//! Self-service password recovery (`/admin/forgot-password`,
//! `/admin/reset-password`) and welcome e-mail helper.

use askama::Template;
use axum::{
    extract::{Form, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use chrono::Duration;
use serde::Deserialize;

use crate::auth::Role;
use crate::db;
use crate::i18n::{Locale, Locales};
use crate::mailer::{portal_link, MailMessage};
use crate::theme::Theme;
use crate::AppState;

const RESET_TOKEN_TTL_MINS: i64 = 30;
const RESET_COOLDOWN_MINS: i64 = 3;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/forgot-password", get(forgot_form).post(forgot_submit))
        .route("/admin/reset-password", get(reset_form).post(reset_submit))
}

#[derive(Template)]
#[template(path = "admin/forgot_password.html")]
struct ForgotPasswordPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    base: std::sync::Arc<str>,
    brand_title: String,
    brand_logo: Option<String>,
    theme_style: String,
    layout: &'static str,
    side_image: Option<String>,
    sent: bool,
    error: &'static str,
}

impl ForgotPasswordPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

#[derive(Template)]
#[template(path = "admin/reset_password.html")]
struct ResetPasswordPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    base: std::sync::Arc<str>,
    brand_title: String,
    brand_logo: Option<String>,
    theme_style: String,
    layout: &'static str,
    side_image: Option<String>,
    token: String,
    valid: bool,
    done: bool,
    error: &'static str,
}

impl ResetPasswordPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

fn no_store_html(html: String) -> Response {
    let mut resp = Html(html).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    resp
}

async fn smtp_ready(state: &AppState) -> bool {
    let Some(db) = state.db.as_ref() else {
        return false;
    };
    crate::mailer::is_enabled(db).await
}

