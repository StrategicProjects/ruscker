//! Admin **System** tab (#766) — a read-only diagnostic of the running
//! server's config + runtime state, plus the one operational control
//! that belongs here: the **alert webhook** (#930 — URL + send-test).
//! Restarting stays an operator/systemd action, not an in-app button —
//! the page just shows the command. Admin-only.

use askama::Template;
use axum::{
    extract::{Form, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use serde::Deserialize;

use crate::auth::{RequireAdmin, Role};
use crate::i18n::{Locale, Locales};
use crate::theme::Theme;
use crate::AppState;

use super::KpiMetric;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/system", get(index))
        .route("/admin/system/alerts", post(save_alerts))
        .route("/admin/system/alerts/test", post(test_alert))
        .route("/admin/system/smtp", post(save_smtp))
        .route("/admin/system/smtp/test", post(test_smtp))
}

#[derive(Template)]
#[template(path = "admin/system.html")]
struct SystemPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    role: Role,
    /// Ruscker version (`CARGO_PKG_VERSION`).
    version: &'static str,
    /// Mount prefix, or `/` at the root.
    base_path: String,
    /// Configured listen address (`bind-address:port`; `--bind` may
    /// override it at launch).
    bind: String,
    /// Docker backend wired in?
    docker_connected: bool,
    /// Docker daemon version, when readable.
    docker_version: Option<String>,
    /// `none` | `sqlite` | `postgres`.
    db_kind: &'static str,
    /// Effective catalog size (DB ∪ YAML).
    spec_count: usize,
    /// Running replicas across all specs right now.
    replica_count: usize,
    /// `server.useForwardHeaders` trust (drives Secure cookie + XFF).
    forward_headers: bool,
    /// `proxy.metrics-enabled` (the unauthenticated `/metrics`).
    metrics_enabled: bool,
    /// HA leader (always true on a single node).
    is_leader: bool,
    /// Graceful-shutdown drain in progress.
    draining: bool,
    /// Alert webhook URL from the settings table (#930); empty = off.
    webhook_url: String,
    /// SMTP & self-service access settings.
    smtp_enabled: bool,
    smtp_host: String,
    smtp_port: u16,
    smtp_tls: &'static str,
    smtp_accept_invalid_certs: bool,
    smtp_from: String,
    smtp_username: String,
    smtp_has_password: bool,
    smtp_public_url: String,
    smtp_welcome_notice: String,
    access_requests_enabled: bool,
    master_key_configured: bool,
    /// "" | "alerts-saved" | "alerts-bad-url" | "alerts-test" |
    /// "alerts-no-url" | "smtp-saved" | "smtp-bad-url" | "smtp-bad-port" |
    /// "smtp-no-key" | "smtp-test-ok" | "smtp-test-fail" | "smtp-disabled" |
    /// "smtp-saved-cert-cleared"
    flash: &'static str,
    /// Why the test e-mail failed, as the SMTP library reported it. Only on
    /// the response to a failed test.
    smtp_test_error: Option<String>,
}

impl SystemPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    /// KPI band (#1055): the handful of facts an operator scans first —
    /// the detail table below keeps everything else.
    fn kpis(&self) -> [KpiMetric; 5] {
        let docker = match (&self.docker_connected, &self.docker_version) {
            (true, Some(v)) => v.clone(),
            (true, None) => self.t("admin-system-yes"),
            (false, _) => self.t("admin-system-no"),
        };
        [
            KpiMetric::new("ti-tag", "admin-system-kpi-version", self.version),
            KpiMetric::new("ti-apps", "admin-system-kpi-specs", self.spec_count),
            KpiMetric::new("ti-box", "admin-system-kpi-replicas", self.replica_count),
            KpiMetric::new("ti-package", "admin-system-kpi-docker", docker),
            KpiMetric::new("ti-database", "admin-system-kpi-db", self.db_kind),
        ]
    }
}

#[derive(Debug, Deserialize)]
struct SystemQuery {
    flash: Option<String>,
}

