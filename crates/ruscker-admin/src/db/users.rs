//! Admin user accounts — per-user password login + roles.
//!
//! Passwords are stored only as argon2id PHC hashes; plaintext never
//! touches the disk. The [`crate::auth::Role`] of each user drives the
//! same route guards as the env-token model it replaces. The
//! `RUSCKER_ADMIN_TOKEN` env var stays a break-glass bootstrap (see
//! [`crate::auth::AdminAuth`]) — it always grants an Admin session and
//! seeds the first account.
//!
//! All write paths attach an `audit_log` row in the same transaction
//! (mirroring the rest of `db::*`), tagged with the acting username.

use anyhow::{Context, Result};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use chrono::{DateTime, Utc};

use crate::auth::Role;
use crate::db::ConfigDb;

/// A user row without the password hash — safe to render.
#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: String,
    pub username: String,
    pub role: Role,
    pub must_change_password: bool,
    /// Group memberships, matched against a spec's `access-groups` for
    /// app visibility (#155). Empty = belongs to no group.
    pub groups: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<String>,
    /// Optional profile fields (#856): department, e-mail, mobile.
    /// `None`/blank when unset.
    pub setor: Option<String>,
    pub email: Option<String>,
    pub celular: Option<String>,
}

/// Global user-account counts shown in the admin KPI band (#1032).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserCounts {
    pub total: i64,
    pub admins: i64,
    pub editors: i64,
    pub viewers: i64,
    pub must_change_password: i64,
}

/// Authoritative filter for the paginated users table (#990 slice 2).
///
/// `visible_groups = None` is the unscoped Admin/break-glass view.
/// `Some(groups)` is an Editor view: Admin accounts are excluded and a row
/// must share at least one exact, case-sensitive group. Keeping this filter
/// in SQL makes the count, page offsets, search and KPI band derive from the
/// same set; filtering a fetched page in Rust would produce lying totals and
/// empty pages.
#[derive(Debug, Clone, Copy)]
pub struct UserFilter<'a> {
    pub search: &'a str,
    pub visible_groups: Option<&'a [String]>,
    pub duplicates_only: bool,
}

/// Normalize a username for storage/lookup: trimmed + lowercased.
/// Usernames are case-insensitive and unique.
pub fn normalize_username(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Normalize an optional e-mail address for storage and uniqueness checks:
/// trimmed + lowercased; blank values become `None`.
pub fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_lowercase())
}

/// Pragmatic syntax check for a non-empty, normalized e-mail address:
/// single `@`, non-empty local part, domain with at least one dot and no
/// leading/trailing/consecutive dots, max 254 chars, no whitespace or control
/// characters.
/// Hours a first / temporary password stays valid (`0` = forever). Set once
/// at start-up from `server.initial-password-validity-hours`; process-wide
/// because every writer of such a password needs it and none of them has
/// the configuration at hand.
static INITIAL_PASSWORD_VALIDITY_HOURS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(ruscker_config::schema::DEFAULT_INITIAL_PASSWORD_VALIDITY_HOURS);

/// Set the validity of first / temporary passwords, in hours (`0` = forever).
pub fn set_initial_password_validity_hours(hours: u32) {
    INITIAL_PASSWORD_VALIDITY_HOURS.store(hours, std::sync::atomic::Ordering::Relaxed);
}

/// The validity of first / temporary passwords, in hours (`0` = forever).
pub fn initial_password_validity_hours() -> u32 {
    INITIAL_PASSWORD_VALIDITY_HOURS.load(std::sync::atomic::Ordering::Relaxed)
}

/// When a password written `now` stops working: only one the account must
/// change (`must_change`) expires, and only when a validity is configured.
fn initial_password_expiry(must_change: bool, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let hours = initial_password_validity_hours();
    (must_change && hours > 0).then(|| now + chrono::Duration::hours(i64::from(hours)))
}

/// Whether the account still owes a password change AND the password it
/// was given for that has expired. Such an account cannot sign in until an
/// administrator (or a reset link) gives it a new password.
pub async fn initial_password_expired(db: &ConfigDb, user_id: &str) -> Result<bool> {
    let now = Utc::now();
    let row: Option<(i64,)> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT 1 FROM users
              WHERE id = ? AND must_change_password = 1
                AND initial_password_expires_at IS NOT NULL
                AND initial_password_expires_at < ?",
        )
        .bind(user_id)
        .bind(now)
        .fetch_optional(pool)
        .await,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT 1::BIGINT FROM users
              WHERE id = $1 AND must_change_password = TRUE
                AND initial_password_expires_at IS NOT NULL
                AND initial_password_expires_at < $2",
        )
        .bind(user_id)
        .bind(now)
        .fetch_optional(pool)
        .await,
    }
    .context("check first-password expiry")?;
    Ok(row.is_some())
}

pub fn is_valid_email(raw: &str) -> bool {
    let email = raw.trim();
    if email.is_empty()
        || email.len() > 254
        || email.chars().any(|c| c.is_whitespace() || c.is_control())
        // A bare address only. These belong to the mailbox grammar
        // (`Name <a@b>`, lists, comments, quoting): a mail library reads
        // them as something other than the text stored here.
        || email.chars().any(|c| "<>\"(),;:[]\\".contains(c))
    {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
}

/// A username is safe iff it's non-empty and made only of identifier-ish
/// chars (letters, digits, `_ . @ -` — `@` so e-mail logins work). It
/// lands un-encoded in the per-user admin action URLs
/// (`/admin/users/{username}/...`), so anything else (`/`, `?`, `#`,
/// space, …) would make the user impossible to edit/delete from the UI
/// (#429, same class as the credential-name fix #423).
pub fn is_valid_username(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
}

/// Parse the stored comma-separated `groups` column into a clean list:
/// trimmed, empties dropped, duplicates removed (first wins, order
/// preserved). Group names are compared case-sensitively against a
/// spec's `access-groups`, so we keep the operator's casing.
pub fn parse_groups(stored: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in stored.split(',') {
        let t = tok.trim();
        if !t.is_empty() && !out.iter().any(|g| g == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// Canonicalize a group list for storage: same cleanup as
/// [`parse_groups`], joined with `,` (no spaces) so the round-trip is
/// stable.
pub fn join_groups(groups: &[String]) -> String {
    parse_groups(&groups.join(",")).join(",")
}

/// Hash a plaintext password with argon2id and a fresh random salt,
/// returning the PHC string to store.
pub fn hash_password(plain: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(plain.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hash password: {e}"))
}

/// Verify a plaintext password against a stored PHC hash. Returns
/// `false` on any parse/verify failure — argon2's verify is the
/// constant-time comparison.
pub fn verify_password(plain: &str, phc: &str) -> bool {
    match PasswordHash::new(phc) {
        Ok(parsed) => Argon2::default()
            .verify_password(plain.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// Number of users with the Admin role. Used to block removing or
/// demoting the last admin (lockout protection).
pub async fn count_admins(db: &ConfigDb) -> Result<i64> {
    // `role` is TEXT without a CHECK: compared case-insensitively, like the
    // Rust parser reads it, so a hand-written `Admin` counts as an admin.
    let sql = "SELECT COUNT(*) FROM users WHERE lower(role) = 'admin'";
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(sql).fetch_one(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(sql).fetch_one(pool).await,
    }
    .context("count admins")?;
    Ok(n)
}

/// Count all roles and pending first-password changes in one query.
///
/// The search term intentionally does not affect KPIs, matching the existing
/// page behaviour, but the authorization scope does: an Editor's KPI band
/// must never reveal accounts outside their group boundary.
pub async fn counts(db: &ConfigDb, visible_groups: Option<&[String]>) -> Result<UserCounts> {
    const SELECT: &str = "SELECT COUNT(*),
                                 COUNT(CASE WHEN lower(role) = 'admin' THEN 1 END),
                                 COUNT(CASE WHEN lower(role) = 'editor' THEN 1 END),
                                 COUNT(CASE WHEN lower(role) = 'viewer' THEN 1 END),
                                 COUNT(CASE WHEN must_change_password = TRUE THEN 1 END)
                            FROM users
                           WHERE 1=1";
    let (total, admins, editors, viewers, must_change_password): (i64, i64, i64, i64, i64) =
        match db {
            ConfigDb::Sqlite(pool) => {
                let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> =
                    sqlx::QueryBuilder::new(SELECT);
                push_visibility_sqlite(&mut qb, visible_groups);
                qb.build_query_as().fetch_one(pool).await
            }
            ConfigDb::Postgres(pool) => {
                let mut qb: sqlx::QueryBuilder<sqlx::Postgres> =
                    sqlx::QueryBuilder::new(SELECT);
                push_visibility_postgres(&mut qb, visible_groups);
                qb.build_query_as().fetch_one(pool).await
            }
        }
        .context("count users by role")?;
    Ok(UserCounts {
        total,
        admins,
        editors,
        viewers,
        must_change_password,
    })
}

/// Whether any admin account exists yet. Drives the bootstrap flow:
/// with no admin user, login falls back to the break-glass token and
/// the setup wizard.
pub async fn any_admin_exists(db: &ConfigDb) -> Result<bool> {
    Ok(count_admins(db).await? > 0)
}

/// Whether any user at all exists (used by the login page to decide
/// between the bootstrap and the normal form).
pub async fn any_user_exists(db: &ConfigDb) -> Result<bool> {
    let sql = "SELECT COUNT(*) FROM users";
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(sql).fetch_one(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(sql).fetch_one(pool).await,
    }
    .context("count users")?;
    Ok(n > 0)
}

/// Map a `(username, role, must_change, created_at, created_by)` tuple
/// to a [`UserRow`]. An unknown role string falls back to Viewer (the
/// least-privileged) so a hand-tampered DB can't escalate.
#[allow(clippy::too_many_arguments)]
fn row_from(
    id: String,
    username: String,
    role: String,
    must_change: bool,
    groups: String,
    created_at: DateTime<Utc>,
    created_by: Option<String>,
    setor: Option<String>,
    email: Option<String>,
    celular: Option<String>,
) -> UserRow {
    // Treat a stored empty string the same as NULL (the form may submit
    // blanks); keep only non-empty trimmed values.
    let clean = |s: Option<String>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    // An unparseable stored role falls back to the LEAST privilege, which is
    // the right default — but it used to do so silently, and a row that
    // suddenly reads as Viewer is exactly the "why did my admin lose access?"
    // mystery nobody can debug from the UI. `role` is plain TEXT with no
    // CHECK, so a hand-edited row or an external provisioner (#934) can put
    // anything there. Say so once per read; an operator needs the row's name.
    let role = match Role::parse(&role) {
        Some(parsed) => parsed,
        None => {
            tracing::warn!(
                username = %username,
                stored_role = %role,
                "stored role does not parse; treating the account as Viewer"
            );
            Role::Viewer
        }
    };
    UserRow {
        id,
        username,
        role,
        // `must_change_password` reads as `bool` on both backends: sqlx
        // decodes SQLite's INTEGER 0/1 and Postgres' native BOOLEAN.
        must_change_password: must_change,
        groups: parse_groups(&groups),
        created_at,
        created_by,
        setor: clean(setor),
        email: clean(email),
        celular: clean(celular),
    }
}

/// List all users (no hashes), most-recent first.
pub async fn list_all(db: &ConfigDb) -> Result<Vec<UserRow>> {
    type Row = (
        String,
        String,
        String,
        bool,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let sql = "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
           FROM users
          ORDER BY created_at DESC, username ASC";
    let rows: Vec<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(sql).fetch_all(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(sql).fetch_all(pool).await,
    }
    .context("list users")?;
    Ok(rows
        .into_iter()
        .map(|(id, u, r, m, g, c, by, se, em, ce)| row_from(id, u, r, m, g, c, by, se, em, ce))
        .collect())
}

/// Editor usernames whose authoritative membership list is empty.
///
/// This is a startup migration safety check for scoped Editor delegation
/// (#990). Read only Editor rows and apply [`parse_groups`] in Rust so a
/// hand-edited value containing only commas/whitespace is treated exactly
/// like the request-time scope resolver would treat it.
pub async fn editors_without_groups(db: &ConfigDb) -> Result<Vec<String>> {
    let sql = "SELECT username, groups
                 FROM users
                WHERE lower(role) = 'editor'
                ORDER BY username ASC";
    let rows: Vec<(String, String)> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(sql).fetch_all(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(sql).fetch_all(pool).await,
    }
    .context("list Editor accounts without groups")?;
    Ok(rows
        .into_iter()
        .filter_map(|(username, groups)| parse_groups(&groups).is_empty().then_some(username))
        .collect())
}

/// Escape `%`, `_` and `\` in a user-typed search term so each matches
/// literally under SQL `LIKE`, then wrap it in `%…%` for a substring
/// match. Both dialects use `\` as the escape character (Postgres by
/// default; SQLite via an explicit `ESCAPE '\'` clause).
fn like_pattern(term: &str) -> String {
    let mut pat = String::with_capacity(term.len() + 2);
    pat.push('%');
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pat.push('\\');
        }
        pat.push(c);
    }
    pat.push('%');
    pat
}

/// The two case variants of a search pattern for the SQLite arm.
///
/// SQLite's `LIKE` only case-folds ASCII, so `JOÃO` would not match a
/// stored `João` (the `Ã`/`ã` pair doesn't fold) while Postgres'
/// `ILIKE` folds full Unicode. Rust's `to_lowercase`/`to_uppercase`
/// ARE Unicode-aware, so matching against both variants covers an
/// accented query in either case against stored text in the usual
/// forms (lowercase, Capitalized, ALL CAPS). Text with mixed-case
/// accents mid-word (`GesTÃo`) can still evade — acceptable for a
/// search box, and impossible to fix in stock SQLite without ICU.
fn like_patterns_sqlite(term: &str) -> (String, String) {
    (
        like_pattern(&term.to_lowercase()),
        like_pattern(&term.to_uppercase()),
    )
}

/// Push the search predicate shared by both SQL dialects.
///
/// SQLite receives lowercase + uppercase variants because its built-in
/// `LIKE` only folds ASCII; Postgres uses the same predicate with `ILIKE`.
fn push_search_sqlite(qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>, search: &str) {
    if search.is_empty() {
        return;
    }
    let (lo, up) = like_patterns_sqlite(search);
    qb.push(" AND (");
    for (index, column) in ["username", "groups", "setor", "email", "celular"]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            qb.push(" OR ");
        }
        if matches!(column, "setor" | "email" | "celular") {
            qb.push("COALESCE(").push(column).push(", '')");
        } else {
            qb.push(column);
        }
        qb.push(" LIKE ").push_bind(lo.clone()).push(" ESCAPE '\\'");
        qb.push(" OR ");
        if matches!(column, "setor" | "email" | "celular") {
            qb.push("COALESCE(").push(column).push(", '')");
        } else {
            qb.push(column);
        }
        qb.push(" LIKE ").push_bind(up.clone()).push(" ESCAPE '\\'");
    }
    qb.push(")");
}

fn push_search_postgres(qb: &mut sqlx::QueryBuilder<sqlx::Postgres>, search: &str) {
    if search.is_empty() {
        return;
    }
    let pattern = like_pattern(search);
    qb.push(" AND (");
    for (index, column) in ["username", "groups", "setor", "email", "celular"]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            qb.push(" OR ");
        }
        if matches!(column, "setor" | "email" | "celular") {
            qb.push("COALESCE(").push(column).push(", '')");
        } else {
            qb.push(column);
        }
        qb.push(" ILIKE ").push_bind(pattern.clone());
    }
    qb.push(")");
}

/// Push the Editor visibility boundary using exact CSV tokens.
///
/// The `users.groups` column is authoritative for this page. Delimiter
/// wrapping makes `time-a` distinct from `time-ab`; `instr`/`strpos` keep
/// matching case-sensitive and avoid treating `%` or `_` in group names as
/// SQL wildcards. `Some([])` deliberately emits `1=0` (fail closed).
fn push_visibility_sqlite(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    visible_groups: Option<&[String]>,
) {
    let Some(groups) = visible_groups else {
        return;
    };
    // `lower(role)` rather than a bare comparison: the column is plain TEXT
    // with no CHECK, so it is only lowercase because every write goes through
    // `Role::as_str`. An externally provisioned row — the OIDC/LDAP work of
    // #934 adds another writer — storing `Admin` must not slip past the one
    // boundary that keeps Editors away from admin accounts.
    qb.push(" AND lower(role) <> 'admin' AND (");
    if groups.is_empty() {
        qb.push("1=0");
    } else {
        for (index, group) in groups.iter().enumerate() {
            if index > 0 {
                qb.push(" OR ");
            }
            qb.push("instr(',' || groups || ',', ")
                .push_bind(format!(",{group},"))
                .push(") > 0");
        }
    }
    qb.push(")");
}

fn push_visibility_postgres(
    qb: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    visible_groups: Option<&[String]>,
) {
    let Some(groups) = visible_groups else {
        return;
    };
    // Same case-insensitive guard as the SQLite arm — see there for why.
    qb.push(" AND lower(role) <> 'admin' AND (");
    if groups.is_empty() {
        qb.push("1=0");
    } else {
        for (index, group) in groups.iter().enumerate() {
            if index > 0 {
                qb.push(" OR ");
            }
            qb.push("strpos(',' || groups || ',', ")
                .push_bind(format!(",{group},"))
                .push(") > 0");
        }
    }
    qb.push(")");
}

const DUPLICATE_EMAIL_PREDICATE: &str = " AND email IS NOT NULL AND trim(email) <> '' \
    AND lower(trim(email)) IN (\
        SELECT lower(trim(email)) \
          FROM users \
         WHERE email IS NOT NULL AND trim(email) <> '' \
         GROUP BY lower(trim(email)) \
        HAVING COUNT(*) > 1\
    )";

/// Count the users matching a search term — the total behind
/// [`list_page`]'s pagination (#999). A blank `search` counts every
/// account; otherwise it's the same case-insensitive substring filter
/// over username, groups and the profile fields.
pub async fn count_filtered(db: &ConfigDb, filter: &UserFilter<'_>) -> Result<i64> {
    let search = filter.search.trim();
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> =
                sqlx::QueryBuilder::new("SELECT COUNT(*) FROM users WHERE 1=1");
            push_search_sqlite(&mut qb, search);
            push_visibility_sqlite(&mut qb, filter.visible_groups);
            if filter.duplicates_only {
                qb.push(DUPLICATE_EMAIL_PREDICATE);
            }
            qb.build_query_as().fetch_one(pool).await
        }
        ConfigDb::Postgres(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Postgres> =
                sqlx::QueryBuilder::new("SELECT COUNT(*) FROM users WHERE 1=1");
            push_search_postgres(&mut qb, search);
            push_visibility_postgres(&mut qb, filter.visible_groups);
            if filter.duplicates_only {
                qb.push(DUPLICATE_EMAIL_PREDICATE);
            }
            qb.build_query_as().fetch_one(pool).await
        }
    }
    .context("count users (filtered)")?;
    Ok(n)
}

/// One page of users (no hashes), most-recent first — the paginated
/// sibling of [`list_all`] (#999), so the users admin page stays fast
/// with thousands of accounts. `search` filters by a case-insensitive
/// substring over username, groups, setor, email and celular; blank
/// means no filter. The caller derives `limit`/`offset` from its page
/// number.
pub async fn list_page(
    db: &ConfigDb,
    filter: &UserFilter<'_>,
    limit: i64,
    offset: i64,
) -> Result<Vec<UserRow>> {
    list_page_ordered(db, filter, UserOrder::default(), limit, offset).await
}

/// Every user matching `filter`, unpaginated — the CSV export (#1056).
/// Same WHERE clause (search + Editor visibility) as [`list_page`], so
/// "export filtered" is exactly the set the page would show across all
/// its pages, and a scoped Editor can't export rows they can't list.
pub async fn list_filtered(db: &ConfigDb, filter: &UserFilter<'_>) -> Result<Vec<UserRow>> {
    list_with(db, filter, UserOrder::default(), None).await
}

/// Server-side sort of the users table (#1057): with pagination in SQL
/// (#999) a client-side sort could only reorder the visible page, so the
/// order lives in the query. A closed enum, never a user string, reaches
/// the `ORDER BY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserOrder {
    /// The historical default: newest accounts first.
    #[default]
    CreatedDesc,
    CreatedAsc,
    UsernameAsc,
    UsernameDesc,
    RoleAsc,
    RoleDesc,
    /// Accounts with the same e-mail next to each other, oldest first: the
    /// default order of the duplicates filter. There is no e-mail column
    /// header; the page asks for this order when the filter is on and no
    /// other was chosen.
    EmailAsc,
}