async fn forgot_form(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    if !smtp_ready(&state).await {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    }
    let brand = super::landing::portal_brand(&state, loc).await;
    let page = ForgotPasswordPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        brand_title: brand.title,
        brand_logo: brand.logo_src,
        theme_style: brand.theme_style,
        layout: brand.login_layout,
        side_image: brand.login_image_src,
        sent: false,
        error: "",
    };
    match page.render() {
        Ok(s) => Html(s).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ForgotForm {
    #[serde(default)]
    identifier: String,
}

/// Longest identifier the recovery form looks up (an e-mail address is at
/// most 254 bytes; usernames are shorter).
const MAX_IDENTIFIER_CHARS: usize = 254;

async fn forgot_submit(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    headers: HeaderMap,
    peer: crate::routes::proxy::MaybePeer,
    Form(form): Form<ForgotForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    };
    if !crate::mailer::is_enabled(db).await {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    }

    let client = crate::activity::ClientInfo::from_request(&state, &headers, peer.0.as_ref());
    let address = crate::activity::address_bucket(client.ip.as_deref());
    let identifier = form.identifier.trim();

    // Longer than any username or e-mail address can be: no account has it.
    // Answered like any other submission, without keeping or looking up the
    // text — the form's budget is keyed by identifier, and nothing
    // unauthenticated should make the portal hold an arbitrarily long one.
    if identifier.chars().count() > MAX_IDENTIFIER_CHARS || identifier.contains('\0') {
        return forgot_sent_page(&state, loc, theme).await;
    }

    if identifier.is_empty() {
        let brand = super::landing::portal_brand(&state, loc).await;
        let page = ForgotPasswordPage {
            locale: loc,
            theme,
            locales: &state.locales,
            locales_all: &Locale::ALL,
            base: state.base_path.clone(),
            brand_title: brand.title,
            brand_logo: brand.logo_src,
            theme_style: brand.theme_style,
            layout: brand.login_layout,
            side_image: brand.login_image_src,
            sent: false,
            error: "empty",
        };
        return match page.render() {
            Ok(s) => (StatusCode::BAD_REQUEST, Html(s)).into_response(),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
        };
    }

    // The form's OWN budget (per identifier, per address, in total), apart
    // from the sign-in throttle: asking for links must not use up what
    // people need to sign in.
    if let Err(wait) = state.public_forms.recovery.admit(identifier, &address) {
        let brand = super::landing::portal_brand(&state, loc).await;
        let page = ForgotPasswordPage {
            locale: loc,
            theme,
            locales: &state.locales,
            locales_all: &Locale::ALL,
            base: state.base_path.clone(),
            brand_title: brand.title,
            brand_logo: brand.logo_src,
            theme_style: brand.theme_style,
            layout: brand.login_layout,
            side_image: brand.login_image_src,
            sent: false,
            error: "too-many",
        };
        let mut resp = match page.render() {
            Ok(s) => (StatusCode::TOO_MANY_REQUESTS, Html(s)).into_response(),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
        };
        let secs = wait.as_secs().max(1);
        if let Ok(v) = secs.to_string().parse() {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    // Everything that depends on WHETHER the account exists — looking it
    // up, issuing the link, writing the message — happens after the answer,
    // in a task of its own. The answer is the same page either way, and now
    // it also takes the same time either way.
    let task_state = state.clone();
    let identifier = identifier.to_string();
    tokio::spawn(async move {
        issue_and_mail_link(&task_state, loc, &identifier).await;
    });

    forgot_sent_page(&state, loc, theme).await
}

/// The work behind a recovery request: find the account, issue a link
/// (unless one was issued moments ago) and queue the message.
async fn issue_and_mail_link(state: &AppState, loc: Locale, identifier: &str) {
    let Some(db) = state.db.as_ref() else { return };
    // By username first; if the input looks like an e-mail, only when there
    // is a UNIQUE account with that e-mail.
    let Some(user) = resolve_unique_recovery_user(db, identifier).await else {
        return;
    };
    if user.email.as_deref().is_none_or(|e| e.trim().is_empty()) {
        return;
    }
    // "No link within the last few minutes" and the new link are decided
    // together: two requests for one account cannot both get one.
    let raw_token = match db::password_resets::issue_if_cooled(
        db,
        &user.id,
        Duration::minutes(RESET_TOKEN_TTL_MINS),
        Duration::minutes(RESET_COOLDOWN_MINS),
    )
    .await
    {
        Ok(Some(raw)) => raw,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(error = ?e, "issue reset link failed");
            return;
        }
    };
    // The recipient is the address the LINK is bound to, read back through
    // the link — not the one from the lookup above, which may be a moment
    // older. No match, no mail.
    let bound_to = db::password_resets::find_valid_by_token(db, &raw_token)
        .await
        .ok()
        .flatten()
        .and_then(|info| info.email)
        .filter(|e| !e.trim().is_empty());
    let Some(email) = bound_to else { return };
    let cfg = crate::mailer::load_config(db, &state.master_key)
        .await
        .unwrap_or_default();
    let link = portal_link(
        &cfg.public_url,
        &state.base_path,
        &format!("/admin/reset-password?token={raw_token}"),
    );
    let subject = state.locales.t(loc, "mail-reset-subject", None);
    let mut args = fluent_bundle::FluentArgs::new();
    args.set("username", user.username.clone());
    args.set("link", link);
    args.set("minutes", RESET_TOKEN_TTL_MINS);
    let body = state.locales.t(loc, "mail-reset-body", Some(&args));
    state.mailer.send(MailMessage { to: email, subject, body, follows: None });
}

/// The one answer of a recovery request, whatever happened behind it.
async fn forgot_sent_page(state: &AppState, loc: Locale, theme: Theme) -> Response {
    let brand = super::landing::portal_brand(state, loc).await;
    let page = ForgotPasswordPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        brand_title: brand.title,
        brand_logo: brand.logo_src,
        theme_style: brand.theme_style,
        layout: brand.login_layout,
        side_image: brand.login_image_src,
        sent: true,
        error: "",
    };
    match page.render() {
        Ok(s) => Html(s).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    }
}

