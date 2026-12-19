//! Access-request queue (`new_account` and `group_access` requests).
//!
//! Public visitors and signed-in users submit requests into `access_requests`;
//! Admins (globally) and Editors (within their group scope) approve or reject
//! them from `/admin/access-requests`.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::users::{join_groups, normalize_username, parse_groups};
use super::ConfigDb;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    NewAccount,
    GroupAccess,
}

impl RequestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RequestKind::NewAccount => "new_account",
            RequestKind::GroupAccess => "group_access",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "new_account" => Some(RequestKind::NewAccount),
            "group_access" => Some(RequestKind::GroupAccess),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestStatus {
    Pending,
    Approved,
    Rejected,
}

impl RequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RequestStatus::Pending => "pending",
            RequestStatus::Approved => "approved",
            RequestStatus::Rejected => "rejected",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(RequestStatus::Pending),
            "approved" => Some(RequestStatus::Approved),
            "rejected" => Some(RequestStatus::Rejected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccessRequestRow {
    pub id: String,
    pub kind: RequestKind,
    pub status: RequestStatus,
    pub username: String,
    pub full_name: Option<String>,
    pub email: Option<String>,
    pub setor: Option<String>,
    pub celular: Option<String>,
    pub requested_groups: Vec<String>,
    pub requested_spec_id: Option<String>,
    pub justification: String,
    pub user_id: Option<String>,
    pub reviewed_by: Option<String>,
    pub reviewed_at: Option<DateTime<Utc>>,
    pub review_note: Option<String>,
    pub created_at: DateTime<Utc>,
}

pub struct NewAccessRequest<'a> {
    pub kind: RequestKind,
    pub username: &'a str,
    pub full_name: Option<&'a str>,
    pub email: Option<&'a str>,
    pub setor: Option<&'a str>,
    pub celular: Option<&'a str>,
    pub requested_groups: &'a [String],
    pub requested_spec_id: Option<&'a str>,
    pub justification: &'a str,
    pub user_id: Option<&'a str>,
}

type StoredRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<String>,
    DateTime<Utc>,
);

fn clean_opt(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn clean_opt_ref(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn map_row(r: StoredRow) -> AccessRequestRow {
    AccessRequestRow {
        id: r.0,
        kind: RequestKind::parse(&r.1).unwrap_or(RequestKind::NewAccount),
        status: RequestStatus::parse(&r.2).unwrap_or(RequestStatus::Pending),
        username: r.3,
        full_name: clean_opt(r.4),
        email: clean_opt(r.5),
        setor: clean_opt(r.6),
        celular: clean_opt(r.7),
        requested_groups: parse_groups(&r.8),
        requested_spec_id: clean_opt(r.9),
        justification: r.10,
        user_id: clean_opt(r.11),
        reviewed_by: clean_opt(r.12),
        reviewed_at: r.13,
        review_note: clean_opt(r.14),
        created_at: r.15,
    }
}

/// What became of a submitted request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    /// Stored, under this id.
    Stored(String),
    /// Nothing stored: the same person already has a request waiting (same
    /// username or e-mail for a new account; same account for a group
    /// request).
    Duplicate,
    /// Nothing stored: the queue reached `max_pending`.
    QueueFull,
}

/// Advisory-lock key that serializes submissions on Postgres (SQLite has a
/// single writer). Arbitrary, unique among the keys this crate uses.
const SUBMIT_LOCK: i64 = 0x5275_7363_6b72_4152; // "RusckrAR"

/// Store a request — unless the same person already has one waiting, or
/// (when `max_pending` is given) the queue is full.
///
/// The check and the insert are ONE statement, so two submissions arriving
/// together cannot both pass: SQLite runs a write statement alone, and on
/// Postgres the transaction first takes an advisory lock.
pub async fn submit(
    db: &ConfigDb,
    req: NewAccessRequest<'_>,
    max_pending: Option<i64>,
) -> Result<Submitted> {
    let id = Uuid::new_v4().to_string();
    let username = normalize_username(req.username);
    let groups = join_groups(req.requested_groups);
    let now = Utc::now();
    let full_name = clean_opt_ref(req.full_name);
    let email = clean_opt_ref(req.email).map(|e| e.to_ascii_lowercase());
    let setor = clean_opt_ref(req.setor);
    let celular = clean_opt_ref(req.celular);
    let spec_id = clean_opt_ref(req.requested_spec_id);
    let justification = req.justification.trim();
    // A group request is one per ACCOUNT; a new-account request is one per
    // username and one per e-mail address.
    let by_account = req.kind == RequestKind::GroupAccess;
    // No ceiling = a number the count never reaches.
    let ceiling = max_pending.unwrap_or(i64::MAX);

    let stored = match db {
        ConfigDb::Sqlite(pool) => {
            let dup = if by_account {
                "p.user_id = ?"
            } else {
                "(p.username = ? OR (p.email IS NOT NULL AND p.email = ?))"
            };
            let sql = format!(
                "INSERT INTO access_requests
                   (id, kind, status, username, full_name, email, setor, celular,
                    requested_groups, requested_spec_id, justification, user_id, created_at)
                 SELECT ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
                  WHERE NOT EXISTS (SELECT 1 FROM access_requests p
                                     WHERE p.status = 'pending' AND {dup})
                    AND (SELECT COUNT(*) FROM access_requests WHERE status = 'pending' AND kind = 'new_account') < ?"
            );
            // Assembled from this function's own constants; every value is bound.
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&id)
                .bind(req.kind.as_str())
                .bind(&username)
                .bind(full_name)
                .bind(&email)
                .bind(setor)
                .bind(celular)
                .bind(&groups)
                .bind(spec_id)
                .bind(justification)
                .bind(req.user_id)
                .bind(now);
            q = if by_account {
                q.bind(req.user_id)
            } else {
                q.bind(&username).bind(&email)
            };
            q.bind(ceiling)
                .execute(pool)
                .await
                .context("insert access request (sqlite)")?
                .rows_affected()
                == 1
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin submit tx (postgres)")?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(SUBMIT_LOCK)
                .execute(&mut *tx)
                .await
                .context("acquire submit lock")?;
            let dup = if by_account {
                "p.user_id = $13"
            } else {
                "(p.username = $13 OR (p.email IS NOT NULL AND p.email = $14))"
            };
            let ceiling_param = if by_account { "$14" } else { "$15" };
            let sql = format!(
                "INSERT INTO access_requests
                   (id, kind, status, username, full_name, email, setor, celular,
                    requested_groups, requested_spec_id, justification, user_id, created_at)
                 SELECT $1, $2, 'pending', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12
                  WHERE NOT EXISTS (SELECT 1 FROM access_requests p
                                     WHERE p.status = 'pending' AND {dup})
                    AND (SELECT COUNT(*) FROM access_requests WHERE status = 'pending' AND kind = 'new_account') < {ceiling_param}"
            );
            // Assembled from this function's own constants; every value is bound.
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&id)
                .bind(req.kind.as_str())
                .bind(&username)
                .bind(full_name)
                .bind(&email)
                .bind(setor)
                .bind(celular)
                .bind(&groups)
                .bind(spec_id)
                .bind(justification)
                .bind(req.user_id)
                .bind(now);
            q = if by_account {
                q.bind(req.user_id)
            } else {
                q.bind(&username).bind(&email)
            };
            let n = q
                .bind(ceiling)
                .execute(&mut *tx)
                .await
                .context("insert access request (postgres)")?
                .rows_affected();
            tx.commit().await.context("commit submit tx (postgres)")?;
            n == 1
        }
    };
    if stored {
        return Ok(Submitted::Stored(id));
    }
    // Why not? Only to pick the answer; the decision was the statement above.
    let full = match max_pending {
        Some(max) => count_pending_total(db).await? >= max,
        None => false,
    };
    Ok(if full { Submitted::QueueFull } else { Submitted::Duplicate })
}