impl UserOrder {
    /// `(sort, dir)` from the page's query string → an order. Unknown
    /// values fall back to the default rather than erroring: a stale or
    /// hand-typed URL still renders the page.
    pub fn parse(sort: &str, dir: &str) -> Self {
        let desc = dir.eq_ignore_ascii_case("desc");
        match sort.to_ascii_lowercase().as_str() {
            "username" if desc => Self::UsernameDesc,
            "username" => Self::UsernameAsc,
            "role" if desc => Self::RoleDesc,
            "role" => Self::RoleAsc,
            "created" if dir.eq_ignore_ascii_case("asc") => Self::CreatedAsc,
            "email" => Self::EmailAsc,
            _ => Self::CreatedDesc,
        }
    }

    /// Canonical `(sort, dir)` pair for links and hidden inputs.
    pub fn as_query(self) -> (&'static str, &'static str) {
        match self {
            Self::CreatedDesc => ("created", "desc"),
            Self::CreatedAsc => ("created", "asc"),
            Self::UsernameAsc => ("username", "asc"),
            Self::UsernameDesc => ("username", "desc"),
            Self::RoleAsc => ("role", "asc"),
            Self::RoleDesc => ("role", "desc"),
            Self::EmailAsc => ("email", "asc"),
        }
    }

    /// The `ORDER BY` clause, with `username` as the tie-breaker so pages
    /// never overlap or skip a row between two requests.
    fn sql(self) -> &'static str {
        match self {
            Self::CreatedDesc => " ORDER BY created_at DESC, username ASC",
            Self::CreatedAsc => " ORDER BY created_at ASC, username ASC",
            Self::UsernameAsc => " ORDER BY username ASC",
            Self::UsernameDesc => " ORDER BY username DESC",
            Self::RoleAsc => " ORDER BY role ASC, username ASC",
            Self::RoleDesc => " ORDER BY role DESC, username ASC",
            Self::EmailAsc => " ORDER BY lower(trim(email)) ASC, created_at ASC, username ASC",
        }
    }
}

pub async fn list_page_ordered(
    db: &ConfigDb,
    filter: &UserFilter<'_>,
    order: UserOrder,
    limit: i64,
    offset: i64,
) -> Result<Vec<UserRow>> {
    list_with(db, filter, order, Some((limit, offset))).await
}

/// Shared SELECT for [`list_page_ordered`] / [`list_filtered`]: one place
/// owns the column list, the search/visibility predicates and the ordering.
async fn list_with(
    db: &ConfigDb,
    filter: &UserFilter<'_>,
    order: UserOrder,
    page: Option<(i64, i64)>,
) -> Result<Vec<UserRow>> {
    type Row = (
        String,
        String,
        String,
        bool,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    const SELECT: &str = "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
                   FROM users
                  WHERE 1=1";
    let search = filter.search.trim();
    let order_sql = order.sql();
    let rows: Vec<Row> = match db {
        ConfigDb::Sqlite(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> = sqlx::QueryBuilder::new(SELECT);
            push_search_sqlite(&mut qb, search);
            push_visibility_sqlite(&mut qb, filter.visible_groups);
            if filter.duplicates_only {
                qb.push(DUPLICATE_EMAIL_PREDICATE);
            }
            qb.push(order_sql);
            if let Some((limit, offset)) = page {
                qb.push(" LIMIT ").push_bind(limit).push(" OFFSET ").push_bind(offset);
            }
            qb.build_query_as().fetch_all(pool).await
        }
        ConfigDb::Postgres(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Postgres> = sqlx::QueryBuilder::new(SELECT);
            push_search_postgres(&mut qb, search);
            push_visibility_postgres(&mut qb, filter.visible_groups);
            if filter.duplicates_only {
                qb.push(DUPLICATE_EMAIL_PREDICATE);
            }
            qb.push(order_sql);
            if let Some((limit, offset)) = page {
                qb.push(" LIMIT ").push_bind(limit).push(" OFFSET ").push_bind(offset);
            }
            qb.build_query_as().fetch_all(pool).await
        }
    }
    .context("list users")?;
    Ok(rows
        .into_iter()
        .map(|(id, u, r, m, g, c, by, se, em, ce)| row_from(id, u, r, m, g, c, by, se, em, ce))
        .collect())
}

/// An account exactly as a handler read it, to be handed back to the write
/// that follows (`*_checked` functions).
///
/// A handler decides on a row it read — "this Editor may touch this account",
/// "the e-mail in the form is the one it already has" — and then writes in a
/// separate statement that finds the account by NAME. In between, an Admin
/// can move the account to another team, promote it to Admin, or delete it
/// and create another with the same name; the write would then land on an
/// account the handler never authorized. The checked writes re-assert, inside
/// their own transaction, that the row is still the one that was read, and
/// fail with [`AccountChanged`] otherwise.
///
/// The values are the STORED text (not the parsed [`UserRow`]), so the
/// comparison in SQL is exact whatever the stored spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSnapshot {
    id: String,
    role: String,
    groups: String,
    email: Option<String>,
}

/// A checked write found the account different from the snapshot it was
/// given: changed, or replaced by another account of the same name.
#[derive(Debug, thiserror::Error)]
#[error("the account changed since it was read")]
pub struct AccountChanged;

/// Whether an error from a `*_checked` write is [`AccountChanged`].
pub fn is_account_changed(e: &anyhow::Error) -> bool {
    e.downcast_ref::<AccountChanged>().is_some()
}

/// First statement of a checked write (SQLite): a write that changes nothing
/// and matches only while the row equals the snapshot. Being a write, it
/// takes the database's write lock at once, so the row cannot change between
/// this check and the statements that follow in the transaction.
pub(crate) async fn claim_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    username: &str,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let Some(snap) = snapshot else { return Ok(()) };
    let res = sqlx::query(
        "UPDATE users SET updated_at = updated_at
          WHERE username = ? AND id = ? AND role = ? AND groups = ? AND email IS ?",
    )
    .bind(username)
    .bind(&snap.id)
    .bind(&snap.role)
    .bind(&snap.groups)
    .bind(&snap.email)
    .execute(&mut **tx)
    .await
    .context("claim account snapshot")?;
    if res.rows_affected() == 0 {
        return Err(AccountChanged.into());
    }
    Ok(())
}

/// Postgres twin of [`claim_sqlite`]: the no-op update takes the row lock,
/// held until the transaction ends.
pub(crate) async fn claim_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    username: &str,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let Some(snap) = snapshot else { return Ok(()) };
    let res = sqlx::query(
        "UPDATE users SET updated_at = updated_at
          WHERE username = $1 AND id = $2 AND role = $3 AND groups = $4
            AND email IS NOT DISTINCT FROM $5",
    )
    .bind(username)
    .bind(&snap.id)
    .bind(&snap.role)
    .bind(&snap.groups)
    .bind(&snap.email)
    .execute(&mut **tx)
    .await
    .context("claim account snapshot")?;
    if res.rows_affected() == 0 {
        return Err(AccountChanged.into());
    }
    Ok(())
}

/// Fetch one user by (normalized) username, without the hash.
pub async fn fetch(db: &ConfigDb, username: &str) -> Result<Option<UserRow>> {
    Ok(fetch_with_snapshot(db, username).await?.map(|(user, _)| user))
}

/// [`fetch`], plus the [`AccountSnapshot`] of that same read — for a handler
/// that will authorize on the row and then write with a `*_checked` function.
pub async fn fetch_with_snapshot(
    db: &ConfigDb,
    username: &str,
) -> Result<Option<(UserRow, AccountSnapshot)>> {
    type Row = (
        String,
        String,
        String,
        bool,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let username = normalize_username(username);
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
               FROM users WHERE username = ?",
        )
        .bind(&username)
        .fetch_optional(pool)
        .await,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
               FROM users WHERE username = $1",
        )
        .bind(&username)
        .fetch_optional(pool)
        .await,
    }
    .with_context(|| format!("fetch user {username}"))?;
    Ok(row.map(|(id, u, r, m, g, c, by, se, em, ce)| {
        let snapshot = AccountSnapshot {
            id: id.clone(),
            role: r.clone(),
            groups: g.clone(),
            email: em.clone(),
        };
        (row_from(id, u, r, m, g, c, by, se, em, ce), snapshot)
    }))
}

