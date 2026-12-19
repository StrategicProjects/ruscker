//! Outbound SMTP mailer for password recovery, welcome e-mails, and
//! access-request notifications.
//!
//! Configuration lives in the `settings` table (managed in `/admin/system`),
//! with the SMTP password encrypted at rest using [`crate::crypto::MasterKey`]
//! (`RUSCKER_MASTER_KEY`). Delivery runs asynchronously on a bounded channel
//! (mirroring [`crate::alerts::AlertSink`]) so HTTP handlers never block on
//! SMTP latency and never leak account existence via response timing.

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::crypto::MasterKey;
use crate::db::{settings, ConfigDb};

const QUEUE_DEPTH: usize = 64;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpTls {
    StartTls,
    Tls,
    None,
}

impl SmtpTls {
    pub fn as_str(self) -> &'static str {
        match self {
            SmtpTls::StartTls => "starttls",
            SmtpTls::Tls => "tls",
            SmtpTls::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tls" | "ssl" | "smtps" => SmtpTls::Tls,
            "none" | "plain" => SmtpTls::None,
            _ => SmtpTls::StartTls,
        }
    }
}

#[derive(Clone)]
pub struct SmtpConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub tls: SmtpTls,
    /// Accept a server certificate that does not verify (expired, issued
    /// for another name, unknown issuer). Off by default: with it on, the
    /// connection is still encrypted but the server is NOT authenticated,
    /// so someone on the network path could read the SMTP password and the
    /// messages. It exists because some internal relays present a
    /// certificate that no client can verify.
    pub accept_invalid_certs: bool,
    pub from: String,
    pub username: String,
    pub password: Zeroizing<String>,
    pub has_password: bool,
    pub public_url: String,
    pub welcome_notice: String,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 587,
            tls: SmtpTls::StartTls,
            accept_invalid_certs: false,
            from: String::new(),
            username: String::new(),
            password: Zeroizing::new(String::new()),
            has_password: false,
            public_url: String::new(),
            welcome_notice: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MailMessage {
    pub to: String,
    pub subject: String,
    pub body: String,
}

/// Cheap-to-clone handle held in [`crate::AppState`].
#[derive(Debug, Clone)]
pub struct MailSink {
    tx: mpsc::Sender<MailMessage>,
    rx: Arc<Mutex<Option<mpsc::Receiver<MailMessage>>>>,
}

impl Default for MailSink {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        Self {
            tx,
            rx: Arc::new(Mutex::new(Some(rx))),
        }
    }
}

impl MailSink {
    pub fn send(&self, msg: MailMessage) {
        if let Err(err) = self.tx.try_send(msg) {
            tracing::warn!(error = ?err, "mail queue full or closed; dropping outbound e-mail");
        }
    }

    pub fn take_receiver(&self) -> Option<mpsc::Receiver<MailMessage>> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Encrypt a secret as `base64(nonce_12 || ciphertext)` using `RUSCKER_MASTER_KEY`.
pub fn encrypt_secret(master_key: &MasterKey, plain: &str) -> Result<String> {
    let (ciphertext, nonce) = master_key.encrypt(plain.as_bytes())?;
    let mut combined = Vec::with_capacity(nonce.len() + ciphertext.len());
    combined.extend_from_slice(&nonce);
    combined.extend_from_slice(&ciphertext);
    Ok(base64::engine::general_purpose::STANDARD.encode(combined))
}

/// Decrypt a secret stored by [`encrypt_secret`].
pub fn decrypt_secret(master_key: &MasterKey, encoded: &str) -> Result<Zeroizing<String>> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .context("decode encrypted smtp password")?;
    if raw.len() <= 12 {
        return Err(anyhow!("encrypted smtp password payload too short"));
    }
    let (nonce, ciphertext) = raw.split_at(12);
    let plain = master_key.decrypt(ciphertext, nonce)?;
    let s = String::from_utf8(plain.to_vec()).context("smtp password is not utf-8")?;
    Ok(Zeroizing::new(s))
}