pub async fn has_pending_for_username(db: &ConfigDb, username: &str) -> Result<bool> {
    let username = normalize_username(username);
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM access_requests WHERE username = ? AND status = 'pending'",
        )
        .bind(&username)
        .fetch_one(pool)
        .await
        .context("count pending requests (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM access_requests WHERE username = $1 AND status = 'pending'",
        )
        .bind(&username)
        .fetch_one(pool)
        .await
        .context("count pending requests (postgres)")?,
    };
    Ok(n > 0)
}

/// How many requests wait for review, in total (one cheap count).
pub async fn count_pending_total(db: &ConfigDb) -> Result<i64> {
    // Requests for a NEW account only: the ceiling protects the reviewers
    // from the unauthenticated form, and a signed-in person's group request
    // (one per account) must not use up the public form's room.
    const SQL: &str =
        "SELECT COUNT(*) FROM access_requests WHERE status = 'pending' AND kind = 'new_account'";
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
    }
    .context("count pending requests")?;
    Ok(n)
}

pub async fn fetch(db: &ConfigDb, id: &str) -> Result<Option<AccessRequestRow>> {
    const SQL_SQLITE: &str = "SELECT id, kind, status, username, full_name, email, setor, celular,
                                     requested_groups, requested_spec_id, justification, user_id,
                                     reviewed_by, reviewed_at, review_note, created_at
                                FROM access_requests WHERE id = ?";
    const SQL_PG: &str = "SELECT id, kind, status, username, full_name, email, setor, celular,
                                 requested_groups, requested_spec_id, justification, user_id,
                                 reviewed_by, reviewed_at, review_note, created_at
                            FROM access_requests WHERE id = $1";
    let row: Option<StoredRow> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(SQL_SQLITE)
            .bind(id)
            .fetch_optional(pool)
            .await
            .context("fetch access request (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(SQL_PG)
            .bind(id)
            .fetch_optional(pool)
            .await
            .context("fetch access request (postgres)")?,
    };
    Ok(row.map(map_row))
}

/// Which part of the queue a page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueView {
    /// Waiting for a decision.
    Pending,
    /// Already approved or rejected.
    Reviewed,
}

/// The requests a scoped Editor may see — the same rule the approve and
/// reject actions apply (`routes::admin::access_requests::editor_may_review`),
/// written in SQL so the queue can be counted and paged by the database.
#[derive(Debug, Clone, Copy)]
pub struct EditorView<'a> {
    /// The Editor's groups: a request must ask for at least one of them.
    pub groups: &'a [String],
    /// The Editor's own username: their own group request is not theirs to
    /// review.
    pub username: &'a str,
}

const SELECT_COLUMNS: &str = "SELECT id, kind, status, username, full_name, email, setor, celular,
                                     requested_groups, requested_spec_id, justification, user_id,
                                     reviewed_by, reviewed_at, review_note, created_at
                                FROM access_requests";