/// Fetch the oldest user account owning `email` (case-insensitive, trimmed),
/// optionally excluding `exclude_username` (used when editing an existing user).
/// Returns `None` when `email` is blank or no other account holds it.
pub async fn find_by_email(
    db: &ConfigDb,
    email: &str,
    exclude_username: Option<&str>,
) -> Result<Option<UserRow>> {
    type Row = (
        String,
        String,
        String,
        bool,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let Some(email) = normalize_email(email) else {
        return Ok(None);
    };
    let exclude = exclude_username.map(normalize_username);
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => match exclude {
            Some(ref u) => {
                sqlx::query_as(
                    "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
                       FROM users
                      WHERE lower(trim(email)) = ? AND username <> ?
                      ORDER BY created_at ASC, username ASC
                      LIMIT 1",
                )
                .bind(&email)
                .bind(u)
                .fetch_optional(pool)
                .await
            }
            None => {
                sqlx::query_as(
                    "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
                       FROM users
                      WHERE lower(trim(email)) = ?
                      ORDER BY created_at ASC, username ASC
                      LIMIT 1",
                )
                .bind(&email)
                .fetch_optional(pool)
                .await
            }
        },
        ConfigDb::Postgres(pool) => match exclude {
            Some(ref u) => {
                sqlx::query_as(
                    "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
                       FROM users
                      WHERE lower(trim(email)) = $1 AND username <> $2
                      ORDER BY created_at ASC, username ASC
                      LIMIT 1",
                )
                .bind(&email)
                .bind(u)
                .fetch_optional(pool)
                .await
            }
            None => {
                sqlx::query_as(
                    "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
                       FROM users
                      WHERE lower(trim(email)) = $1
                      ORDER BY created_at ASC, username ASC
                      LIMIT 1",
                )
                .bind(&email)
                .fetch_optional(pool)
                .await
            }
        },
    }
    .context("find user by email")?;
    Ok(row.map(|(id, u, r, m, g, c, by, se, em, ce)| row_from(id, u, r, m, g, c, by, se, em, ce)))
}

/// Map of every normalized non-empty e-mail currently in `users` to its
/// oldest owning username. Used by CSV import preview to flag conflicts in
/// a single query instead of per-row lookups.
pub async fn existing_emails(db: &ConfigDb) -> Result<std::collections::HashMap<String, String>> {
    const SQL: &str = "SELECT lower(trim(email)), username
                         FROM users
                        WHERE email IS NOT NULL AND trim(email) <> ''
                        ORDER BY created_at ASC, username ASC";
    let rows: Vec<(String, String)> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(SQL).fetch_all(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(SQL).fetch_all(pool).await,
    }
    .context("list existing emails")?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for (email, username) in rows {
        map.entry(email).or_insert(username);
    }
    Ok(map)
}

/// Count how many user accounts share a non-empty normalized e-mail with at
/// least one other account.
pub async fn duplicate_email_count(db: &ConfigDb) -> Result<i64> {
    const SQL: &str = "SELECT COUNT(*)
                         FROM users
                        WHERE email IS NOT NULL AND trim(email) <> ''
                          AND lower(trim(email)) IN (
                              SELECT lower(trim(email))
                                FROM users
                               WHERE email IS NOT NULL AND trim(email) <> ''
                               GROUP BY lower(trim(email))
                              HAVING COUNT(*) > 1
                          )";
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
    }
    .context("count duplicate email accounts")?;
    Ok(n)
}

/// Fetch one user by the account's permanent id (the `sub` an SSO client
/// holds), without the hash. Used where a token names the person: the
/// id cannot change hands, a username can.
pub async fn fetch_by_id(db: &ConfigDb, id: &str) -> Result<Option<UserRow>> {
    type Row = (
        String,
        String,
        String,
        bool,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
               FROM users WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular
               FROM users WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await,
    }
    .context("fetch user by id")?;
    Ok(row.map(|(id, u, r, m, g, c, by, se, em, ce)| row_from(id, u, r, m, g, c, by, se, em, ce)))
}

/// Verify a login. Returns the [`UserRow`] on a correct password,
/// `None` on unknown username or wrong password (indistinguishable to
/// the caller). Always runs an argon2 verify — even for an unknown
/// user, against a dummy hash — so response time doesn't reveal
/// whether the username exists.
pub async fn verify_login(
    db: &ConfigDb,
    username: &str,
    password: &str,
) -> Result<Option<UserRow>> {
    Ok(verify_login_with_epoch(db, username, password).await?.map(|(user, _)| user))
}

/// [`verify_login`], also returning the account's authentication
/// generation read in the SAME row as the password hash and role. A
/// session minted with it dies as soon as a later change moves the
/// generation, even one that landed while the password was being checked
/// (security review 2026-11-19).
pub async fn verify_login_with_epoch(
    db: &ConfigDb,
    username: &str,
    password: &str,
) -> Result<Option<(UserRow, i64)>> {
    type Row = (
        String,
        String,
        String,
        bool,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        i64,
    );
    let username = normalize_username(username);
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular, password_hash, auth_epoch
               FROM users WHERE username = ?",
        )
        .bind(&username)
        .fetch_optional(pool)
        .await,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT id, username, role, must_change_password, groups, created_at, created_by, setor, email, celular, password_hash, auth_epoch
               FROM users WHERE username = $1",
        )
        .bind(&username)
        .fetch_optional(pool)
        .await,
    }
    .with_context(|| format!("login lookup {username}"))?;

    // argon2id is ~tens of ms of pure CPU — run it on the blocking
    // pool so it can't stall a tokio worker (and every proxied request
    // sharing it) during a login burst (#744). The unknown-username
    // branch spends the same verify time on a decoy hash so response
    // timing doesn't reveal whether the account exists.
    let pw = password.to_string();
    let (hash_to_check, found) = match &row {
        Some((.., hash, _)) => (hash.clone(), true),
        None => (dummy_hash().to_string(), false),
    };
    let verified = tokio::task::spawn_blocking(move || verify_password(&pw, &hash_to_check))
        .await
        .context("password verify task")?;
    match row {
        Some((id, u, r, m, g, c, by, se, em, ce, _, epoch)) if found && verified => {
            Ok(Some((row_from(id, u, r, m, g, c, by, se, em, ce), epoch)))
        }
        _ => Ok(None),
    }
}

/// What a queued first password is checked against at the moment it is
/// sent: the account's address, its stored password hash, and whether that
/// password is still a first password that has not expired. `None` when no
/// account has this id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTarget {
    pub email: Option<String>,
    pub password_hash: String,
    /// Still to be changed at first sign-in, and not past its validity.
    pub first_password_usable: bool,
}

pub async fn mail_target(db: &ConfigDb, user_id: &str) -> Result<Option<MailTarget>> {
    type Row = (Option<String>, String, bool, Option<DateTime<Utc>>);
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT email, password_hash, must_change_password, initial_password_expires_at
               FROM users WHERE id = ?",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT email, password_hash, must_change_password, initial_password_expires_at
               FROM users WHERE id = $1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await,
    }
    .context("mail target of an account")?;
    Ok(row.map(|(email, password_hash, must_change, expires_at)| MailTarget {
        email,
        password_hash,
        first_password_usable: must_change && expires_at.is_none_or(|at| at > Utc::now()),
    }))
}

/// The id and stored password hash of the account with this username;
/// `None` when it does not exist. Used to tie a first-password e-mail to
/// the exact password it carries.
pub async fn id_and_password_hash(db: &ConfigDb, username: &str) -> Result<Option<(String, String)>> {
    let username = normalize_username(username);
    let row: Option<(String, String)> = match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query_as("SELECT id, password_hash FROM users WHERE username = ?")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query_as("SELECT id, password_hash FROM users WHERE username = $1")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
    }
    .with_context(|| format!("password hash of {username}"))?;
    Ok(row)
}

/// The account's immutable id, role and authentication generation, read
/// together; `None` when the account does not exist. What a session is
/// minted against.
pub async fn account_ref(db: &ConfigDb, username: &str) -> Result<Option<(String, Role, i64)>> {
    let username = normalize_username(username);
    let row: Option<(String, String, i64)> = match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query_as("SELECT id, role, auth_epoch FROM users WHERE username = ?")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query_as("SELECT id, role, auth_epoch FROM users WHERE username = $1")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
    }
    .with_context(|| format!("account of {username}"))?;
    Ok(row.map(|(id, role, epoch)| (id, Role::parse(&role).unwrap_or(Role::Viewer), epoch)))
}

/// The account's role and authentication generation, read together;
/// `None` when the account does not exist.
pub async fn role_and_epoch(db: &ConfigDb, username: &str) -> Result<Option<(Role, i64)>> {
    let username = normalize_username(username);
    let row: Option<(String, i64)> = match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query_as("SELECT role, auth_epoch FROM users WHERE username = ?")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query_as("SELECT role, auth_epoch FROM users WHERE username = $1")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
    }
    .with_context(|| format!("role and auth epoch of {username}"))?;
    Ok(row.map(|(role, epoch)| (Role::parse(&role).unwrap_or(Role::Viewer), epoch)))
}

/// A real argon2id hash of a throwaway password, computed once, used
/// only to keep unknown-username logins as slow as real ones.
fn dummy_hash() -> &'static str {
    use std::sync::OnceLock;
    static H: OnceLock<String> = OnceLock::new();
    H.get_or_init(|| hash_password("ruscker-timing-decoy").expect("hash dummy"))
}

/// Optional profile fields supplied on account creation.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProfileInput<'a> {
    pub setor: Option<&'a str>,
    pub email: Option<&'a str>,
    pub celular: Option<&'a str>,
}

/// Create a new user. `must_change` marks the optional first-login
/// password-change prompt. Errors if the username already exists.
pub async fn create(
    db: &ConfigDb,
    username: &str,
    password: &str,
    role: Role,
    must_change: bool,
    groups: &[String],
    actor: Option<&str>,
) -> Result<()> {
    create_with_profile(
        db,
        username,
        password,
        role,
        must_change,
        groups,
        ProfileInput::default(),
        actor,
    )
    .await
}

/// Create a new user together with its optional profile fields (`setor`,
/// normalized `email`, `celular`) in a single transaction.
#[allow(clippy::too_many_arguments)]
pub async fn create_with_profile(
    db: &ConfigDb,
    username: &str,
    password: &str,
    role: Role,
    must_change: bool,
    groups: &[String],
    profile: ProfileInput<'_>,
    actor: Option<&str>,
) -> Result<()> {
    let user = prepare_new_user(username, password, role, must_change, groups, profile, None, actor)
        .await?;
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin user tx")?;
            insert_prepared_sqlite(&mut tx, &user).await?;
            tx.commit().await.context("commit user create")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin user tx")?;
            insert_prepared_pg(&mut tx, &user).await?;
            tx.commit().await.context("commit user create")?;
        }
    }
    Ok(())
}

/// A new account ready to be written: everything normalized and the
/// password already hashed, so the insert can run inside a transaction that
/// also does something else (approving an access request) without the slow
/// hash holding the database's write lock.
#[derive(Debug, Clone)]
pub struct PreparedUser {
    id: String,
    pub username: String,
    hash: String,
    role: Role,
    must_change: bool,
    groups: String,
    setor: Option<String>,
    email: Option<String>,
    celular: Option<String>,
    full_name: Option<String>,
    actor: Option<String>,
    now: DateTime<Utc>,
}

/// Normalize the fields of a new account and hash its password (see
/// [`PreparedUser`]). `full_name` is cleaned as [`clean_full_name`] does.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_new_user(
    username: &str,
    password: &str,
    role: Role,
    must_change: bool,
    groups: &[String],
    profile: ProfileInput<'_>,
    full_name: Option<&str>,
    actor: Option<&str>,
) -> Result<PreparedUser> {
    fn norm(s: Option<&str>) -> Option<String> {
        s.map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
    }
    // argon2id hashing is CPU-bound — blocking pool, not a tokio
    // worker (#744).
    let hash = {
        let pw = password.to_string();
        tokio::task::spawn_blocking(move || hash_password(&pw))
            .await
            .context("password hash task")??
    };
    Ok(PreparedUser {
        id: uuid::Uuid::new_v4().to_string(),
        username: normalize_username(username),
        hash,
        role,
        must_change,
        groups: join_groups(groups),
        setor: norm(profile.setor),
        email: profile.email.and_then(normalize_email),
        celular: norm(profile.celular),
        full_name: full_name.and_then(clean_full_name),
        actor: actor.map(str::to_string),
        now: Utc::now(),
    })
}

impl PreparedUser {
    /// The initial profile gets its own `user.profile` audit row, written in
    /// the creation transaction, so the log shows the first e-mail an account
    /// had (`user.create` records only the role). No row when nothing was
    /// filled in.
    fn profile_diff(&self) -> Option<String> {
        (self.setor.is_some() || self.email.is_some() || self.celular.is_some()).then(|| {
            serde_json::json!({ "setor": self.setor, "email": self.email, "celular": self.celular })
                .to_string()
        })
    }
}

/// Insert a [`PreparedUser`] and its audit rows inside the caller's
/// transaction (SQLite). Fails when the username is taken.
pub(crate) async fn insert_prepared_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    u: &PreparedUser,
) -> Result<()> {
    let actor = u.actor.as_deref();
    let target = format!("user:{}", u.username);
    sqlx::query(
        "INSERT INTO users
           (id, username, password_hash, role, must_change_password,
            groups, setor, email, celular, created_at, updated_at, created_by,
            initial_password_expires_at, full_name)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&u.id)
    .bind(&u.username)
    .bind(&u.hash)
    .bind(u.role.as_str())
    .bind(u.must_change as i64)
    .bind(&u.groups)
    .bind(&u.setor)
    .bind(&u.email)
    .bind(&u.celular)
    .bind(u.now)
    .bind(u.now)
    .bind(actor)
    .bind(initial_password_expiry(u.must_change, u.now))
    .bind(&u.full_name)
    .execute(&mut **tx)
    .await
    .with_context(|| format!("insert user {}", u.username))?;
    audit(tx, actor, "user.create", &u.username, &u.role, u.now).await?;
    if let Some(diff) = u.profile_diff() {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES (?, 'user.profile', ?, ?, ?)",
        )
        .bind(actor)
        .bind(&target)
        .bind(diff)
        .bind(u.now)
        .execute(&mut **tx)
        .await
        .context("audit initial profile")?;
    }
    if let Some(name) = &u.full_name {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES (?, 'user.full-name', ?, ?, ?)",
        )
        .bind(actor)
        .bind(&target)
        .bind(serde_json::json!({ "full_name": name }).to_string())
        .bind(u.now)
        .execute(&mut **tx)
        .await
        .context("audit initial full name")?;
    }
    Ok(())
}

