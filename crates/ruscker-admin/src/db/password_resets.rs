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
    /// The account's current password hash, so the caller can refuse a
    /// "new" password equal to the current one.
    pub current_hash: String,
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
            const SQL: &str = "INSERT INTO password_reset_tokens
                   (id, user_id, token_hash, purpose, expires_at, used_at, created_at, auth_epoch, email)
                 SELECT ?, u.id, ?, ?, ?, NULL, ?, u.auth_epoch, u.email
                   FROM users u WHERE u.id = ?";
            let res = sqlx::query(SQL)
                .bind(&id)
                .bind(&token_hash)
                .bind(purpose.as_str())
                .bind(expires_at)
                .bind(now)
                .bind(user_id)
                .execute(pool)
                .await
                .context("insert password reset token (sqlite)")?;
            // The account was deleted between the lookup and here.
            if res.rows_affected() != 1 {
                anyhow::bail!("account no longer exists");
            }
        }
        ConfigDb::Postgres(pool) => {
            const SQL: &str = "INSERT INTO password_reset_tokens
                   (id, user_id, token_hash, purpose, expires_at, used_at, created_at, auth_epoch, email)
                 SELECT $1, u.id, $2, $3, $4, NULL, $5, u.auth_epoch, u.email
                   FROM users u WHERE u.id = $6";
            let res = sqlx::query(SQL)
                .bind(&id)
                .bind(&token_hash)
                .bind(purpose.as_str())
                .bind(expires_at)
                .bind(now)
                .bind(user_id)
                .execute(pool)
                .await
                .context("insert password reset token (postgres)")?;
            // The account was deleted between the lookup and here.
            if res.rows_affected() != 1 {
                anyhow::bail!("account no longer exists");
            }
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
    type Row = (String, String, Option<String>, String, String);
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(
            "SELECT u.id, u.username, u.email, t.purpose, u.password_hash
               FROM password_reset_tokens t
               JOIN users u ON u.id = t.user_id
              WHERE t.token_hash = ? AND t.used_at IS NULL AND t.expires_at > ?
                    AND u.auth_epoch = t.auth_epoch
                    AND COALESCE(u.email, '') = COALESCE(t.email, '')",
        )
        .bind(&token_hash)
        .bind(now)
        .fetch_optional(pool)
        .await
        .context("find valid reset token (sqlite)")?,
        ConfigDb::Postgres(pool) => sqlx::query_as(
            "SELECT u.id, u.username, u.email, t.purpose, u.password_hash
               FROM password_reset_tokens t
               JOIN users u ON u.id = t.user_id
              WHERE t.token_hash = $1 AND t.used_at IS NULL AND t.expires_at > $2
                    AND u.auth_epoch = t.auth_epoch
                    AND COALESCE(u.email, '') = COALESCE(t.email, '')",
        )
        .bind(&token_hash)
        .bind(now)
        .fetch_optional(pool)
        .await
        .context("find valid reset token (postgres)")?,
    };
    Ok(row.and_then(|(user_id, username, email, purpose_raw, current_hash)| {
        Some(TokenInfo {
            user_id,
            username,
            email,
            purpose: TokenPurpose::parse(&purpose_raw)?,
            current_hash,
        })
    }))
}