fn push_filter_sqlite(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    view: QueueView,
    editor: Option<EditorView<'_>>,
) {
    qb.push(match view {
        QueueView::Pending => " WHERE status = 'pending'",
        QueueView::Reviewed => " WHERE status <> 'pending'",
    });
    let Some(editor) = editor else { return };
    qb.push(" AND (");
    if editor.groups.is_empty() {
        qb.push("1=0");
    }
    for (i, group) in editor.groups.iter().enumerate() {
        if i > 0 {
            qb.push(" OR ");
        }
        qb.push("instr(',' || requested_groups || ',', ")
            .push_bind(format!(",{group},"))
            .push(") > 0");
    }
    // Never an Admin's request, nor the Editor's own. `user_id IS NOT NULL`
    // is spelled out: with a NULL the IN would be NULL, and NOT NULL hides
    // the row.
    qb.push(
        ") AND NOT (kind = 'group_access' AND user_id IS NOT NULL
                    AND user_id IN (SELECT id FROM users
                                     WHERE lower(role) = 'admin' OR username = ",
    )
    .push_bind(editor.username.to_string())
    .push("))");
}

fn push_filter_pg(
    qb: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    view: QueueView,
    editor: Option<EditorView<'_>>,
) {
    qb.push(match view {
        QueueView::Pending => " WHERE status = 'pending'",
        QueueView::Reviewed => " WHERE status <> 'pending'",
    });
    let Some(editor) = editor else { return };
    qb.push(" AND (");
    if editor.groups.is_empty() {
        qb.push("1=0");
    }
    for (i, group) in editor.groups.iter().enumerate() {
        if i > 0 {
            qb.push(" OR ");
        }
        qb.push("strpos(',' || requested_groups || ',', ")
            .push_bind(format!(",{group},"))
            .push(") > 0");
    }
    qb.push(
        ") AND NOT (kind = 'group_access' AND user_id IS NOT NULL
                    AND user_id IN (SELECT id FROM users
                                     WHERE lower(role) = 'admin' OR username = ",
    )
    .push_bind(editor.username.to_string())
    .push("))");
}

/// One page of the queue, newest first. `editor` = `None` for an Admin.
pub async fn list_page(
    db: &ConfigDb,
    view: QueueView,
    editor: Option<EditorView<'_>>,
    limit: i64,
    offset: i64,
) -> Result<Vec<AccessRequestRow>> {
    let rows: Vec<StoredRow> = match db {
        ConfigDb::Sqlite(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> = sqlx::QueryBuilder::new(SELECT_COLUMNS);
            push_filter_sqlite(&mut qb, view, editor);
            qb.push(" ORDER BY created_at DESC, id LIMIT ")
                .push_bind(limit)
                .push(" OFFSET ")
                .push_bind(offset);
            qb.build_query_as()
                .fetch_all(pool)
                .await
                .context("list access requests (sqlite)")?
        }
        ConfigDb::Postgres(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Postgres> = sqlx::QueryBuilder::new(SELECT_COLUMNS);
            push_filter_pg(&mut qb, view, editor);
            qb.push(" ORDER BY created_at DESC, id LIMIT ")
                .push_bind(limit)
                .push(" OFFSET ")
                .push_bind(offset);
            qb.build_query_as()
                .fetch_all(pool)
                .await
                .context("list access requests (postgres)")?
        }
    };
    Ok(rows.into_iter().map(map_row).collect())
}

/// How many requests [`list_page`] would page through.
pub async fn count(db: &ConfigDb, view: QueueView, editor: Option<EditorView<'_>>) -> Result<i64> {
    const COUNT: &str = "SELECT COUNT(*) FROM access_requests";
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> = sqlx::QueryBuilder::new(COUNT);
            push_filter_sqlite(&mut qb, view, editor);
            qb.build_query_as()
                .fetch_one(pool)
                .await
                .context("count access requests (sqlite)")?
        }
        ConfigDb::Postgres(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Postgres> = sqlx::QueryBuilder::new(COUNT);
            push_filter_pg(&mut qb, view, editor);
            qb.build_query_as()
                .fetch_one(pool)
                .await
                .context("count access requests (postgres)")?
        }
    };
    Ok(n)
}

/// Reject a pending request. `false` when it was no longer pending.
///
/// `editor`: the username of a scoped Editor doing the rejecting. The scope
/// decision was read BEFORE this write; with it, the write itself refuses
/// (`Ok(false)`) a group request whose account is — by now — an Admin's or
/// the Editor's own.
pub async fn mark_rejected(
    db: &ConfigDb,
    id: &str,
    actor: &str,
    note: Option<&str>,
    editor: Option<&str>,
) -> Result<bool> {
    let now = Utc::now();
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin review tx (sqlite)")?;
            // The claim is a write, so from here on nothing else changes.
            if !claim_sqlite(&mut tx, id, RequestStatus::Rejected, actor, note, now).await? {
                return Ok(false);
            }
            if let Some(editor) = editor {
                let (protected,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM access_requests r JOIN users u ON u.id = r.user_id
                      WHERE r.id = ? AND r.kind = 'group_access'
                        AND (lower(u.role) = 'admin' OR u.username = ?)",
                )
                .bind(id)
                .bind(editor)
                .fetch_one(&mut *tx)
                .await
                .context("re-check request owner (sqlite)")?;
                if protected > 0 {
                    return Ok(false); // rolled back
                }
            }
            tx.commit().await.context("commit review tx (sqlite)")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin review tx (postgres)")?;
            if let Some(editor) = editor {
                // Account row first (the lock order), held to the commit.
                let owner: Option<(String, String)> = sqlx::query_as(
                    "SELECT lower(u.role), u.username FROM users u
                      WHERE u.id = (SELECT r.user_id FROM access_requests r
                                     WHERE r.id = $1 AND r.kind = 'group_access')
                        FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .context("re-check request owner (postgres)")?;
                if owner.is_some_and(|(role, name)| role == "admin" || name == editor) {
                    return Ok(false);
                }
            }
            if !claim_pg(&mut tx, id, RequestStatus::Rejected, actor, note, now).await? {
                return Ok(false);
            }
            tx.commit().await.context("commit review tx (postgres)")?;
        }
    }
    Ok(true)
}

