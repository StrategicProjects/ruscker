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

pub async fn create(db: &ConfigDb, req: NewAccessRequest<'_>) -> Result<String> {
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

    match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query(
                "INSERT INTO access_requests
                   (id, kind, status, username, full_name, email, setor, celular,
                    requested_groups, requested_spec_id, justification, user_id, created_at)
                 VALUES (?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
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
            .bind(now)
            .execute(pool)
            .await
            .context("insert access request (sqlite)")?;
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query(
                "INSERT INTO access_requests
                   (id, kind, status, username, full_name, email, setor, celular,
                    requested_groups, requested_spec_id, justification, user_id, created_at)
                 VALUES ($1, $2, 'pending', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            )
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
            .bind(now)
            .execute(pool)
            .await
            .context("insert access request (postgres)")?;
        }
    }
    Ok(id)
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

/// Whether an unreviewed request already names this e-mail address — the
/// public form sends one receipt per address, not one per submission.
pub async fn has_pending_for_email(db: &ConfigDb, email: &str) -> Result<bool> {
    let email = email.trim().to_ascii_lowercase();
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM access_requests WHERE email = ? AND status = 'pending'",
        )
        .bind(&email)
        .fetch_one(pool)
        .await
        .context("count pending requests by e-mail (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM access_requests WHERE email = $1 AND status = 'pending'",
        )
        .bind(&email)
        .fetch_one(pool)
        .await
        .context("count pending requests by e-mail (postgres)")?,
    };
    Ok(n > 0)
}

/// How many requests wait for review, in total (one cheap count).
pub async fn count_pending_total(db: &ConfigDb) -> Result<i64> {
    const SQL: &str = "SELECT COUNT(*) FROM access_requests WHERE status = 'pending'";
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(SQL).fetch_one(pool).await,
    }
    .context("count pending requests")?;
    Ok(n)
}