/// Atomically mark the token as used, update the user's password hash, clear
/// `must_change_password`, bump `auth_epoch` (revoking active sessions),
/// drop the trusted-device grants and append an `audit_log` row. The audit
/// action is the ordinary `user.password` (with a cause): the sign-in
/// throttle and the activity pages look for that action to know a password
/// changed.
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
                  WHERE t.token_hash = ? AND t.used_at IS NULL AND t.expires_at > ?
                    AND u.auth_epoch = t.auth_epoch
                    AND COALESCE(u.email, '') = COALESCE(t.email, '')",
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

            let changed = sqlx::query(
                "UPDATE users
                    SET password_hash = ?, must_change_password = 0, auth_epoch = auth_epoch + 1, updated_at = ?
                  WHERE id = ?
                    -- Still the account the link was issued for, checked by
                    -- the write itself (not only by the read above).
                    AND EXISTS (SELECT 1 FROM password_reset_tokens t
                                 WHERE t.token_hash = ?
                                   AND t.user_id = users.id
                                   AND t.auth_epoch = users.auth_epoch
                                   AND COALESCE(t.email, '') = COALESCE(users.email, ''))",
            )
            .bind(new_password_hash)
            .bind(now)
            .bind(&user_id)
            .bind(&token_hash)
            .execute(&mut *tx)
            .await
            .context("update user password (sqlite)")?
            .rows_affected();
            if changed != 1 {
                return Ok(None);
            }
            // Trusted-device grants go in the SAME transaction as the
            // password, as in every other password change.
            crate::db::mfa_grants::delete_all_sqlite(&mut tx, &username).await?;

            // One reset closes every other link still open for the account
            // (a second link asked for, or one sitting in an old mailbox).
            sqlx::query(
                "UPDATE password_reset_tokens SET used_at = ?
                  WHERE user_id = ? AND used_at IS NULL",
            )
            .bind(now)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .context("close other reset tokens (sqlite)")?;

            let target = format!("user:{username}");
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'user.password', ?, '{\"cause\":\"self_service_reset\"}', ?)",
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
            // Lock ORDER: the ACCOUNT row first, then tokens. Two links of
            // one account redeemed at once then queue on the account, and
            // the one that waits finds its link already closed — instead of
            // each holding its own token and deadlocking on the other's.
            sqlx::query(
                "SELECT id FROM users
                  WHERE id = (SELECT user_id FROM password_reset_tokens WHERE token_hash = $1)
                    FOR UPDATE",
            )
            .bind(&token_hash)
            .fetch_optional(&mut *tx)
            .await
            .context("lock account for reset (postgres)")?;
            let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
                "SELECT u.id, u.username, u.email, t.purpose
                   FROM password_reset_tokens t
                   JOIN users u ON u.id = t.user_id
                  WHERE t.token_hash = $1 AND t.used_at IS NULL AND t.expires_at > $2
                    AND u.auth_epoch = t.auth_epoch
                    AND COALESCE(u.email, '') = COALESCE(t.email, '')
                  FOR UPDATE OF t, u",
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

            let changed = sqlx::query(
                "UPDATE users
                    SET password_hash = $1, must_change_password = FALSE, auth_epoch = auth_epoch + 1, updated_at = $2
                  WHERE id = $3
                    -- Still the account the link was issued for, checked by
                    -- the write itself (not only by the read above).
                    AND EXISTS (SELECT 1 FROM password_reset_tokens t
                                 WHERE t.token_hash = $4
                                   AND t.user_id = users.id
                                   AND t.auth_epoch = users.auth_epoch
                                   AND COALESCE(t.email, '') = COALESCE(users.email, ''))",
            )
            .bind(new_password_hash)
            .bind(now)
            .bind(&user_id)
            .bind(&token_hash)
            .execute(&mut *tx)
            .await
            .context("update user password (postgres)")?
            .rows_affected();
            if changed != 1 {
                return Ok(None);
            }
            // Trusted-device grants go in the SAME transaction as the
            // password, as in every other password change.
            crate::db::mfa_grants::delete_all_postgres(&mut tx, &username).await?;

            // One reset closes every other link still open for the account
            // (a second link asked for, or one sitting in an old mailbox).
            sqlx::query(
                "UPDATE password_reset_tokens SET used_at = $1
                  WHERE user_id = $2 AND used_at IS NULL",
            )
            .bind(now)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .context("close other reset tokens (postgres)")?;

            let target = format!("user:{username}");
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'user.password', $2, '{\"cause\":\"self_service_reset\"}', $3)",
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

    async fn account(db: &ConfigDb, name: &str, email: &str) -> crate::db::users::UserRow {
        crate::db::users::create_with_profile(
            db,
            name,
            "InitPass1!",
            crate::auth::Role::Viewer,
            false,
            &[],
            crate::db::users::ProfileInput { email: Some(email), ..Default::default() },
            None,
        )
        .await
        .unwrap();
        crate::db::users::fetch(db, name).await.unwrap().unwrap()
    }

    fn sqlite(db: &ConfigDb) -> &sqlx::SqlitePool {
        match db {
            ConfigDb::Sqlite(pool) => pool,
            ConfigDb::Postgres(_) => unreachable!("in-memory database is SQLite"),
        }
    }

    /// One successful reset closes every other link still open for the
    /// account — a second link must not be usable afterwards.
    #[tokio::test]
    async fn a_reset_closes_the_accounts_other_links() {
        let db = mem_db().await;
        let user = account(&db, "erin", "erin@example.org").await;
        let first = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
        let second = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();

        let hash = crate::db::users::hash_password("NewPass2!").unwrap();
        assert!(consume_and_set_password(&db, &first, &hash).await.unwrap().is_some());
        assert!(find_valid_by_token(&db, &second).await.unwrap().is_none());
        assert!(consume_and_set_password(&db, &second, &hash).await.unwrap().is_none());
    }

    /// A link is only good for the account as it was when the link was
    /// sent: a later password/role change (new sign-in generation) or a
    /// new e-mail address kills it.
    #[tokio::test]
    async fn a_link_dies_when_the_account_changes() {
        let db = mem_db().await;
        let hash = crate::db::users::hash_password("NewPass2!").unwrap();

        let user = account(&db, "frank", "frank@example.org").await;
        let raw = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
        sqlx::query("UPDATE users SET auth_epoch = auth_epoch + 1 WHERE id = ?")
            .bind(&user.id)
            .execute(sqlite(&db))
            .await
            .unwrap();
        assert!(find_valid_by_token(&db, &raw).await.unwrap().is_none());
        assert!(consume_and_set_password(&db, &raw, &hash).await.unwrap().is_none());

        let user = account(&db, "grace", "grace@example.org").await;
        let raw = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
        sqlx::query("UPDATE users SET email = 'other@example.org' WHERE id = ?")
            .bind(&user.id)
            .execute(sqlite(&db))
            .await
            .unwrap();
        assert!(find_valid_by_token(&db, &raw).await.unwrap().is_none());
        assert!(consume_and_set_password(&db, &raw, &hash).await.unwrap().is_none());
    }

    /// No link for an account that no longer exists.
    #[tokio::test]
    async fn no_link_for_a_missing_account() {
        let db = mem_db().await;
        assert!(issue(&db, "no-such-id", TokenPurpose::Reset, Duration::minutes(20)).await.is_err());
    }

    // The Postgres arm of the token queries against a real daemon: the
    // INSERT … SELECT that copies the account's state, the validity join,
    // the reset transaction and the closing of the other links.
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn reset_tokens_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
        let db = ConfigDb::Postgres(pg.clone());
        let hash = crate::db::users::hash_password("NewPass2!").unwrap();

        let user = account(&db, "pgreset", "pgreset@example.org").await;
        assert!(issue(&db, "no-such-id", TokenPurpose::Reset, Duration::minutes(20)).await.is_err());
        let first = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
        let second = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
        assert!(has_recent_token(&db, &user.id, Duration::minutes(5)).await.unwrap());
        let info = find_valid_by_token(&db, &first).await.unwrap().unwrap();
        assert_eq!(info.username, "pgreset");

        let done = consume_and_set_password(&db, &first, &hash).await.unwrap().unwrap();
        assert_eq!(done.user_id, user.id);
        assert!(consume_and_set_password(&db, &first, &hash).await.unwrap().is_none());
        assert!(find_valid_by_token(&db, &second).await.unwrap().is_none());
        let (action, diff): (String, Option<String>) = sqlx::query_as(
            "SELECT action, diff_json FROM audit_log WHERE target = 'user:pgreset'
              ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pg)
        .await
        .unwrap();
        assert_eq!(action, "user.password");
        assert!(diff.unwrap().contains("self_service_reset"));

        // A link issued before the e-mail changed is dead.
        let third = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
        sqlx::query("UPDATE users SET email = 'other@example.org' WHERE id = $1")
            .bind(&user.id)
            .execute(&pg)
            .await
            .unwrap();
        assert!(consume_and_set_password(&db, &third, &hash).await.unwrap().is_none());

        // Two different links of one account redeemed at the same moment:
        // exactly one wins, the other is told "invalid" — no deadlock, no
        // error — every time.
        for round in 0..10 {
            let name = format!("pgrace{round}");
            let user = account(&db, &name, &format!("{name}@example.org")).await;
            let a = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
            let b = issue(&db, &user.id, TokenPurpose::Reset, Duration::minutes(20)).await.unwrap();
            let (ra, rb) = tokio::join!(
                consume_and_set_password(&db, &a, &hash),
                consume_and_set_password(&db, &b, &hash),
            );
            let (ra, rb) = (ra.expect("no error for a"), rb.expect("no error for b"));
            assert_eq!(ra.is_some() as u8 + rb.is_some() as u8, 1, "round {round}");
        }
        sqlx::query("DELETE FROM users").execute(&pg).await.unwrap();
    }
}
