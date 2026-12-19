//! Generic key/value settings store (#930).
//!
//! For small operator settings that don't deserve their own table.
//! First user: the alert webhook URL (`alert.webhook-url`). Values are
//! plain text; callers own any encoding. Writes audit under
//! `settings.update` with the key (never the value — a webhook URL can
//! embed a token).

use super::ConfigDb;
use anyhow::{Context, Result};
use chrono::Utc;

/// Key for the alert-notification webhook URL (#930). Empty/absent ⇒
/// alert delivery is off.
pub const ALERT_WEBHOOK_URL: &str = "alert.webhook-url";

/// SMTP & self-service e-mail settings (configured in `/admin/system`).
pub const SMTP_ENABLED: &str = "smtp.enabled";
pub const SMTP_HOST: &str = "smtp.host";
pub const SMTP_PORT: &str = "smtp.port";
pub const SMTP_TLS: &str = "smtp.tls";
/// `"true"` = accept a server certificate that does not verify. Off unless
/// stored exactly so.
pub const SMTP_TLS_ACCEPT_INVALID_CERTS: &str = "smtp.tls_accept_invalid_certs";
pub const SMTP_FROM: &str = "smtp.from";
pub const SMTP_USERNAME: &str = "smtp.username";
/// Base64(nonce_12 || aes_gcm_ciphertext) encrypted with `RUSCKER_MASTER_KEY`.
pub const SMTP_PASSWORD_ENC: &str = "smtp.password_enc";
pub const SMTP_PUBLIC_URL: &str = "smtp.public_url";
/// Optional custom notice appended to welcome e-mails (e.g. 2FA instructions).
pub const SMTP_WELCOME_NOTICE: &str = "smtp.welcome_notice";
/// Public access-request form toggle (`"true"` | `"false"`).
pub const ACCESS_REQUESTS_ENABLED: &str = "access_requests.enabled";

/// Read one setting. `Ok(None)` when the key was never set.
pub async fn get(db: &ConfigDb, key: &str) -> Result<Option<String>> {
    let row: Option<(String,)> = match db {
        ConfigDb::Sqlite(pool) => {
            sqlx::query_as("SELECT value FROM settings WHERE key = ?")
                .bind(key)
                .fetch_optional(pool)
                .await
                .with_context(|| format!("get setting {key} (sqlite)"))?
        }
        ConfigDb::Postgres(pool) => {
            sqlx::query_as("SELECT value FROM settings WHERE key = $1")
                .bind(key)
                .fetch_optional(pool)
                .await
                .with_context(|| format!("get setting {key} (postgres)"))?
        }
    };
    Ok(row.map(|(v,)| v))
}

/// Upsert one setting and write the audit row in the same transaction.
/// The audit diff records only the key — values may be sensitive.
pub async fn set(db: &ConfigDb, key: &str, value: &str, actor: Option<&str>) -> Result<()> {
    let now = Utc::now();
    let target = format!("setting:{key}");
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin setting update")?;
            sqlx::query(
                "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value,
                                                updated_at = excluded.updated_at",
            )
            .bind(key)
            .bind(value)
            .bind(now)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("set setting {key} (sqlite)"))?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'settings.update', ?, NULL, ?)",
            )
            .bind(actor)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit setting update")?;
            tx.commit().await.context("commit setting update")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin setting update")?;
            sqlx::query(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value,
                                                 updated_at = EXCLUDED.updated_at",
            )
            .bind(key)
            .bind(value)
            .bind(now)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("set setting {key} (postgres)"))?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'settings.update', $2, NULL, $3)",
            )
            .bind(actor)
            .bind(&target)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit setting update")?;
            tx.commit().await.context("commit setting update")?;
        }
    }
    Ok(())
}