/// Postgres twin of [`insert_prepared_sqlite`].
pub(crate) async fn insert_prepared_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    u: &PreparedUser,
) -> Result<()> {
    let actor = u.actor.as_deref();
    let target = format!("user:{}", u.username);
    sqlx::query(
        "INSERT INTO users
           (id, username, password_hash, role, must_change_password,
            groups, setor, email, celular, created_at, updated_at, created_by,
            initial_password_expires_at, full_name)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(&u.id)
    .bind(&u.username)
    .bind(&u.hash)
    .bind(u.role.as_str())
    .bind(u.must_change)
    .bind(&u.groups)
    .bind(&u.setor)
    .bind(&u.email)
    .bind(&u.celular)
    .bind(u.now)
    .bind(u.now)
    .bind(actor)
    .bind(initial_password_expiry(u.must_change, u.now))
    .bind(&u.full_name)
    .execute(&mut **tx)
    .await
    .with_context(|| format!("insert user {}", u.username))?;
    audit_pg(tx, actor, "user.create", &u.username, &u.role, u.now).await?;
    if let Some(diff) = u.profile_diff() {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES ($1, 'user.profile', $2, $3, $4)",
        )
        .bind(actor)
        .bind(&target)
        .bind(diff)
        .bind(u.now)
        .execute(&mut **tx)
        .await
        .context("audit initial profile")?;
    }
    if let Some(name) = &u.full_name {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES ($1, 'user.full-name', $2, $3, $4)",
        )
        .bind(actor)
        .bind(&target)
        .bind(serde_json::json!({ "full_name": name }).to_string())
        .bind(u.now)
        .execute(&mut **tx)
        .await
        .context("audit initial full name")?;
    }
    Ok(())
}

/// Replace a user's password and set/clear the must-change prompt.
pub async fn set_password(
    db: &ConfigDb,
    username: &str,
    new_password: &str,
    must_change: bool,
    actor: Option<&str>,
) -> Result<()> {
    match set_password_guarded(db, username, new_password, must_change, actor, None, None).await? {
        Some(_) => Ok(()),
        None => anyhow::bail!("user {} not found", normalize_username(username)),
    }
}

/// [`set_password`], applied only while the account still equals `snapshot`
/// ([`AccountChanged`] otherwise) — an administrator resetting someone
/// else's password must not reach an account that was meanwhile promoted or
/// replaced.
pub async fn set_password_checked(
    db: &ConfigDb,
    username: &str,
    new_password: &str,
    must_change: bool,
    actor: Option<&str>,
    snapshot: &AccountSnapshot,
) -> Result<()> {
    match set_password_guarded(db, username, new_password, must_change, actor, None, Some(snapshot))
        .await?
    {
        Some(_) => Ok(()),
        None => anyhow::bail!("user {} not found", normalize_username(username)),
    }
}

/// [`set_password`] for the account's OWN change: applied only while the
/// account is still the one (`id`) and at the generation (`epoch`) its
/// current password was verified under, and returning the role and the new
/// generation from the same statement. `None` when that no longer holds —
/// a concurrent change (another password change, a role change, a delete)
/// got there first, and this one must not adopt its generation (Codex
/// review of #1123).
pub async fn set_own_password(
    db: &ConfigDb,
    username: &str,
    new_password: &str,
    id: &str,
    epoch: i64,
) -> Result<Option<(Role, i64)>> {
    set_password_guarded(db, username, new_password, false, Some(username), Some((id, epoch)), None).await
}

async fn set_password_guarded(
    db: &ConfigDb,
    username: &str,
    new_password: &str,
    must_change: bool,
    actor: Option<&str>,
    guard: Option<(&str, i64)>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<Option<(Role, i64)>> {
    let username = normalize_username(username);
    let hash = {
        let pw = new_password.to_string();
        tokio::task::spawn_blocking(move || hash_password(&pw))
            .await
            .context("password hash task")??
    };
    let now = Utc::now();
    let target = format!("user:{username}");

    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin password tx")?;
            claim_sqlite(&mut tx, &username, snapshot).await?;
            let (guard_id, guard_epoch) = guard.unzip();
            let row: Option<(String, i64)> = sqlx::query_as(
                "UPDATE users
                    SET password_hash = ?, must_change_password = ?, updated_at = ?,
                        initial_password_expires_at = ?,
                        auth_epoch = auth_epoch + 1
                  WHERE username = ?
                    AND (? IS NULL OR id = ?)
                    AND (? IS NULL OR auth_epoch = ?)
              RETURNING role, auth_epoch",
            )
            .bind(&hash)
            .bind(must_change as i64)
            .bind(now)
            .bind(initial_password_expiry(must_change, now))
            .bind(&username)
            .bind(guard_id)
            .bind(guard_id)
            .bind(guard_epoch)
            .bind(guard_epoch)
            .fetch_optional(&mut *tx)
            .await
            .with_context(|| format!("set password for {username}"))?;
            let Some((role, epoch)) = row else {
                return Ok(None);
            };
            crate::db::mfa_grants::delete_all_sqlite(&mut tx, &username).await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'user.password', ?, NULL, ?)",
            )
            .bind(actor)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit password change")?;
            tx.commit().await.context("commit password change")?;
            Ok(Some((Role::parse(&role).unwrap_or(Role::Viewer), epoch)))
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin password tx")?;
            claim_pg(&mut tx, &username, snapshot).await?;
            let (guard_id, guard_epoch) = guard.unzip();
            let row: Option<(String, i64)> = sqlx::query_as(
                "UPDATE users
                    SET password_hash = $1, must_change_password = $2, updated_at = $3,
                        initial_password_expires_at = $7,
                        auth_epoch = auth_epoch + 1
                  WHERE username = $4
                    AND ($5::TEXT IS NULL OR id = $5)
                    AND ($6::BIGINT IS NULL OR auth_epoch = $6)
              RETURNING role, auth_epoch",
            )
            .bind(&hash)
            .bind(must_change)
            .bind(now)
            .bind(&username)
            .bind(guard_id)
            .bind(guard_epoch)
            .bind(initial_password_expiry(must_change, now))
            .fetch_optional(&mut *tx)
            .await
            .with_context(|| format!("set password for {username}"))?;
            let Some((role, epoch)) = row else {
                return Ok(None);
            };
            crate::db::mfa_grants::delete_all_postgres(&mut tx, &username).await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'user.password', $2, NULL, $3)",
            )
            .bind(actor)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit password change")?;
            tx.commit().await.context("commit password change")?;
            Ok(Some((Role::parse(&role).unwrap_or(Role::Viewer), epoch)))
        }
    }
}

/// Change a user's role.
/// Postgres advisory-lock key serializing admin-count mutations
/// (`set_role`/`delete`) so the last-admin guard can't be raced (#872).
/// SQLite needs no equivalent — its writes already serialize.
const ADMIN_MUTATION_LOCK: i64 = 0x7275_7363_6b72_0001;

/// Editable account fields saved together by the consolidated user form.
/// Password resets remain a separate, deliberately explicit operation.
pub struct AccountUpdate<'a> {
    pub role: Role,
    pub groups: &'a [String],
    pub setor: Option<&'a str>,
    pub email: Option<&'a str>,
    pub celular: Option<&'a str>,
}

/// Update role, groups and profile in one transaction. The conditional
/// role predicate is the same last-admin backstop used by [`set_role`],
/// so a concurrent demotion cannot leave the portal without an admin.
pub async fn update_account(
    db: &ConfigDb,
    username: &str,
    update: AccountUpdate<'_>,
    actor: Option<&str>,
) -> Result<()> {
    update_account_inner(db, username, update, None, actor, None).await
}

/// [`update_account`], applied only while the account still equals
/// `snapshot` ([`AccountChanged`] otherwise).
///
/// `full_name` rides in the same transaction: `None` leaves the name alone
/// (a form that did not send the field), `Some("")` clears it. A name that
/// really changes gets its own `user.full-name` audit row, as
/// [`set_full_name`] writes. One transaction, so a refusal saves nothing and
/// there is no second write for the account to change under.
pub async fn update_account_checked(
    db: &ConfigDb,
    username: &str,
    update: AccountUpdate<'_>,
    full_name: Option<&str>,
    actor: Option<&str>,
    snapshot: &AccountSnapshot,
) -> Result<()> {
    update_account_inner(db, username, update, full_name, actor, Some(snapshot)).await
}

async fn update_account_inner(
    db: &ConfigDb,
    username: &str,
    update: AccountUpdate<'_>,
    full_name: Option<&str>,
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    // `Some(None)` = clear the name; `None` = leave it alone.
    let new_name: Option<Option<String>> = full_name.map(clean_full_name);
    fn norm(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|v| !v.is_empty())
    }

    let username = normalize_username(username);
    let groups = join_groups(update.groups);
    let setor = norm(update.setor);
    let email = update.email.and_then(normalize_email);
    let celular = norm(update.celular);
    let now = Utc::now();
    let target = format!("user:{username}");
    let diff = serde_json::json!({
        "role": update.role.as_str(),
        "groups": groups,
        "setor": setor,
        "email": email,
        "celular": celular,
    })
    .to_string();

    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin account update")?;
            claim_sqlite(&mut tx, &username, snapshot).await?;
            close_links_on_email_change_sqlite(&mut tx, &username, email.as_deref(), now).await?;
            // A role change ends the account's sessions: decided HERE, on the
            // stored role inside this transaction, not on a role the page
            // read earlier (Codex review of #1123: a concurrent promotion
            // could otherwise be overwritten without a revocation).
            sqlx::query("UPDATE users SET auth_epoch = auth_epoch + 1 WHERE username = ? AND lower(role) <> ?")
                .bind(&username)
                .bind(update.role.as_str())
                .execute(&mut *tx)
                .await
                .context("advance auth epoch on role change")?;
            let res = sqlx::query(
                "UPDATE users
                    SET role = ?, groups = ?, setor = ?, email = ?, celular = ?, updated_at = ?
                  WHERE username = ?
                    AND (lower(role) <> 'admin' OR ? = 'admin'
                         OR (SELECT count(*) FROM users WHERE lower(role) = 'admin') > 1)",
            )
            .bind(update.role.as_str())
            .bind(&groups)
            .bind(setor)
            .bind(email)
            .bind(celular)
            .bind(now)
            .bind(&username)
            .bind(update.role.as_str())
            .execute(&mut *tx)
            .await
            .with_context(|| format!("update account {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!(
                    "update account {username}: no-op (not found, or would strip the last admin)"
                );
            }
            // Same transaction as the membership change (#1067).
            crate::db::group_roles::prune_memberships_sqlite(&mut tx, &username, &groups, actor, now)
                .await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'user.update', ?, ?, ?)",
            )
            .bind(actor)
            .bind(&target)
            .bind(&diff)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit account update")?;
            if let Some(name) = &new_name {
                let changed = sqlx::query(
                    "UPDATE users SET full_name = ? WHERE username = ? AND full_name IS NOT ?",
                )
                .bind(name)
                .bind(&username)
                .bind(name)
                .execute(&mut *tx)
                .await
                .context("update full name")?
                .rows_affected();
                if changed == 1 {
                    sqlx::query(
                        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                         VALUES (?, 'user.full-name', ?, ?, ?)",
                    )
                    .bind(actor)
                    .bind(&target)
                    .bind(serde_json::json!({ "full_name": name }).to_string())
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .context("audit full name update")?;
                }
            }
            tx.commit().await.context("commit account update")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin account update")?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(ADMIN_MUTATION_LOCK)
                .execute(&mut *tx)
                .await
                .context("acquire admin-mutation lock")?;
            claim_pg(&mut tx, &username, snapshot).await?;
            close_links_on_email_change_pg(&mut tx, &username, email.as_deref(), now).await?;
            sqlx::query("UPDATE users SET auth_epoch = auth_epoch + 1 WHERE username = $1 AND lower(role) <> $2")
                .bind(&username)
                .bind(update.role.as_str())
                .execute(&mut *tx)
                .await
                .context("advance auth epoch on role change")?;
            let res = sqlx::query(
                "UPDATE users
                    SET role = $1, groups = $2, setor = $3, email = $4, celular = $5, updated_at = $6
                  WHERE username = $7
                    AND (lower(role) <> 'admin' OR $1 = 'admin'
                         OR (SELECT count(*) FROM users WHERE lower(role) = 'admin') > 1)",
            )
            .bind(update.role.as_str())
            .bind(&groups)
            .bind(setor)
            .bind(email)
            .bind(celular)
            .bind(now)
            .bind(&username)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("update account {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!(
                    "update account {username}: no-op (not found, or would strip the last admin)"
                );
            }
            crate::db::group_roles::prune_memberships_postgres(&mut tx, &username, &groups, actor, now)
                .await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'user.update', $2, $3, $4)",
            )
            .bind(actor)
            .bind(&target)
            .bind(&diff)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit account update")?;
            if let Some(name) = &new_name {
                let changed = sqlx::query(
                    "UPDATE users SET full_name = $1
                      WHERE username = $2 AND full_name IS DISTINCT FROM $1",
                )
                .bind(name)
                .bind(&username)
                .execute(&mut *tx)
                .await
                .context("update full name")?
                .rows_affected();
                if changed == 1 {
                    sqlx::query(
                        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                         VALUES ($1, 'user.full-name', $2, $3, $4)",
                    )
                    .bind(actor)
                    .bind(&target)
                    .bind(serde_json::json!({ "full_name": name }).to_string())
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .context("audit full name update")?;
                }
            }
            tx.commit().await.context("commit account update")?;
        }
    }
    Ok(())
}

