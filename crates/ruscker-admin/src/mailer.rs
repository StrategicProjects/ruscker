//! Outbound SMTP mailer for password recovery, welcome e-mails, and
//! access-request notifications.
//!
//! Configuration lives in the `settings` table (managed in `/admin/system`),
//! with the SMTP password encrypted at rest using [`crate::crypto::MasterKey`]
//! (`RUSCKER_MASTER_KEY`). Delivery runs asynchronously on a bounded channel
//! (mirroring [`crate::alerts::AlertSink`]) so HTTP handlers never block on
//! SMTP latency and never leak account existence via response timing.
//!
//! The delivery task ([`spawn`]) spaces messages out and tries a failed one
//! again — see [`Outbox`]. A relay answering "accepted" is not a delivery:
//! a destination may still hold a message back, and nothing here can know.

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
/// Longest one whole SMTP exchange may take (connect, greeting, TLS, login,
/// message). The library's timeout does not cover a server gone silent.
const SEND_DEADLINE: Duration = Duration::from_secs(60);

/// Shortest pause between two messages, whoever they are for. A relay may
/// accept a burst that the destination then holds back.
const GLOBAL_SPACING: Duration = Duration::from_secs(2);
/// Shortest pause between two messages to the SAME address. Seen with a
/// large provider: of three similar messages within ten seconds only the
/// first arrived; a minute apart, all did.
const RECIPIENT_SPACING: Duration = Duration::from_secs(60);
/// Times a message is tried in all, and the waits before the 2nd and 3rd.
const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(120)];
/// Most messages kept waiting for their turn; past it new ones are dropped
/// (and logged).
const MAX_WAITING: usize = 256;

/// Every key [`load_config`] reads — fetched together, in one query.
const SMTP_KEYS: [&str; 10] = [
    settings::SMTP_ENABLED,
    settings::SMTP_HOST,
    settings::SMTP_PORT,
    settings::SMTP_TLS,
    settings::SMTP_TLS_ACCEPT_INVALID_CERTS,
    settings::SMTP_FROM,
    settings::SMTP_USERNAME,
    settings::SMTP_PASSWORD_ENC,
    settings::SMTP_PUBLIC_URL,
    settings::SMTP_WELCOME_NOTICE,
];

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
    /// Set for a message that carries an account's FIRST PASSWORD: it is
    /// checked against the account again at the moment it is sent.
    pub follows: Option<AccountMail>,
}

/// The account, and the exact password, a queued message was written for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountMail {
    pub user_id: String,
    /// SHA-256 of the account's stored password hash when the message was
    /// written. It changes when — and only when — the password does: a
    /// role change leaves it alone, a deleted-and-recreated username has
    /// another id and another hash.
    password_mark: String,
}

impl AccountMail {
    pub fn new(user_id: String, stored_password_hash: &str) -> Self {
        Self { user_id, password_mark: Self::mark(stored_password_hash) }
    }

    fn mark(stored_password_hash: &str) -> String {
        let digest = ring::digest::digest(&ring::digest::SHA256, stored_password_hash.as_bytes());
        hex::encode(digest.as_ref())
    }
}