/// Read several settings in ONE query: every value comes from the same
/// moment, so a reader never sees half of a group that [`set_many`] is
/// replacing. Keys never set are simply absent from the map.
pub async fn get_many(
    db: &ConfigDb,
    keys: &[&str],
) -> Result<std::collections::HashMap<String, String>> {
    if keys.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<(String, String)> = match db {
        ConfigDb::Sqlite(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Sqlite> =
                sqlx::QueryBuilder::new("SELECT key, value FROM settings WHERE key IN (");
            let mut list = qb.separated(", ");
            for key in keys {
                list.push_bind(*key);
            }
            qb.push(")");
            qb.build_query_as().fetch_all(pool).await.context("get settings (sqlite)")?
        }
        ConfigDb::Postgres(pool) => {
            let mut qb: sqlx::QueryBuilder<sqlx::Postgres> =
                sqlx::QueryBuilder::new("SELECT key, value FROM settings WHERE key IN (");
            let mut list = qb.separated(", ");
            for key in keys {
                list.push_bind(*key);
            }
            qb.push(")");
            qb.build_query_as().fetch_all(pool).await.context("get settings (postgres)")?
        }
    };
    Ok(rows.into_iter().collect())
}

/// Upsert several settings — and one audit row per key — in ONE
/// transaction: either all of them are saved or none is. For settings that
/// only make sense together (the SMTP server, its login and its certificate
/// exception).
pub async fn set_many(db: &ConfigDb, pairs: &[(&str, &str)], actor: Option<&str>) -> Result<()> {
    let now = Utc::now();
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin settings update")?;
            write_pairs_sqlite(&mut tx, pairs, actor, now).await?;
            tx.commit().await.context("commit settings update")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin settings update")?;
            write_pairs_pg(&mut tx, pairs, actor, now).await?;
            tx.commit().await.context("commit settings update")?;
        }
    }
    Ok(())
}

/// Advisory-lock key that serializes guarded settings writes on Postgres
/// ("RuscSett").
const SETTINGS_LOCK: i64 = 0x5275_7363_5365_7474;

/// [`set_many`], but only while the `watched` keys still hold what the
/// caller read (`seen`; a key absent there must still be absent). The check
/// and the write are one transaction that no other guarded write can
/// interleave with, so a decision taken from `seen` — "the server is the
/// same, keep its stored password" — cannot be applied to a configuration
/// someone else saved in between.
///
/// `Ok(false)`: something watched changed; nothing was written.
pub async fn set_many_if_unchanged(
    db: &ConfigDb,
    pairs: &[(&str, &str)],
    actor: Option<&str>,
    watched: &[&str],
    seen: &std::collections::HashMap<String, String>,
) -> Result<bool> {
    let now = Utc::now();
    let same = |current: &std::collections::HashMap<String, String>| {
        watched.iter().all(|key| current.get(*key) == seen.get(*key))
    };
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin settings update")?;
            // A write as the FIRST statement takes SQLite's write lock now:
            // what is read next cannot change before the commit (and the
            // transaction never has to upgrade a stale read snapshot).
            sqlx::query("UPDATE settings SET updated_at = updated_at WHERE key = ?")
                .bind(watched.first().copied().unwrap_or_default())
                .execute(&mut *tx)
                .await
                .context("lock settings (sqlite)")?;
            let mut current = std::collections::HashMap::new();
            for key in watched {
                let row: Option<(String,)> =
                    sqlx::query_as("SELECT value FROM settings WHERE key = ?")
                        .bind(key)
                        .fetch_optional(&mut *tx)
                        .await
                        .with_context(|| format!("re-read setting {key} (sqlite)"))?;
                if let Some((value,)) = row {
                    current.insert((*key).to_string(), value);
                }
            }
            if !same(&current) {
                return Ok(false);
            }
            write_pairs_sqlite(&mut tx, pairs, actor, now).await?;
            tx.commit().await.context("commit settings update")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin settings update")?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(SETTINGS_LOCK)
                .execute(&mut *tx)
                .await
                .context("lock settings (postgres)")?;
            let mut current = std::collections::HashMap::new();
            for key in watched {
                let row: Option<(String,)> =
                    sqlx::query_as("SELECT value FROM settings WHERE key = $1")
                        .bind(key)
                        .fetch_optional(&mut *tx)
                        .await
                        .with_context(|| format!("re-read setting {key} (postgres)"))?;
                if let Some((value,)) = row {
                    current.insert((*key).to_string(), value);
                }
            }
            if !same(&current) {
                return Ok(false);
            }
            write_pairs_pg(&mut tx, pairs, actor, now).await?;
            tx.commit().await.context("commit settings update")?;
        }
    }
    Ok(true)
}