async fn index(
    admin: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(q): Query<SystemQuery>,
) -> Response {
    let flash = match q.flash.as_deref() {
        Some("alerts-saved") => "alerts-saved",
        Some("alerts-bad-url") => "alerts-bad-url",
        Some("alerts-test") => "alerts-test",
        Some("alerts-no-url") => "alerts-no-url",
        Some("smtp-saved") => "smtp-saved",
        Some("smtp-saved-host-changed") => "smtp-saved-host-changed",
        Some("smtp-stale") => "smtp-stale",
        Some("smtp-bad-url") => "smtp-bad-url",
        Some("smtp-bad-port") => "smtp-bad-port",
        Some("smtp-bad-from") => "smtp-bad-from",
        Some("smtp-no-key") => "smtp-no-key",
        Some("smtp-test-ok") => "smtp-test-ok",
        Some("smtp-test-fail") => "smtp-test-fail",
        Some("smtp-disabled") => "smtp-disabled",
        _ => "",
    };
    render_page(&admin, &state, loc, theme, flash, None).await
}

/// The System page. `smtp_test_error` is the reason of a failed test
/// e-mail, shown on the response to that test only.
async fn render_page(
    admin: &RequireAdmin,
    state: &AppState,
    loc: Locale,
    theme: Theme,
    flash: &'static str,
    smtp_test_error: Option<String>,
) -> Response {
    let (docker_connected, docker_version) = match state.backend.as_ref() {
        Some(b) => (true, b.backend_version().await.ok().flatten()),
        None => (false, None),
    };
    let db_kind = match state.db.as_ref() {
        None => "none",
        Some(crate::db::ConfigDb::Sqlite(_)) => "sqlite",
        Some(crate::db::ConfigDb::Postgres(_)) => "postgres",
    };
    let spec_count = crate::catalog::effective_specs_cached(state)
        .await
        .len();
    let replica_count = state.replicas.read().await.all().count();
    let base_path = if state.base_path.is_empty() {
        "/".to_string()
    } else {
        state.base_path.to_string()
    };
    let webhook_url = match state.db.as_ref() {
        Some(db) => crate::db::settings::get(db, crate::db::settings::ALERT_WEBHOOK_URL)
            .await
            .ok()
            .flatten()
            .unwrap_or_default(),
        None => String::new(),
    };
    let smtp_cfg = match state.db.as_ref() {
        Some(db) => crate::mailer::load_config(db, &state.master_key)
            .await
            .unwrap_or_default(),
        None => crate::mailer::SmtpConfig::default(),
    };
    let access_requests_enabled = match state.db.as_ref() {
        Some(db) => crate::db::settings::get(db, crate::db::settings::ACCESS_REQUESTS_ENABLED)
            .await
            .ok()
            .flatten()
            .is_some_and(|v| v == "true"),
        None => false,
    };

    let page = SystemPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "system",
        role: admin.role,
        version: crate::APP_VERSION,
        base_path,
        bind: format!(
            "{}:{}",
            state.config.proxy.bind_address, state.config.proxy.port
        ),
        docker_connected,
        docker_version,
        db_kind,
        spec_count,
        replica_count,
        forward_headers: crate::routes::proxy::forward_headers_trusted(&state.config.server),
        metrics_enabled: state.config.proxy.metrics_enabled,
        is_leader: state.leader.is_leader().await,
        draining: state
            .draining
            .load(std::sync::atomic::Ordering::Relaxed),
        webhook_url,
        smtp_enabled: smtp_cfg.enabled,
        smtp_host: smtp_cfg.host,
        smtp_port: smtp_cfg.port,
        smtp_tls: smtp_cfg.tls.as_str(),
        smtp_accept_invalid_certs: smtp_cfg.accept_invalid_certs,
        smtp_from: smtp_cfg.from,
        smtp_username: smtp_cfg.username,
        smtp_has_password: smtp_cfg.has_password,
        smtp_public_url: smtp_cfg.public_url,
        smtp_welcome_notice: smtp_cfg.welcome_notice,
        access_requests_enabled,
        master_key_configured: state.master_key.is_configured(),
        flash,
        smtp_test_error,
    };
    super::render(&page).into_response()
}

