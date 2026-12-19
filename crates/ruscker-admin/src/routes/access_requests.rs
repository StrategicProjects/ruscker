//! Public and authenticated access-request forms (`/request-access`,
//! `/account/access-request`).

use askama::Template;
use axum::{
    extract::{Form, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Router,
};
use serde::Deserialize;

use crate::auth::AdminSession;
use crate::db;
use crate::i18n::{Locale, Locales};
use crate::mailer::MailMessage;
use crate::theme::Theme;
use crate::AppState;

/// Unreviewed requests the public form may pile up before it refuses more.
const MAX_PENDING_REQUESTS: i64 = 500;

/// Longest username the public form accepts. An account's username has no
/// such limit of its own; this one keeps a stranger from storing (and a
/// reviewer from having to read) an arbitrarily long one.
const MAX_USERNAME_CHARS: usize = 64;

/// Longest free-text field accepted from the forms, in characters.
const MAX_TEXT_CHARS: usize = 2000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/request-access", get(public_form).post(public_submit))
        .route(
            "/account/access-request",
            get(account_form).post(account_submit),
        )
}

#[derive(Template)]
#[template(path = "admin/request_access.html")]
struct RequestAccessPage<'a> {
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
    authenticated: bool,
    current_username: String,
    action_url: &'static str,
    submitted: bool,
    error: &'static str,
}

impl RequestAccessPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

pub(crate) async fn is_public_enabled(state: &AppState) -> bool {
    let Some(db) = state.db.as_ref() else {
        return false;
    };
    db::settings::get(db, db::settings::ACCESS_REQUESTS_ENABLED)
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v == "true")
}