/// Validate the configured public portal URL used in outbound e-mail links.
///
/// Accepts empty (when SMTP is disabled) or an absolute `https://` URL
/// (or `http://` for loopback hosts during local development) with no query
/// or fragment, whose path matches `base_path`.
pub fn is_valid_public_url(raw: &str, base_path: &str) -> bool {
    let raw = raw.trim();
    if raw.is_empty() {
        return true;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let is_loopback = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    let scheme_ok = match parsed.scheme() {
        "https" => true,
        "http" => is_loopback,
        _ => false,
    };
    scheme_ok && parsed.path().trim_end_matches('/') == base_path.trim_end_matches('/')
}

/// Build an absolute portal URL for `route` (e.g. `"/admin/reset-password?token=..."`).
pub fn portal_link(public_url: &str, base_path: &str, route: &str) -> String {
    let base = public_url.trim().trim_end_matches('/');
    if !base.is_empty() {
        format!("{base}{route}")
    } else {
        format!("{base_path}{route}")
    }
}

pub async fn load_config(db: &ConfigDb, master_key: &MasterKey) -> Result<SmtpConfig> {
    let enabled = settings::get(db, settings::SMTP_ENABLED)
        .await?
        .is_some_and(|v| v == "true");
    let host = settings::get(db, settings::SMTP_HOST)
        .await?
        .unwrap_or_default();
    let port = settings::get(db, settings::SMTP_PORT)
        .await?
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(587);
    let tls = settings::get(db, settings::SMTP_TLS)
        .await?
        .as_deref()
        .map(SmtpTls::parse)
        .unwrap_or(SmtpTls::StartTls);
    // Anything but the exact stored "true" keeps verification ON.
    let accept_invalid_certs = settings::get(db, settings::SMTP_TLS_ACCEPT_INVALID_CERTS)
        .await?
        .is_some_and(|v| v == "true");
    let from = settings::get(db, settings::SMTP_FROM)
        .await?
        .unwrap_or_default();
    let username = settings::get(db, settings::SMTP_USERNAME)
        .await?
        .unwrap_or_default();
    let enc_pw = settings::get(db, settings::SMTP_PASSWORD_ENC)
        .await?
        .unwrap_or_default();
    let has_password = !enc_pw.is_empty();
    let password = if has_password && master_key.is_configured() {
        match decrypt_secret(master_key, &enc_pw) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(error = ?err, "could not decrypt smtp password");
                Zeroizing::new(String::new())
            }
        }
    } else {
        Zeroizing::new(String::new())
    };
    let public_url = settings::get(db, settings::SMTP_PUBLIC_URL)
        .await?
        .unwrap_or_default();
    let welcome_notice = settings::get(db, settings::SMTP_WELCOME_NOTICE)
        .await?
        .unwrap_or_default();

    Ok(SmtpConfig {
        enabled,
        host,
        port,
        tls,
        accept_invalid_certs,
        from,
        username,
        password,
        has_password,
        public_url,
        welcome_notice,
    })
}

pub async fn is_enabled(db: &ConfigDb) -> bool {
    let enabled = settings::get(db, settings::SMTP_ENABLED)
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v == "true");
    if !enabled {
        return false;
    }
    let host_ok = settings::get(db, settings::SMTP_HOST)
        .await
        .ok()
        .flatten()
        .is_some_and(|h| !h.trim().is_empty());
    let from_ok = settings::get(db, settings::SMTP_FROM)
        .await
        .ok()
        .flatten()
        .is_some_and(|f| !f.trim().is_empty());
    // Links in an e-mail must be absolute: without the public address a
    // reset link would be a bare path nobody can open.
    let url_ok = settings::get(db, settings::SMTP_PUBLIC_URL)
        .await
        .ok()
        .flatten()
        .is_some_and(|u| !u.trim().is_empty());
    host_ok && from_ok && url_ok
}