#[derive(Debug, Deserialize)]
struct AlertsForm {
    #[serde(default)]
    webhook_url: String,
}

/// Accept empty (webhook off) or an absolute `http(s)://` URL. Nothing
/// fancier — the send-test button is the real validation.
fn webhook_url_acceptable(url: &str) -> bool {
    url.is_empty() || url.starts_with("https://") || url.starts_with("http://")
}

async fn save_alerts(
    admin: RequireAdmin,
    State(state): State<AppState>,
    Form(form): Form<AlertsForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let url = form.webhook_url.trim();
    if !webhook_url_acceptable(url) {
        return Redirect::to("/admin/system?flash=alerts-bad-url").into_response();
    }
    if let Err(e) = crate::db::settings::set(
        db,
        crate::db::settings::ALERT_WEBHOOK_URL,
        url,
        Some(admin.actor()),
    )
    .await
    {
        tracing::error!(error = ?e, "save alert webhook failed");
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
    }
    Redirect::to("/admin/system?flash=alerts-saved").into_response()
}

async fn test_alert(
    admin: RequireAdmin,
    State(state): State<AppState>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let configured = crate::db::settings::get(db, crate::db::settings::ALERT_WEBHOOK_URL)
        .await
        .ok()
        .flatten()
        .is_some_and(|u| !u.trim().is_empty());
    if !configured {
        return Redirect::to("/admin/system?flash=alerts-no-url").into_response();
    }
    state.alerts.notify(crate::alerts::AlertEvent {
        kind: crate::alerts::AlertKind::Test,
        spec: "-".to_string(),
        replica: None,
        message: format!("test alert sent by {}", admin.actor()),
    });
    Redirect::to("/admin/system?flash=alerts-test").into_response()
}

#[derive(Debug, Deserialize)]
struct SmtpForm {
    #[serde(default)]
    smtp_enabled: Option<String>,
    #[serde(default)]
    smtp_host: String,
    #[serde(default)]
    smtp_port: String,
    #[serde(default)]
    smtp_tls: String,
    #[serde(default)]
    smtp_accept_invalid_certs: Option<String>,
    #[serde(default)]
    smtp_from: String,
    #[serde(default)]
    smtp_username: String,
    #[serde(default)]
    smtp_password: String,
    #[serde(default)]
    smtp_clear_password: Option<String>,
    #[serde(default)]
    smtp_public_url: String,
    #[serde(default)]
    smtp_welcome_notice: String,
    #[serde(default)]
    access_requests_enabled: Option<String>,
}