async fn public_form(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    if !is_public_enabled(&state).await {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    }
    let brand = super::landing::portal_brand(&state, loc).await;
    let page = RequestAccessPage {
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
        authenticated: false,
        current_username: String::new(),
        action_url: "/request-access",
        submitted: false,
        error: "",
    };
    match page.render() {
        Ok(s) => Html(s).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct PublicRequestForm {
    #[serde(default)]
    username: String,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    setor: String,
    #[serde(default)]
    groups: String,
    #[serde(default)]
    justification: String,
}

async fn public_submit(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    headers: HeaderMap,
    peer: crate::routes::proxy::MaybePeer,
    Form(form): Form<PublicRequestForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    };
    if !is_public_enabled(&state).await {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    }

    let render_page = |submitted: bool, error: &'static str, status: StatusCode| {
        let state = state.clone();
        async move {
            let brand = super::landing::portal_brand(&state, loc).await;
            let page = RequestAccessPage {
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
                authenticated: false,
                current_username: String::new(),
                action_url: "/request-access",
                submitted,
                error,
            };
            match page.render() {
                Ok(s) => (status, Html(s)).into_response(),
                Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
            }
        }
    };

    let username = db::users::normalize_username(&form.username);
    if !db::users::is_valid_username(&username) || username.chars().count() > MAX_USERNAME_CHARS {
        return render_page(false, "bad-username", StatusCode::BAD_REQUEST).await;
    }
    // Same normalization and validity rule as an account's e-mail.
    let Some(email) = db::users::normalize_email(&form.email).filter(|e| db::users::is_valid_email(e))
    else {
        return render_page(false, "bad-email", StatusCode::BAD_REQUEST).await;
    };
    let email = email.as_str();
    let justification = form.justification.trim();
    // Control characters have no place in these fields (and a NUL cannot be
    // stored as text by Postgres): refused here, for every username alike.
    let has_control = |text: &str| text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'));
    if [form.full_name.as_str(), form.setor.as_str(), form.groups.as_str(), justification]
        .into_iter()
        .any(has_control)
    {
        return render_page(false, "bad-justification", StatusCode::BAD_REQUEST).await;
    }
    if justification.is_empty()
        || justification.chars().count() > MAX_TEXT_CHARS
        || form.full_name.chars().count() > 200
        || form.setor.chars().count() > 200
        || form.groups.chars().count() > 500
    {
        return render_page(false, "bad-justification", StatusCode::BAD_REQUEST).await;
    }

    // The form's OWN budget — per requested username, per address and in
    // total — apart from the sign-in throttle: a flood here must not use up
    // what people need to sign in, and a whole office behind one address
    // may submit without a delay that grows.
    let client = crate::activity::ClientInfo::from_request(&state, &headers, peer.0.as_ref());
    let address = crate::activity::address_bucket(client.ip.as_deref());
    let too_many = |wait: std::time::Duration| async move {
        let mut resp = render_page(false, "too-many", StatusCode::TOO_MANY_REQUESTS).await;
        if let Ok(v) = wait.as_secs().max(1).to_string().parse() {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        resp
    };
    if let Err(wait) = state.public_forms.access_request.admit(&username, &address) {
        return too_many(wait).await;
    }

    let groups = db::users::parse_groups(&form.groups);

    // A full queue answers the same to everyone, BEFORE the account lookup:
    // otherwise "submitted" (the username exists) against "too many" (it
    // does not) would tell the two apart while the queue is full. The
    // ceiling inside the insert below stays as the guard against a burst.
    if db::access_requests::count_pending_total(db).await.unwrap_or(0) >= MAX_PENDING_REQUESTS {
        return too_many(std::time::Duration::from_secs(600)).await;
    }

    // Everything that depends on WHETHER the username or the address is
    // already known — the account lookup, storing the request, the receipt
    // — runs in a task of its own, and the page answers "submitted" without
    // waiting for it: the same answer, after the same work, for a username
    // that exists and for one that does not.
    let task_state = state.clone();
    let request = PublicRequest {
        username,
        full_name: form.full_name.clone(),
        email: email.to_string(),
        setor: form.setor.clone(),
        groups,
        justification: justification.to_string(),
    };
    tokio::spawn(async move {
        store_public_request(&task_state, loc, request).await;
    });

    render_page(true, "", StatusCode::OK).await
}

/// A validated public request, owned so it can outlive the HTTP exchange.
struct PublicRequest {
    username: String,
    full_name: String,
    email: String,
    setor: String,
    groups: Vec<String>,
    justification: String,
}

/// Store a public request unless its username already has an account, and
/// acknowledge it by e-mail. Nothing here reaches the person who submitted
/// the form except that receipt.
async fn store_public_request(state: &AppState, loc: Locale, req: PublicRequest) {
    let Some(db) = state.db.as_ref() else { return };
    match db::users::fetch(db, &req.username).await {
        Ok(None) => {}
        // The username is taken: nothing to store, and nothing said.
        Ok(Some(_)) => return,
        Err(e) => {
            tracing::error!(error = ?e, "account lookup for a public access request failed");
            return;
        }
    }
    // One open request per username AND per e-mail address (the receipt
    // below goes to an address nobody has verified, so the form must not be
    // a way to send someone the same message over and over), and a ceiling
    // on the whole queue — all decided by the statement that stores the
    // request, so submissions arriving together cannot slip past.
    let stored = db::access_requests::submit(
        db,
        db::access_requests::NewAccessRequest {
            kind: db::access_requests::RequestKind::NewAccount,
            username: &req.username,
            full_name: Some(&req.full_name),
            email: Some(&req.email),
            setor: Some(&req.setor),
            celular: None,
            requested_groups: &req.groups,
            requested_spec_id: None,
            justification: &req.justification,
            user_id: None,
        },
        Some(MAX_PENDING_REQUESTS),
    )
    .await;
    match stored {
        Ok(db::access_requests::Submitted::Stored(_)) => {
            if crate::mailer::is_enabled(db).await {
                let subject = state.locales.t(loc, "mail-req-received-subject", None);
                let mut args = fluent_bundle::FluentArgs::new();
                args.set("username", req.username.clone());
                let body = state.locales.t(loc, "mail-req-received-body", Some(&args));
                state.mailer.send(MailMessage { to: req.email.clone(), subject, body });
            }
        }
        Ok(db::access_requests::Submitted::Duplicate) => {}
        // The queue filled between the page's check and this insert.
        Ok(db::access_requests::Submitted::QueueFull) => {
            tracing::warn!("access-request queue is full; a public request was not stored");
        }
        Err(e) => tracing::error!(error = ?e, "create public access request failed"),
    }
}

async fn account_form(
    session: AdminSession,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    // Both request forms sit behind the same switch in System.
    if !is_public_enabled(&state).await {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    }
    let Some(username) = session.actor.clone() else {
        return (StatusCode::BAD_REQUEST, "break-glass token cannot request group access")
            .into_response();
    };
    let brand = super::landing::portal_brand(&state, loc).await;
    let page = RequestAccessPage {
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
        authenticated: true,
        current_username: username,
        action_url: "/account/access-request",
        submitted: false,
        error: "",
    };
    match page.render() {
        Ok(s) => Html(s).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct AccountRequestForm {
    #[serde(default)]
    groups: String,
    #[serde(default)]
    justification: String,
}

async fn account_submit(
    session: AdminSession,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Form(form): Form<AccountRequestForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    // Both request forms sit behind the same switch in System.
    if !is_public_enabled(&state).await {
        return (StatusCode::NOT_FOUND, "not enabled").into_response();
    }
    let Some(username) = session.actor.clone() else {
        return (StatusCode::BAD_REQUEST, "break-glass token cannot request group access")
            .into_response();
    };
    // The account the SESSION belongs to — a username can be deleted and
    // created again for someone else while a page sits open.
    let user = match db::users::fetch(db, &username).await {
        Ok(Some(u)) if session.account_id.as_deref() == Some(u.id.as_str()) => u,
        _ => return (StatusCode::NOT_FOUND, "user not found").into_response(),
    };
    // An account that still owes its first password change does that first
    // (this page is outside `/admin/`, where the guard for it lives).
    if user.must_change_password {
        return axum::response::Redirect::to("/admin/account/password").into_response();
    }
    let groups = if form.groups.chars().count() > 500 {
        Vec::new()
    } else {
        db::users::parse_groups(&form.groups)
    };
    let justification = form.justification.trim();
    let error = if groups.is_empty() {
        "bad-groups"
    } else if justification.is_empty() || justification.chars().count() > MAX_TEXT_CHARS {
        "bad-justification"
    } else {
        ""
    };

    if error.is_empty() {
        // One open request per account (a second one changes nothing for
        // the reviewer and only grows the queue) — decided by the statement
        // that stores it. No queue ceiling here: that one protects the form
        // open to strangers, and an account can hold only one request.
        if let Err(e) = db::access_requests::submit(
            db,
            db::access_requests::NewAccessRequest {
                kind: db::access_requests::RequestKind::GroupAccess,
                username: &user.username,
                full_name: None,
                email: user.email.as_deref(),
                setor: user.setor.as_deref(),
                celular: user.celular.as_deref(),
                requested_groups: &groups,
                requested_spec_id: None,
                justification,
                user_id: Some(&user.id),
            },
            None,
        )
        .await
        {
            tracing::error!(error = ?e, "create group access request failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    }

    let brand = super::landing::portal_brand(&state, loc).await;
    let page = RequestAccessPage {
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
        authenticated: true,
        current_username: user.username,
        action_url: "/account/access-request",
        submitted: error.is_empty(),
        error,
    };
    match page.render() {
        Ok(s) => Html(s).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    }
}