/// For a message that [follows](MailMessage::follows) an account, decide at
/// send time where it goes — a message may wait minutes for its turn or a
/// retry. `Ok(false)`: do not send it — the account is gone, has no address
/// any more, its password was replaced since, or the first password has
/// expired (the message would carry a password that no longer works). When
/// the account's address was changed, typically to fix a typo, the message
/// goes to the address it has NOW.
///
/// What this cannot undo: a send that was already under way, or that the
/// server accepted without our hearing so, may have reached the OLD
/// address. An administrator who corrects an address after a first
/// password was issued should reset that password.
async fn settle_recipient(db: &ConfigDb, msg: &mut MailMessage) -> Result<bool> {
    let Some(account) = msg.follows.as_ref() else {
        return Ok(true);
    };
    let Some(target) = crate::db::users::mail_target(db, &account.user_id).await? else {
        return Ok(false);
    };
    if AccountMail::mark(&target.password_hash) != account.password_mark || !target.first_password_usable {
        return Ok(false);
    }
    let Some(email) = target.email.as_deref().and_then(crate::db::users::normalize_email) else {
        return Ok(false);
    };
    if !email.eq_ignore_ascii_case(msg.to.trim()) {
        tracing::info!(subject = %msg.subject, "the account's address changed while its e-mail waited; sending to the new one");
        msg.to = email;
    }
    Ok(true)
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
    /// Hand a message to the delivery task. `false` when it could not be
    /// queued (the queue is full): the message is lost, and a caller that
    /// tells a person "an e-mail is on its way" must not say so.
    ///
    /// `true` means QUEUED — not sent, and not delivered.
    pub fn send(&self, msg: MailMessage) -> bool {
        match self.tx.try_send(msg) {
            Ok(()) => true,
            Err(err) => {
                let msg = match &err {
                    mpsc::error::TrySendError::Full(m) | mpsc::error::TrySendError::Closed(m) => m,
                };
                tracing::warn!(
                    to = %msg.to,
                    subject = %msg.subject,
                    "mail queue full or closed; dropping outbound e-mail"
                );
                false
            }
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

/// The e-mail settings, all read in ONE query (see
/// [`settings::get_many`]): a message is never sent with the server of one
/// saved configuration and the password or the certificate exception of
/// another.
pub async fn load_config(db: &ConfigDb, master_key: &MasterKey) -> Result<SmtpConfig> {
    let mut stored = settings::get_many(db, &SMTP_KEYS).await?;
    let mut take = |key: &str| stored.remove(key).unwrap_or_default();

    let enc_pw = take(settings::SMTP_PASSWORD_ENC);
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
    let tls = take(settings::SMTP_TLS);

    Ok(SmtpConfig {
        enabled: take(settings::SMTP_ENABLED) == "true",
        host: take(settings::SMTP_HOST),
        port: take(settings::SMTP_PORT).parse::<u16>().unwrap_or(587),
        tls: if tls.is_empty() { SmtpTls::StartTls } else { SmtpTls::parse(&tls) },
        // Anything but the exact stored "true" keeps verification ON.
        accept_invalid_certs: take(settings::SMTP_TLS_ACCEPT_INVALID_CERTS) == "true",
        from: take(settings::SMTP_FROM),
        username: take(settings::SMTP_USERNAME),
        password,
        has_password,
        public_url: take(settings::SMTP_PUBLIC_URL),
        welcome_notice: take(settings::SMTP_WELCOME_NOTICE),
    })
}

/// Whether e-mail is switched on AND complete: a server, a sender and the
/// public address. Links in an e-mail must be absolute — without the public
/// address a reset link would be a bare path nobody can open.
pub async fn is_enabled(db: &ConfigDb) -> bool {
    let keys = [
        settings::SMTP_ENABLED,
        settings::SMTP_HOST,
        settings::SMTP_FROM,
        settings::SMTP_PUBLIC_URL,
    ];
    let Ok(stored) = settings::get_many(db, &keys).await else {
        return false;
    };
    let filled = |key: &str| stored.get(key).is_some_and(|v| !v.trim().is_empty());
    stored.get(settings::SMTP_ENABLED).is_some_and(|v| v == "true")
        && filled(settings::SMTP_HOST)
        && filled(settings::SMTP_FROM)
        && filled(settings::SMTP_PUBLIC_URL)
}

pub async fn send_now(cfg: &SmtpConfig, msg: &MailMessage) -> Result<()> {
    send_with_deadline(cfg, msg, SEND_DEADLINE).await
}

async fn send_with_deadline(cfg: &SmtpConfig, msg: &MailMessage, deadline: Duration) -> Result<()> {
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
        // Said outright instead of left to the library's default: the
        // bodies are plain text with accented characters.
        .header(lettre::message::header::ContentType::TEXT_PLAIN)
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
    // One deadline for the WHOLE exchange. The library's own timeout covers
    // connecting, not a server that accepts the connection and then says
    // nothing — which would hold the single delivery task for ever.
    match tokio::time::timeout(deadline, transport.send(email)).await {
        Ok(sent) => {
            sent.context("send SMTP message")?;
            Ok(())
        }
        Err(_) => Err(anyhow::Error::new(SendTimedOut(deadline))),
    }
}

/// The SMTP exchange did not finish within its deadline.
#[derive(Debug)]
struct SendTimedOut(Duration);

impl std::fmt::Display for SendTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the SMTP server did not finish the exchange within {} s", self.0.as_secs())
    }
}

impl std::error::Error for SendTimedOut {}

/// `text` with the SMTP login's secrets cut out — the password as it is,
/// and in the base64 forms it travels in (AUTH PLAIN and AUTH LOGIN). A
/// server's refusal can quote what it was sent, and that text is shown to
/// the admin who ran the test.
pub fn redact_secrets(cfg: &SmtpConfig, text: &str) -> String {
    let password = cfg.password.as_str();
    if password.is_empty() {
        return text.to_string();
    }
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let user = cfg.username.trim();
    let mut out = text.to_string();
    for secret in [
        b64(format!("\0{user}\0{password}").as_bytes()),
        b64(password.as_bytes()),
        password.to_string(),
    ] {
        out = out.replace(&secret, "[redacted]");
    }
    out
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

/// Whether a failed send is worth trying again: only when the SMTP library
/// reports something other than a permanent refusal (a timeout, a dropped
/// connection, a "try later" answer). A message the server refused for good,
/// or one that could not even be built, is not retried.
fn is_retryable(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.is::<SendTimedOut>())
        || err
            .chain()
            .find_map(|e| e.downcast_ref::<lettre::transport::smtp::Error>())
            .is_some_and(|e| !e.is_permanent())
}

/// A message waiting for its turn.
#[derive(Debug)]
struct Waiting {
    /// Not before this moment (a retry's delay; "now" for a new message).
    due: tokio::time::Instant,
    msg: MailMessage,
    /// Sends already tried.
    attempts: u32,
}

/// The delivery task's waiting list and the spacing rules.
///
/// Messages go out in the order they came, except that one whose recipient
/// was written to less than [`RECIPIENT_SPACING`] ago waits and lets others
/// pass; and no two messages leave less than [`GLOBAL_SPACING`] apart.
#[derive(Debug, Default)]
struct Outbox {
    waiting: std::collections::VecDeque<Waiting>,
    last_sent: Option<tokio::time::Instant>,
    last_to: std::collections::HashMap<String, tokio::time::Instant>,
}

impl Outbox {
    fn recipient_key(msg: &MailMessage) -> String {
        msg.to.trim().to_ascii_lowercase()
    }

    /// Queue a message; `false` when the list is full (the message is dropped).
    fn push(&mut self, msg: MailMessage, attempts: u32, due: tokio::time::Instant) -> bool {
        if self.waiting.len() >= MAX_WAITING {
            return false;
        }
        self.waiting.push_back(Waiting { due, msg, attempts });
        true
    }

    /// The earliest moment `w` may leave.
    fn ready_at(&self, w: &Waiting) -> tokio::time::Instant {
        let mut at = w.due;
        if let Some(last) = self.last_sent {
            at = at.max(last + GLOBAL_SPACING);
        }
        if let Some(last) = self.last_to.get(&Self::recipient_key(&w.msg)) {
            at = at.max(*last + RECIPIENT_SPACING);
        }
        at
    }

    /// The first message that may leave now; otherwise when to look again
    /// (`None`: nothing is waiting).
    fn next(&mut self, now: tokio::time::Instant) -> Result<Waiting, Option<tokio::time::Instant>> {
        let ready = self.waiting.iter().position(|w| self.ready_at(w) <= now);
        if let Some(w) = ready.and_then(|i| self.waiting.remove(i)) {
            return Ok(w);
        }
        Err(self.waiting.iter().map(|w| self.ready_at(w)).min())
    }

    /// A send to `msg`'s recipient was just tried. Every attempt counts
    /// for the spacing between messages; only a DELIVERED one starts the
    /// recipient's own spacing — a failed attempt put nothing in their
    /// mailbox, and its retry has a delay of its own.
    fn tried(&mut self, msg: &MailMessage, now: tokio::time::Instant, delivered: bool) {
        self.last_sent = Some(now);
        self.last_to.retain(|_, at| *at + RECIPIENT_SPACING > now);
        if delivered {
            self.last_to.insert(Self::recipient_key(msg), now);
        }
    }
}

pub fn spawn(sink: &MailSink, db: ConfigDb, master_key: MasterKey) -> tokio::task::JoinHandle<()> {
    let rx = sink.take_receiver();
    tokio::spawn(async move {
        let Some(mut rx) = rx else { return };
        let mut outbox = Outbox::default();
        loop {
            let wake = match outbox.next(tokio::time::Instant::now()) {
                Ok(w) => {
                    deliver(&db, &master_key, &mut outbox, w).await;
                    continue;
                }
                Err(wake) => wake,
            };
            // Wait for a new message or for the next one's turn.
            let incoming = match wake {
                Some(at) => tokio::select! {
                    m = rx.recv() => Some(m),
                    _ = tokio::time::sleep_until(at) => None,
                },
                None => Some(rx.recv().await),
            };
            match incoming {
                Some(Some(msg)) => {
                    let (to, subject) = (msg.to.clone(), msg.subject.clone());
                    if !outbox.push(msg, 0, tokio::time::Instant::now()) {
                        tracing::warn!(%to, %subject, "too many e-mails waiting; dropping one");
                    }
                }
                // Every sender is gone (the process is stopping): nothing
                // more will come, and what still waits is not sent.
                Some(None) => {
                    if !outbox.waiting.is_empty() {
                        tracing::warn!(waiting = outbox.waiting.len(), "e-mail queue closed with e-mails still waiting");
                    }
                    return;
                }
                None => {}
            }
        }
    })
}

/// Try one waiting message; put it back for later when the failure may pass.
async fn deliver(db: &ConfigDb, master_key: &MasterKey, outbox: &mut Outbox, mut w: Waiting) {
    let subject = w.msg.subject.clone();
    // Where it goes is settled FIRST: the spacing per recipient and the
    // log lines below must be about the address actually written to.
    let queued_to = w.msg.to.clone();
    let settled = settle_recipient(db, &mut w.msg).await;
    if matches!(settled, Ok(false)) {
        tracing::warn!(%subject, "the account changed while its e-mail waited; not sending it");
        return;
    }
    if w.msg.to != queued_to {
        // The new address may have been written to a moment ago: wait its
        // turn like any other message to it. Not an attempt.
        let ready = outbox.ready_at(&w);
        if ready > tokio::time::Instant::now() {
            let attempts = w.attempts;
            if !outbox.push(w.msg, attempts, ready) {
                tracing::warn!(%subject, "too many e-mails waiting; giving up on one");
            }
            return;
        }
    }
    let to = w.msg.to.clone();
    // (may it pass?, the error)
    let result = match load_config(db, master_key).await {
        Ok(cfg) if !cfg.enabled => {
            tracing::warn!(%to, %subject, "e-mail was switched off; dropping a waiting e-mail");
            return;
        }
        // The error is kept as TEXT with the login's secrets cut out (a
        // server may quote back what it was sent): it only goes to the log.
        Ok(cfg) => match settled {
            Ok(_) => send_now(&cfg, &w.msg)
                .await
                .map_err(|e| (is_retryable(&e), redact_secrets(&cfg, &format!("{e:#}")))),
            // The account could not be read just now: that may pass.
            Err(e) => Err((true, format!("read the account: {e:#}"))),
        },
        // The settings could not be read just now: that may pass.
        Err(e) => Err((true, format!("load SMTP settings: {e:#}"))),
    };
    let now = tokio::time::Instant::now();
    outbox.tried(&w.msg, now, result.is_ok());
    let Err((may_pass, err)) = result else { return };
    let attempts = w.attempts + 1;
    if may_pass && attempts < MAX_ATTEMPTS {
        let wait = RETRY_DELAYS[(attempts as usize - 1).min(RETRY_DELAYS.len() - 1)];
        tracing::warn!(%to, %subject, attempts, retry_in_secs = wait.as_secs(), error = %err,
            "SMTP delivery failed; will try again");
        if !outbox.push(w.msg, attempts, now + wait) {
            tracing::warn!(%to, %subject, "too many e-mails waiting; giving up on one");
        }
    } else {
        tracing::warn!(%to, %subject, attempts, error = %err, "SMTP delivery failed; e-mail lost");
    }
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

    fn mail(to: &str) -> MailMessage {
        MailMessage { to: to.into(), subject: "s".into(), body: "b".into(), follows: None }
    }

    /// Two messages to one address leave a minute apart; a message to
    /// someone else passes in between, after the short global pause.
    #[test]
    fn outbox_spaces_messages_per_recipient_and_globally() {
        let t0 = tokio::time::Instant::now();
        let mut ob = Outbox::default();
        assert!(ob.push(mail("ana@example.org"), 0, t0));
        assert!(ob.push(mail("Ana@Example.org "), 0, t0));
        assert!(ob.push(mail("bia@example.org"), 0, t0));

        let first = ob.next(t0).expect("first leaves at once");
        assert_eq!(first.msg.to, "ana@example.org");
        ob.tried(&first.msg, t0, true);

        // Nothing may leave yet: the global pause.
        assert_eq!(ob.next(t0).unwrap_err(), Some(t0 + GLOBAL_SPACING));
        // After it, the message to the OTHER address goes first.
        let t1 = t0 + GLOBAL_SPACING;
        let second = ob.next(t1).expect("other recipient passes");
        assert_eq!(second.msg.to, "bia@example.org");
        ob.tried(&second.msg, t1, true);

        // The second message to the first address waits its full minute.
        assert_eq!(ob.next(t1 + GLOBAL_SPACING).unwrap_err(), Some(t0 + RECIPIENT_SPACING));
        let third = ob.next(t0 + RECIPIENT_SPACING).expect("same recipient, a minute later");
        assert_eq!(third.msg.to, "Ana@Example.org ");
        ob.tried(&third.msg, t0 + RECIPIENT_SPACING, true);
        assert_eq!(ob.next(t0 + RECIPIENT_SPACING).unwrap_err(), None);
    }

    /// A retry is not offered before its delay, and the list is bounded.
    #[test]
    fn outbox_honours_retry_delay_and_its_bound() {
        let t0 = tokio::time::Instant::now();
        let mut ob = Outbox::default();
        assert!(ob.push(mail("ana@example.org"), 1, t0 + RETRY_DELAYS[0]));
        assert_eq!(ob.next(t0).unwrap_err(), Some(t0 + RETRY_DELAYS[0]));
        assert_eq!(ob.next(t0 + RETRY_DELAYS[0]).unwrap().attempts, 1);

        for i in 0..MAX_WAITING {
            assert!(ob.push(mail(&format!("u{i}@example.org")), 0, t0));
        }
        assert!(!ob.push(mail("one-too-many@example.org"), 0, t0));
    }

    /// A full queue says so instead of dropping silently.
    #[tokio::test]
    async fn a_full_queue_reports_the_message_was_not_queued() {
        let sink = MailSink::default();
        for _ in 0..QUEUE_DEPTH {
            assert!(sink.send(mail("ana@example.org")));
        }
        assert!(!sink.send(mail("ana@example.org")));
    }

    /// Only failures that may pass are tried again.
    #[test]
    fn only_passing_failures_are_retried() {
        assert!(!is_retryable(&anyhow!("SMTP host or sender address is missing")));
        assert!(is_retryable(&anyhow::Error::new(SendTimedOut(SEND_DEADLINE)).context("send")));
    }

    /// A server that accepts the connection and never speaks does not hold
    /// the delivery task: the exchange has a deadline, and missing it is a
    /// failure that may pass.
    #[tokio::test]
    async fn a_silent_server_is_given_up_on() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket); // accepted, kept open, never answered
            }
        });
        let cfg = SmtpConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            tls: SmtpTls::None,
            from: "portal@example.org".into(),
            ..SmtpConfig::default()
        };
        let started = std::time::Instant::now();
        let err = send_with_deadline(&cfg, &mail("ana@example.org"), Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(is_retryable(&err), "{err:#}");
    }

    /// A failed attempt does not start the recipient's spacing: its retry
    /// leaves when its own delay is over (30 s), not a minute later.
    #[test]
    fn a_failed_attempt_is_retried_after_its_own_delay() {
        let t0 = tokio::time::Instant::now();
        let mut ob = Outbox::default();
        assert!(ob.push(mail("ana@example.org"), 0, t0));
        let w = ob.next(t0).unwrap();
        ob.tried(&w.msg, t0, false);
        assert!(ob.push(w.msg, 1, t0 + RETRY_DELAYS[0]));
        assert_eq!(ob.next(t0).unwrap_err(), Some(t0 + RETRY_DELAYS[0]));
        assert!(RETRY_DELAYS[0] < RECIPIENT_SPACING);
        // Delivered this time: now the recipient's spacing starts.
        let w = ob.next(t0 + RETRY_DELAYS[0]).unwrap();
        ob.tried(&w.msg, t0 + RETRY_DELAYS[0], true);
        assert!(ob.push(mail("ana@example.org"), 0, t0));
        assert_eq!(ob.next(t0 + RETRY_DELAYS[0]).unwrap_err(), Some(t0 + RETRY_DELAYS[0] + RECIPIENT_SPACING));
    }

    /// A queued first password is checked against its account when it is
    /// sent: it follows a corrected address, and is dropped when the
    /// password was replaced, the address removed or the account deleted.
    #[tokio::test]
    async fn a_first_password_follows_its_account() {
        use crate::db::users;
        let db = ConfigDb::Sqlite(crate::db::open_memory().await.unwrap());
        users::create(&db, "root", "StartPass1!", crate::auth::Role::Admin, false, &[], None).await.unwrap();
        users::create(&db, "nina", "FirstPass1!", crate::auth::Role::Viewer, true, &[], None).await.unwrap();
        users::update_profile(&db, "nina", None, Some("nnia@example.org"), None, None).await.unwrap();
        let (id, hash) = users::id_and_password_hash(&db, "nina").await.unwrap().unwrap();
        let queued = || MailMessage {
            follows: Some(AccountMail::new(id.clone(), &hash)),
            ..mail("nnia@example.org")
        };

        // Nothing changed: sent where it was addressed.
        let mut msg = queued();
        assert!(settle_recipient(&db, &mut msg).await.unwrap());
        assert_eq!(msg.to, "nnia@example.org");
        // A message that follows no account is never touched.
        let mut plain = mail("someone@example.org");
        assert!(settle_recipient(&db, &mut plain).await.unwrap());
        assert_eq!(plain.to, "someone@example.org");

        // The typo in the address is fixed while the message waits.
        users::update_profile(&db, "nina", None, Some("Nina@Example.org"), None, None).await.unwrap();
        let mut msg = queued();
        assert!(settle_recipient(&db, &mut msg).await.unwrap());
        assert_eq!(msg.to, "nina@example.org");

        // The address is removed: nowhere to send it.
        users::update_profile(&db, "nina", None, None, None, None).await.unwrap();
        assert!(!settle_recipient(&db, &mut queued()).await.unwrap());
        users::update_profile(&db, "nina", None, Some("nina@example.org"), None, None).await.unwrap();
        assert!(settle_recipient(&db, &mut queued()).await.unwrap());

        // A role change is not a password change: still sent.
        users::set_role(&db, "nina", crate::auth::Role::Editor, None).await.unwrap();
        assert!(settle_recipient(&db, &mut queued()).await.unwrap());

        // The first password expired: it would be refused at sign-in.
        let pool = match &db { ConfigDb::Sqlite(p) => p.clone(), _ => unreachable!() };
        sqlx::query("UPDATE users SET initial_password_expires_at = ? WHERE id = ?")
            .bind(chrono::Utc::now() - chrono::Duration::hours(1))
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!settle_recipient(&db, &mut queued()).await.unwrap());
        sqlx::query("UPDATE users SET initial_password_expires_at = NULL WHERE id = ?")
            .bind(&id).execute(&pool).await.unwrap();
        assert!(settle_recipient(&db, &mut queued()).await.unwrap());

        // The password is replaced: the queued one no longer works.
        users::set_password(&db, "nina", "OtherPass2!", true, None).await.unwrap();
        assert!(!settle_recipient(&db, &mut queued()).await.unwrap());

        // The same username deleted and created again is another account.
        users::delete(&db, "nina", None).await.unwrap();
        users::create(&db, "nina", "FirstPass1!", crate::auth::Role::Viewer, true, &[], None).await.unwrap();
        users::update_profile(&db, "nina", None, Some("other@example.org"), None, None).await.unwrap();
        assert!(!settle_recipient(&db, &mut queued()).await.unwrap());

        // The account is deleted.
        users::delete(&db, "nina", None).await.unwrap();
        assert!(!settle_recipient(&db, &mut queued()).await.unwrap());
    }

    /// A message whose address was corrected waits the corrected
    /// address's turn — it is put back, not sent two seconds after another
    /// message to the same person, and that is not counted as an attempt.
    #[tokio::test]
    async fn a_corrected_address_keeps_the_recipient_spacing() {
        use crate::db::users;
        let db = ConfigDb::Sqlite(crate::db::open_memory().await.unwrap());
        let key = MasterKey::default();
        users::create(&db, "nina", "FirstPass1!", crate::auth::Role::Viewer, true, &[], None).await.unwrap();
        users::update_profile(&db, "nina", None, Some("nina@example.org"), None, None).await.unwrap();
        let (id, hash) = users::id_and_password_hash(&db, "nina").await.unwrap().unwrap();

        let now = tokio::time::Instant::now();
        let mut outbox = Outbox::default();
        // Something was just delivered to the right address.
        outbox.tried(&mail("nina@example.org"), now, true);
        let waiting = Waiting {
            due: now,
            msg: MailMessage { follows: Some(AccountMail::new(id, &hash)), ..mail("nnia@example.org") },
            attempts: 0,
        };
        deliver(&db, &key, &mut outbox, waiting).await;

        let back = outbox.waiting.front().expect("put back to wait");
        assert_eq!(back.msg.to, "nina@example.org");
        assert_eq!(back.attempts, 0);
        assert!(outbox.ready_at(back) >= now + RECIPIENT_SPACING);
    }

    /// What a server quotes back is cut out of a failure reason.
    #[test]
    fn secrets_are_cut_out_of_a_failure_reason() {
        let cfg = SmtpConfig {
            username: "mailer".into(),
            password: zeroize::Zeroizing::new("s3cr3t+".to_string()),
            has_password: true,
            ..SmtpConfig::default()
        };
        let plain = base64::engine::general_purpose::STANDARD.encode("\0mailer\0s3cr3t+");
        let login = base64::engine::general_purpose::STANDARD.encode("s3cr3t+");
        let text = format!("535 bad credentials: {plain} / {login} / s3cr3t+ for mailer");
        let out = redact_secrets(&cfg, &text);
        assert!(!out.contains("s3cr3t") && !out.contains(&plain) && !out.contains(&login), "{out}");
        assert!(out.contains("535 bad credentials") && out.contains("for mailer"));
        // No password stored: the text is left alone.
        assert_eq!(redact_secrets(&SmtpConfig::default(), &text), text);
    }

    /// The settings are read together, and e-mail counts as on only when
    /// switched on AND complete.
    #[tokio::test]
    async fn config_is_loaded_in_one_read_and_needs_every_part() {
        let db = ConfigDb::Sqlite(crate::db::open_memory().await.unwrap());
        let key = MasterKey::parse(&"ab".repeat(32)).unwrap();
        assert!(!is_enabled(&db).await);
        let cfg = load_config(&db, &key).await.unwrap();
        assert!(!cfg.enabled && cfg.port == 587 && cfg.tls == SmtpTls::StartTls);

        let enc = encrypt_secret(&key, "pw").unwrap();
        settings::set_many(
            &db,
            &[
                (settings::SMTP_ENABLED, "true"),
                (settings::SMTP_HOST, "relay.example.org"),
                (settings::SMTP_PORT, "2525"),
                (settings::SMTP_TLS, "tls"),
                (settings::SMTP_TLS_ACCEPT_INVALID_CERTS, "true"),
                (settings::SMTP_FROM, "portal@example.org"),
                (settings::SMTP_PASSWORD_ENC, &enc),
            ],
            Some("root"),
        )
        .await
        .unwrap();
        // No public address yet: not enabled.
        assert!(!is_enabled(&db).await);
        settings::set(&db, settings::SMTP_PUBLIC_URL, "https://portal.example.org", None)
            .await
            .unwrap();
        assert!(is_enabled(&db).await);

        let cfg = load_config(&db, &key).await.unwrap();
        assert!(cfg.enabled && cfg.accept_invalid_certs && cfg.has_password);
        assert_eq!((cfg.host.as_str(), cfg.port, cfg.tls), ("relay.example.org", 2525, SmtpTls::Tls));
        assert_eq!(cfg.password.as_str(), "pw");
    }
}
