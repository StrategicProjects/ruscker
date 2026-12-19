//! User-account management — global for Admins, group-scoped for Editors.
//!
//! Create/edit/delete the per-user accounts that back password login
//! (see [`crate::db::users`]). [`EditorScope`] gives Editors delegated
//! helpdesk access only to non-Admin users who share a group. Bulk import,
//! MFA reset and account deletion remain [`RequireAdmin`] operations. A
//! **last-admin guard** prevents deleting or demoting the only remaining
//! admin, so an operator can't lock the role out of the portal.

use askama::Template;
use axum::{
    extract::{Form, Multipart, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use serde::Deserialize;

use axum::http::header;

use crate::auth::{RequireAdmin, Role};
use crate::db;
use crate::i18n::{Locale, Locales};
use crate::scope::EditorScope;
use crate::theme::Theme;
use crate::AppState;

use super::KpiMetric;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/users", get(index).post(create))
        .route("/admin/users/export.csv", get(export_csv))
        .route("/admin/users/import", post(import))
        .route("/admin/users/import/confirm", post(import_confirm))
        .route("/admin/users/{username}/edit", get(edit).post(save_edit))
        .route("/admin/users/{username}/role", post(set_role))
        .route("/admin/users/{username}/groups", post(set_groups))
        .route("/admin/users/{username}/profile", post(set_profile))
        .route("/admin/users/{username}/password", post(reset_password))
        .route("/admin/users/{username}/mfa/reset", post(reset_mfa))
        .route("/admin/users/{username}/delete", post(delete))
}

#[derive(Template)]
#[template(path = "admin/users.html")]
struct UsersPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294).
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    role: Role,
    users: Vec<db::users::UserRow>,
    /// Server-side pagination state (#999): 1-based current page,
    /// total page count, and how many users match the search.
    page: i64,
    pages: i64,
    total: i64,
    kpi_total: i64,
    kpi_admins: i64,
    kpi_editors: i64,
    kpi_viewers: i64,
    kpi_password_change: i64,
    /// The active search term, echoed back into the search box and
    /// carried on the pager links; `""` when unfiltered.
    q: String,
    /// Canonical sort column + direction (#1057) for the header state,
    /// the hidden form inputs and the pager links.
    sort: &'static str,
    dir: &'static str,
    /// The order the page has when the URL names none: newest first, or
    /// grouped by e-mail under the duplicates filter. The filter form leaves
    /// `sort`/`dir` out of the URL only when they equal this pair, so an
    /// order the person CHOSE (also "newest first" under the filter) is
    /// always written out and honoured.
    default_sort: &'static str,
    default_dir: &'static str,
    /// Username of the logged-in admin — flags the "you" row.
    me: String,
    /// Admin/break-glass sessions may use the deliberately global controls
    /// (CSV import and account deletion); Editors may not.
    unscoped: bool,
    /// "" | "saved" | "created" | "deleted" | "last-admin" | "bad-input"
    /// | "weak-password" | "exists" | "bad-email" | "email-exists" | "imported"
    flash: &'static str,
    /// Owning username when `flash == "email-exists"` and the caller may
    /// view that account.
    conflict_user: Option<String>,
    /// True when filtering to accounts that share a non-empty e-mail.
    duplicates_only: bool,
    /// Total accounts currently sharing a duplicate e-mail (unscoped only).
    duplicate_email_count: i64,
    /// `(imported, skipped)` counts for a CSV import summary (#862),
    /// shown when `flash == "imported"`.
    import_summary: Option<(usize, usize)>,
}

impl UsersPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    /// Localized "Page X of Y · N users" line under the table (#999).
    /// `&q=…&sort=…&dir=…` for pager links — only the non-default parts,
    /// so a plain listing keeps a plain URL.
    fn query_suffix(&self) -> String {
        let mut out = String::new();
        if !self.q.is_empty() {
            out.push_str("&q=");
            out.push_str(&urlencoding::encode(&self.q));
        }
        if self.duplicates_only {
            out.push_str("&duplicates=1");
        }
        if (self.sort, self.dir) != (self.default_sort, self.default_dir) {
            out.push_str("&sort=");
            out.push_str(self.sort);
            out.push_str("&dir=");
            out.push_str(self.dir);
        }
        out
    }

    /// `aria-sort` value for a header, or empty when it isn't the active
    /// sort column.
    fn aria_sort(&self, col: &str) -> &'static str {
        if self.sort != col {
            ""
        } else if self.dir == "asc" {
            "ascending"
        } else {
            "descending"
        }
    }

    fn pager_status(&self) -> String {
        use fluent_bundle::FluentArgs;
        let mut args = FluentArgs::new();
        args.set("page", self.page);
        args.set("pages", self.pages);
        args.set("total", self.total);
        self.locales
            .t(self.locale, "admin-users-pager-status", Some(&args))
    }

    /// Human label for a role (Fluent).
    fn role_label(&self, role: &Role) -> String {
        self.t(role.label_key())
    }

    /// The three roles, for the create/edit selectors.
    fn assignable_roles(&self) -> Vec<Role> {
        if self.unscoped {
            vec![Role::Viewer, Role::Editor, Role::Admin]
        } else {
            vec![Role::Viewer, Role::Editor]
        }
    }

    fn can_edit_user(&self, user: &db::users::UserRow) -> bool {
        self.unscoped || user.username != self.me
    }

    fn kpis(&self) -> [KpiMetric; 5] {
        [
            KpiMetric::new("ti-users", "admin-users-kpi-total", self.kpi_total),
            KpiMetric::new("ti-user-check", "admin-users-kpi-admins", self.kpi_admins),
            KpiMetric::new("ti-edit", "admin-users-kpi-editors", self.kpi_editors),
            KpiMetric::new("ti-eye", "admin-users-kpi-viewers", self.kpi_viewers),
            KpiMetric::new(
                "ti-key",
                "admin-users-kpi-password-change",
                self.kpi_password_change,
            ),
        ]
    }
}

#[derive(Template)]
#[template(path = "admin/user_edit.html")]
struct UserEditPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    role: Role,
    user: db::users::UserRow,
    /// The person's full name (#1081); empty when unset.
    full_name: String,
    me: String,
    /// Groups this caller may replace and the foreign memberships preserved
    /// read-only by `merge_preserving_out_of_scope`.
    editable_groups: Vec<String>,
    readonly_groups: Vec<String>,
    unscoped: bool,
    /// Empty means pending/not configured; otherwise the confirmation date.
    mfa_enrolled_at: String,
    /// "" | "saved" | "mfa-reset" | "last-admin" | "bad-input"
    /// | "weak-password" | "bad-email" | "email-exists"
    flash: &'static str,
    conflict_user: Option<String>,
}

impl UserEditPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    fn role_label(&self, role: &Role) -> String {
        self.t(role.label_key())
    }

    fn assignable_roles(&self) -> Vec<Role> {
        if self.unscoped {
            vec![Role::Viewer, Role::Editor, Role::Admin]
        } else {
            vec![Role::Viewer, Role::Editor]
        }
    }
}