async fn save_smtp(
    admin: RequireAdmin,
    State(state): State<AppState>,
    Form(form): Form<SmtpForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let port_str = form.smtp_port.trim();
    let port: u16 = if port_str.is_empty() {
        587
    } else {
        match port_str.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return Redirect::to("/admin/system?flash=smtp-bad-port").into_response(),
        }
    };
    let public_url = form.smtp_public_url.trim().trim_end_matches('/');
    if !crate::mailer::is_valid_public_url(public_url, &state.base_path) {
        return Redirect::to("/admin/system?flash=smtp-bad-url").into_response();
    }

    // E-mail cannot be switched on without the address its links point to.
    if form.smtp_enabled.is_some() && public_url.is_empty() {
        return Redirect::to("/admin/system?flash=smtp-bad-url").into_response();
    }
    // …nor without a server and a sender.
    if form.smtp_enabled.is_some()
        && (form.smtp_host.trim().is_empty() || form.smtp_from.trim().is_empty())
    {
        return Redirect::to("/admin/system?flash=smtp-disabled").into_response();
    }
    // The sender must be a plain mailbox the SMTP library can parse — find
    // out here, not at the first message.
    let from = form.smtp_from.trim();
    if !from.is_empty() && from.parse::<lettre::message::Mailbox>().is_err() {
        return Redirect::to("/admin/system?flash=smtp-bad-from").into_response();
    }

    let actor = Some(admin.actor());
    let enabled = if form.smtp_enabled.is_some() { "true" } else { "false" };
    let access_req = if form.access_requests_enabled.is_some() {
        "true"
    } else {
        "false"
    };
    let tls = crate::mailer::SmtpTls::parse(&form.smtp_tls).as_str();

    if !form.smtp_password.is_empty() && !state.master_key.is_configured() {
        return Redirect::to("/admin/system?flash=smtp-no-key").into_response();
    }

    let host = form.smtp_host.trim();
    // The certificate exception and the stored password belong to ONE
    // server. When the server changes, neither follows it: the exception is
    // ticked again, knowingly, and the password is typed again. Otherwise
    // whoever holds an Admin session could point the form at a server of
    // their own and be handed a password the admin never shows.
    // A failed read refuses the save: guessing "nothing was stored" here
    // would carry both over. And the save below goes through only while
    // these five still hold what is read here — two admins saving at once
    // cannot end with the server of one and the password of the other.
    const WATCHED: [&str; 5] = [
        crate::db::settings::SMTP_HOST,
        crate::db::settings::SMTP_TLS_ACCEPT_INVALID_CERTS,
        crate::db::settings::SMTP_PASSWORD_ENC,
        crate::db::settings::SMTP_PORT,
        crate::db::settings::SMTP_TLS,
    ];
    let stored = match crate::db::settings::get_many(db, &WATCHED).await {
        Ok(stored) => stored,
        Err(e) => {
            tracing::error!(error = ?e, "read smtp settings before saving failed");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let stored_host = stored
        .get(crate::db::settings::SMTP_HOST)
        .map(|h| h.trim())
        .unwrap_or_default();
    let had_exception = stored
        .get(crate::db::settings::SMTP_TLS_ACCEPT_INVALID_CERTS)
        .is_some_and(|v| v == "true");
    let host_changed = !stored_host.eq_ignore_ascii_case(host);
    let cert_cleared =
        host_changed && had_exception && form.smtp_accept_invalid_certs.is_some();
    let accept_invalid = form.smtp_accept_invalid_certs.is_some() && !cert_cleared;
    let had_password = stored
        .get(crate::db::settings::SMTP_PASSWORD_ENC)
        .is_some_and(|v| !v.is_empty());
    // The password was given to one destination at one level of protection:
    // server, port, TLS mode, certificate checked. Any of those changing —
    // not only the name — asks for it again.
    let stored_port = stored
        .get(crate::db::settings::SMTP_PORT)
        .and_then(|p| p.trim().parse::<u16>().ok())
        .unwrap_or(587);
    let stored_tls = crate::mailer::SmtpTls::parse(
        stored.get(crate::db::settings::SMTP_TLS).map(String::as_str).unwrap_or_default(),
    )
    .as_str();
    let destination_changed = host_changed
        || stored_port != port
        || stored_tls != tls
        || (accept_invalid && !had_exception);
    let password_dropped = destination_changed
        && had_password
        && form.smtp_password.is_empty()
        && form.smtp_clear_password.is_none();

    // The new password (or its removal) is saved WITH the rest.
    let password_enc = if form.smtp_clear_password.is_some() || password_dropped {
        Some(String::new())
    } else if !form.smtp_password.is_empty() {
        match crate::mailer::encrypt_secret(&state.master_key, &form.smtp_password) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::error!(error = ?e, "encrypt smtp password failed");
                return Redirect::to("/admin/system?flash=smtp-no-key").into_response();
            }
        }
    } else {
        None
    };

    let port = port.to_string();
    let accept_invalid = accept_invalid.to_string();
    let username = form.smtp_username.trim();
    let notice = form.smtp_welcome_notice.trim();
    let mut pairs: Vec<(&str, &str)> = vec![
        (crate::db::settings::SMTP_ENABLED, enabled),
        (crate::db::settings::SMTP_HOST, host),
        (crate::db::settings::SMTP_PORT, &port),
        (crate::db::settings::SMTP_TLS, tls),
        (crate::db::settings::SMTP_TLS_ACCEPT_INVALID_CERTS, &accept_invalid),
        (crate::db::settings::SMTP_FROM, from),
        (crate::db::settings::SMTP_USERNAME, username),
        (crate::db::settings::SMTP_PUBLIC_URL, public_url),
        (crate::db::settings::SMTP_WELCOME_NOTICE, notice),
        (crate::db::settings::ACCESS_REQUESTS_ENABLED, access_req),
    ];
    if let Some(enc) = password_enc.as_deref() {
        pairs.push((crate::db::settings::SMTP_PASSWORD_ENC, enc));
    }
    // ONE transaction: the server, its login, its password and its
    // certificate exception are saved together or not at all, so a message
    // is never sent with parts of two configurations.
    match crate::db::settings::set_many_if_unchanged(db, &pairs, actor, &WATCHED, &stored).await {
        Ok(true) => {}
        // Someone else saved these settings since this form's decision was
        // taken: nothing was written; the page shows what is stored now.
        Ok(false) => return Redirect::to("/admin/system?flash=smtp-stale").into_response(),
        Err(e) => {
            tracing::error!(error = ?e, "save smtp settings failed");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    }

    if cert_cleared || password_dropped {
        return Redirect::to("/admin/system?flash=smtp-saved-host-changed").into_response();
    }
    Redirect::to("/admin/system?flash=smtp-saved").into_response()
}

