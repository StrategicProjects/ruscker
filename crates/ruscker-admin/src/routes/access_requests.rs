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

async fn is_public_enabled(state: &AppState) -> bool {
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
    if !db::users::is_valid_username(&username) {
        return render_page(false, "bad-username", StatusCode::BAD_REQUEST).await;
    }
    // Same normalization and validity rule as an account's e-mail.
    let Some(email) = db::users::normalize_email(&form.email).filter(|e| db::users::is_valid_email(e))
    else {
        return render_page(false, "bad-email", StatusCode::BAD_REQUEST).await;
    };
    let email = email.as_str();
    let justification = form.justification.trim();
    if justification.is_empty()
        || justification.chars().count() > MAX_TEXT_CHARS
        || form.full_name.chars().count() > 200
        || form.setor.chars().count() > 200
        || form.groups.chars().count() > 500
    {
        return render_page(false, "bad-justification", StatusCode::BAD_REQUEST).await;
    }

    // Throttle per requested username and per address. The key carries the
    // username on purpose: one key for the whole form would be ONE shared
    // "account" in the sign-in throttle — thirty requests in ten minutes for
    // the entire portal, and a growing delay for everybody behind the same
    // office address.
    let client = crate::activity::ClientInfo::from_request(&state, &headers, peer.0.as_ref());
    let address = crate::activity::address_bucket(client.ip.as_deref());
    let throttle_key = format!("__request_access__:{username}");
    let refused = match state.login_limiter.begin(&throttle_key, &address) {
        Err(wait) => Some(wait),
        // Admitted. The form is open to anyone: past this many unreviewed
        // requests it stops storing new ones until reviewers catch up.
        Ok(_) => db::access_requests::count_pending_total(db)
            .await
            .map_or(true, |n| n >= MAX_PENDING_REQUESTS)
            .then_some(std::time::Duration::from_secs(600)),
    };
    if let Some(wait) = refused {
        let mut resp = render_page(false, "too-many", StatusCode::TOO_MANY_REQUESTS).await;
        if let Ok(v) = wait.as_secs().max(1).to_string().parse() {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let groups = db::users::parse_groups(&form.groups);

    // Avoid enumerating existing usernames or pending requests: if already
    // taken/pending, still return the generic "submitted" confirmation.
    let exists_user = db::users::fetch(db, &username).await.ok().flatten().is_some();
    // One open request per username AND per e-mail address: the receipt
    // below goes to an address nobody has verified, so the form must not
    // be a way to send someone the same message over and over.
    let exists_pending = db::access_requests::has_pending_for_username(db, &username)
        .await
        .unwrap_or(true)
        || db::access_requests::has_pending_for_email(db, email).await.unwrap_or(true);

    if !exists_user && !exists_pending {
        if let Err(e) = db::access_requests::create(
            db,
            db::access_requests::NewAccessRequest {
                kind: db::access_requests::RequestKind::NewAccount,
                username: &username,
                full_name: Some(&form.full_name),
                email: Some(email),
                setor: Some(&form.setor),
                celular: None,
                requested_groups: &groups,
                requested_spec_id: None,
                justification,
                user_id: None,
            },
        )
        .await
        {
            tracing::error!(error = ?e, "create public access request failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }

        if crate::mailer::is_enabled(db).await {
            let subject = state.locales.t(loc, "mail-req-received-subject", None);
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("username", username.clone());
            let body = state.locales.t(loc, "mail-req-received-body", Some(&args));
            state.mailer.send(MailMessage {
                to: email.to_string(),
                subject,
                body,
            });
        }
    }

    render_page(true, "", StatusCode::OK).await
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
    // One open request per account: a second one changes nothing for the
    // reviewer and only grows the queue.
    let already_pending = db::access_requests::has_pending_for_account(db, &user.id)
        .await
        .unwrap_or(false);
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

    if error.is_empty() && !already_pending {
        if let Err(e) = db::access_requests::create(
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