/// Rows per page on the users table (#999). The page paginates
/// server-side so a large user base (e.g. a big CSV import) doesn't
/// fetch and render thousands of rows per view.
const USERS_PER_PAGE: i64 = 50;

#[derive(Debug, Deserialize)]
pub struct UsersQuery {
    pub flash: Option<String>,
    /// CSV-import summary counts (#862), set on the post-import redirect.
    #[serde(default)]
    pub n: Option<usize>,
    #[serde(default)]
    pub skipped: Option<usize>,
    /// 1-based page of the users table (#999); out-of-range clamps.
    #[serde(default)]
    pub page: Option<i64>,
    /// Server-side search term (#999) — substring over username,
    /// groups and the profile fields.
    #[serde(default)]
    pub q: Option<String>,
    /// Server-side sort (#1057): `username` | `role` | `created` + `asc` |
    /// `desc`; anything else is the default (newest first).
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    /// `1` filters the table to accounts sharing a duplicate e-mail.
    #[serde(default)]
    pub duplicates: Option<String>,
    /// Optional owning username carried on `flash=email-exists`.
    #[serde(default)]
    pub conflict: Option<String>,
}

fn redirect_flash(flash: &str) -> Response {
    Redirect::to(&format!("/admin/users?flash={flash}")).into_response()
}

fn redirect_email_conflict(owner: Option<&str>) -> Response {
    match owner {
        Some(u) => Redirect::to(&format!(
            "/admin/users?flash=email-exists&conflict={}",
            urlencoding::encode(u)
        ))
        .into_response(),
        None => redirect_flash("email-exists"),
    }
}

fn redirect_edit_flash(username: &str, flash: &str) -> Response {
    Redirect::to(&format!("/admin/users/{username}/edit?flash={flash}")).into_response()
}

fn redirect_edit_email_conflict(username: &str, owner: Option<&str>) -> Response {
    match owner {
        Some(u) => Redirect::to(&format!(
            "/admin/users/{username}/edit?flash=email-exists&conflict={}",
            urlencoding::encode(u)
        ))
        .into_response(),
        None => redirect_edit_flash(username, "email-exists"),
    }
}

enum EmailCheck {
    Ok(Option<String>),
    Invalid,
    Conflict(Option<String>),
}