pub async fn set_role(
    db: &ConfigDb,
    username: &str,
    role: Role,
    actor: Option<&str>,
) -> Result<()> {
    set_role_inner(db, username, role, actor, None).await
}

/// [`set_role`], applied only while the account still equals `snapshot`
/// ([`AccountChanged`] otherwise).
pub async fn set_role_checked(
    db: &ConfigDb,
    username: &str,
    role: Role,
    actor: Option<&str>,
    snapshot: &AccountSnapshot,
) -> Result<()> {
    set_role_inner(db, username, role, actor, Some(snapshot)).await
}

async fn set_role_inner(
    db: &ConfigDb,
    username: &str,
    role: Role,
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let username = normalize_username(username);
    let now = Utc::now();

    // The UPDATE is **conditional** so it can never demote the last admin
    // (#872): it no-ops when the row is the sole admin and the new role
    // isn't admin. Combined with SQLite write-serialization / the Postgres
    // advisory lock below, two concurrent demotions can't both pass.
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin role tx")?;
            claim_sqlite(&mut tx, &username, snapshot).await?;
            let res = sqlx::query(
                "UPDATE users SET role = ?, updated_at = ?, auth_epoch = auth_epoch + 1 WHERE username = ?
                   AND (lower(role) <> 'admin' OR ? = 'admin'
                        OR (SELECT count(*) FROM users WHERE lower(role) = 'admin') > 1)",
            )
            .bind(role.as_str())
            .bind(now)
            .bind(&username)
            .bind(role.as_str())
            .execute(&mut *tx)
            .await
            .with_context(|| format!("set role for {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!("set role for {username}: no-op (not found, or would strip the last admin)");
            }
            audit(&mut tx, actor, "user.role", &username, &role, now).await?;
            tx.commit().await.context("commit role change")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin role tx")?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(ADMIN_MUTATION_LOCK)
                .execute(&mut *tx)
                .await
                .context("acquire admin-mutation lock")?;
            claim_pg(&mut tx, &username, snapshot).await?;
            let res = sqlx::query(
                "UPDATE users SET role = $1, updated_at = $2, auth_epoch = auth_epoch + 1 WHERE username = $3
                   AND (lower(role) <> 'admin' OR $1 = 'admin'
                        OR (SELECT count(*) FROM users WHERE lower(role) = 'admin') > 1)",
            )
            .bind(role.as_str())
            .bind(now)
            .bind(&username)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("set role for {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!("set role for {username}: no-op (not found, or would strip the last admin)");
            }
            audit_pg(&mut tx, actor, "user.role", &username, &role, now).await?;
            tx.commit().await.context("commit role change")?;
        }
    }
    Ok(())
}

/// Replace a user's group memberships. The list is canonicalized
/// ([`join_groups`]) before storage. Records the new list in the audit
/// log's `diff_json`.
pub async fn set_groups(
    db: &ConfigDb,
    username: &str,
    groups: &[String],
    actor: Option<&str>,
) -> Result<()> {
    set_groups_inner(db, username, groups, actor, None).await
}

/// [`set_groups`], applied only while the account still equals `snapshot`
/// ([`AccountChanged`] otherwise).
pub async fn set_groups_checked(
    db: &ConfigDb,
    username: &str,
    groups: &[String],
    actor: Option<&str>,
    snapshot: &AccountSnapshot,
) -> Result<()> {
    set_groups_inner(db, username, groups, actor, Some(snapshot)).await
}

async fn set_groups_inner(
    db: &ConfigDb,
    username: &str,
    groups: &[String],
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let username = normalize_username(username);
    let groups = join_groups(groups);
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin groups tx")?;
            apply_groups_sqlite(&mut tx, &username, &groups, actor, snapshot).await?;
            tx.commit().await.context("commit groups change")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin groups tx")?;
            apply_groups_pg(&mut tx, &username, &groups, actor, snapshot).await?;
            tx.commit().await.context("commit groups change")?;
        }
    }
    Ok(())
}

/// The membership write of [`set_groups`], inside the caller's transaction
/// (SQLite): snapshot claim first, then the groups, the group roles that go
/// with a group that was left, and the audit row. `username` is normalized
/// and `groups` already joined ([`join_groups`]).
pub(crate) async fn apply_groups_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    username: &str,
    groups: &str,
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let now = Utc::now();
    claim_sqlite(tx, username, snapshot).await?;
    let res = sqlx::query("UPDATE users SET groups = ?, updated_at = ? WHERE username = ?")
        .bind(groups)
        .bind(now)
        .bind(username)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("set groups for {username}"))?;
    if res.rows_affected() == 0 {
        anyhow::bail!("user {username} not found");
    }
    // Leaving a group drops the group roles held there (#1067), in
    // this same transaction — every membership writer passes here.
    crate::db::group_roles::prune_memberships_sqlite(tx, username, groups, actor, now).await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
         VALUES (?, 'user.groups', ?, ?, ?)",
    )
    .bind(actor)
    .bind(format!("user:{username}"))
    .bind(serde_json::json!({ "groups": groups }).to_string())
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("audit groups change")?;
    Ok(())
}

/// Postgres twin of [`apply_groups_sqlite`].
pub(crate) async fn apply_groups_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    username: &str,
    groups: &str,
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let now = Utc::now();
    claim_pg(tx, username, snapshot).await?;
    let res = sqlx::query("UPDATE users SET groups = $1, updated_at = $2 WHERE username = $3")
        .bind(groups)
        .bind(now)
        .bind(username)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("set groups for {username}"))?;
    if res.rows_affected() == 0 {
        anyhow::bail!("user {username} not found");
    }
    crate::db::group_roles::prune_memberships_postgres(tx, username, groups, actor, now).await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
         VALUES ($1, 'user.groups', $2, $3, $4)",
    )
    .bind(actor)
    .bind(format!("user:{username}"))
    .bind(serde_json::json!({ "groups": groups }).to_string())
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("audit groups change")?;
    Ok(())
}

/// Longest full name stored. Generous for any real name; it travels in
/// ID tokens, so it is bounded.
pub const MAX_FULL_NAME_LEN: usize = 120;

/// The person's full name (#1081), or `None` when unset.
///
/// Kept apart from [`UserRow`] on purpose: it is read in exactly two
/// places (the user edit form and the SSO claims), and every list of
/// users would otherwise carry a column it never shows.
pub async fn full_name(db: &ConfigDb, username: &str) -> Result<Option<String>> {
    let username = normalize_username(username);
    let row: Option<(Option<String>,)> = match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query_as("SELECT full_name FROM users WHERE username = ?")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query_as("SELECT full_name FROM users WHERE username = $1")
                .bind(&username)
                .fetch_optional(pool)
                .await
        }
    }
    .with_context(|| format!("fetch full name of {username}"))?;
    Ok(row
        .and_then(|(name,)| name)
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty()))
}

/// Normalise a full name for storage: whitespace and control characters
/// become single spaces (a pasted tab or line break must not fuse two
/// words), invisible formatting characters that can reorder or hide text
/// are dropped (bidirectional overrides and isolates, zero-width space,
/// BOM — the name is shown by other systems, and must read as written),
/// the result is trimmed and cut at [`MAX_FULL_NAME_LEN`] characters.
/// Zero-width joiners stay: some scripts need them. Blank → `None`.
pub fn clean_full_name(raw: &str) -> Option<String> {
    let invisible = |c: char| {
        matches!(c, '\u{200B}' | '\u{FEFF}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    let spaced: String = raw
        .chars()
        .filter(|c| !invisible(*c))
        .map(|c| if c.is_whitespace() || c.is_control() { ' ' } else { c })
        .collect();
    let joined = spaced.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    let cut: String = joined.chars().take(MAX_FULL_NAME_LEN).collect();
    let cut = cut.trim_end();
    (!cut.is_empty()).then(|| cut.to_string())
}

/// Set (or, with a blank value, clear) the person's full name, cleaned
/// by [`clean_full_name`]. Audited. Errors when the account does not
/// exist. Returns whether anything changed: an unchanged name writes
/// nothing — no audit row repeating a person's name on every edit.
pub async fn set_full_name(
    db: &ConfigDb,
    username: &str,
    full_name: Option<&str>,
    actor: Option<&str>,
) -> Result<bool> {
    let username = normalize_username(username);
    let clean: Option<String> = full_name.and_then(clean_full_name);
    if fetch(db, &username).await?.is_none() {
        anyhow::bail!("no such user: {username}");
    }
    if self::full_name(db, &username).await? == clean {
        return Ok(false);
    }
    let now = Utc::now();
    let target = format!("user:{username}");
    let diff = serde_json::json!({ "full_name": clean }).to_string();
    let affected = match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin full name update")?;
            let n = sqlx::query("UPDATE users SET full_name = ?, updated_at = ? WHERE username = ?")
                .bind(&clean)
                .bind(now)
                .bind(&username)
                .execute(&mut *tx)
                .await
                .context("update full name")?
                .rows_affected();
            if n == 1 {
                sqlx::query(
                    "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                     VALUES (?, 'user.full-name', ?, ?, ?)",
                )
                .bind(actor)
                .bind(&target)
                .bind(&diff)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("audit full name update")?;
            }
            tx.commit().await.context("commit full name update")?;
            n
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin full name update")?;
            let n = sqlx::query("UPDATE users SET full_name = $1, updated_at = $2 WHERE username = $3")
                .bind(&clean)
                .bind(now)
                .bind(&username)
                .execute(&mut *tx)
                .await
                .context("update full name")?
                .rows_affected();
            if n == 1 {
                sqlx::query(
                    "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                     VALUES ($1, 'user.full-name', $2, $3, $4)",
                )
                .bind(actor)
                .bind(&target)
                .bind(&diff)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("audit full name update")?;
            }
            tx.commit().await.context("commit full name update")?;
            n
        }
    };
    if affected == 0 {
        anyhow::bail!("no such user: {username}");
    }
    Ok(true)
}

/// Replace a user's optional profile fields (#856): setor, e-mail,
/// celular. A blank value is stored as `NULL` (see [`row_from`]'s clean).
/// Records the change in the audit log.
pub async fn update_profile(
    db: &ConfigDb,
    username: &str,
    setor: Option<&str>,
    email: Option<&str>,
    celular: Option<&str>,
    actor: Option<&str>,
) -> Result<()> {
    update_profile_inner(db, username, setor, email, celular, actor, None).await
}

/// [`update_profile`], applied only while the account still equals
/// `snapshot` ([`AccountChanged`] otherwise).
pub async fn update_profile_checked(
    db: &ConfigDb,
    username: &str,
    setor: Option<&str>,
    email: Option<&str>,
    celular: Option<&str>,
    actor: Option<&str>,
    snapshot: &AccountSnapshot,
) -> Result<()> {
    update_profile_inner(db, username, setor, email, celular, actor, Some(snapshot)).await
}

async fn update_profile_inner(
    db: &ConfigDb,
    username: &str,
    setor: Option<&str>,
    email: Option<&str>,
    celular: Option<&str>,
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    // Normalize "" → NULL so a cleared field round-trips as absent.
    fn norm(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|v| !v.is_empty())
    }
    let (setor, email, celular) = (
        norm(setor),
        email.and_then(normalize_email),
        norm(celular),
    );
    let username = normalize_username(username);
    let now = Utc::now();
    let target = format!("user:{username}");
    let diff = serde_json::json!({
        "setor": setor, "email": email, "celular": celular,
    })
    .to_string();

    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin profile tx")?;
            claim_sqlite(&mut tx, &username, snapshot).await?;
            close_links_on_email_change_sqlite(&mut tx, &username, email.as_deref(), now).await?;
            let res = sqlx::query(
                "UPDATE users SET setor = ?, email = ?, celular = ?, updated_at = ? WHERE username = ?",
            )
            .bind(setor)
            .bind(email)
            .bind(celular)
            .bind(now)
            .bind(&username)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("set profile for {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!("user {username} not found");
            }
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'user.profile', ?, ?, ?)",
            )
            .bind(actor)
            .bind(&target)
            .bind(&diff)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit profile change")?;
            tx.commit().await.context("commit profile change")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin profile tx")?;
            claim_pg(&mut tx, &username, snapshot).await?;
            close_links_on_email_change_pg(&mut tx, &username, email.as_deref(), now).await?;
            let res = sqlx::query(
                "UPDATE users SET setor = $1, email = $2, celular = $3, updated_at = $4 WHERE username = $5",
            )
            .bind(setor)
            .bind(email)
            .bind(celular)
            .bind(now)
            .bind(&username)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("set profile for {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!("user {username} not found");
            }
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'user.profile', $2, $3, $4)",
            )
            .bind(actor)
            .bind(&target)
            .bind(&diff)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit profile change")?;
            tx.commit().await.context("commit profile change")?;
        }
    }
    Ok(())
}

/// A new e-mail address closes the account's unused recovery links.
///
/// A link is bound to the address it was sent to, so it already stops
/// working when the address changes — but it would work AGAIN if the old
/// address were put back within the link's lifetime. Closing the links at
/// the change makes that final. Runs inside the transaction that changes the
/// address, BEFORE that write (it compares with the stored value); nothing
/// happens when the address stays the same.
pub(crate) async fn close_links_on_email_change_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    username: &str,
    new_email: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "UPDATE password_reset_tokens SET used_at = ?
          WHERE used_at IS NULL
            AND user_id IN (SELECT id FROM users WHERE username = ? AND email IS NOT ?)",
    )
    .bind(now)
    .bind(username)
    .bind(new_email)
    .execute(&mut **tx)
    .await
    .context("close reset links on e-mail change")?;
    Ok(())
}

/// Postgres twin of [`close_links_on_email_change_sqlite`]. It locks the
/// ACCOUNT row first — the order every writer of reset links follows
/// (account, then links) — so it cannot deadlock with a link being redeemed.
pub(crate) async fn close_links_on_email_change_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    username: &str,
    new_email: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("SELECT id FROM users WHERE username = $1 FOR UPDATE")
        .bind(username)
        .fetch_optional(&mut **tx)
        .await
        .context("lock account before closing reset links")?;
    sqlx::query(
        "UPDATE password_reset_tokens SET used_at = $1
          WHERE used_at IS NULL
            AND user_id IN (SELECT id FROM users
                             WHERE username = $2 AND email IS DISTINCT FROM $3)",
    )
    .bind(now)
    .bind(username)
    .bind(new_email)
    .execute(&mut **tx)
    .await
    .context("close reset links on e-mail change")?;
    Ok(())
}

