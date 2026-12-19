//! One-time tokens for self-service password resets and new-account invites.
//!
//! Raw tokens are 32 random bytes encoded as URL-safe base64 and returned
//! once to the caller for e-mail delivery; only the SHA-256 hex digest is
//! persisted. Consumption runs inside a transaction so concurrent submits
//! cannot use the same token twice.

use anyhow::{Context, Result};
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use uuid::Uuid;

use super::ConfigDb;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenPurpose {
    Reset,
    Invite,
}

impl TokenPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenPurpose::Reset => "reset",
            TokenPurpose::Invite => "invite",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "reset" => Some(TokenPurpose::Reset),
            "invite" => Some(TokenPurpose::Invite),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TokenInfo {
    pub user_id: String,
    pub username: String,
    pub email: Option<String>,
    pub purpose: TokenPurpose,
}

#[derive(Debug, Clone)]
pub struct ConsumedReset {
    pub user_id: String,
    pub username: String,
    pub email: Option<String>,
    pub purpose: TokenPurpose,
}

pub fn hash_token(raw_token: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, raw_token.as_bytes());
    hex::encode(digest.as_ref())
}

fn generate_raw_token() -> Result<String> {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 32];
    rng.fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("CSPRNG failed generating reset token"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

/// Issue a new single-use token for `user_id`, returning the raw URL-safe token.
pub async fn issue(
    db: &ConfigDb,
    user_id: &str,
    purpose: TokenPurpose,
    ttl: Duration,
) -> Result<String> {
    let id = Uuid::new_v4().to_string();
    let raw = generate_raw_token()?;
    let token_hash = hash_token(&raw);
    let now = Utc::now();
    let expires_at = now + ttl;

    match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query(
                "INSERT INTO password_reset_tokens (id, user_id, token_hash, purpose, expires_at, used_at, created_at)
                 VALUES (?, ?, ?, ?, ?, NULL, ?)",
            )
            .bind(&id)
            .bind(user_id)
            .bind(&token_hash)
            .bind(purpose.as_str())
            .bind(expires_at)
            .bind(now)
            .execute(pool)
            .await
            .context("insert password reset token (sqlite)")?;
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query(
                "INSERT INTO password_reset_tokens (id, user_id, token_hash, purpose, expires_at, used_at, created_at)
                 VALUES ($1, $2, $3, $4, $5, NULL, $6)",
            )
            .bind(&id)
            .bind(user_id)
            .bind(&token_hash)
            .bind(purpose.as_str())
            .bind(expires_at)
            .bind(now)
            .execute(pool)
            .await
            .context("insert password reset token (postgres)")?;
        }
    }
    Ok(raw)
}

/// Whether `user_id` already received a reset token within `cooldown`.
pub async fn has_recent_token(
    db: &ConfigDb,
    user_id: &str,
    cooldown: Duration,
) -> Result<bool> {
    let cutoff = Utc::now() - cooldown;
    let count: (i64,) = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM password_reset_tokens
              WHERE user_id = ? AND purpose = 'reset' AND created_at > ?",
        )
        .bind(user_id)
        .bind(cutoff)
        .fetch_one(pool)
        .await
        .context("check recent reset token (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT COUNT(*) FROM password_reset_tokens
              WHERE user_id = $1 AND purpose = 'reset' AND created_at > $2",
        )
        .bind(user_id)
        .bind(cutoff)
        .fetch_one(pool)
        .await
        .context("check recent reset token (postgres)")?,
    };
    Ok(count.0 > 0)
}

/// Look up an unused, unexpired token for rendering the reset form.
pub async fn find_valid_by_token(db: &ConfigDb, raw_token: &str) -> Result<Option<TokenInfo>> {
    let token_hash = hash_token(raw_token);
    let now = Utc::now();
    type Row = (String, String, Option<String>, String);
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT u.id, u.username, u.email, t.purpose
               FROM password_reset_tokens t
               JOIN users u ON u.id = t.user_id
              WHERE t.token_hash = ? AND t.used_at IS NULL AND t.expires_at > ?",
        )
        .bind(&token_hash)
        .bind(now)
        .fetch_optional(pool)
        .await
        .context("find valid reset token (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT u.id, u.username, u.email, t.purpose
               FROM password_reset_tokens t
               JOIN users u ON u.id = t.user_id
              WHERE t.token_hash = $1 AND t.used_at IS NULL AND t.expires_at > $2",
        )
        .bind(&token_hash)
        .bind(now)
        .fetch_optional(pool)
        .await
        .context("find valid reset token (postgres)")?,
    };
    Ok(row.and_then(|(user_id, username, email, purpose_raw)| {
        Some(TokenInfo {
            user_id,
            username,
            email,
            purpose: TokenPurpose::parse(&purpose_raw)?,
        })
    }))
}