/// Validate the e-mail typed in a form and check that no other account
/// holds it. `current` is the account being edited (`None` on creation).
///
/// An e-mail that is the one the account ALREADY has is accepted without
/// either check: accounts created before uniqueness existed may share an
/// address (or hold one the validator would refuse), and saving an unrelated
/// field (role, groups, department) must not be blocked by that. Only a NEW
/// address has to be valid and free.
async fn check_email_input(
    pool: &crate::db::ConfigDb,
    scope: &EditorScope,
    raw: &str,
    current: Option<&db::users::UserRow>,
) -> Result<EmailCheck, Response> {
    let Some(email) = db::users::normalize_email(raw) else {
        return Ok(EmailCheck::Ok(None));
    };
    let stored = current
        .and_then(|u| u.email.as_deref())
        .and_then(db::users::normalize_email);
    if stored.as_deref() == Some(email.as_str()) {
        return Ok(EmailCheck::Ok(Some(email)));
    }
    let exclude_username = current.map(|u| u.username.as_str());
    if !db::users::is_valid_email(&email) {
        return Ok(EmailCheck::Invalid);
    }
    match db::users::find_by_email(pool, &email, exclude_username).await {
        Ok(Some(owner)) => {
            // The owner is named only to an Admin. The lookup returns the
            // OLDEST owner over all accounts; a scoped Editor who got a
            // name for some conflicts and none for others could tell that an
            // address they see on a visible account is also held by an
            // older account outside their scope.
            let visible_owner = scope.unscoped.then_some(owner.username);
            Ok(EmailCheck::Conflict(visible_owner))
        }
        Ok(None) => Ok(EmailCheck::Ok(Some(email))),
        Err(e) => {
            tracing::error!(error = ?e, "check email uniqueness failed");
            Err((StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response())
        }
    }
}

/// Resolve a path username to its authoritative `users` row and apply the
/// shared scope predicate. Every Editor-accessible username route calls this
/// before validation or mutation, returning the same 404 for a missing and a
/// foreign account so guessed usernames do not disclose membership.
///
/// The scope decision holds for the row as it was READ. The snapshot returned
/// with it goes to the `*_checked` write that follows, which refuses when the
/// account is no longer that row (moved to another team, promoted, or
/// replaced by a new account of the same name) — see
/// [`db::users::AccountSnapshot`].
///
/// `shown_account_id` is the id of the account the submitting page showed,
/// when the form sent one: the name may have passed to another account while
/// the page sat open, and a change confirmed for one person must not land on
/// another. Checked AFTER the scope, so an account outside it is still a
/// plain 404. `None` (the GET of the edit page, a script) skips it.
async fn scoped_target(
    pool: &crate::db::ConfigDb,
    scope: &EditorScope,
    raw_username: &str,
    shown_account_id: Option<&str>,
) -> Result<(db::users::UserRow, db::users::AccountSnapshot), Response> {
    let username = db::users::normalize_username(raw_username);
    if !db::users::is_valid_username(&username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    match db::users::fetch_with_snapshot(pool, &username).await {
        Ok(Some((user, snapshot))) if scope.may_touch_user(&user) => {
            if shown_account_id.is_some_and(|shown| !shown.is_empty() && shown != user.id) {
                return Err(redirect_flash("stale"));
            }
            Ok((user, snapshot))
        }
        Ok(Some(_)) | Ok(None) => Err(StatusCode::NOT_FOUND.into_response()),
        Err(e) => {
            tracing::error!(error = ?e, %username, "fetch scoped user target failed");
            Err((StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response())
        }
    }
}

fn is_scoped_self_edit(scope: &EditorScope, username: &str) -> bool {
    !scope.unscoped && scope.actor.as_deref() == Some(username)
}

async fn index(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(q): Query<UsersQuery>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "database not attached — start with --db <path>",
        )
            .into_response();
    };
    // Server-side pagination + search (#999): count first, clamp the
    // requested page into range, then fetch only that page's rows.
    let search = q.q.as_deref().unwrap_or("").trim().to_string();
    // Admin-only, like the banner that links here: the duplicate test looks
    // at EVERY account, so for a scoped Editor a visible row showing up under
    // this filter would reveal that an account outside their scope holds the
    // same address. For them the parameter is ignored.
    let duplicates_only = scope.unscoped && q.duplicates.as_deref() == Some("1");
    let mut filter = scope.user_filter(&search);
    filter.duplicates_only = duplicates_only;
    let total = match db::users::count_filtered(pool, &filter).await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(error = ?e, "count users failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let counts = match db::users::counts(pool, filter.visible_groups).await {
        Ok(counts) => counts,
        Err(e) => {
            tracing::error!(error = ?e, "count user KPIs failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    // Ceiling division (i64::div_ceil is still unstable on our floor).
    let pages = ((total + USERS_PER_PAGE - 1) / USERS_PER_PAGE).max(1);
    let page = q.page.unwrap_or(1).clamp(1, pages);
    let default_order = if duplicates_only {
        db::users::UserOrder::EmailAsc
    } else {
        db::users::UserOrder::CreatedDesc
    };
    let order = match q.sort.as_deref() {
        Some(sort) if !sort.is_empty() => {
            db::users::UserOrder::parse(sort, q.dir.as_deref().unwrap_or(""))
        }
        _ => default_order,
    };
    let users = match db::users::list_page_ordered(
        pool,
        &filter,
        order,
        USERS_PER_PAGE,
        (page - 1) * USERS_PER_PAGE,
    )
    .await
    {
        Ok(u) if u.iter().all(|user| scope.may_touch_user(user)) => u,
        Ok(_) => {
            // SQL owns pagination, but `may_touch_user` remains the policy
            // oracle. A mismatch is a query bug and must fail closed rather
            // than render a row the predicate rejects.
            tracing::error!("users scope query returned an unauthorized row");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
        Err(e) => {
            tracing::error!(error = ?e, "list users failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let flash = match q.flash.as_deref() {
        Some("saved") => "saved",
        Some("created") => "created",
        Some("deleted") => "deleted",
        Some("last-admin") => "last-admin",
        Some("bad-input") => "bad-input",
        Some("weak-password") => "weak-password",
        Some("exists") => "exists",
        Some("bad-email") => "bad-email",
        Some("email-exists") => "email-exists",
        Some("imported") => "imported",
        Some("scope-role") => "scope-role",
        Some("scope-groups") => "scope-groups",
        Some("group-required") => "group-required",
        Some("self-edit") => "self-edit",
        Some("stale") => "stale",
        _ => "",
    };
    let conflict_user = (flash == "email-exists")
        .then(|| q.conflict.as_deref().map(db::users::normalize_username))
        .flatten()
        // Query-string value: shown only to an Admin (see
        // `check_email_input`), never as a name an Editor could be fed.
        .filter(|u| scope.unscoped && db::users::is_valid_username(u));
    let duplicate_email_count = if scope.unscoped {
        match db::users::duplicate_email_count(pool).await {
            Ok(n) => n,
            Err(e) => {
                tracing::error!(error = ?e, "count duplicate email accounts failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
            }
        }
    } else {
        0
    };
    let import_summary = (flash == "imported")
        .then(|| (q.n.unwrap_or(0), q.skipped.unwrap_or(0)));
    let page = UsersPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "users",
        role: scope.role,
        users,
        page,
        pages,
        total,
        kpi_total: counts.total,
        kpi_admins: counts.admins,
        kpi_editors: counts.editors,
        kpi_viewers: counts.viewers,
        kpi_password_change: counts.must_change_password,
        q: search,
        sort: order.as_query().0,
        dir: order.as_query().1,
        default_sort: default_order.as_query().0,
        default_dir: default_order.as_query().1,
        me: scope.actor().to_string(),
        unscoped: scope.unscoped,
        flash,
        conflict_user,
        duplicates_only,
        duplicate_email_count,
        import_summary,
    };
    super::render(&page)
}

/// `?scope=` of [`export_csv`] (#1056). A closed enum: an unknown value
/// is a 400 from the query extractor, never silently "all".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExportScope {
    #[default]
    All,
    Filtered,
}

/// `GET /admin/users/export.csv?scope=all|filtered&q=…` (#1056).
#[derive(Debug, Deserialize, Default)]
pub struct ExportQuery {
    /// `filtered` applies `q` (the page's search); `all` — the default —
    /// exports every account.
    #[serde(default)]
    pub scope: ExportScope,
    #[serde(default)]
    pub q: Option<String>,
    /// `1` with `scope=filtered`: only accounts sharing an e-mail, the
    /// same filter as the page's `?duplicates=1`.
    #[serde(default)]
    pub duplicates: Option<String>,
}

/// CSV export of the users table (#1056). **Admin-only**, like the CSV
/// import it mirrors: a bulk download of the directory (usernames,
/// departments, e-mails, phones) is not something a group-scoped Editor
/// gets, even over rows they could page through. Columns mirror the
/// import contract — including an always-empty `password` column, so the
/// file re-imports once that column is filled in — plus `created_at`;
/// groups are `;`-joined inside the field exactly as the importer expects.
async fn export_csv(
    admin: RequireAdmin,
    State(state): State<AppState>,
    Query(q): Query<ExportQuery>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "database not attached — start with --db <path>",
        )
            .into_response();
    };
    let search = match q.scope {
        ExportScope::Filtered => q.q.as_deref().unwrap_or("").trim().to_string(),
        ExportScope::All => String::new(),
    };
    // `scope=filtered` with an empty term IS "all" — say so in the audit
    // row rather than recording a filter that filtered nothing.
    let duplicates_only =
        q.scope == ExportScope::Filtered && q.duplicates.as_deref() == Some("1");
    let filtered = !search.is_empty() || duplicates_only;
    let filter = db::users::UserFilter {
        search: &search,
        visible_groups: None,
        duplicates_only,
    };
    let users = match db::users::list_filtered(pool, &filter).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = ?e, "export users failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    // Exports move a user directory out of the portal: the audit row (who,
    // what filter, how many — never the rows) is written BEFORE the body
    // leaves, and a failure to write it fails the export (codex review).
    let diff = serde_json::json!({
        "scope": if filtered { "filtered" } else { "all" },
        "q": search,
        "duplicates": duplicates_only,
        "rows": users.len(),
    })
    .to_string();
    if let Err(e) = db::audit::record(pool, admin.actor(), "users.export", "users", Some(&diff)).await
    {
        tracing::error!(error = ?e, "audit users.export failed; export refused");
        return (StatusCode::INTERNAL_SERVER_ERROR, "audit error").into_response();
    }
    let body = users_csv(&users);
    let filename = format!(
        "ruscker-users-{}{}.csv",
        chrono::Utc::now().format("%Y%m%d"),
        if filtered { "-filtered" } else { "" }
    );
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        body,
    )
        .into_response()
}

/// Column order of the export — the importer looks columns up by header
/// name, so order is cosmetic, but keeping `username` first matches the
/// documented import layout.
const EXPORT_COLUMNS: [&str; 8] = [
    "username",
    "role",
    "password",
    "groups",
    "setor",
    "email",
    "celular",
    "created_at",
];

/// Render users as RFC-4180-style CSV (`,` delimiter, `"` quoting, `\n`
/// rows, UTF-8, header row). Groups are `;`-joined inside one field —
/// the importer's contract. Every free-text field (groups, department,
/// e-mail, phone) gets the spreadsheet formula-injection guard (a
/// leading `= + - @` or tab is prefixed with `'`), which the importer
/// strips again (`csv_unguard`); usernames and roles are closed
/// vocabularies and travel as-is. The `password` column is always empty:
/// hashes never leave, and the importer needs the column filled in.
fn users_csv(rows: &[db::users::UserRow]) -> String {
    let mut out = String::with_capacity(64 + rows.len() * 96);
    out.push_str(&EXPORT_COLUMNS.join(","));
    out.push('\n');
    for u in rows {
        let fields = [
            csv_field(&u.username, false),
            csv_field(u.role.as_str(), false),
            String::new(),
            csv_field(&u.groups.join(";"), true),
            csv_field(u.setor.as_deref().unwrap_or(""), true),
            csv_field(u.email.as_deref().unwrap_or(""), true),
            csv_field(u.celular.as_deref().unwrap_or(""), true),
            csv_field(&u.created_at.format("%Y-%m-%dT%H:%M:%SZ").to_string(), false),
        ];
        out.push_str(&fields.join(","));
        out.push('\n');
    }
    out
}

/// A value a spreadsheet would evaluate as a formula (or that would carry
/// the guard apostrophe itself).
fn csv_needs_guard(value: &str) -> bool {
    value
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r' | '\''))
}

/// Inverse of the export's formula guard, applied by the importer to the
/// free-text fields: `'=x` → `=x`, `'+55…` → `+55…`. Only a guard
/// apostrophe is removed (one followed by a character we would have
/// guarded), so a value that legitimately starts with `'` and a letter
/// is untouched.
fn csv_unguard(value: &str) -> &str {
    match value.strip_prefix('\'') {
        Some(rest) if csv_needs_guard(rest) => rest,
        _ => value,
    }
}

/// Quote one CSV field when it needs it; `guard_formula` neutralizes a
/// value a spreadsheet would otherwise evaluate.
fn csv_field(value: &str, guard_formula: bool) -> String {
    let guarded: std::borrow::Cow<'_, str> = if guard_formula && csv_needs_guard(value) {
        format!("'{value}").into()
    } else {
        value.into()
    };
    if guarded
        .chars()
        .any(|c| matches!(c, ',' | '"' | '\n' | '\r'))
    {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded.into_owned()
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateForm {
    pub username: String,
    pub password: String,
    pub role: String,
    /// Comma-separated group names; canonicalized in `db::users`.
    #[serde(default)]
    pub groups: String,
    /// Optional profile fields (#856) — blank ⇒ unset.
    #[serde(default)]
    pub setor: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub celular: String,
}

async fn create(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    Form(form): Form<CreateForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let username = db::users::normalize_username(&form.username);
    let role = Role::parse(&form.role).unwrap_or(Role::Viewer);
    if !db::users::is_valid_username(&username) {
        return redirect_flash("bad-input");
    }
    if !crate::auth::password_meets_policy(&form.password) {
        return redirect_flash("weak-password");
    }
    let groups = db::users::parse_groups(&form.groups);
    if !scope.may_assign_role(role) {
        return redirect_flash("scope-role");
    }
    if !scope.may_assign_groups(&groups) {
        return redirect_flash("scope-groups");
    }
    if !scope.unscoped && groups.is_empty() {
        // A delegated account needs a shared team boundary. Without one the
        // creating Editor would immediately lose sight of the new account.
        return redirect_flash("group-required");
    }
    let email = match check_email_input(pool, &scope, &form.email, None).await {
        Ok(EmailCheck::Ok(email)) => email,
        Ok(EmailCheck::Invalid) => return redirect_flash("bad-email"),
        Ok(EmailCheck::Conflict(owner)) => return redirect_email_conflict(owner.as_deref()),
        Err(response) => return response,
    };
    let profile = db::users::ProfileInput {
        setor: Some(&form.setor),
        email: email.as_deref(),
        celular: Some(&form.celular),
    };
    // New accounts get the "change your password?" prompt on first login.
    match db::users::create_with_profile(
        pool,
        &username,
        &form.password,
        role,
        true,
        &groups,
        profile,
        Some(scope.actor()),
    )
    .await
    {
        Ok(()) => {
            if let Some(to_email) = email.as_deref() {
                crate::routes::recovery::send_welcome_email(
                    &state,
                    loc,
                    &username,
                    &form.password,
                    role,
                    &groups,
                    to_email,
                )
                .await;
            }
            redirect_flash("created")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "create user failed");
            redirect_flash("exists")
        }
    }
}

#[derive(Debug, Deserialize)]
struct EditQuery {
    flash: Option<String>,
    #[serde(default)]
    conflict: Option<String>,
}

async fn edit(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Path(username): Path<String>,
    Query(q): Query<EditQuery>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let user = match scoped_target(pool, &scope, &username, None).await {
        Ok((user, _)) => user,
        Err(response) => return response,
    };
    let username = user.username.clone();
    let flash = match q.flash.as_deref() {
        Some("saved") => "saved",
        Some("mfa-reset") => "mfa-reset",
        Some("last-admin") => "last-admin",
        Some("bad-input") => "bad-input",
        Some("weak-password") => "weak-password",
        Some("bad-email") => "bad-email",
        Some("email-exists") => "email-exists",
        Some("scope-role") => "scope-role",
        Some("scope-groups") => "scope-groups",
        Some("self-edit") => "self-edit",
        _ => "",
    };
    let conflict_user = (flash == "email-exists")
        .then(|| q.conflict.as_deref().map(db::users::normalize_username))
        .flatten()
        // Query-string value: shown only to an Admin (see
        // `check_email_input`), never as a name an Editor could be fed.
        .filter(|u| scope.unscoped && db::users::is_valid_username(u));
    // MFA is a security control and remains Admin-only. Editors neither see
    // enrollment state nor receive the reset form.
    let mfa_enrolled_at = if scope.unscoped {
        match db::mfa::fetch(pool, &username).await {
            Ok(row) => row
                .and_then(|row| row.confirmed_at)
                .map(|at| at.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_default(),
            Err(e) => {
                tracing::error!(error = ?e, %username, "fetch MFA status for user edit failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
            }
        }
    } else {
        String::new()
    };
    // A failed read must not render a blank field: saving the form would
    // then clear the name.
    let full_name = match db::users::full_name(pool, &user.username).await {
        Ok(name) => name.unwrap_or_default(),
        Err(e) => {
            tracing::error!(error = ?e, %username, "fetch full name for user edit failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let editable_groups = scope.merge_preserving_out_of_scope(&[], &user.groups);
    let readonly_groups = scope.merge_preserving_out_of_scope(&user.groups, &[]);
    super::render(&UserEditPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "users",
        role: scope.role,
        full_name,
        user,
        me: scope.actor().to_string(),
        editable_groups,
        readonly_groups,
        unscoped: scope.unscoped,
        mfa_enrolled_at,
        flash,
        conflict_user,
    })
}

#[derive(Debug, Deserialize)]
struct EditForm {
    /// Id of the account the page showed (see [`ShownAccountForm`]).
    #[serde(default)]
    account_id: Option<String>,
    /// The person's full name; blank clears it, absent leaves it alone.
    #[serde(default)]
    full_name: Option<String>,
    #[serde(default)]
    role: String,
    #[serde(default)]
    groups: String,
    #[serde(default)]
    setor: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    celular: String,
}

async fn save_edit(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(username): Path<String>,
    Form(form): Form<EditForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let (current, snapshot) =
        match scoped_target(pool, &scope, &username, form.account_id.as_deref()).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let username = current.username.clone();
    if is_scoped_self_edit(&scope, &username) {
        // Editors manage their own password through `/admin/account`; letting
        // this consolidated form touch self role/groups would be a direct
        // privilege-escalation path.
        return redirect_edit_flash(&username, "self-edit");
    }
    let Some(role) = Role::parse(&form.role) else {
        return redirect_edit_flash(&username, "bad-input");
    };
    if !scope.may_assign_role(role) {
        return redirect_edit_flash(&username, "scope-role");
    }
    if would_strip_last_admin(pool, &username, Some(role)).await {
        return redirect_edit_flash(&username, "last-admin");
    }

    let requested_groups = db::users::parse_groups(&form.groups);
    if !scope.may_assign_groups(&requested_groups) {
        return redirect_edit_flash(&username, "scope-groups");
    }
    let groups = scope.merge_preserving_out_of_scope(&current.groups, &requested_groups);
    let email = match check_email_input(pool, &scope, &form.email, Some(&current)).await {
        Ok(EmailCheck::Ok(email)) => email,
        Ok(EmailCheck::Invalid) => return redirect_edit_flash(&username, "bad-email"),
        Ok(EmailCheck::Conflict(owner)) => {
            return redirect_edit_email_conflict(&username, owner.as_deref())
        }
        Err(response) => return response,
    };
    let update = db::users::AccountUpdate {
        role,
        groups: &groups,
        setor: Some(&form.setor),
        email: email.as_deref(),
        celular: Some(&form.celular),
    };
    // The full name (#1081) goes in the same transaction: a refused update
    // (last admin, a changed account) never changes it. A form that does not
    // send the field (a script, a page loaded before the upgrade) leaves the
    // name alone.
    match db::users::update_account_checked(
        pool,
        &username,
        update,
        form.full_name.as_deref(),
        Some(scope.actor()),
        &snapshot,
    )
    .await
    {
        Ok(()) => {
            if current.role != role {
                // Role changes take effect immediately, including self-demotion.
                crate::auth::end_obsolete_sessions(&state, &username, &current.id).await;
            }
            // Group edits must reach the proxy's access checks and
            // identity headers now, not at cache expiry (#1001).
            state.invalidate_identity_cache();
            redirect_flash("saved")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "consolidated user update failed");
            if db::users::is_account_changed(&e) {
                redirect_flash("stale")
            } else if would_strip_last_admin(pool, &username, Some(role)).await {
                redirect_edit_flash(&username, "last-admin")
            } else {
                redirect_edit_flash(&username, "bad-input")
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ProfileForm {
    /// Id of the account the page showed (see [`ShownAccountForm`]).
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    pub setor: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub celular: String,
}

async fn set_profile(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(username): Path<String>,
    Form(form): Form<ProfileForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let (target, snapshot) =
        match scoped_target(pool, &scope, &username, form.account_id.as_deref()).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let email = match check_email_input(pool, &scope, &form.email, Some(&target)).await {
        Ok(EmailCheck::Ok(email)) => email,
        Ok(EmailCheck::Invalid) => return redirect_flash("bad-email"),
        Ok(EmailCheck::Conflict(owner)) => return redirect_email_conflict(owner.as_deref()),
        Err(response) => return response,
    };
    match db::users::update_profile_checked(
        pool,
        &target.username,
        Some(&form.setor),
        email.as_deref(),
        Some(&form.celular),
        Some(scope.actor()),
        &snapshot,
    )
    .await
    {
        Ok(()) => {
            // email/setor are cached for identity claims (#1001 slice B) —
            // a profile edit/clear must reach the proxy now, not at TTL.
            state.invalidate_identity_cache();
            redirect_flash("saved")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "set profile failed");
            if db::users::is_account_changed(&e) {
                redirect_flash("stale")
            } else {
                redirect_flash("bad-input")
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct GroupsForm {
    /// Id of the account the page showed (see [`ShownAccountForm`]).
    #[serde(default)]
    account_id: Option<String>,
    /// Comma-separated group names; canonicalized in `db::users`.
    #[serde(default)]
    pub groups: String,
}

async fn set_groups(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(username): Path<String>,
    Form(form): Form<GroupsForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let (target, snapshot) =
        match scoped_target(pool, &scope, &username, form.account_id.as_deref()).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if is_scoped_self_edit(&scope, &target.username) {
        return redirect_edit_flash(&target.username, "self-edit");
    }
    let requested = db::users::parse_groups(&form.groups);
    if !scope.may_assign_groups(&requested) {
        return redirect_edit_flash(&target.username, "scope-groups");
    }
    let groups = scope.merge_preserving_out_of_scope(&target.groups, &requested);
    match db::users::set_groups_checked(
        pool,
        &target.username,
        &groups,
        Some(scope.actor()),
        &snapshot,
    )
    .await
    {
        Ok(()) => {
            state.invalidate_identity_cache();
            redirect_flash("saved")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "set groups failed");
            if db::users::is_account_changed(&e) {
                redirect_flash("stale")
            } else {
                redirect_flash("bad-input")
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RoleForm {
    /// Id of the account the page showed (see [`ShownAccountForm`]).
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    pub role: String,
}

async fn set_role(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(username): Path<String>,
    Form(form): Form<RoleForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let (target, snapshot) =
        match scoped_target(pool, &scope, &username, form.account_id.as_deref()).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if is_scoped_self_edit(&scope, &target.username) {
        return redirect_edit_flash(&target.username, "self-edit");
    }
    let new_role = Role::parse(&form.role).unwrap_or(Role::Viewer);
    if !scope.may_assign_role(new_role) {
        return redirect_edit_flash(&target.username, "scope-role");
    }

    // Last-admin guard: don't let the only admin be demoted.
    if would_strip_last_admin(pool, &target.username, Some(new_role)).await {
        return redirect_flash("last-admin");
    }
    match db::users::set_role_checked(
        pool,
        &target.username,
        new_role,
        Some(scope.actor()),
        &snapshot,
    )
    .await
    {
        Ok(()) => {
            // Kick the user's live sessions so the new role takes effect
            // now, not after the cookie expires (#544) — a demotion must
            // drop elevated access immediately.
            crate::auth::end_obsolete_sessions(&state, &target.username, &target.id).await;
            // The change moved the account's generation: drop this node's
            // cached copy so its sessions are refused now, not in 2 s.
            state.invalidate_identity_cache();
            redirect_flash("saved")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "set role failed");
            if db::users::is_account_changed(&e) {
                redirect_flash("stale")
            } else {
                redirect_flash("bad-input")
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ResetForm {
    /// Id of the account the page showed (see [`ShownAccountForm`]).
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    pub password: String,
}

async fn reset_password(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(username): Path<String>,
    Form(form): Form<ResetForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let (target, snapshot) =
        match scoped_target(pool, &scope, &username, form.account_id.as_deref()).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if is_scoped_self_edit(&scope, &target.username) {
        return redirect_edit_flash(&target.username, "self-edit");
    }
    if !crate::auth::password_meets_policy(&form.password) {
        return redirect_edit_flash(&target.username, "weak-password");
    }
    // Admin-assigned password ⇒ prompt the user to change it next login.
    match db::users::set_password_checked(
        pool,
        &target.username,
        &form.password,
        true,
        Some(scope.actor()),
        &snapshot,
    )
    .await
    {
        Ok(()) => {
            // …and the sign-in throttle forgets where the account was
            // known: a reset is often the answer to a stolen password.
            super::forget_known_sign_ins(&state, &target.username).await;
            // A password reset must invalidate existing sessions (#544).
            crate::auth::end_obsolete_sessions(&state, &target.username, &target.id).await;
            // The change moved the account's generation: drop this node's
            // cached copy so its sessions are refused now, not in 2 s.
            state.invalidate_identity_cache();
            redirect_flash("saved")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "reset password failed");
            if db::users::is_account_changed(&e) {
                redirect_flash("stale")
            } else {
                redirect_flash("bad-input")
            }
        }
    }
}

/// MFA reset changes a security control, not ordinary team membership, so it
/// deliberately remains Admin/break-glass only even for an in-scope user.
/// What the delete and MFA-reset forms send besides the path: the id of the
/// account the page SHOWED. The handler's own snapshot only covers the
/// moment between its read and its write; this covers the time the page sat
/// open — the name may belong to another account by the time the Admin
/// confirms. Optional, so a request without it (a script) still works as
/// before.
#[derive(Debug, Deserialize, Default)]
struct ShownAccountForm {
    #[serde(default)]
    account_id: Option<String>,
}

impl ShownAccountForm {
    fn is_other_than(&self, user: &db::users::UserRow) -> bool {
        self.account_id
            .as_deref()
            .is_some_and(|shown| !shown.is_empty() && shown != user.id)
    }
}

async fn reset_mfa(
    admin: RequireAdmin,
    State(state): State<AppState>,
    Path(username): Path<String>,
    form: Result<Form<ShownAccountForm>, axum::extract::rejection::FormRejection>,
) -> Response {
    // A request without a form body (a script, an older page) is accepted.
    let form = form.map(|Form(f)| f).unwrap_or_default();
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let username = db::users::normalize_username(&username);
    if !db::users::is_valid_username(&username) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Admin-only, so there is no scope to decide; the snapshot is for the
    // name being reused: the reset must hit the account that was read.
    let snapshot = match db::users::fetch_with_snapshot(pool, &username).await {
        Ok(Some((user, _))) if form.is_other_than(&user) => return redirect_flash("stale"),
        Ok(Some((_, snapshot))) => snapshot,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = ?e, %username, "fetch user before MFA reset failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    match db::mfa::reset_checked(pool, &username, admin.actor(), &snapshot).await {
        Ok(()) => redirect_edit_flash(&username, "mfa-reset"),
        Err(e) if db::users::is_account_changed(&e) => redirect_flash("stale"),
        Err(e) => {
            tracing::warn!(error = ?e, %username, "reset user MFA failed");
            redirect_edit_flash(&username, "bad-input")
        }
    }
}

/// Account deletion removes every membership, including groups an Editor
/// does not administer. It therefore remains Admin/break-glass only; an
/// Editor offboards someone from their team by removing the shared group.
async fn delete(
    admin: RequireAdmin,
    State(state): State<AppState>,
    Path(username): Path<String>,
    form: Result<Form<ShownAccountForm>, axum::extract::rejection::FormRejection>,
) -> Response {
    // A request without a form body (a script, an older page) is accepted.
    let form = form.map(|Form(f)| f).unwrap_or_default();
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let username = db::users::normalize_username(&username);
    if !db::users::is_valid_username(&username) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The snapshot ties the delete to the account that was read: a name
    // deleted by someone else and created again must not lose the new
    // account to this request.
    let (target, snapshot) = match db::users::fetch_with_snapshot(pool, &username).await {
        Ok(Some(found)) => found,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = ?e, %username, "fetch user before delete failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    if form.is_other_than(&target) {
        return redirect_flash("stale");
    }
    // Last-admin guard: deleting the only admin would lock everyone out.
    if would_strip_last_admin(pool, &username, None).await {
        return redirect_flash("last-admin");
    }
    match db::users::delete_checked(pool, &username, Some(admin.actor()), &snapshot).await {
        Ok(()) => {
            // A deleted user must lose access now, not at session expiry
            // (#544) — the sessions of THAT account, by its id.
            crate::auth::end_obsolete_sessions(&state, &username, &target.id).await;
            // The username can be reused: the next person must not
            // inherit where this one was known to the sign-in throttle.
            // (If the name was already taken again, this only makes the
            // throttle stricter for the new account for a while.)
            super::forget_known_sign_ins(&state, &username).await;
            state.invalidate_identity_cache();
            redirect_flash("deleted")
        }
        Err(e) => {
            tracing::warn!(error = ?e, %username, "delete user failed");
            if db::users::is_account_changed(&e) {
                redirect_flash("stale")
            } else {
                redirect_flash("bad-input")
            }
        }
    }
}

// ── CSV bulk import (#862) ───────────────────────────────────────────

/// One parsed CSV row + its validation outcome. `error` ⇒ the row can't
/// be imported (bad username/password/role); `exists` ⇒ the username is
/// already taken (skipped, never overwritten).
struct CsvRow {
    line_no: usize,
    username: String,
    role: Role,
    password: String,
    groups: Vec<String>,
    setor: String,
    email: String,
    celular: String,
    error: Option<&'static str>,
    exists: bool,
}

impl CsvRow {
    /// Will this row actually create a user on confirm?
    fn importable(&self) -> bool {
        self.error.is_none() && !self.exists
    }

    /// Fluent key for the row's status chip.
    fn status_key(&self) -> &'static str {
        match (self.error, self.exists) {
            (Some(e), _) => match e {
                "bad-username" => "admin-users-import-status-bad-username",
                "bad-password" => "admin-users-import-status-bad-password",
                "bad-email" => "admin-users-import-status-bad-email",
                "duplicate-email" => "admin-users-import-status-duplicate-email",
                "email-exists" => "admin-users-import-status-email-exists",
                _ => "admin-users-import-status-bad-role",
            },
            (None, true) => "admin-users-import-status-exists",
            (None, false) => "admin-users-import-status-ok",
        }
    }
}

/// Split one CSV line into fields (RFC4180-ish, single-line records — a
/// user-admin CSV never has newlines inside a field). Handles
/// double-quoted fields, `""` escapes, and commas inside quotes.
fn split_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_q {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_q = false;
                }
            } else {
                cur.push(c);
            }
        } else {
            match c {
                '"' => in_q = true,
                ',' => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
    }
    out.push(cur);
    out.into_iter().map(|s| s.trim().to_string()).collect()
}

/// Parse a CSV body into validated rows. The first non-empty,
/// non-`#`-comment line is the header; columns are matched by name
/// (case-insensitive): `username` (required), `role`, `password`,
/// `groups`, `setor`, `email`, `celular`. `Err` only when the header is
/// unusable (no `username` column); per-row problems ride on `error`.
fn parse_csv_users(body: &str) -> Result<Vec<CsvRow>, &'static str> {
    let mut lines = body
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
    let (_, header_line) = lines.next().ok_or("empty-csv")?;
    let header: Vec<String> = split_csv_line(header_line)
        .into_iter()
        .map(|h| h.to_lowercase())
        .collect();
    let col = |name: &str| header.iter().position(|h| h == name);
    let Some(i_user) = col("username") else {
        return Err("no-username-column");
    };
    let (i_role, i_pass, i_groups, i_setor, i_email, i_cel) = (
        col("role"),
        col("password"),
        col("groups"),
        col("setor"),
        col("email"),
        col("celular"),
    );
    let get = |f: &[String], idx: Option<usize>| -> String {
        idx.and_then(|i| f.get(i)).cloned().unwrap_or_default()
    };

    let mut rows = Vec::new();
    for (line_no, line) in lines {
        let f = split_csv_line(line);
        let username = db::users::normalize_username(&get(&f, Some(i_user)));
        let password = get(&f, i_pass);
        let role_raw = get(&f, i_role);
        let role = Role::parse(&role_raw.to_lowercase()).unwrap_or(Role::Viewer);
        // In a CSV the comma is the field delimiter, so groups inside a
        // single field are separated by `;` — normalize to `,` so the
        // shared `parse_groups` splits them.
        let groups = db::users::parse_groups(&csv_unguard(&get(&f, i_groups)).replace(';', ","));
        let email_field = get(&f, i_email);
        let email = db::users::normalize_email(csv_unguard(&email_field)).unwrap_or_default();

        let error = if !db::users::is_valid_username(&username) {
            Some("bad-username")
        } else if !crate::auth::password_meets_policy(&password) {
            Some("bad-password")
        } else if !role_raw.is_empty() && Role::parse(&role_raw.to_lowercase()).is_none() {
            Some("bad-role")
        } else if !email.is_empty() && !db::users::is_valid_email(&email) {
            Some("bad-email")
        } else {
            None
        };

        rows.push(CsvRow {
            line_no: line_no + 1,
            username,
            role,
            password,
            groups,
            setor: csv_unguard(&get(&f, i_setor)).to_string(),
            email,
            celular: csv_unguard(&get(&f, i_cel)).to_string(),
            error,
            exists: false,
        });
    }
    Ok(rows)
}

#[derive(Template)]
#[template(path = "admin/users_import_preview.html")]
struct UsersImportPreviewPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    role: Role,
    rows: Vec<CsvRow>,
    /// The uploaded CSV, carried in a hidden field so confirm re-parses
    /// the same content (no second upload).
    raw_csv: String,
    /// How many rows will actually be created on confirm.
    importable: usize,
}

impl UsersImportPreviewPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
    fn role_label(&self, role: &Role) -> String {
        self.t(role.label_key())
    }
}

/// `POST /admin/users/import` — multipart CSV upload → parse → preview
/// (no writes). Bulk import has no natural single-row scope boundary, so both
/// preview and confirm deliberately remain Admin/break-glass only.
async fn import(
    admin: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    mut multipart: Multipart,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let mut raw: Option<String> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() != Some("file") {
                    continue;
                }
                match field.bytes().await {
                    Ok(b) if !b.is_empty() => raw = Some(String::from_utf8_lossy(&b).into_owned()),
                    Ok(_) => {}
                    Err(_) => return redirect_flash("bad-input"),
                }
            }
            Ok(None) => break,
            Err(_) => return redirect_flash("bad-input"),
        }
    }
    let Some(raw) = raw else {
        return redirect_flash("bad-input");
    };
    let mut rows = match parse_csv_users(&raw) {
        Ok(r) => r,
        Err(_) => return redirect_flash("bad-input"),
    };
    // Flag already-existing usernames and conflicting e-mails (skipped, never overwritten).
    let existing_emails = match db::users::existing_emails(pool).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = ?e, "load existing emails for CSV preview failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    // An address is taken inside the file only by a row that WILL be
    // imported — the same rule the confirm step applies, where an address is
    // reserved after a successful insert. A row skipped for another reason
    // (its username already exists) must not block a later valid row.
    // The same goes for a username repeated in the file: the confirm step
    // creates the first and the second fails as existing, so the preview
    // shows the repeat as "exists — skipped" and does not let it take an
    // address.
    let mut seen_emails = std::collections::HashSet::new();
    let mut seen_usernames = std::collections::HashSet::new();
    for r in &mut rows {
        if r.error.is_none() {
            if seen_usernames.contains(&r.username)
                || matches!(db::users::fetch(pool, &r.username).await, Ok(Some(_)))
            {
                r.exists = true;
            } else if !r.email.is_empty() && existing_emails.contains_key(&r.email) {
                r.error = Some("email-exists");
            } else if !r.email.is_empty() && seen_emails.contains(&r.email) {
                r.error = Some("duplicate-email");
            } else {
                seen_usernames.insert(r.username.clone());
                if !r.email.is_empty() {
                    seen_emails.insert(r.email.clone());
                }
            }
        }
    }
    let importable = rows.iter().filter(|r| r.importable()).count();
    let page = UsersImportPreviewPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "users",
        role: admin.role,
        rows,
        raw_csv: raw,
        importable,
    };
    super::render(&page)
}

#[derive(Debug, Deserialize)]
pub struct ImportConfirmForm {
    pub raw_csv: String,
}

/// `POST /admin/users/import/confirm` — re-parse the previewed CSV and
/// create the importable rows. New accounts get `must_change_password`
/// so the imported initial password is changed on first login. Existing
/// usernames + invalid rows are skipped (create is fail-closed on a
/// duplicate anyway). Redirects with an `imported`/`skipped` summary.
/// This remains Admin-only for the same bulk-scope reason as [`import`].
async fn import_confirm(
    admin: RequireAdmin,
    State(state): State<AppState>,
    Form(form): Form<ImportConfirmForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let rows = match parse_csv_users(&form.raw_csv) {
        Ok(r) => r,
        Err(_) => return redirect_flash("bad-input"),
    };
    let mut existing_emails = match db::users::existing_emails(pool).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = ?e, "load existing emails for CSV confirm failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let mut imported = 0usize;
    let mut skipped = 0usize;
    for r in &rows {
        if r.error.is_some()
            || (!r.email.is_empty() && existing_emails.contains_key(&r.email))
        {
            skipped += 1;
            continue;
        }
        let profile = db::users::ProfileInput {
            setor: Some(&r.setor),
            email: (!r.email.is_empty()).then_some(r.email.as_str()),
            celular: Some(&r.celular),
        };
        match db::users::create_with_profile(
            pool,
            &r.username,
            &r.password,
            r.role,
            true,
            &r.groups,
            profile,
            Some(admin.actor()),
        )
        .await
        {
            Ok(()) => {
                if !r.email.is_empty() {
                    existing_emails.insert(r.email.clone(), r.username.clone());
                }
                imported += 1;
            }
            // Duplicate (raced in since preview) or a DB error — skip,
            // never overwrite an existing account.
            Err(_) => skipped += 1,
        }
    }
    // Imported rows may re-create a recently-deleted username (#1001).
    state.invalidate_identity_cache();
    Redirect::to(&format!(
        "/admin/users?flash=imported&n={imported}&skipped={skipped}"
    ))
    .into_response()
}

/// Would changing `username`'s role to `new_role` (or deleting it when
/// `new_role` is `None`) leave the portal with zero admins? True ⇒ the
/// caller must refuse.
async fn would_strip_last_admin(
    pool: &crate::db::ConfigDb,
    username: &str,
    new_role: Option<Role>,
) -> bool {
    // Only relevant if the target is currently an admin.
    let target = match db::users::fetch(pool, username).await {
        Ok(Some(u)) => u,
        _ => return false,
    };
    if target.role != Role::Admin {
        return false;
    }
    // Staying admin is always fine.
    if new_role == Some(Role::Admin) {
        return false;
    }
    // Removing/demoting an admin is only a problem when it's the last.
    db::users::count_admins(pool).await.unwrap_or(0) <= 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The export re-imports once the `password` column is filled (#1056):
    /// same column names the importer looks up, `;`-joined groups,
    /// quoting that survives `split_csv_line`, and a formula guard the
    /// importer strips again — so nothing but the password stands between
    /// the file and a clean import.
    #[test]
    fn users_csv_round_trips_through_the_importer_once_passwords_are_filled() {
        use chrono::TimeZone;
        let at = chrono::Utc.with_ymd_and_hms(2026, 9, 18, 12, 0, 0).unwrap();
        let rows = vec![
            db::users::UserRow {
                id: "1".into(),
                username: "ana@x.gov".into(),
                role: Role::Editor,
                must_change_password: false,
                groups: vec!["saude".into(), "educação".into()],
                created_at: at,
                created_by: None,
                setor: Some("Dados, Estatística".into()),
                email: Some("ana@x.gov".into()),
                celular: Some("+55 81 9".into()),
            },
            db::users::UserRow {
                id: "2".into(),
                username: "bob".into(),
                role: Role::Viewer,
                must_change_password: true,
                groups: vec!["=cmd".into()],
                created_at: at,
                created_by: Some("ana".into()),
                setor: Some("=HYPERLINK(\"x\")".into()),
                email: None,
                celular: None,
            },
        ];
        let csv = users_csv(&rows);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "username,role,password,groups,setor,email,celular,created_at");
        assert_eq!(
            lines[1],
            "ana@x.gov,editor,,saude;educação,\"Dados, Estatística\",ana@x.gov,'+55 81 9,2026-09-18T12:00:00Z"
        );
        assert_eq!(lines[2], "bob,viewer,,'=cmd,\"'=HYPERLINK(\"\"x\"\")\",,,2026-09-18T12:00:00Z");

        // As exported: every row is refused ONLY for the missing password.
        let parsed = parse_csv_users(&csv).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().all(|r| r.error == Some("bad-password") && !r.importable()));

        // With passwords filled in, the rows import and the guard is gone.
        let filled = csv
            .replace("ana@x.gov,editor,,", "ana@x.gov,editor,Strong#Pass1,")
            .replace("bob,viewer,,", "bob,viewer,Strong#Pass2,");
        let parsed = parse_csv_users(&filled).unwrap();
        assert!(parsed.iter().all(|r| r.error.is_none() && r.importable()), "{:?}", parsed.iter().map(|r| r.error).collect::<Vec<_>>());
        assert_eq!(parsed[0].username, "ana@x.gov");
        assert_eq!(parsed[0].role, Role::Editor);
        assert_eq!(parsed[0].groups, vec!["saude".to_string(), "educação".to_string()]);
        assert_eq!(parsed[0].setor, "Dados, Estatística");
        assert_eq!(parsed[0].celular, "+55 81 9", "the guard apostrophe is stripped");
        assert_eq!(parsed[1].username, "bob");
        assert_eq!(parsed[1].role, Role::Viewer);
        assert_eq!(parsed[1].groups, vec!["=cmd".to_string()]);
        assert_eq!(parsed[1].setor, "=HYPERLINK(\"x\")");
        // A value that legitimately starts with an apostrophe is untouched.
        assert_eq!(csv_unguard("'Ana"), "'Ana");
    }

    #[test]
    fn splits_quoted_csv_fields() {
        assert_eq!(split_csv_line("a,b,c"), vec!["a", "b", "c"]);
        // Comma + semicolons inside quotes stay in one field.
        assert_eq!(
            split_csv_line(r#"alice,editor,"x,y","g1;g2""#),
            vec!["alice", "editor", "x,y", "g1;g2"]
        );
        // `""` is an escaped quote.
        assert_eq!(
            split_csv_line(r#""he said ""hi""",z"#),
            vec![r#"he said "hi""#, "z"]
        );
    }

    #[test]
    fn parses_csv_users_with_validation() {
        let csv = "username,role,password,groups,setor\n\
                   alice,editor,Alice!pass1,\"a;b\",GAPE\n\
                   bad user,viewer,short,,\n";
        let rows = parse_csv_users(csv).unwrap();
        assert_eq!(rows.len(), 2);
        // Valid row: role parsed, groups split, profile carried.
        assert!(rows[0].error.is_none());
        assert!(rows[0].importable());
        assert_eq!(rows[0].role, Role::Editor);
        assert_eq!(rows[0].groups, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(rows[0].setor, "GAPE");
        // Invalid row: space in username (and short password) ⇒ error.
        assert!(rows[1].error.is_some());
        assert!(!rows[1].importable());

        // Blank role defaults to Viewer.
        let r = parse_csv_users("username,password\nbob,Bob!pass12\n").unwrap();
        assert_eq!(r[0].role, Role::Viewer);
        assert!(r[0].error.is_none());

        // No `username` column ⇒ header error.
        assert!(parse_csv_users("role,password\neditor,x").is_err());
    }
}