/// Clear the first-login password-change prompt once it's been
/// answered (whether or not the user actually changed it). No audit —
/// it's a benign per-user UI flag. `= FALSE` is valid on both backends.
pub async fn clear_must_change(db: &ConfigDb, username: &str) -> Result<()> {
    let username = normalize_username(username);
    let ctx = || format!("clear must-change for {username}");
    match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query("UPDATE users SET must_change_password = FALSE WHERE username = ?")
                .bind(&username)
                .execute(pool)
                .await
                .with_context(ctx)?;
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query("UPDATE users SET must_change_password = FALSE WHERE username = $1")
                .bind(&username)
                .execute(pool)
                .await
                .with_context(ctx)?;
        }
    }
    Ok(())
}

/// Delete a user.
pub async fn delete(db: &ConfigDb, username: &str, actor: Option<&str>) -> Result<()> {
    delete_inner(db, username, actor, None).await
}

/// [`delete`], applied only while the account still equals `snapshot`
/// ([`AccountChanged`] otherwise): the confirmation the Admin clicked was
/// for that account, not for another one created under its name meanwhile.
pub async fn delete_checked(
    db: &ConfigDb,
    username: &str,
    actor: Option<&str>,
    snapshot: &AccountSnapshot,
) -> Result<()> {
    delete_inner(db, username, actor, Some(snapshot)).await
}

async fn delete_inner(
    db: &ConfigDb,
    username: &str,
    actor: Option<&str>,
    snapshot: Option<&AccountSnapshot>,
) -> Result<()> {
    let username = normalize_username(username);
    let now = Utc::now();
    let target = format!("user:{username}");

    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin user delete")?;
            claim_sqlite(&mut tx, &username, snapshot).await?;
            crate::db::access_requests::close_for_deleted_account_sqlite(&mut tx, &username, actor, now)
                .await?;
            // Conditional so it can never delete the last admin (#872).
            // `user_mfa_grants.username` has ON DELETE CASCADE, so this
            // already-audited user deletion revokes grants atomically without
            // a duplicate trusted-device audit row.
            let res = sqlx::query(
                "DELETE FROM users WHERE username = ?
                   AND (lower(role) <> 'admin'
                        OR (SELECT count(*) FROM users WHERE lower(role) = 'admin') > 1)",
            )
            .bind(&username)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("delete user {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!("delete user {username}: no-op (not found, or would strip the last admin)");
            }
            // The FK cascades group-role assignments (#1067); the explicit
            // delete keeps that true even on a connection without
            // `PRAGMA foreign_keys`.
            sqlx::query("DELETE FROM user_group_roles WHERE username = ?")
                .bind(&username)
                .execute(&mut *tx)
                .await
                .context("drop group roles of deleted user")?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'user.delete', ?, NULL, ?)",
            )
            .bind(actor)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit user delete")?;
            tx.commit().await.context("commit user delete")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin user delete")?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(ADMIN_MUTATION_LOCK)
                .execute(&mut *tx)
                .await
                .context("acquire admin-mutation lock")?;
            claim_pg(&mut tx, &username, snapshot).await?;
            crate::db::access_requests::close_for_deleted_account_pg(&mut tx, &username, actor, now)
                .await?;
            let res = sqlx::query(
                "DELETE FROM users WHERE username = $1
                   AND (lower(role) <> 'admin'
                        OR (SELECT count(*) FROM users WHERE lower(role) = 'admin') > 1)",
            )
            .bind(&username)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("delete user {username}"))?;
            if res.rows_affected() == 0 {
                anyhow::bail!("delete user {username}: no-op (not found, or would strip the last admin)");
            }
            sqlx::query("DELETE FROM user_group_roles WHERE username = $1")
                .bind(&username)
                .execute(&mut *tx)
                .await
                .context("drop group roles of deleted user")?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'user.delete', $2, NULL, $3)",
            )
            .bind(actor)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit user delete")?;
            tx.commit().await.context("commit user delete")?;
        }
    }
    Ok(())
}

/// Shared audit insert for create/role changes (records the new role
/// in `diff_json`).
async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor: Option<&str>,
    action: &str,
    username: &str,
    role: &Role,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(actor)
    .bind(action)
    .bind(format!("user:{username}"))
    .bind(serde_json::json!({ "role": role.as_str() }).to_string())
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("audit user op")?;
    Ok(())
}