/// Approve a new-account request: the request's decision, the account and
/// their audit rows are ONE transaction.
///
/// `Ok(false)`: the request was no longer pending (someone else decided it);
/// nothing was written. `Err`: the account could not be created (its
/// username was taken meanwhile, typically); nothing was written either, so
/// the request is still pending — there is no state in which a request is
/// approved and its account does not exist.
pub async fn approve_new_account(
    db: &ConfigDb,
    id: &str,
    actor: &str,
    note: Option<&str>,
    user: &super::users::PreparedUser,
) -> Result<bool> {
    let now = Utc::now();
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin approval tx (sqlite)")?;
            if !claim_sqlite(&mut tx, id, RequestStatus::Approved, actor, note, now).await? {
                return Ok(false);
            }
            super::users::insert_prepared_sqlite(&mut tx, user).await?;
            tx.commit().await.context("commit approval tx (sqlite)")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin approval tx (postgres)")?;
            if !claim_pg(&mut tx, id, RequestStatus::Approved, actor, note, now).await? {
                return Ok(false);
            }
            super::users::insert_prepared_pg(&mut tx, user).await?;
            tx.commit().await.context("commit approval tx (postgres)")?;
        }
    }
    Ok(true)
}

/// Approve a group request: the new membership (written only while the
/// account still equals `snapshot`) and the request's decision are ONE
/// transaction. `groups` is the account's complete new list.
///
/// `Ok(false)`: the request was no longer pending. `Err`: the account
/// changed since it was read ([`super::users::AccountChanged`]) or could not
/// be written. Either way nothing was written.
///
/// Lock order on Postgres: the ACCOUNT row first, then the request — the
/// same order as deleting the account, which closes its requests.
pub async fn approve_group_access(
    db: &ConfigDb,
    id: &str,
    actor: &str,
    note: Option<&str>,
    username: &str,
    groups: &[String],
    snapshot: &super::users::AccountSnapshot,
) -> Result<bool> {
    let now = Utc::now();
    let username = normalize_username(username);
    let groups = join_groups(groups);
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin approval tx (sqlite)")?;
            super::users::apply_groups_sqlite(&mut tx, &username, &groups, Some(actor), Some(snapshot))
                .await?;
            if !claim_sqlite(&mut tx, id, RequestStatus::Approved, actor, note, now).await? {
                return Ok(false);
            }
            tx.commit().await.context("commit approval tx (sqlite)")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin approval tx (postgres)")?;
            super::users::apply_groups_pg(&mut tx, &username, &groups, Some(actor), Some(snapshot))
                .await?;
            if !claim_pg(&mut tx, id, RequestStatus::Approved, actor, note, now).await? {
                return Ok(false);
            }
            tx.commit().await.context("commit approval tx (postgres)")?;
        }
    }
    Ok(true)
}

/// Record a decision on a still-pending request and its audit row, inside
/// the caller's transaction (SQLite). `false`: it was not pending — the
/// caller drops the transaction and nothing is written.
async fn claim_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
    status: RequestStatus,
    actor: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE access_requests
            SET status = ?, reviewed_by = ?, reviewed_at = ?, review_note = ?
          WHERE id = ? AND status = 'pending'",
    )
    .bind(status.as_str())
    .bind(actor)
    .bind(now)
    .bind(clean_opt_ref(note))
    .bind(id)
    .execute(&mut **tx)
    .await
    .context("update access request (sqlite)")?;
    if res.rows_affected() != 1 {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
         VALUES (?, ?, ?, NULL, ?)",
    )
    .bind(actor)
    .bind(audit_action(status))
    .bind(format!("access_request:{id}"))
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("audit access request review (sqlite)")?;
    Ok(true)
}

/// Postgres twin of [`claim_sqlite`].
async fn claim_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    status: RequestStatus,
    actor: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE access_requests
            SET status = $1, reviewed_by = $2, reviewed_at = $3, review_note = $4
          WHERE id = $5 AND status = 'pending'",
    )
    .bind(status.as_str())
    .bind(actor)
    .bind(now)
    .bind(clean_opt_ref(note))
    .bind(id)
    .execute(&mut **tx)
    .await
    .context("update access request (postgres)")?;
    if res.rows_affected() != 1 {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
         VALUES ($1, $2, $3, NULL, $4)",
    )
    .bind(actor)
    .bind(audit_action(status))
    .bind(format!("access_request:{id}"))
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("audit access request review (postgres)")?;
    Ok(true)
}

fn audit_action(status: RequestStatus) -> &'static str {
    match status {
        RequestStatus::Approved => "access_request.approve",
        _ => "access_request.reject",
    }
}

/// Note left on a request closed because its account was deleted.
pub const NOTE_ACCOUNT_DELETED: &str = "account deleted";

/// An account is being deleted: its group requests still waiting are closed
/// (rejected, with [`NOTE_ACCOUNT_DELETED`]) in the SAME transaction —
/// otherwise they would sit in the queue for an account that no longer
/// exists. Call BEFORE the row is deleted (the requests are found through
/// it). One audit row, only when something was closed.
pub(crate) async fn close_for_deleted_account_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    username: &str,
    actor: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let n = sqlx::query(
        "UPDATE access_requests
            SET status = 'rejected', reviewed_by = ?, reviewed_at = ?, review_note = ?
          WHERE status = 'pending'
            AND user_id IN (SELECT id FROM users WHERE username = ?)",
    )
    .bind(actor)
    .bind(now)
    .bind(NOTE_ACCOUNT_DELETED)
    .bind(username)
    .execute(&mut **tx)
    .await
    .context("close requests of deleted account (sqlite)")?
    .rows_affected();
    if n > 0 {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES (?, 'access_request.reject', ?, ?, ?)",
        )
        .bind(actor)
        .bind(format!("user:{username}"))
        .bind(serde_json::json!({ "cause": "account_deleted", "requests": n }).to_string())
        .bind(now)
        .execute(&mut **tx)
        .await
        .context("audit requests closed by account deletion (sqlite)")?;
    }
    Ok(())
}