/// Resolve a user for self-service password recovery.
///
/// `identifier` is a username or an e-mail address. Either way the account is
/// returned only when its e-mail belongs to no other account.
pub(crate) async fn resolve_unique_recovery_user(
    db: &db::ConfigDb,
    identifier: &str,
) -> Option<db::users::UserRow> {
    let trimmed = identifier.trim();
    if trimmed.is_empty() {
        return None;
    }
    let user = match db::users::fetch(db, trimmed).await {
        Ok(Some(u)) => u,
        _ => {
            let email = db::users::normalize_email(trimmed)?;
            db::users::find_by_email(db, &email, None).await.ok()??
        }
    };
    // Whichever way the account was found, the link goes to its mailbox —
    // so that mailbox must belong to this account ALONE. With an address
    // shared by several accounts (legacy duplicates), whoever reads it could
    // take over any of them: those are reset by an administrator.
    let email = user.email.as_deref().and_then(db::users::normalize_email)?;
    match db::users::find_by_email(db, &email, Some(&user.username)).await {
        Ok(None) => Some(user),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct ResetQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    done: Option<String>,
}

async fn reset_form(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(q): Query<ResetQuery>,
) -> Response {
    let brand = super::landing::portal_brand(&state, loc).await;
    if q.done.as_deref() == Some("1") {
        let page = ResetPasswordPage {
            locale: loc,
            theme,
            locales: &state.locales,
            locales_all: &Locale::ALL,
            base: state.base_path.clone(),
            brand_title: brand.title,
            brand_logo: brand.logo_src,
            theme_style: brand.theme_style,
            layout: brand.login_layout,
            side_image: brand.login_image_src,
            token: String::new(),
            valid: false,
            done: true,
            error: "",
        };
        return match page.render() {
            Ok(s) => no_store_html(s),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
        };
    }

    let valid = match (state.db.as_ref(), q.token.trim()) {
        (Some(db), tok) if !tok.is_empty() => db::password_resets::find_valid_by_token(db, tok)
            .await
            .ok()
            .flatten()
            .is_some(),
        _ => false,
    };

    let page = ResetPasswordPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        brand_title: brand.title,
        brand_logo: brand.logo_src,
        theme_style: brand.theme_style,
        layout: brand.login_layout,
        side_image: brand.login_image_src,
        token: q.token,
        valid,
        done: false,
        error: "",
    };
    match page.render() {
        Ok(s) => no_store_html(s),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ResetForm {
    token: String,
    password: String,
    confirm: String,
}

async fn reset_submit(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Form(form): Form<ResetForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let render_err = |error: &'static str, valid: bool| {
        let state = state.clone();
        let token = form.token.clone();
        async move {
            let brand = super::landing::portal_brand(&state, loc).await;
            let page = ResetPasswordPage {
                locale: loc,
                theme,
                locales: &state.locales,
                locales_all: &Locale::ALL,
                base: state.base_path.clone(),
                brand_title: brand.title,
                brand_logo: brand.logo_src,
                theme_style: brand.theme_style,
                layout: brand.login_layout,
                side_image: brand.login_image_src,
                token,
                valid,
                done: false,
                error,
            };
            match page.render() {
                Ok(s) => no_store_html(s),
                Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
            }
        }
    };

    if form.password != form.confirm {
        return render_err("mismatch", true).await;
    }
    if !crate::auth::password_meets_policy(&form.password) {
        return render_err("weak", true).await;
    }

    // Look the link up BEFORE hashing: argon2 is expensive on purpose, and
    // this route is open to anyone — a made-up token must not buy a hash.
    let info = match db::password_resets::find_valid_by_token(db, form.token.trim()).await {
        Ok(Some(info)) => info,
        Ok(None) => return render_err("invalid", false).await,
        Err(e) => {
            tracing::error!(error = ?e, "look up reset token failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    // The same password again is not a change — and it would clear a
    // mandatory rotation while keeping the password that went out by e-mail.
    {
        let (candidate, current) = (form.password.clone(), info.current_hash);
        let same = tokio::task::spawn_blocking(move || db::users::verify_password(&candidate, &current))
            .await
            .unwrap_or(false);
        if same {
            return render_err("same", true).await;
        }
    }

    let pw = form.password.clone();
    let hash = match tokio::task::spawn_blocking(move || db::users::hash_password(&pw)).await {
        Ok(Ok(h)) => h,
        _ => return (StatusCode::INTERNAL_SERVER_ERROR, "hash error").into_response(),
    };

    let consumed = match db::password_resets::consume_and_set_password(
        db,
        form.token.trim(),
        &hash,
    )
    .await
    {
        Ok(Some(c)) => c,
        Ok(None) => return render_err("invalid", false).await,
        Err(e) => {
            tracing::error!(error = ?e, "consume reset token failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };

    crate::auth::end_obsolete_sessions(&state, &consumed.username, &consumed.user_id).await;
    state.invalidate_identity_cache();
    super::admin::forget_known_sign_ins(&state, &consumed.username).await;

    if let Some(email) = consumed.email.as_deref().filter(|e| !e.trim().is_empty()) {
        if crate::mailer::is_enabled(db).await {
            let subject = state.locales.t(loc, "mail-password-changed-subject", None);
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("username", consumed.username.clone());
            let body = state.locales.t(loc, "mail-password-changed-body", Some(&args));
            state.mailer.send(MailMessage {
                to: email.to_string(),
                subject,
                body,
                follows: None,
            });
        }
    }

    Redirect::to("/admin/reset-password?done=1").into_response()
}

/// Send the welcome e-mail when an account is created via `/admin/users` (or
/// when an access request is approved), including username, initial password,
/// accessible app links, and the optional notice configured in `/admin/system`.
///
/// Returns whether the message was QUEUED for delivery (not whether it was
/// sent, which nobody knows yet).
pub(crate) async fn send_welcome_email(
    state: &AppState,
    loc: Locale,
    username: &str,
    initial_password: &str,
    role: Role,
    groups: &[String],
    to_email: &str,
) -> bool {
    let Some(db) = state.db.as_ref() else { return false };
    let Ok(cfg) = crate::mailer::load_config(db, &state.master_key).await else {
        return false;
    };
    if !cfg.enabled || cfg.host.trim().is_empty() || cfg.from.trim().is_empty() {
        return false;
    }

    let specs = crate::catalog::effective_specs_cached(state).await;
    let is_admin = role == Role::Admin;
    let mut app_lines = Vec::new();
    for spec in specs.iter() {
        if !spec.access_allows(is_admin, Some(username), groups) {
            continue;
        }
        let card = crate::view_model::CardCtx::from_spec(spec, &state.base_path);
        let url = if card.href.starts_with('/') {
            let route = card
                .href
                .strip_prefix(state.base_path.as_ref())
                .unwrap_or(&card.href);
            portal_link(&cfg.public_url, &state.base_path, route)
        } else {
            card.href
        };
        app_lines.push(format!("- {}: {url}", card.display_name));
    }

    let apps_block = if app_lines.is_empty() {
        state.locales.t(loc, "mail-welcome-no-apps", None)
    } else {
        app_lines.join("\n")
    };
    let portal_url = portal_link(&cfg.public_url, &state.base_path, "/admin/login");

    let mut args = fluent_bundle::FluentArgs::new();
    args.set("portal_url", portal_url);
    args.set("username", username.to_string());
    args.set("password", initial_password.to_string());
    args.set("apps", apps_block);

    let subject = state.locales.t(loc, "mail-welcome-subject", None);
    let mut body = state.locales.t(loc, "mail-welcome-body", Some(&args));
    // Say so when the first password has a validity (0 = it has none).
    let hours = db::users::initial_password_validity_hours();
    if hours > 0 {
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("hours", hours);
        body.push_str("\n\n");
        body.push_str(&state.locales.t(loc, "mail-welcome-expires", Some(&args)));
    }
    if !cfg.welcome_notice.trim().is_empty() {
        body.push_str("\n\n");
        body.push_str(cfg.welcome_notice.trim());
    }

    // The message carries a working password and may wait minutes for its
    // turn: it is tied to the account AND to this very password, and
    // checked again when it leaves (address corrected → the new address;
    // password replaced, expired or account gone → not sent). The password
    // is verified against what is stored now, so a username that changed
    // hands — or got another password — since the caller's write cannot
    // have this one mailed to it.
    let follows = match db::users::id_and_password_hash(db, username).await {
        Ok(Some((user_id, stored))) => {
            let plain = initial_password.to_string();
            let check = stored.clone();
            let matches = tokio::task::spawn_blocking(move || db::users::verify_password(&plain, &check))
                .await
                .unwrap_or(false);
            if !matches {
                tracing::warn!("the account's password changed before its welcome e-mail was written; not sending it");
                return false;
            }
            Some(crate::mailer::AccountMail::new(user_id, &stored))
        }
        // No such account (any more): nothing to send a first password for.
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(error = ?e, "account lookup for the welcome e-mail failed");
            return false;
        }
    };
    state.mailer.send(MailMessage {
        to: to_email.to_string(),
        subject,
        body,
        follows,
    })
}