/// Whether this ACCOUNT (by id, not by name) already has a request waiting.
pub async fn has_pending_for_account(db: &ConfigDb, user_id: &str) -> Result<bool> {
    let (n,): (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM access_requests WHERE user_id = ? AND status = 'pending'",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .context("count pending requests by account (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM access_requests WHERE user_id = $1 AND status = 'pending'",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .context("count pending requests by account (postgres)")?,
    };
    Ok(n > 0)
}

/// Undo an approval that `actor` claimed but could not carry out (the
/// account could not be created or changed): the request goes back to the
/// queue. Only the reviewer's own, still-approved claim is undone.
pub async fn reopen(db: &ConfigDb, id: &str, actor: &str) -> Result<bool> {
    let n = match db {
        ConfigDb::Sqlite(pool) => sqlx::query(
            "UPDATE access_requests
                SET status = 'pending', reviewed_by = NULL, reviewed_at = NULL, review_note = NULL
              WHERE id = ? AND status = 'approved' AND reviewed_by = ?",
        )
        .bind(id)
        .bind(actor)
        .execute(pool)
        .await
        .context("reopen access request (sqlite)")?
        .rows_affected(),
        ConfigDb::Postgres(pool) => sqlx::query(
            "UPDATE access_requests
                SET status = 'pending', reviewed_by = NULL, reviewed_at = NULL, review_note = NULL
              WHERE id = $1 AND status = 'approved' AND reviewed_by = $2",
        )
        .bind(id)
        .bind(actor)
        .execute(pool)
        .await
        .context("reopen access request (postgres)")?
        .rows_affected(),
    };
    if n == 1 {
        // The approval's audit row stays; this one says it was undone.
        crate::db::audit::record(
            db,
            actor,
            "access_request.reopen",
            &format!("access_request:{id}"),
            None,
        )
        .await?;
    }
    Ok(n == 1)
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

/// List requests filtered by optional status and optional `EditorScope` groups.
/// An Editor sees only requests whose `requested_groups` overlap their own groups.
pub async fn list(
    db: &ConfigDb,
    status: Option<RequestStatus>,
    visible_groups: Option<&[String]>,
) -> Result<Vec<AccessRequestRow>> {
    const SELECT: &str = "SELECT id, kind, status, username, full_name, email, setor, celular,
                                 requested_groups, requested_spec_id, justification, user_id,
                                 reviewed_by, reviewed_at, review_note, created_at
                            FROM access_requests
                           WHERE 1=1";
    let rows: Vec<StoredRow> = match db {
        ConfigDb::Sqlite(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> = sqlx::QueryBuilder::new(SELECT);
            if let Some(st) = status {
                qb.push(" AND status = ").push_bind(st.as_str());
            }
            qb.push(" ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END, created_at DESC");
            qb.build_query_as()
                .fetch_all(pool)
                .await
                .context("list access requests (sqlite)")?
        }
        ConfigDb::Postgres(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Postgres> = sqlx::QueryBuilder::new(SELECT);
            if let Some(st) = status {
                qb.push(" AND status = ").push_bind(st.as_str());
            }
            qb.push(" ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END, created_at DESC");
            qb.build_query_as()
                .fetch_all(pool)
                .await
                .context("list access requests (postgres)")?
        }
    };

    let all: Vec<AccessRequestRow> = rows.into_iter().map(map_row).collect();
    let Some(scope) = visible_groups else {
        return Ok(all);
    };
    Ok(all
        .into_iter()
        .filter(|r| r.requested_groups.iter().any(|g| scope.iter().any(|s| s == g)))
        .collect())
}

pub async fn count_pending(db: &ConfigDb, visible_groups: Option<&[String]>) -> Result<i64> {
    let items = list(db, Some(RequestStatus::Pending), visible_groups).await?;
    Ok(items.len() as i64)
}

pub async fn mark_approved(
    db: &ConfigDb,
    id: &str,
    actor: &str,
    note: Option<&str>,
) -> Result<bool> {
    mark_reviewed(db, id, RequestStatus::Approved, actor, note, "access_request.approve").await
}

pub async fn mark_rejected(
    db: &ConfigDb,
    id: &str,
    actor: &str,
    note: Option<&str>,
) -> Result<bool> {
    mark_reviewed(db, id, RequestStatus::Rejected, actor, note, "access_request.reject").await
}

async fn mark_reviewed(
    db: &ConfigDb,
    id: &str,
    status: RequestStatus,
    actor: &str,
    note: Option<&str>,
    audit_action: &str,
) -> Result<bool> {
    let now = Utc::now();
    let note = clean_opt_ref(note);
    let target = format!("access_request:{id}");
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin review tx (sqlite)")?;
            let res = sqlx::query(
                "UPDATE access_requests
                    SET status = ?, reviewed_by = ?, reviewed_at = ?, review_note = ?
                  WHERE id = ? AND status = 'pending'",
            )
            .bind(status.as_str())
            .bind(actor)
            .bind(now)
            .bind(note)
            .bind(id)
            .execute(&mut *tx)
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
            .bind(audit_action)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit access request review (sqlite)")?;
            tx.commit().await.context("commit review tx (sqlite)")?;
            Ok(true)
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin review tx (postgres)")?;
            let res = sqlx::query(
                "UPDATE access_requests
                    SET status = $1, reviewed_by = $2, reviewed_at = $3, review_note = $4
                  WHERE id = $5 AND status = 'pending'",
            )
            .bind(status.as_str())
            .bind(actor)
            .bind(now)
            .bind(note)
            .bind(id)
            .execute(&mut *tx)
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
            .bind(audit_action)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit access request review (postgres)")?;
            tx.commit().await.context("commit review tx (postgres)")?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mem_db() -> ConfigDb {
        ConfigDb::Sqlite(crate::db::open_memory().await.expect("open in-memory"))
    }

    #[tokio::test]
    async fn create_scope_filter_and_review_roundtrip() {
        let db = mem_db().await;
        let id1 = create(
            &db,
            NewAccessRequest {
                kind: RequestKind::NewAccount,
                username: "carol",
                full_name: Some("Carol Silva"),
                email: Some("carol@example.org"),
                setor: Some("Analytics"),
                celular: None,
                requested_groups: &["analytics".to_string()],
                requested_spec_id: None,
                justification: "Need access to dashboards",
                user_id: None,
            },
        )
        .await
        .unwrap();

        let id2 = create(
            &db,
            NewAccessRequest {
                kind: RequestKind::NewAccount,
                username: "dave",
                full_name: None,
                email: Some("dave@example.org"),
                setor: None,
                celular: None,
                requested_groups: &["finance".to_string()],
                requested_spec_id: None,
                justification: "Monthly reports",
                user_id: None,
            },
        )
        .await
        .unwrap();

        assert!(has_pending_for_username(&db, "carol").await.unwrap());
        assert_eq!(list(&db, Some(RequestStatus::Pending), None).await.unwrap().len(), 2);

        // Editor scoped to "analytics" sees only Carol.
        let scoped = list(&db, Some(RequestStatus::Pending), Some(&["analytics".to_string()]))
            .await
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].id, id1);

        assert!(mark_approved(&db, &id1, "admin", Some("Welcome")).await.unwrap());
        // Double-approve is blocked.
        assert!(!mark_approved(&db, &id1, "admin", None).await.unwrap());
        assert!(mark_rejected(&db, &id2, "admin", Some("Missing approval")).await.unwrap());
        assert!(!has_pending_for_username(&db, "carol").await.unwrap());
    }

    /// A claimed approval that could not be carried out goes back to the
    /// queue — but only the reviewer's own claim, and only once.
    #[tokio::test]
    async fn reopen_undoes_only_the_reviewers_own_approval() {
        let db = mem_db().await;
        let id = create(
            &db,
            NewAccessRequest {
                kind: RequestKind::NewAccount,
                username: "heidi",
                full_name: None,
                email: Some("Heidi@Example.org"),
                setor: None,
                celular: None,
                requested_groups: &[],
                requested_spec_id: None,
                justification: "x",
                user_id: None,
            },
        )
        .await
        .unwrap();
        assert!(has_pending_for_email(&db, " heidi@example.org ").await.unwrap());
        assert!(mark_approved(&db, &id, "ana", None).await.unwrap());
        assert!(!has_pending_for_email(&db, "heidi@example.org").await.unwrap());
        assert!(!reopen(&db, &id, "bia").await.unwrap());
        assert!(reopen(&db, &id, "ana").await.unwrap());
        assert!(!reopen(&db, &id, "ana").await.unwrap());
        assert!(has_pending_for_username(&db, "heidi").await.unwrap());
    }
}