/// Postgres twin of [`close_for_deleted_account_sqlite`]. Locks the ACCOUNT
/// row first (see the lock order on [`approve_group_access`]).
pub(crate) async fn close_for_deleted_account_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    username: &str,
    actor: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("SELECT id FROM users WHERE username = $1 FOR UPDATE")
        .bind(username)
        .fetch_optional(&mut **tx)
        .await
        .context("lock account before closing its requests")?;
    let n = sqlx::query(
        "UPDATE access_requests
            SET status = 'rejected', reviewed_by = $1, reviewed_at = $2, review_note = $3
          WHERE status = 'pending'
            AND user_id IN (SELECT id FROM users WHERE username = $4)",
    )
    .bind(actor)
    .bind(now)
    .bind(NOTE_ACCOUNT_DELETED)
    .bind(username)
    .execute(&mut **tx)
    .await
    .context("close requests of deleted account (postgres)")?
    .rows_affected();
    if n > 0 {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES ($1, 'access_request.reject', $2, $3, $4)",
        )
        .bind(actor)
        .bind(format!("user:{username}"))
        .bind(serde_json::json!({ "cause": "account_deleted", "requests": n }).to_string())
        .bind(now)
        .execute(&mut **tx)
        .await
        .context("audit requests closed by account deletion (postgres)")?;
    }
    Ok(())
}