pub async fn send_now(cfg: &SmtpConfig, msg: &MailMessage) -> Result<()> {
    if !cfg.enabled {
        return Err(anyhow!("SMTP is disabled"));
    }
    if cfg.host.trim().is_empty() || cfg.from.trim().is_empty() {
        return Err(anyhow!("SMTP host or sender address is missing"));
    }
    let from_box: Mailbox = cfg
        .from
        .trim()
        .parse()
        .with_context(|| format!("invalid From mailbox `{}`", cfg.from))?;
    // The recipient is a BARE address (`user@host`), never the mailbox
    // grammar: `Name <a@b>`, or a list, typed into a form must not turn
    // into a different recipient than the one that was validated.
    let to_addr: lettre::Address = msg
        .to
        .trim()
        .parse()
        .with_context(|| format!("invalid recipient address `{}`", msg.to))?;
    let to_box = Mailbox::new(None, to_addr);

    let email = Message::builder()
        .from(from_box)
        .to(to_box)
        .subject(&msg.subject)
        .body(msg.body.clone())
        .context("build e-mail message")?;

    let host = cfg.host.trim();
    let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
        .port(cfg.port)
        .timeout(Some(SEND_TIMEOUT));
    if cfg.tls != SmtpTls::None {
        // Certificate verification stays on unless the operator turned it
        // off for this server in `/admin/system`.
        let params = TlsParameters::builder(host.to_string())
            // Two separate checks in the TLS library: the chain/expiry and
            // the name. A relay with a certificate "for another name" needs
            // both relaxed.
            .dangerous_accept_invalid_certs(cfg.accept_invalid_certs)
            .dangerous_accept_invalid_hostnames(cfg.accept_invalid_certs)
            .build()
            .context("configure SMTP TLS")?;
        builder = builder.tls(match cfg.tls {
            // STARTTLS is REQUIRED: if the server does not offer it the
            // send fails instead of going on in clear text.
            SmtpTls::StartTls => Tls::Required(params),
            _ => Tls::Wrapper(params),
        });
    }

    // A password is stored but could not be read (wrong or missing
    // RUSCKER_MASTER_KEY): fail here instead of trying to send without it.
    if cfg.has_password && cfg.password.is_empty() {
        return Err(anyhow!("the stored SMTP password cannot be decrypted"));
    }
    let wants_auth = !cfg.username.trim().is_empty() || !cfg.password.is_empty();
    // Never send the SMTP password over an unencrypted connection to
    // another machine.
    if wants_auth && cfg.tls == SmtpTls::None && !is_loopback_host(host) {
        return Err(anyhow!(
            "refusing to send SMTP credentials without TLS; choose STARTTLS or TLS"
        ));
    }
    if wants_auth {
        builder = builder.credentials(Credentials::new(
            cfg.username.trim().to_string(),
            cfg.password.to_string(),
        ));
    }

    let transport = builder.build();
    transport.send(email).await.context("send SMTP message")?;
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

pub fn spawn(sink: &MailSink, db: ConfigDb, master_key: MasterKey) -> tokio::task::JoinHandle<()> {
    let rx = sink.take_receiver();
    tokio::spawn(async move {
        let Some(mut rx) = rx else { return };
        while let Some(msg) = rx.recv().await {
            let cfg = match load_config(&db, &master_key).await {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(error = ?err, "failed to load SMTP config");
                    continue;
                }
            };
            if !cfg.enabled {
                continue;
            }
            if let Err(err) = send_now(&cfg, &msg).await {
                tracing::warn!(to = %msg.to, subject = %msg.subject, error = ?err, "SMTP delivery failed");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_url_validation() {
        assert!(is_valid_public_url("", ""));
        assert!(is_valid_public_url("https://portal.example.org", ""));
        assert!(is_valid_public_url("https://portal.example.org/", ""));
        assert!(is_valid_public_url("https://portal.example.org/apps", "/apps"));
        assert!(is_valid_public_url("http://localhost:8080", ""));
        assert!(is_valid_public_url("http://127.0.0.1:8080/apps", "/apps"));
        assert!(!is_valid_public_url("http://portal.example.org", ""));
        assert!(!is_valid_public_url("https://portal.example.org/wrong", "/apps"));
        assert!(!is_valid_public_url("https://portal.example.org?a=1", ""));
        assert!(!is_valid_public_url("ftp://portal.example.org", ""));
    }

    #[test]
    fn encrypt_decrypt_secret_roundtrip() {
        let key = MasterKey::parse(&"ab".repeat(32)).unwrap();
        let enc = encrypt_secret(&key, "s3cr3t-smtp").unwrap();
        let dec = decrypt_secret(&key, &enc).unwrap();
        assert_eq!(dec.as_str(), "s3cr3t-smtp");
    }

    #[test]
    fn portal_link_joins_cleanly() {
        assert_eq!(
            portal_link("https://portal.example.org/apps/", "/apps", "/admin/reset-password?token=abc"),
            "https://portal.example.org/apps/admin/reset-password?token=abc"
        );
        assert_eq!(
            portal_link("", "/apps", "/admin/reset-password?token=abc"),
            "/apps/admin/reset-password?token=abc"
        );
    }
}