/// Postgres twin of [`audit`] — `$n` placeholders.
async fn audit_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: Option<&str>,
    action: &str,
    username: &str,
    role: &Role,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(format!("user:{username}"))
    .bind(serde_json::json!({ "role": role.as_str() }).to_string())
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("audit user op")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> ConfigDb {
        ConfigDb::Sqlite(crate::db::open_memory().await.expect("memory db"))
    }

    fn unscoped(search: &str) -> UserFilter<'_> {
        UserFilter {
            search,
            visible_groups: None,
            duplicates_only: false,
        }
    }

    #[test]
    fn hash_and_verify_roundtrip() {
        let h = hash_password("s3cret-pw").unwrap();
        assert!(verify_password("s3cret-pw", &h));
        assert!(!verify_password("wrong", &h));
        assert!(!verify_password("s3cret-pw", "not-a-phc-string"));
    }

    #[test]
    fn username_charset_is_restricted() {
        assert!(is_valid_username("jane"));
        assert!(is_valid_username("jane.doe_99"));
        assert!(is_valid_username("ops@de.ufpe.br")); // e-mail logins
        // Unsafe in the per-user action URL path segment (#429).
        assert!(!is_valid_username("foo/bar"));
        assert!(!is_valid_username("a?b"));
        assert!(!is_valid_username("a#b"));
        assert!(!is_valid_username("with space"));
        assert!(!is_valid_username(""));
    }

    #[tokio::test]
    async fn full_name_is_trimmed_bounded_and_clearable() {
        let p = ConfigDb::Sqlite(crate::db::open_memory().await.unwrap());
        create(&p, "ana", "CorrectPass9!", Role::Viewer, false, &[], None).await.unwrap();
        assert_eq!(full_name(&p, "ana").await.unwrap(), None);

        // A pasted tab or line break separates words, it does not fuse them;
        // invisible direction overrides and zero-width spaces are dropped.
        let changed = set_full_name(&p, "ANA", Some("  Ana Maria\tde\n\u{7}Souza\u{202E}\u{200B}  "), Some("root"))
            .await
            .unwrap();
        assert!(changed);
        assert_eq!(full_name(&p, "ana").await.unwrap().as_deref(), Some("Ana Maria de Souza"));

        // Saving the same name again writes nothing: one audit row so far.
        let audit_rows = || async {
            let ConfigDb::Sqlite(pool) = &p else { unreachable!() };
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE action = 'user.full-name'")
                .fetch_one(pool)
                .await
                .unwrap()
        };
        assert!(!set_full_name(&p, "ana", Some("Ana Maria de Souza "), None).await.unwrap());
        assert_eq!(audit_rows().await, 1);

        // Bounded: it travels in tokens.
        set_full_name(&p, "ana", Some(&"é".repeat(500)), None).await.unwrap();
        assert_eq!(full_name(&p, "ana").await.unwrap().unwrap().chars().count(), MAX_FULL_NAME_LEN);

        // Blank clears it; a missing account is an error, not a silent no-op.
        set_full_name(&p, "ana", Some("   "), None).await.unwrap();
        assert_eq!(full_name(&p, "ana").await.unwrap(), None);
        assert!(set_full_name(&p, "ghost", Some("x"), None).await.is_err());
        assert_eq!(full_name(&p, "ghost").await.unwrap(), None);
    }

    #[tokio::test]
    async fn create_then_verify_login() {
        let p = pool().await;
        create(
            &p,
            "Alice",
            "pw-alice",
            Role::Editor,
            true,
            &["analysts".to_string()],
            Some("admin"),
        )
        .await
        .unwrap();
        // Username is case-insensitive.
        let u = verify_login(&p, "alice", "pw-alice").await.unwrap();
        let u = u.expect("login ok");
        assert_eq!(u.username, "alice");
        assert_eq!(u.role, Role::Editor);
        assert!(u.must_change_password);
        // Groups round-trip through the column.
        assert_eq!(u.groups, vec!["analysts".to_string()]);
        // Wrong password / unknown user ⇒ None.
        assert!(verify_login(&p, "alice", "nope").await.unwrap().is_none());
        assert!(verify_login(&p, "ghost", "pw").await.unwrap().is_none());
    }

    #[test]
    fn parse_and_join_groups_canonicalize() {
        // Trim, drop empties, dedupe (first wins), preserve order.
        assert_eq!(
            parse_groups(" analysts , ,leads, analysts ,viewers"),
            vec![
                "analysts".to_string(),
                "leads".to_string(),
                "viewers".to_string()
            ]
        );
        assert!(parse_groups("").is_empty());
        assert!(parse_groups("  ,  , ").is_empty());
        assert_eq!(
            join_groups(&["a".to_string(), " a ".to_string(), "b".to_string()]),
            "a,b"
        );
    }

    #[tokio::test]
    async fn set_groups_replaces_membership() {
        let p = pool().await;
        create(&p, "carol", "pw-carol1", Role::Viewer, false, &[], Some("a"))
            .await
            .unwrap();
        assert!(fetch(&p, "carol").await.unwrap().unwrap().groups.is_empty());
        set_groups(
            &p,
            "carol",
            &["leads".to_string(), "leads".to_string(), "ops".to_string()],
            Some("a"),
        )
        .await
        .unwrap();
        let u = fetch(&p, "carol").await.unwrap().unwrap();
        assert_eq!(u.groups, vec!["leads".to_string(), "ops".to_string()]);
        // Clearing groups writes an empty list back.
        set_groups(&p, "carol", &[], Some("a")).await.unwrap();
        assert!(fetch(&p, "carol").await.unwrap().unwrap().groups.is_empty());
        // Unknown user ⇒ error.
        assert!(set_groups(&p, "ghost", &[], Some("a")).await.is_err());
    }

    #[tokio::test]
    async fn update_account_saves_role_groups_and_profile_together() {
        let p = pool().await;
        create(&p, "alice", "pw-alice1", Role::Viewer, false, &[], Some("root"))
            .await
            .unwrap();
        let groups = vec!["analysts".to_string(), "managers".to_string()];

        update_account(
            &p,
            "alice",
            AccountUpdate {
                role: Role::Editor,
                groups: &groups,
                setor: Some(" Data "),
                email: Some(" alice@example.com "),
                celular: Some(" 555-0100 "),
            },
            Some("root"),
        )
        .await
        .unwrap();

        let user = fetch(&p, "alice").await.unwrap().unwrap();
        assert_eq!(user.role, Role::Editor);
        assert_eq!(user.groups, groups);
        assert_eq!(user.setor.as_deref(), Some("Data"));
        assert_eq!(user.email.as_deref(), Some("alice@example.com"));
        assert_eq!(user.celular.as_deref(), Some("555-0100"));
    }

    #[tokio::test]
    async fn update_account_rolls_back_fields_when_demoting_last_admin() {
        let p = pool().await;
        create(&p, "root", "pw-root12", Role::Admin, false, &[], None)
            .await
            .unwrap();
        let groups = vec!["changed".to_string()];

        let result = update_account(
            &p,
            "root",
            AccountUpdate {
                role: Role::Viewer,
                groups: &groups,
                setor: Some("Changed"),
                email: Some("changed@example.com"),
                celular: Some("555"),
            },
            Some("root"),
        )
        .await;
        assert!(result.is_err());

        let user = fetch(&p, "root").await.unwrap().unwrap();
        assert_eq!(user.role, Role::Admin);
        assert!(user.groups.is_empty());
        assert!(user.setor.is_none());
        assert!(user.email.is_none());
        assert!(user.celular.is_none());
    }

    #[tokio::test]
    async fn profile_fields_roundtrip() {
        let p = pool().await;
        create(&p, "dora", "pw-dora123", Role::Viewer, false, &[], Some("a"))
            .await
            .unwrap();
        // Absent by default.
        let u = fetch(&p, "dora").await.unwrap().unwrap();
        assert_eq!((u.setor, u.email, u.celular), (None, None, None));

        // Set them; blanks/whitespace normalize to None.
        update_profile(
            &p,
            "dora",
            Some("  GAPE  "),
            Some("dora@orgao.gov.br"),
            Some("   "),
            Some("a"),
        )
        .await
        .unwrap();
        let u = fetch(&p, "dora").await.unwrap().unwrap();
        assert_eq!(u.setor.as_deref(), Some("GAPE")); // trimmed
        assert_eq!(u.email.as_deref(), Some("dora@orgao.gov.br"));
        assert_eq!(u.celular, None); // whitespace ⇒ NULL

        // Clearing wipes back to None.
        update_profile(&p, "dora", Some(""), None, None, Some("a"))
            .await
            .unwrap();
        let u = fetch(&p, "dora").await.unwrap().unwrap();
        assert_eq!((u.setor, u.email, u.celular), (None, None, None));

        // Unknown user ⇒ error.
        assert!(update_profile(&p, "ghost", Some("x"), None, None, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn admin_count_and_roles() {
        let p = pool().await;
        assert!(!any_admin_exists(&p).await.unwrap());
        create(&p, "root", "pw", Role::Admin, false, &[], None)
            .await
            .unwrap();
        create(&p, "ed", "pw", Role::Editor, false, &[], None)
            .await
            .unwrap();
        create(&p, "viewer", "pw", Role::Viewer, true, &[], None)
            .await
            .unwrap();
        assert_eq!(count_admins(&p).await.unwrap(), 1);
        assert_eq!(
            counts(&p, None).await.unwrap(),
            UserCounts {
                total: 3,
                admins: 1,
                editors: 1,
                viewers: 1,
                must_change_password: 1,
            }
        );
        assert!(any_admin_exists(&p).await.unwrap());
        // Promote editor → admin.
        set_role(&p, "ed", Role::Admin, Some("root")).await.unwrap();
        assert_eq!(count_admins(&p).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn last_admin_guard_is_atomic_at_the_db() {
        // #872: the conditional UPDATE/DELETE refuses to strip the last
        // admin even if a handler-level pre-check were raced away.
        let p = pool().await;
        create(&p, "root", "rootpw12", Role::Admin, false, &[], None)
            .await
            .unwrap();
        // Sole admin: demote is refused and the row stays admin.
        assert!(set_role(&p, "root", Role::Viewer, None).await.is_err());
        assert_eq!(fetch(&p, "root").await.unwrap().unwrap().role, Role::Admin);
        // Sole admin: delete is refused and the row stays.
        assert!(delete(&p, "root", None).await.is_err());
        assert!(fetch(&p, "root").await.unwrap().is_some());

        // With two admins, demoting one works and leaves exactly one…
        create(&p, "root2", "rootpw34", Role::Admin, false, &[], None)
            .await
            .unwrap();
        set_role(&p, "root2", Role::Editor, None).await.unwrap();
        assert_eq!(count_admins(&p).await.unwrap(), 1);
        // …and the remaining sole admin still can't be stripped.
        assert!(set_role(&p, "root", Role::Viewer, None).await.is_err());
        assert!(delete(&p, "root", None).await.is_err());
    }

    #[tokio::test]
    async fn duplicate_username_rejected() {
        let p = pool().await;
        create(&p, "dup", "pw", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        assert!(create(&p, "DUP", "pw2", Role::Viewer, false, &[], None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn set_password_clears_must_change() {
        let p = pool().await;
        create(&p, "bob", "init-pw", Role::Viewer, true, &[], Some("admin"))
            .await
            .unwrap();
        set_password(&p, "bob", "new-pw", false, Some("bob"))
            .await
            .unwrap();
        let u = verify_login(&p, "bob", "new-pw").await.unwrap().unwrap();
        assert!(!u.must_change_password);
        assert!(verify_login(&p, "bob", "init-pw").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn list_page_and_count_filtered() {
        let p = pool().await;
        create(&p, "alice", "pw-a", Role::Admin, false, &[], None)
            .await
            .unwrap();
        create(&p, "bob", "pw-b", Role::Viewer, false, &["ops".to_string()], None)
            .await
            .unwrap();
        create(&p, "carol", "pw-c", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        update_profile(&p, "carol", None, Some("carol@example.com"), None, None)
            .await
            .unwrap();

        // Unfiltered: pages partition the full set with no overlap.
        assert_eq!(count_filtered(&p, &unscoped("")).await.unwrap(), 3);
        // Server-side order (#1057): a closed enum, unknown input → default.
        assert_eq!(UserOrder::parse("username", "asc"), UserOrder::UsernameAsc);
        assert_eq!(UserOrder::parse("USERNAME", "DESC"), UserOrder::UsernameDesc);
        assert_eq!(UserOrder::parse("role", ""), UserOrder::RoleAsc);
        assert_eq!(UserOrder::parse("created", "asc"), UserOrder::CreatedAsc);
        assert_eq!(UserOrder::parse("created", ""), UserOrder::CreatedDesc);
        assert_eq!(UserOrder::parse("nope; DROP TABLE users", "asc"), UserOrder::CreatedDesc);
        let by_name = list_page_ordered(&p, &unscoped(""), UserOrder::UsernameAsc, 50, 0)
            .await
            .unwrap();
        let mut names: Vec<String> = by_name.iter().map(|u| u.username.clone()).collect();
        let sorted = {
            let mut v = names.clone();
            v.sort();
            v
        };
        assert_eq!(names, sorted, "username asc");
        names.reverse();
        let by_name_desc = list_page_ordered(&p, &unscoped(""), UserOrder::UsernameDesc, 50, 0)
            .await
            .unwrap();
        assert_eq!(
            by_name_desc.iter().map(|u| u.username.clone()).collect::<Vec<_>>(),
            names,
            "username desc"
        );
        let first = list_page(&p, &unscoped(""), 2, 0).await.unwrap();
        let rest = list_page(&p, &unscoped(""), 2, 2).await.unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(rest.len(), 1);
        let mut all: Vec<String> = first
            .iter()
            .chain(rest.iter())
            .map(|u| u.username.clone())
            .collect();
        all.sort();
        assert_eq!(all, vec!["alice", "bob", "carol"]);
        // Past the end ⇒ empty page, not an error.
        assert!(list_page(&p, &unscoped(""), 2, 4)
            .await
            .unwrap()
            .is_empty());

        // Search is a case-insensitive substring over username, groups
        // and profile fields.
        assert_eq!(count_filtered(&p, &unscoped("ALI")).await.unwrap(), 1);
        let hit = list_page(&p, &unscoped("ALI"), 50, 0).await.unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].username, "alice");
        assert_eq!(
            list_page(&p, &unscoped("ops"), 50, 0).await.unwrap()[0].username,
            "bob"
        );
        assert_eq!(
            list_page(&p, &unscoped("@example"), 50, 0).await.unwrap()[0].username,
            "carol"
        );
        // LIKE wildcards in the term match literally, not as patterns.
        assert_eq!(count_filtered(&p, &unscoped("%")).await.unwrap(), 0);
        assert_eq!(count_filtered(&p, &unscoped("a_i")).await.unwrap(), 0);
        assert_eq!(count_filtered(&p, &unscoped("nobody")).await.unwrap(), 0);

        // Accented text: SQLite's LIKE only folds ASCII, so the sqlite
        // arm matches both Rust-cased variants of the term (codex
        // review, PR #1000). `GESTÃO` must find a stored `Gestão` and
        // vice-versa.
        update_profile(&p, "bob", Some("Gestão"), None, None, None)
            .await
            .unwrap();
        assert_eq!(count_filtered(&p, &unscoped("GESTÃO")).await.unwrap(), 1);
        assert_eq!(count_filtered(&p, &unscoped("gestão")).await.unwrap(), 1);
        assert_eq!(
            list_page(&p, &unscoped("GESTÃO"), 50, 0).await.unwrap()[0].username,
            "bob"
        );
        update_profile(&p, "bob", Some("GESTÃO"), None, None, None)
            .await
            .unwrap();
        assert_eq!(count_filtered(&p, &unscoped("gestão")).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn scoped_filter_excludes_admins_and_matches_exact_groups_before_paging() {
        let p = pool().await;
        create(
            &p,
            "admin-shared",
            "pw-admin",
            Role::Admin,
            false,
            &["time-a".to_string()],
            None,
        )
        .await
        .unwrap();
        create(
            &p,
            "viewer-shared",
            "pw-viewer",
            Role::Viewer,
            true,
            &["time-a".to_string(), "time-b".to_string()],
            None,
        )
        .await
        .unwrap();
        create(
            &p,
            "viewer-prefix",
            "pw-prefix",
            Role::Viewer,
            false,
            &["time-ab".to_string()],
            None,
        )
        .await
        .unwrap();
        let groups = vec!["time-a".to_string()];
        let filter = UserFilter {
            search: "",
            visible_groups: Some(&groups),
            duplicates_only: false,
        };

        assert_eq!(count_filtered(&p, &filter).await.unwrap(), 1);
        let page = list_page(&p, &filter, 50, 0).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].username, "viewer-shared");
        assert_eq!(
            counts(&p, Some(&groups)).await.unwrap(),
            UserCounts {
                total: 1,
                admins: 0,
                editors: 0,
                viewers: 1,
                must_change_password: 1,
            }
        );

        let empty: Vec<String> = Vec::new();
        let fail_closed = UserFilter {
            search: "",
            visible_groups: Some(&empty),
            duplicates_only: false,
        };
        assert_eq!(count_filtered(&p, &fail_closed).await.unwrap(), 0);
        assert!(list_page(&p, &fail_closed, 50, 0)
            .await
            .unwrap()
            .is_empty());
    }

    // Full user lifecycle through the `ConfigDb::Postgres` arm against a
    // real daemon (BOOLEAN `must_change_password`, argon2 verify, audit,
    // last-admin count). Gated on `postgres-it`.
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn users_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        sqlx::query("DELETE FROM users")
            .execute(&pg)
            .await
            .unwrap();
        let db = ConfigDb::Postgres(pg);

        // Full name (#1081) on the Postgres arm: set, read, clear, missing.
        create(&db, "pgname", "CorrectPass9!", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        set_full_name(&db, "pgname", Some(" Ana Maria "), Some("root")).await.unwrap();
        assert_eq!(full_name(&db, "pgname").await.unwrap().as_deref(), Some("Ana Maria"));
        set_full_name(&db, "pgname", Some(""), None).await.unwrap();
        assert_eq!(full_name(&db, "pgname").await.unwrap(), None);
        assert!(set_full_name(&db, "pg-ghost", Some("x"), None).await.is_err());
        delete(&db, "pgname", None).await.unwrap();

        assert!(!any_admin_exists(&db).await.unwrap());
        create(&db, "Root", "rootpw12", Role::Admin, false, &[], None)
            .await
            .unwrap();
        create(&db, "Ed", "edpw1234", Role::Editor, true, &["leads".to_string()], Some("root"))
            .await
            .unwrap();
        assert_eq!(count_admins(&db).await.unwrap(), 1);
        assert!(any_user_exists(&db).await.unwrap());
        assert_eq!(list_all(&db).await.unwrap().len(), 2);

        // Pagination + ILIKE search through the Postgres arm (#999).
        assert_eq!(count_filtered(&db, &unscoped("")).await.unwrap(), 2);
        assert_eq!(list_page(&db, &unscoped(""), 1, 0).await.unwrap().len(), 1);
        assert_eq!(
            list_page(&db, &unscoped(""), 10, 2)
                .await
                .unwrap()
                .len(),
            0
        );
        let hit = list_page(&db, &unscoped("ED"), 10, 0).await.unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].username, "ed");
        assert_eq!(count_filtered(&db, &unscoped("%")).await.unwrap(), 0);
        let leads = vec!["leads".to_string()];
        let scoped = UserFilter {
            search: "",
            visible_groups: Some(&leads),
            duplicates_only: false,
        };
        assert_eq!(count_filtered(&db, &scoped).await.unwrap(), 1);
        assert_eq!(
            list_page(&db, &scoped, 10, 0).await.unwrap()[0].username,
            "ed"
        );

        // Case-insensitive login + must_change BOOLEAN round-trip.
        let u = verify_login(&db, "ed", "edpw1234")
            .await
            .unwrap()
            .expect("login ok");
        assert_eq!(u.role, Role::Editor);
        assert!(u.must_change_password);
        // A first password carries an expiry (TIMESTAMPTZ arm): not yet
        // expired, expired once the date is in the past.
        assert!(!initial_password_expired(&db, &u.id).await.unwrap());
        if let ConfigDb::Postgres(pool) = &db {
            sqlx::query("UPDATE users SET initial_password_expires_at = $1 WHERE id = $2")
                .bind(Utc::now() - chrono::Duration::minutes(1))
                .bind(&u.id)
                .execute(pool)
                .await
                .unwrap();
        }
        assert!(initial_password_expired(&db, &u.id).await.unwrap());
        // Groups column round-trips through the Postgres TEXT arm.
        assert_eq!(u.groups, vec!["leads".to_string()]);
        assert!(verify_login(&db, "ed", "wrong").await.unwrap().is_none());
        assert!(verify_login(&db, "ghost", "x").await.unwrap().is_none());

        // Replace group membership, then clear it.
        set_groups(
            &db,
            "ed",
            &["leads".to_string(), "ops".to_string()],
            Some("root"),
        )
        .await
        .unwrap();
        assert_eq!(
            fetch(&db, "ed").await.unwrap().unwrap().groups,
            vec!["leads".to_string(), "ops".to_string()]
        );
        set_groups(&db, "ed", &[], Some("root")).await.unwrap();
        assert!(fetch(&db, "ed").await.unwrap().unwrap().groups.is_empty());

        // Promote, re-set password (clears must_change), then delete.
        set_role(&db, "ed", Role::Admin, Some("root")).await.unwrap();
        assert_eq!(count_admins(&db).await.unwrap(), 2);
        set_password(&db, "ed", "newpw123", false, Some("ed"))
            .await
            .unwrap();
        assert!(!verify_login(&db, "ed", "newpw123")
            .await
            .unwrap()
            .unwrap()
            .must_change_password);
        clear_must_change(&db, "root").await.unwrap();
        delete(&db, "ed", Some("root")).await.unwrap();
        assert!(fetch(&db, "ed").await.unwrap().is_none());
        assert_eq!(count_admins(&db).await.unwrap(), 1);
    }

    // The e-mail queries through the `ConfigDb::Postgres` arm against a real
    // daemon: creation with a profile (and its audit row), the
    // case-insensitive lookup, the duplicates filter with its count and
    // grouped order, and the map the CSV import reads.
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn emails_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
        sqlx::query("DELETE FROM audit_log WHERE target LIKE 'user:pgmail%'")
            .execute(&pg)
            .await
            .unwrap();
        let db = ConfigDb::Postgres(pg.clone());

        create_with_profile(
            &db,
            "pgmail.one",
            "CorrectPass9!",
            Role::Viewer,
            false,
            &[],
            ProfileInput {
                setor: Some("Ops"),
                email: Some("  Shared@Example.ORG "),
                celular: None,
            },
            Some("root"),
        )
        .await
        .unwrap();
        let one = fetch(&db, "pgmail.one").await.unwrap().unwrap();
        assert_eq!(one.email.as_deref(), Some("shared@example.org"));
        assert_eq!(one.setor.as_deref(), Some("Ops"));
        let (diff,): (String,) = sqlx::query_as(
            "SELECT diff_json FROM audit_log
              WHERE action = 'user.profile' AND target = 'user:pgmail.one'",
        )
        .fetch_one(&pg)
        .await
        .expect("creation with a profile leaves a user.profile row");
        assert!(diff.contains("shared@example.org"), "{diff}");

        // Lookup: case-insensitive, and blind to the excluded account.
        let found = find_by_email(&db, "SHARED@example.org", None).await.unwrap().unwrap();
        assert_eq!(found.username, "pgmail.one");
        assert!(find_by_email(&db, "shared@example.org", Some("pgmail.one"))
            .await
            .unwrap()
            .is_none());

        // A second holder (the storage layer does not check uniqueness), one
        // account with another address and one with none.
        for who in ["pgmail.two", "pgmail.solo", "pgmail.none"] {
            create(&db, who, "CorrectPass9!", Role::Viewer, false, &[], None)
                .await
                .unwrap();
        }
        update_profile(&db, "pgmail.two", None, Some("shared@example.org"), None, None)
            .await
            .unwrap();
        update_profile(&db, "pgmail.solo", None, Some("solo@example.org"), None, None)
            .await
            .unwrap();

        assert_eq!(duplicate_email_count(&db).await.unwrap(), 2);
        let dups = UserFilter {
            search: "",
            visible_groups: None,
            duplicates_only: true,
        };
        assert_eq!(count_filtered(&db, &dups).await.unwrap(), 2);
        let names: Vec<String> = list_page_ordered(&db, &dups, UserOrder::EmailAsc, 50, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|u| u.username)
            .collect();
        assert_eq!(names, vec!["pgmail.one", "pgmail.two"]);

        let emails = existing_emails(&db).await.unwrap();
        assert_eq!(emails.len(), 2);
        assert_eq!(
            emails.get("shared@example.org").map(String::as_str),
            Some("pgmail.one")
        );

        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
    }

    #[test]
    fn email_normalization_and_validation() {
        assert_eq!(normalize_email("  "), None);
        assert_eq!(
            normalize_email("  Ana.Silva@Example.ORG "),
            Some("ana.silva@example.org".to_string())
        );
        assert!(is_valid_email("ana@example.org"));
        assert!(is_valid_email("user+tag@sub.example.com"));
        assert!(!is_valid_email(""));
        assert!(!is_valid_email("no-at-sign.org"));
        assert!(!is_valid_email("@example.org"));
        assert!(!is_valid_email("ana@localhost"));
        assert!(!is_valid_email("ana@.example.org"));
        assert!(!is_valid_email("ana@example.org."));
        assert!(!is_valid_email("ana@example..org"));
        assert!(!is_valid_email("ana@a@example.org"));
        assert!(!is_valid_email("ana silva@example.org"));
    }

    #[tokio::test]
    async fn email_lookup_and_duplicate_filter() {
        let db = pool().await;
        create_with_profile(
            &db,
            "alice",
            "Correct#Pass9",
            Role::Viewer,
            false,
            &[],
            ProfileInput {
                setor: Some("Ops"),
                email: Some("  Alice@Example.ORG "),
                celular: None,
            },
            None,
        )
        .await
        .unwrap();
        let alice = fetch(&db, "alice").await.unwrap().unwrap();
        assert_eq!(alice.email.as_deref(), Some("alice@example.org"));

        // Case-insensitive lookup + exclude_username.
        let found = find_by_email(&db, "ALICE@example.org", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.username, "alice");
        assert!(find_by_email(&db, "alice@example.org", Some("alice"))
            .await
            .unwrap()
            .is_none());

        // Seed a legacy duplicate directly via SQL to verify detection.
        create(&db, "alice.dup", "Correct#Pass9", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        update_profile(&db, "alice.dup", None, Some("alice@example.org"), None, None)
            .await
            .unwrap();
        create(&db, "bob", "Correct#Pass9", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        update_profile(&db, "bob", None, Some("bob@example.org"), None, None)
            .await
            .unwrap();

        assert_eq!(duplicate_email_count(&db).await.unwrap(), 2);
        let dup_filter = UserFilter {
            search: "",
            visible_groups: None,
            duplicates_only: true,
        };
        assert_eq!(count_filtered(&db, &dup_filter).await.unwrap(), 2);
        let dup_rows = list_page_ordered(&db, &dup_filter, UserOrder::EmailAsc, 50, 0)
            .await
            .unwrap();
        let names: Vec<&str> = dup_rows.iter().map(|r| r.username.as_str()).collect();
        assert_eq!(names, vec!["alice", "alice.dup"]);

        let emails = existing_emails(&db).await.unwrap();
        assert_eq!(emails.get("alice@example.org").map(String::as_str), Some("alice"));
        assert_eq!(emails.get("bob@example.org").map(String::as_str), Some("bob"));
    }

    /// The scenarios of the checked writes, on whichever database: an
    /// account is read, something changes it, and the write that carries the
    /// old snapshot must refuse and leave the row alone.
    async fn checked_writes_scenarios(db: &ConfigDb) {
        let team_a = ["team-a".to_string()];
        let team_b = ["team-b".to_string()];
        create(db, "snap.root", "Correct#Pass9", Role::Admin, false, &[], None)
            .await
            .unwrap();
        create(db, "snap.user", "Correct#Pass9", Role::Viewer, false, &team_a, None)
            .await
            .unwrap();

        // Nothing changed in between: every checked write goes through.
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        update_profile_checked(db, "snap.user", Some("Ops"), None, None, None, &snap)
            .await
            .unwrap();

        // 1. Moved to another team after the read: the update is refused and
        //    nothing of it is stored.
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        set_groups(db, "snap.user", &team_b, None).await.unwrap();
        let err = update_account_checked(
            db,
            "snap.user",
            AccountUpdate {
                role: Role::Editor,
                groups: &team_a,
                setor: Some("Taken"),
                email: Some("taken@example.org"),
                celular: None,
            },
            Some("Taken Name"),
            None,
            &snap,
        )
        .await
        .unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        assert_eq!(full_name(db, "snap.user").await.unwrap(), None);
        let now = fetch(db, "snap.user").await.unwrap().unwrap();
        assert_eq!(now.role, Role::Viewer);
        assert_eq!(now.groups, team_b);
        assert_eq!(now.setor.as_deref(), Some("Ops"));
        assert_eq!(now.email, None);
        // The other writes refuse the same stale snapshot.
        assert!(is_account_changed(
            &set_groups_checked(db, "snap.user", &team_a, None, &snap).await.unwrap_err()
        ));
        assert!(is_account_changed(
            &set_role_checked(db, "snap.user", Role::Editor, None, &snap).await.unwrap_err()
        ));
        assert!(is_account_changed(
            &update_profile_checked(db, "snap.user", None, Some("x@example.org"), None, None, &snap)
                .await
                .unwrap_err()
        ));

        // 2. Promoted to Admin after the read: a password reset carrying the
        //    old snapshot must not reach the new Admin.
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        set_role(db, "snap.user", Role::Admin, None).await.unwrap();
        let err = set_password_checked(db, "snap.user", "Another#Pass9", true, None, &snap)
            .await
            .unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        assert!(verify_login(db, "snap.user", "Correct#Pass9").await.unwrap().is_some());
        assert!(verify_login(db, "snap.user", "Another#Pass9").await.unwrap().is_none());

        // 3. Deleted and created again under the same name: another account
        //    (new id) even though role and groups read the same.
        set_role(db, "snap.user", Role::Viewer, None).await.unwrap();
        set_groups(db, "snap.user", &team_a, None).await.unwrap();
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        delete(db, "snap.user", None).await.unwrap();
        create(db, "snap.user", "Correct#Pass9", Role::Viewer, false, &team_a, None)
            .await
            .unwrap();
        let err = update_profile_checked(db, "snap.user", None, Some("old@example.org"), None, None, &snap)
            .await
            .unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        assert_eq!(fetch(db, "snap.user").await.unwrap().unwrap().email, None);

        // 4. The full name rides in the account update: set with the other
        //    fields, audited once, left alone when the form does not send
        //    it, cleared by a blank.
        async fn audits(db: &ConfigDb) -> i64 {
            const SQL: &str = "SELECT COUNT(*) FROM audit_log
                                WHERE action = 'user.full-name' AND target = 'user:snap.user'";
            let (n,): (i64,) = match db {
                ConfigDb::Sqlite(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
                ConfigDb::Postgres(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
            }
            .unwrap();
            n
        }
        let update = || AccountUpdate {
            role: Role::Viewer,
            groups: &team_a,
            setor: None,
            email: None,
            celular: None,
        };
        let before = audits(db).await;
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        update_account_checked(db, "snap.user", update(), Some("New Person"), None, &snap)
            .await
            .unwrap();
        assert_eq!(full_name(db, "snap.user").await.unwrap().as_deref(), Some("New Person"));
        assert_eq!(audits(db).await, before + 1);
        // Same name again, then no field at all: nothing more is audited.
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        update_account_checked(db, "snap.user", update(), Some("New Person"), None, &snap)
            .await
            .unwrap();
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        update_account_checked(db, "snap.user", update(), None, None, &snap)
            .await
            .unwrap();
        assert_eq!(full_name(db, "snap.user").await.unwrap().as_deref(), Some("New Person"));
        assert_eq!(audits(db).await, before + 1);
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        update_account_checked(db, "snap.user", update(), Some("  "), None, &snap)
            .await
            .unwrap();
        assert_eq!(full_name(db, "snap.user").await.unwrap(), None);
        assert_eq!(audits(db).await, before + 2);

        // 5. Group roles: a member promoted to Admin after the read keeps the
        //    membership, so only the snapshot stops the assignment.
        use crate::db::group_roles;
        group_roles::define(db, "team-a", "analyst", None).await.unwrap();
        let (_, snap) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        set_role(db, "snap.user", Role::Admin, None).await.unwrap();
        let err = group_roles::assign_checked(db, "snap.user", "team-a", "analyst", None, &snap)
            .await
            .unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        // Assigned with a fresh snapshot, then a stale one cannot remove it.
        let (_, fresh) = fetch_with_snapshot(db, "snap.user").await.unwrap().unwrap();
        group_roles::assign_checked(db, "snap.user", "team-a", "analyst", None, &fresh)
            .await
            .unwrap();
        let err = group_roles::unassign_checked(db, "snap.user", "team-a", "analyst", None, &snap)
            .await
            .unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        assert!(group_roles::unassign_checked(db, "snap.user", "team-a", "analyst", None, &fresh)
            .await
            .unwrap());
    }

    /// Admin-only writes that used to go by name alone: a delete or an MFA
    /// reset confirmed for one account must not hit another account created
    /// under the same name in the meantime.
    async fn name_reuse_scenarios(db: &ConfigDb) {
        create(db, "reuse.root", "Correct#Pass9", Role::Admin, false, &[], None)
            .await
            .unwrap();
        create(db, "reuse.user", "Correct#Pass9", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        let (old, snap) = fetch_with_snapshot(db, "reuse.user").await.unwrap().unwrap();
        delete(db, "reuse.user", None).await.unwrap();
        create(db, "reuse.user", "Correct#Pass9", Role::Viewer, false, &[], None)
            .await
            .unwrap();
        let new = fetch(db, "reuse.user").await.unwrap().unwrap();
        assert_ne!(old.id, new.id);

        let err = delete_checked(db, "reuse.user", None, &snap).await.unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        let err = crate::db::mfa::reset_checked(db, "reuse.user", "root", &snap)
            .await
            .unwrap_err();
        assert!(is_account_changed(&err), "{err:?}");
        assert_eq!(fetch(db, "reuse.user").await.unwrap().unwrap().id, new.id);

        // With the snapshot of the account that is there, both go through.
        let (_, fresh) = fetch_with_snapshot(db, "reuse.user").await.unwrap().unwrap();
        crate::db::mfa::reset_checked(db, "reuse.user", "root", &fresh)
            .await
            .unwrap();
        delete_checked(db, "reuse.user", None, &fresh).await.unwrap();
        assert!(fetch(db, "reuse.user").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_and_mfa_reset_refuse_another_account_of_the_same_name() {
        let db = pool().await;
        name_reuse_scenarios(&db).await;
    }

    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn name_reuse_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
        let db = ConfigDb::Postgres(pg.clone());
        name_reuse_scenarios(&db).await;
        last_admin_casing_scenarios(&db, "UPDATE users SET role = 'Admin' WHERE username = $1").await;
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
    }

    /// `role` is TEXT without a CHECK and the Rust side reads it
    /// case-insensitively; the last-admin guards must count the same way.
    /// `recase` is the dialect's statement that stores `Admin` for one user.
    async fn last_admin_casing_scenarios(db: &ConfigDb, recase: &'static str) {
        async fn run(db: &ConfigDb, sql: &'static str, who: &str) {
            match db {
                ConfigDb::Sqlite(p) => sqlx::query(sql).bind(who).execute(p).await.map(|_| ()),
                ConfigDb::Postgres(p) => sqlx::query(sql).bind(who).execute(p).await.map(|_| ()),
            }
            .unwrap();
        }
        sqlx_delete_all(db).await;
        create(db, "case.one", "Correct#Pass9", Role::Admin, false, &[], None)
            .await
            .unwrap();
        create(db, "case.two", "Correct#Pass9", Role::Admin, false, &[], None)
            .await
            .unwrap();
        run(db, recase, "case.two").await;
        assert_eq!(count_admins(db).await.unwrap(), 2);

        // Two admins (one spelled `Admin`): demoting the other is allowed —
        // it used to be refused, the count seeing only one.
        set_role(db, "case.one", Role::Viewer, None).await.unwrap();
        // Now `Admin` is the only one: it must be protected, by demotion and
        // by delete — it used to pass, the guard not seeing it as an admin.
        assert!(set_role(db, "case.two", Role::Viewer, None).await.is_err());
        assert!(delete(db, "case.two", None).await.is_err());
        assert_eq!(count_admins(db).await.unwrap(), 1);
    }

    async fn sqlx_delete_all(db: &ConfigDb) {
        match db {
            ConfigDb::Sqlite(p) => sqlx::query("DELETE FROM users").execute(p).await.map(|_| ()),
            ConfigDb::Postgres(p) => sqlx::query("DELETE FROM users").execute(p).await.map(|_| ()),
        }
        .unwrap();
    }

    #[tokio::test]
    async fn last_admin_guards_read_the_role_case_insensitively() {
        let db = pool().await;
        last_admin_casing_scenarios(&db, "UPDATE users SET role = 'Admin' WHERE username = ?").await;
    }

    #[tokio::test]
    async fn checked_writes_refuse_an_account_that_changed_since_it_was_read() {
        let db = pool().await;
        checked_writes_scenarios(&db).await;
    }

    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn checked_writes_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
        let db = ConfigDb::Postgres(pg.clone());
        checked_writes_scenarios(&db).await;
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
    }
}
