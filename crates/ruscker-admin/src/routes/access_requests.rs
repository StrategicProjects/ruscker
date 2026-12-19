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

    let client = crate::activity::ClientInfo::from_request(&state, &headers, peer.0.as_ref());
    let address = crate::activity::address_bucket(client.ip.as_deref());
    if let Err(wait) = state.login_limiter.begin("__request_access__", &address) {
        let mut resp = render_page(false, "too-many", StatusCode::TOO_MANY_REQUESTS).await;
        if let Ok(v) = wait.as_secs().max(1).to_string().parse() {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let username = db::users::normalize_username(&form.username);
    if !db::users::is_valid_username(&username) {
        return render_page(false, "bad-username", StatusCode::BAD_REQUEST).await;
    }
    let email = form.email.trim();
    if email.is_empty() || !email.contains('@') {
        return render_page(false, "bad-email", StatusCode::BAD_REQUEST).await;
    }
    let justification = form.justification.trim();
    if justification.is_empty() {
        return render_page(false, "bad-justification", StatusCode::BAD_REQUEST).await;
    }

    let groups = db::users::parse_groups(&form.groups);

    // Avoid enumerating existing usernames or pending requests: if already
    // taken/pending, still return the generic "submitted" confirmation.
    let exists_user = db::users::fetch(db, &username).await.ok().flatten().is_some();
    let exists_pending = db::access_requests::has_pending_for_username(db, &username)
        .await
        .unwrap_or(false);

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
    let Some(username) = session.actor.clone() else {
        return (StatusCode::BAD_REQUEST, "break-glass token cannot request group access")
            .into_response();
    };
    let user = match db::users::fetch(db, &username).await {
        Ok(Some(u)) => u,
        _ => return (StatusCode::NOT_FOUND, "user not found").into_response(),
    };
    let groups = db::users::parse_groups(&form.groups);
    let justification = form.justification.trim();
    let error = if groups.is_empty() {
        "bad-groups"
    } else if justification.is_empty() {
        "bad-justification"
    } else {
        ""
    };

    if error.is_empty() {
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