async fn write_pairs_sqlite(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    pairs: &[(&str, &str)],
    actor: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    for (key, value) in pairs {
        sqlx::query(
            "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value,
                                            updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("set setting {key} (sqlite)"))?;
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES (?, 'settings.update', ?, NULL, ?)",
        )
        .bind(actor)
        .bind(format!("setting:{key}"))
        .bind(now)
        .execute(&mut **tx)
        .await
        .context("audit setting update")?;
    }
    Ok(())
}

async fn write_pairs_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    pairs: &[(&str, &str)],
    actor: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    for (key, value) in pairs {
        sqlx::query(
            "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value,
                                             updated_at = EXCLUDED.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("set setting {key} (postgres)"))?;
        sqlx::query(
            "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
             VALUES ($1, 'settings.update', $2, NULL, $3)",
        )
        .bind(actor)
        .bind(format!("setting:{key}"))
        .bind(now)
        .execute(&mut **tx)
        .await
        .context("audit setting update")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mem_db() -> ConfigDb {
        ConfigDb::Sqlite(crate::db::open_memory().await.expect("open in-memory"))
    }

    #[tokio::test]
    async fn get_set_roundtrip_and_overwrite() {
        let db = mem_db().await;
        assert_eq!(get(&db, ALERT_WEBHOOK_URL).await.unwrap(), None);

        set(&db, ALERT_WEBHOOK_URL, "https://hooks.example/x", Some("root"))
            .await
            .unwrap();
        assert_eq!(
            get(&db, ALERT_WEBHOOK_URL).await.unwrap().as_deref(),
            Some("https://hooks.example/x")
        );

        // Overwrite wins; audit rows accumulate but never carry the value.
        set(&db, ALERT_WEBHOOK_URL, "", Some("root")).await.unwrap();
        assert_eq!(get(&db, ALERT_WEBHOOK_URL).await.unwrap().as_deref(), Some(""));

        let audits = crate::db::audit::list(&db, &crate::db::audit::AuditFilter::new())
            .await
            .unwrap();
        let ours: Vec<_> = audits
            .iter()
            .filter(|e| e.action == "settings.update")
            .collect();
        assert_eq!(ours.len(), 2);
        assert!(ours.iter().all(|e| e.diff.is_none()));
    }

    /// A group of settings is written and read together, with one audit
    /// row per key and never a value in the log.
    #[tokio::test]
    async fn many_settings_are_written_and_read_together() {
        let db = mem_db().await;
        assert!(get_many(&db, &[]).await.unwrap().is_empty());
        set_many(
            &db,
            &[(SMTP_HOST, "relay.example.org"), (SMTP_PORT, "587"), (SMTP_PASSWORD_ENC, "c2VjcmV0")],
            Some("root"),
        )
        .await
        .unwrap();
        set_many(&db, &[(SMTP_HOST, "other.example.org")], Some("root")).await.unwrap();

        let got = get_many(&db, &[SMTP_HOST, SMTP_PORT, SMTP_FROM]).await.unwrap();
        assert_eq!(got.get(SMTP_HOST).map(String::as_str), Some("other.example.org"));
        assert_eq!(got.get(SMTP_PORT).map(String::as_str), Some("587"));
        assert!(!got.contains_key(SMTP_FROM), "a key never set is absent");

        let audits = crate::db::audit::list(&db, &crate::db::audit::AuditFilter::new())
            .await
            .unwrap();
        let ours: Vec<_> = audits.iter().filter(|e| e.action == "settings.update").collect();
        assert_eq!(ours.len(), 4);
        assert!(ours.iter().all(|e| e.diff.is_none()));
    }

    /// A guarded save is refused when what it was decided from has changed
    /// — including a key that appeared or vanished — and writes nothing.
    #[tokio::test]
    async fn a_guarded_save_refuses_a_configuration_that_changed() {
        let db = mem_db().await;
        let watched = [SMTP_HOST, SMTP_PASSWORD_ENC];
        // Nothing stored, nothing seen: goes through.
        let seen = get_many(&db, &watched).await.unwrap();
        assert!(set_many_if_unchanged(&db, &[(SMTP_HOST, "a.example.org"), (SMTP_PASSWORD_ENC, "pw-a")], None, &watched, &seen)
            .await
            .unwrap());

        // One admin reads A…
        let seen = get_many(&db, &watched).await.unwrap();
        // …another saves B with its password…
        set_many(&db, &[(SMTP_HOST, "b.example.org"), (SMTP_PASSWORD_ENC, "pw-b")], None).await.unwrap();
        // …and the first save ("same server A, keep the password") must not
        // put A back next to B's password.
        assert!(!set_many_if_unchanged(&db, &[(SMTP_HOST, "a.example.org")], None, &watched, &seen)
            .await
            .unwrap());
        let now = get_many(&db, &watched).await.unwrap();
        assert_eq!(now.get(SMTP_HOST).map(String::as_str), Some("b.example.org"));
        assert_eq!(now.get(SMTP_PASSWORD_ENC).map(String::as_str), Some("pw-b"));

        // A key that was absent when read and exists now also refuses.
        let empty = std::collections::HashMap::new();
        assert!(!set_many_if_unchanged(&db, &[(SMTP_PORT, "25")], None, &watched, &empty).await.unwrap());
        assert!(get(&db, SMTP_PORT).await.unwrap().is_none());
    }

    // The dual-dialect UPSERT against a real Postgres. Gated on
    // `postgres-it`.
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn settings_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pg = crate::db::open_pg(&url).await.unwrap();
        sqlx::query("DELETE FROM settings").execute(&pg).await.unwrap();
        let db = ConfigDb::Postgres(pg);

        set(&db, ALERT_WEBHOOK_URL, "https://hooks.example/y", None)
            .await
            .unwrap();
        set(&db, ALERT_WEBHOOK_URL, "https://hooks.example/z", None)
            .await
            .unwrap();
        assert_eq!(
            get(&db, ALERT_WEBHOOK_URL).await.unwrap().as_deref(),
            Some("https://hooks.example/z")
        );
        set_many(&db, &[(SMTP_HOST, "a.example.org"), (SMTP_PORT, "25")], None).await.unwrap();
        set_many(&db, &[(SMTP_HOST, "b.example.org")], None).await.unwrap();
        let got = get_many(&db, &[SMTP_HOST, SMTP_PORT, SMTP_FROM]).await.unwrap();
        assert_eq!(got.get(SMTP_HOST).map(String::as_str), Some("b.example.org"));
        assert_eq!(got.len(), 2);
        // Guarded save: fresh read passes, stale read refuses.
        let watched = [SMTP_HOST, SMTP_PORT];
        let seen = get_many(&db, &watched).await.unwrap();
        assert!(set_many_if_unchanged(&db, &[(SMTP_HOST, "c.example.org")], None, &watched, &seen).await.unwrap());
        assert!(!set_many_if_unchanged(&db, &[(SMTP_HOST, "d.example.org")], None, &watched, &seen).await.unwrap());
        assert_eq!(get(&db, SMTP_HOST).await.unwrap().as_deref(), Some("c.example.org"));
    }
}