#[derive(Debug, Deserialize)]
struct SmtpTestForm {
    #[serde(default)]
    test_to: String,
}

async fn test_smtp(
    admin: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Form(form): Form<SmtpTestForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let cfg = match crate::mailer::load_config(db, &state.master_key).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = ?e, "load smtp config for test failed");
            return Redirect::to("/admin/system?flash=smtp-test-fail").into_response();
        }
    };
    if !cfg.enabled || cfg.host.trim().is_empty() || cfg.from.trim().is_empty() {
        return Redirect::to("/admin/system?flash=smtp-disabled").into_response();
    }
    let to = form.test_to.trim();
    if to.is_empty() {
        return Redirect::to("/admin/system?flash=smtp-test-fail").into_response();
    }
    let mut args = fluent_bundle::FluentArgs::new();
    args.set("actor", admin.actor().to_string());
    let msg = crate::mailer::MailMessage {
        to: to.to_string(),
        subject: state.locales.t(loc, "mail-smtp-test-subject", None),
        body: state.locales.t(loc, "mail-smtp-test-body", Some(&args)),
        follows: None,
    };
    match crate::mailer::send_now(&cfg, &msg).await {
        Ok(()) => Redirect::to("/admin/system?flash=smtp-test-ok").into_response(),
        Err(e) => {
            // The reason goes on the page (an Admin asked for this test and
            // is the one who can fix the settings), not only to the log. A
            // server may quote back what it was sent: the login's secrets
            // are cut out of the text first, for the page and for the log.
            let reason = crate::mailer::redact_secrets(&cfg, &format!("{e:#}"));
            tracing::warn!(error = %reason, "smtp test send failed");
            let reason: String = reason.chars().take(MAX_TEST_ERROR_CHARS).collect();
            let mut resp =
                render_page(&admin, &state, loc, theme, "smtp-test-fail", Some(reason)).await;
            // Answered in place (no redirect), so mark it as not to be kept.
            resp.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            );
            resp
        }
    }
}

/// Longest failure reason shown after a failed test e-mail.
const MAX_TEST_ERROR_CHARS: usize = 600;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_validation() {
        assert!(webhook_url_acceptable(""));
        assert!(webhook_url_acceptable("https://hooks.slack.com/x"));
        assert!(webhook_url_acceptable("http://10.0.0.5:9000/hook"));
        assert!(!webhook_url_acceptable("ftp://nope"));
        assert!(!webhook_url_acceptable("hooks.slack.com/x"));
        assert!(!webhook_url_acceptable("javascript:alert(1)"));
    }
}