/// Delete requests decided before `cutoff`. Pending ones are never touched,
/// however old; the decision itself stays in the audit log.
pub async fn purge_reviewed_before(db: &ConfigDb, cutoff: DateTime<Utc>) -> Result<u64> {
    let n = match db {
        ConfigDb::Sqlite(pool) => sqlx::query(
            "DELETE FROM access_requests WHERE status <> 'pending' AND reviewed_at < ?",
        )
        .bind(cutoff)
        .execute(pool)
        .await
        .context("purge reviewed requests (sqlite)")?
        .rows_affected(),
        ConfigDb::Postgres(pool) => sqlx::query(
            "DELETE FROM access_requests WHERE status <> 'pending' AND reviewed_at < $1",
        )
        .bind(cutoff)
        .execute(pool)
        .await
        .context("purge reviewed requests (postgres)")?
        .rows_affected(),
    };
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role;
    use crate::db::users;

    async fn mem_db() -> ConfigDb {
        ConfigDb::Sqlite(crate::db::open_memory().await.expect("open in-memory"))
    }

    fn sqlite(db: &ConfigDb) -> &sqlx::SqlitePool {
        match db {
            ConfigDb::Sqlite(pool) => pool,
            ConfigDb::Postgres(_) => unreachable!("in-memory database is SQLite"),
        }
    }

    fn new_account<'a>(username: &'a str, email: &'a str, groups: &'a [String]) -> NewAccessRequest<'a> {
        NewAccessRequest {
            kind: RequestKind::NewAccount,
            username,
            full_name: Some("Some Person"),
            email: Some(email),
            setor: None,
            celular: None,
            requested_groups: groups,
            requested_spec_id: None,
            justification: "please",
            user_id: None,
        }
    }

    fn group_request<'a>(user: &'a users::UserRow, groups: &'a [String]) -> NewAccessRequest<'a> {
        NewAccessRequest {
            kind: RequestKind::GroupAccess,
            username: &user.username,
            full_name: None,
            email: None,
            setor: None,
            celular: None,
            requested_groups: groups,
            requested_spec_id: None,
            justification: "please",
            user_id: Some(&user.id),
        }
    }

    async fn stored(db: &ConfigDb, req: NewAccessRequest<'_>) -> String {
        match submit(db, req, None).await.unwrap() {
            Submitted::Stored(id) => id,
            other => panic!("expected a stored request, got {other:?}"),
        }
    }

    async fn account(db: &ConfigDb, name: &str, role: Role, groups: &[&str]) -> users::UserRow {
        let groups: Vec<String> = groups.iter().map(|g| g.to_string()).collect();
        users::create(db, name, "InitPass1!", role, false, &groups, None).await.unwrap();
        users::fetch(db, name).await.unwrap().unwrap()
    }

    async fn status_of(db: &ConfigDb, id: &str) -> RequestStatus {
        fetch(db, id).await.unwrap().unwrap().status
    }

    fn g(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// One open request per username and per e-mail (new account), one per
    /// account (group request); a decided request frees the slot.
    #[tokio::test]
    async fn one_open_request_per_person() {
        let db = mem_db().await;
        let none = g(&[]);
        let id = stored(&db, new_account("carol", "Carol@Example.org", &none)).await;
        // Same username, other address; other username, same address.
        for (user, email) in [("carol", "other@example.org"), ("carla", " carol@example.org ")] {
            assert_eq!(
                submit(&db, new_account(user, email, &none), None).await.unwrap(),
                Submitted::Duplicate
            );
        }
        assert!(has_pending_for_username(&db, "carol").await.unwrap());
        assert!(mark_rejected(&db, &id, "root", None, None).await.unwrap());
        // Decided: the same person may ask again.
        stored(&db, new_account("carol", "carol@example.org", &none)).await;

        let bob = account(&db, "bob", Role::Viewer, &[]).await;
        let team = g(&["team-a"]);
        stored(&db, group_request(&bob, &team)).await;
        assert_eq!(
            submit(&db, group_request(&bob, &team), None).await.unwrap(),
            Submitted::Duplicate
        );
        // Only requests for a new account count against the form's ceiling.
        assert_eq!(count_pending_total(&db).await.unwrap(), 1);
        assert_eq!(
            submit(&db, new_account("dora", "dora@example.org", &none), Some(1)).await.unwrap(),
            Submitted::QueueFull
        );
        assert!(matches!(
            submit(&db, new_account("dora", "dora@example.org", &none), Some(2)).await.unwrap(),
            Submitted::Stored(_)
        ));
    }

    /// The queue ceiling is part of the insert: at the ceiling nothing more
    /// is stored — and a burst arriving together cannot overshoot it.
    #[tokio::test]
    async fn the_queue_ceiling_holds_under_a_burst() {
        let db = mem_db().await;
        let none = g(&[]);
        let mut burst = Vec::new();
        for i in 0..12 {
            let db = db.clone();
            let none = none.clone();
            burst.push(tokio::spawn(async move {
                let (user, email) = (format!("user{i}"), format!("user{i}@example.org"));
                submit(&db, new_account(&user, &email, &none), Some(5)).await.unwrap()
            }));
        }
        let mut kept = 0;
        for task in burst {
            match task.await.unwrap() {
                Submitted::Stored(_) => kept += 1,
                Submitted::QueueFull => {}
                Submitted::Duplicate => panic!("no two of these are the same person"),
            }
        }
        assert_eq!(kept, 5);
        assert_eq!(count_pending_total(&db).await.unwrap(), 5);
    }

    /// Approving a new-account request and creating its account are one
    /// transaction: when the account cannot be created, the request is still
    /// pending and no approval was recorded.
    #[tokio::test]
    async fn a_failed_account_creation_leaves_the_request_pending() {
        let db = mem_db().await;
        let groups = g(&["team-a"]);
        let id = stored(&db, new_account("dave", "dave@example.org", &groups)).await;
        // The username is taken between the request and its approval.
        account(&db, "dave", Role::Viewer, &[]).await;

        let prepared = users::prepare_new_user(
            "dave", "FirstPass1!", Role::Viewer, true, &groups,
            users::ProfileInput::default(), None, Some("root"),
        )
        .await
        .unwrap();
        assert!(approve_new_account(&db, &id, "root", None, &prepared).await.is_err());
        assert_eq!(status_of(&db, &id).await, RequestStatus::Pending);
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'access_request.approve'",
        )
        .fetch_one(sqlite(&db))
        .await
        .unwrap();
        assert_eq!(n, 0, "no approval was recorded");

        // A free username: account, full name and approval together.
        let id = stored(&db, new_account("erin", "erin@example.org", &groups)).await;
        let prepared = users::prepare_new_user(
            "erin", "FirstPass1!", Role::Viewer, true, &groups,
            users::ProfileInput { email: Some("erin@example.org"), ..Default::default() },
            Some("  Erin   Example "), Some("root"),
        )
        .await
        .unwrap();
        assert!(approve_new_account(&db, &id, "root", Some("welcome"), &prepared).await.unwrap());
        assert_eq!(status_of(&db, &id).await, RequestStatus::Approved);
        let erin = users::fetch(&db, "erin").await.unwrap().unwrap();
        assert_eq!(erin.groups, groups);
        assert_eq!(users::full_name(&db, "erin").await.unwrap().as_deref(), Some("Erin Example"));
        // Decided once: a second approval writes nothing.
        assert!(!approve_new_account(&db, &id, "root", None, &prepared).await.unwrap());
    }

    /// A group approval writes the membership and the decision together —
    /// and neither when the account changed since it was read.
    #[tokio::test]
    async fn a_group_approval_is_all_or_nothing() {
        let db = mem_db().await;
        let frank = account(&db, "frank", Role::Viewer, &["team-a"]).await;
        let asked = g(&["team-b"]);
        let id = stored(&db, group_request(&frank, &asked)).await;
        let (_, snapshot) = users::fetch_with_snapshot(&db, "frank").await.unwrap().unwrap();

        // The account's groups change after the snapshot was taken.
        users::set_groups(&db, "frank", &g(&["team-c"]), None).await.unwrap();
        let merged = g(&["team-a", "team-b"]);
        let err = approve_group_access(&db, &id, "root", None, "frank", &merged, &snapshot)
            .await
            .unwrap_err();
        assert!(users::is_account_changed(&err));
        assert_eq!(status_of(&db, &id).await, RequestStatus::Pending);
        assert_eq!(users::fetch(&db, "frank").await.unwrap().unwrap().groups, g(&["team-c"]));

        // With a fresh snapshot it goes through, once.
        let (_, snapshot) = users::fetch_with_snapshot(&db, "frank").await.unwrap().unwrap();
        let merged = g(&["team-c", "team-b"]);
        assert!(approve_group_access(&db, &id, "root", None, "frank", &merged, &snapshot).await.unwrap());
        assert_eq!(status_of(&db, &id).await, RequestStatus::Approved);
        assert_eq!(users::fetch(&db, "frank").await.unwrap().unwrap().groups, merged);

        // A request already decided: the membership write is rolled back.
        let (_, snapshot) = users::fetch_with_snapshot(&db, "frank").await.unwrap().unwrap();
        let more = g(&["team-c", "team-b", "team-z"]);
        assert!(!approve_group_access(&db, &id, "root", None, "frank", &more, &snapshot).await.unwrap());
        assert_eq!(users::fetch(&db, "frank").await.unwrap().unwrap().groups, merged);
    }

    /// Deleting an account closes its waiting group requests in the same
    /// transaction; other people's requests are untouched.
    #[tokio::test]
    async fn deleting_an_account_closes_its_requests() {
        let db = mem_db().await;
        account(&db, "root", Role::Admin, &[]).await;
        let gina = account(&db, "gina", Role::Viewer, &[]).await;
        let hugo = account(&db, "hugo", Role::Viewer, &[]).await;
        let team = g(&["team-a"]);
        let ginas = stored(&db, group_request(&gina, &team)).await;
        let hugos = stored(&db, group_request(&hugo, &team)).await;

        users::delete(&db, "gina", Some("root")).await.unwrap();
        let closed = fetch(&db, &ginas).await.unwrap().unwrap();
        assert_eq!(closed.status, RequestStatus::Rejected);
        assert_eq!(closed.review_note.as_deref(), Some(NOTE_ACCOUNT_DELETED));
        assert_eq!(closed.reviewed_by.as_deref(), Some("root"));
        assert_eq!(status_of(&db, &hugos).await, RequestStatus::Pending);
        let (diff,): (String,) = sqlx::query_as(
            "SELECT diff_json FROM audit_log
              WHERE action = 'access_request.reject' AND target = 'user:gina'",
        )
        .fetch_one(sqlite(&db))
        .await
        .unwrap();
        assert!(diff.contains("account_deleted"), "{diff}");
    }

    /// The Editor's view of the queue, in SQL: only requests asking for one
    /// of their groups, never an Admin's nor their own; counted and paged by
    /// the database.
    #[tokio::test]
    async fn the_editors_view_is_filtered_counted_and_paged() {
        let db = mem_db().await;
        let boss = account(&db, "boss", Role::Admin, &[]).await;
        let ed = account(&db, "ed", Role::Editor, &["team-a"]).await;
        let ivy = account(&db, "ivy", Role::Viewer, &[]).await;
        let (a, b, ab) = (g(&["team-a"]), g(&["team-b"]), g(&["team-b", "team-a"]));
        // A group whose name CONTAINS the Editor's is not the Editor's.
        let lookalike = g(&["team-a2", "xteam-a"]);

        let mine = [
            stored(&db, new_account("n1", "n1@example.org", &a)).await,
            stored(&db, new_account("n2", "n2@example.org", &ab)).await,
            stored(&db, group_request(&ivy, &a)).await,
        ];
        stored(&db, new_account("n3", "n3@example.org", &b)).await;
        stored(&db, new_account("n4", "n4@example.org", &lookalike)).await;
        stored(&db, new_account("n5", "n5@example.org", &g(&[]))).await;
        stored(&db, group_request(&boss, &a)).await;
        stored(&db, group_request(&ed, &a)).await;

        let editor = Some(EditorView { groups: &ed.groups, username: "ed" });
        assert_eq!(count(&db, QueueView::Pending, None).await.unwrap(), 8);
        assert_eq!(count(&db, QueueView::Pending, editor).await.unwrap(), 3);
        let mut seen: Vec<String> = list_page(&db, QueueView::Pending, editor, 50, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        seen.sort();
        let mut expected = mine.to_vec();
        expected.sort();
        assert_eq!(seen, expected);

        // Paged: two, then one, then nothing — no row twice.
        let first = list_page(&db, QueueView::Pending, editor, 2, 0).await.unwrap();
        let second = list_page(&db, QueueView::Pending, editor, 2, 2).await.unwrap();
        assert_eq!((first.len(), second.len()), (2, 1));
        assert!(first.iter().all(|r| r.id != second[0].id));
        assert!(list_page(&db, QueueView::Pending, editor, 2, 4).await.unwrap().is_empty());

        // An Editor without groups sees nothing.
        let nobody = Some(EditorView { groups: &[], username: "zed" });
        assert_eq!(count(&db, QueueView::Pending, nobody).await.unwrap(), 0);

        // The requester is promoted: the request leaves the Editor's view.
        users::set_role(&db, "ivy", Role::Admin, None).await.unwrap();
        assert_eq!(count(&db, QueueView::Pending, editor).await.unwrap(), 2);
        // …and the Editor's rejection — whose scope was decided before the
        // promotion — is refused by the write itself. Their own request too.
        assert!(!mark_rejected(&db, &mine[2], "ed", None, Some("ed")).await.unwrap());
        assert_eq!(status_of(&db, &mine[2]).await, RequestStatus::Pending);
        let own = list_page(&db, QueueView::Pending, None, 50, 0)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.username == "ed")
            .unwrap();
        assert!(!mark_rejected(&db, &own.id, "ed", None, Some("ed")).await.unwrap());
        assert_eq!(status_of(&db, &own.id).await, RequestStatus::Pending);

        // Reviewed requests are a view of their own.
        assert!(mark_rejected(&db, &mine[0], "ed", None, Some("ed")).await.unwrap());
        assert_eq!(count(&db, QueueView::Pending, editor).await.unwrap(), 1);
        assert_eq!(count(&db, QueueView::Reviewed, editor).await.unwrap(), 1);
        assert_eq!(count(&db, QueueView::Reviewed, None).await.unwrap(), 1);
    }

    /// Old decided requests are purged; waiting ones never are.
    #[tokio::test]
    async fn only_old_decided_requests_are_purged() {
        let db = mem_db().await;
        let none = g(&[]);
        let old = stored(&db, new_account("old", "old@example.org", &none)).await;
        let recent = stored(&db, new_account("recent", "recent@example.org", &none)).await;
        let waiting = stored(&db, new_account("waiting", "waiting@example.org", &none)).await;
        for id in [&old, &recent] {
            assert!(mark_rejected(&db, id, "root", None, None).await.unwrap());
        }
        let long_ago = Utc::now() - chrono::Duration::days(400);
        sqlx::query("UPDATE access_requests SET reviewed_at = ?, created_at = ? WHERE id IN (?, ?)")
            .bind(long_ago)
            .bind(long_ago)
            .bind(&old)
            .bind(&waiting)
            .execute(sqlite(&db))
            .await
            .unwrap();

        let cutoff = Utc::now() - chrono::Duration::days(180);
        assert_eq!(purge_reviewed_before(&db, cutoff).await.unwrap(), 1);
        assert!(fetch(&db, &old).await.unwrap().is_none());
        assert!(fetch(&db, &recent).await.unwrap().is_some());
        assert_eq!(status_of(&db, &waiting).await, RequestStatus::Pending);
    }

    // The Postgres arm of everything above that differs by dialect: the
    // guarded insert under its advisory lock, the Editor's filter, the two
    // approval transactions and the closing of a deleted account's requests.
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn access_requests_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        for table in ["access_requests", "users"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&pg)
                .await
                .unwrap();
        }
        let db = ConfigDb::Postgres(pg.clone());
        let (none, a) = (g(&[]), g(&["team-a"]));

        // A burst against a ceiling of 5: exactly 5 are stored.
        let mut burst = Vec::new();
        for i in 0..12 {
            let (db, none) = (db.clone(), none.clone());
            burst.push(tokio::spawn(async move {
                let (user, email) = (format!("pg{i}"), format!("pg{i}@example.org"));
                submit(&db, new_account(&user, &email, &none), Some(5)).await.unwrap()
            }));
        }
        let mut kept = 0;
        for task in burst {
            kept += matches!(task.await.unwrap(), Submitted::Stored(_)) as i64;
        }
        assert_eq!(kept, 5);
        assert_eq!(count_pending_total(&db).await.unwrap(), 5);
        // The same person twice, at once: one request.
        let (x, y) = tokio::join!(
            submit(&db, new_account("twin", "twin@example.org", &none), None),
            submit(&db, new_account("twin", "twin@example.org", &none), None),
        );
        let both = [x.unwrap(), y.unwrap()];
        assert_eq!(both.iter().filter(|s| matches!(s, Submitted::Stored(_))).count(), 1);
        sqlx::query("DELETE FROM access_requests").execute(&pg).await.unwrap();

        let boss = account(&db, "pgboss", Role::Admin, &[]).await;
        let ed = account(&db, "pged", Role::Editor, &["team-a"]).await;
        let ivy = account(&db, "pgivy", Role::Viewer, &[]).await;
        let new_id = stored(&db, new_account("pgnew", "pgnew@example.org", &a)).await;
        let ivys = stored(&db, group_request(&ivy, &a)).await;
        stored(&db, new_account("pgother", "pgother@example.org", &g(&["team-a2"]))).await;
        stored(&db, group_request(&boss, &a)).await;
        stored(&db, group_request(&ed, &a)).await;
        let editor = Some(EditorView { groups: &ed.groups, username: "pged" });
        assert_eq!(count(&db, QueueView::Pending, None).await.unwrap(), 5);
        assert_eq!(count(&db, QueueView::Pending, editor).await.unwrap(), 2);
        assert_eq!(list_page(&db, QueueView::Pending, editor, 1, 1).await.unwrap().len(), 1);

        // New account: taken username → still pending; free → approved.
        account(&db, "pgnew", Role::Viewer, &[]).await;
        let prepared = users::prepare_new_user(
            "pgnew", "FirstPass1!", Role::Viewer, true, &a,
            users::ProfileInput::default(), Some("Pg New"), Some("pgboss"),
        )
        .await
        .unwrap();
        assert!(approve_new_account(&db, &new_id, "pgboss", None, &prepared).await.is_err());
        assert_eq!(status_of(&db, &new_id).await, RequestStatus::Pending);
        users::delete(&db, "pgnew", None).await.unwrap();
        assert!(approve_new_account(&db, &new_id, "pgboss", None, &prepared).await.unwrap());
        assert_eq!(users::full_name(&db, "pgnew").await.unwrap().as_deref(), Some("Pg New"));

        // Group access: stale snapshot refused, fresh one applied.
        let (_, stale) = users::fetch_with_snapshot(&db, "pgivy").await.unwrap().unwrap();
        users::set_groups(&db, "pgivy", &g(&["team-c"]), None).await.unwrap();
        let merged = g(&["team-c", "team-a"]);
        assert!(approve_group_access(&db, &ivys, "pgboss", None, "pgivy", &merged, &stale).await.is_err());
        assert_eq!(status_of(&db, &ivys).await, RequestStatus::Pending);
        let (_, fresh) = users::fetch_with_snapshot(&db, "pgivy").await.unwrap().unwrap();
        assert!(approve_group_access(&db, &ivys, "pgboss", None, "pgivy", &merged, &fresh).await.unwrap());
        assert_eq!(users::fetch(&db, "pgivy").await.unwrap().unwrap().groups, merged);

        // An Editor's rejection of an Admin's request is refused by the write.
        let bosses = list_page(&db, QueueView::Pending, None, 50, 0)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.username == "pgboss")
            .unwrap();
        assert!(!mark_rejected(&db, &bosses.id, "pged", None, Some("pged")).await.unwrap());
        assert_eq!(status_of(&db, &bosses.id).await, RequestStatus::Pending);
        assert!(mark_rejected(&db, &bosses.id, "pgboss", None, None).await.unwrap());

        // Deleting an account closes its waiting request.
        let again = stored(&db, group_request(&ivy, &g(&["team-z"]))).await;
        users::delete(&db, "pgivy", Some("pgboss")).await.unwrap();
        let closed = fetch(&db, &again).await.unwrap().unwrap();
        assert_eq!(closed.status, RequestStatus::Rejected);
        assert_eq!(closed.review_note.as_deref(), Some(NOTE_ACCOUNT_DELETED));

        assert_eq!(purge_reviewed_before(&db, Utc::now() + chrono::Duration::days(1)).await.unwrap(), 4);
        for table in ["access_requests", "users"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&pg)
                .await
                .unwrap();
        }
    }
}