/// Atomically mark the token as used, update the user's password hash, clear
/// `must_change_password`, bump `auth_epoch` (revoking active sessions), and
/// append an `audit_log` row.
pub async fn consume_and_set_password(
    db: &ConfigDb,
    raw_token: &str,
    new_password_hash: &str,
) -> Result<Option<ConsumedReset>> {
    let token_hash = hash_token(raw_token);
    let now: DateTime<Utc> = Utc::now();

    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin reset tx (sqlite)")?;
            let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
                "SELECT u.id, u.username, u.email, t.purpose
                   FROM password_reset_tokens t
                   JOIN users u ON u.id = t.user_id
                  WHERE t.token_hash = ? AND t.used_at IS NULL AND t.expires_at > ?",
            )
            .bind(&token_hash)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await
            .context("select token in tx (sqlite)")?;

            let Some((user_id, username, email, purpose_raw)) = row else {
                return Ok(None);
            };
            let Some(purpose) = TokenPurpose::parse(&purpose_raw) else {
                return Ok(None);
            };

            let updated = sqlx::query(
                "UPDATE password_reset_tokens
                    SET used_at = ?
                  WHERE token_hash = ? AND used_at IS NULL",
            )
            .bind(now)
            .bind(&token_hash)
            .execute(&mut *tx)
            .await
            .context("mark token used (sqlite)")?;
            if updated.rows_affected() != 1 {
                return Ok(None);
            }

            sqlx::query(
                "UPDATE users
                    SET password_hash = ?, must_change_password = 0, auth_epoch = auth_epoch + 1, updated_at = ?
                  WHERE id = ?",
            )
            .bind(new_password_hash)
            .bind(now)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .context("update user password (sqlite)")?;

            let target = format!("user:{username}");
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'user.password_reset_self', ?, NULL, ?)",
            )
            .bind(&username)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit self password reset (sqlite)")?;

            tx.commit().await.context("commit reset tx (sqlite)")?;
            Ok(Some(ConsumedReset {
                user_id,
                username,
                email,
                purpose,
            }))
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin reset tx (postgres)")?;
            let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
                "SELECT u.id, u.username, u.email, t.purpose
                   FROM password_reset_tokens t
                   JOIN users u ON u.id = t.user_id
                  WHERE t.token_hash = $1 AND t.used_at IS NULL AND t.expires_at > $2
                  FOR UPDATE OF t",
            )
            .bind(&token_hash)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await
            .context("select token in tx (postgres)")?;

            let Some((user_id, username, email, purpose_raw)) = row else {
                return Ok(None);
            };
            let Some(purpose) = TokenPurpose::parse(&purpose_raw) else {
                return Ok(None);
            };

            let updated = sqlx::query(
                "UPDATE password_reset_tokens
                    SET used_at = $1
                  WHERE token_hash = $2 AND used_at IS NULL",
            )
            .bind(now)
            .bind(&token_hash)
            .execute(&mut *tx)
            .await
            .context("mark token used (postgres)")?;
            if updated.rows_affected() != 1 {
                return Ok(None);
            }

            sqlx::query(
                "UPDATE users
                    SET password_hash = $1, must_change_password = FALSE, auth_epoch = auth_epoch + 1, updated_at = $2
                  WHERE id = $3",
            )
            .bind(new_password_hash)
            .bind(now)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .context("update user password (postgres)")?;

            let target = format!("user:{username}");
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'user.password_reset_self', $2, NULL, $3)",
            )
            .bind(&username)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit self password reset (postgres)")?;

            tx.commit().await.context("commit reset tx (postgres)")?;
            Ok(Some(ConsumedReset {
                user_id,
                username,
                email,
                purpose,
            }))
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
    async fn issue_validate_and_single_use_consume() {
        let db = mem_db().await;
        crate::db::users::create_with_profile(
            &db,
            "alice",
            "InitPass1!",
            crate::auth::Role::Viewer,
            false,
            &["team-a".to_string()],
            crate::db::users::ProfileInput {
                email: Some("alice@example.org"),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let user = crate::db::users::fetch(&db, "alice").await.unwrap().unwrap();

        let raw = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20))
            .await
            .unwrap();
        assert!(find_valid_by_token(&db, &raw).await.unwrap().is_some());
        assert!(has_recent_token(&db, &user.id, Duration::minutes(5))
            .await
            .unwrap());

        let new_hash = crate::db::users::hash_password("NewPass2!").unwrap();
        let consumed = consume_and_set_password(&db, &raw, &new_hash)
            .await
            .unwrap();
        assert!(consumed.is_some());

        // Second use must fail.
        assert!(find_valid_by_token(&db, &raw).await.unwrap().is_none());
        let second = consume_and_set_password(&db, &raw, &new_hash)
            .await
            .unwrap();
        assert!(second.is_none());
    }

    #[tokio::test]
    async fn expired_token_is_rejected() {
        let db = mem_db().await;
        crate::db::users::create_with_profile(
            &db,
            "bob",
            "InitPass1!",
            crate::auth::Role::Viewer,
            false,
            &[],
            crate::db::users::ProfileInput {
                email: Some("bob@example.org"),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let user = crate::db::users::fetch(&db, "bob").await.unwrap().unwrap();

        let raw = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(-5))
            .await
            .unwrap();
        assert!(find_valid_by_token(&db, &raw).await.unwrap().is_none());
    }
}
