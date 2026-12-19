//! Admin routes — login, logout, and the `/admin/*` subtree.
//!
//! All routes here either render the login form or assume an
//! authenticated session (via [`crate::auth::AdminSession`]). The
//! login form does NOT require auth; everything else does.

use askama::Template;
use axum::{
    extract::{Form, Query, State},
    http::{header::REFERER, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use serde::Deserialize;
use tower_cookies::cookie::time::Duration;
use tower_cookies::{Cookie, Cookies};

use crate::auth::{AdminSession, MaybeAdminSession, RequireAdmin, Role, COOKIE_NAME};
use crate::db;
use crate::i18n::{Locale, Locales};
use crate::theme::Theme;
use crate::AppState;

pub mod access_requests;
pub mod audit;
pub mod blocks;
pub mod user_activity;
pub mod credentials;
pub mod dashboard;
pub mod disk;
pub mod groups;
pub mod images;
pub mod landing;
pub mod logs;
pub mod mfa;
pub mod schedules_ui;
pub mod spec_form;
pub mod specs;
pub mod sso_clients;
pub mod system;
pub mod users;

/// One item in the shared KPI band used at the top of admin pages (#1032).
/// Pages calculate their own cheap aggregates and expose them through a
/// `kpis()` method consumed by `admin/_kpi_band.html`.
#[derive(Clone)]
struct KpiMetric {
    icon: &'static str,
    label_key: &'static str,
    value: String,
}

impl KpiMetric {
    fn new(icon: &'static str, label_key: &'static str, value: impl ToString) -> Self {
        Self {
            icon,
            label_key,
            value: value.to_string(),
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin", get(redirect_to_dashboard))
        // Username/password login is the primary path; the admin token
        // is a break-glass that always grants an Admin session (and
        // bootstraps the first account).
        .route("/admin/login", get(login_form).post(login_submit))
        .route("/admin/login/token", post(token_login))
        .route("/admin/logout", post(logout))
        // First-admin bootstrap (only when no admin user exists).
        .route("/admin/setup", get(setup_form).post(setup_submit))
        // Self-service password change + first-login prompt.
        .route(
            "/admin/account/password",
            get(password_form).post(password_submit),
        )
        .merge(mfa::routes())
        .merge(dashboard::routes())
        .merge(disk::routes())
        .merge(specs::routes())
        .merge(spec_form::routes())
        .merge(images::routes())
        .merge(credentials::routes())
        .merge(sso_clients::routes())
        .merge(landing::routes())
        .merge(blocks::routes())
        .merge(audit::routes())
        .merge(user_activity::routes())
        .merge(groups::routes())
        .merge(logs::routes())
        .merge(schedules_ui::routes())
        .merge(users::routes())
        .merge(access_requests::routes())
        .merge(system::routes())
}

// ── Templates ────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "admin/login.html")]
struct LoginPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// URL prefix the portal is mounted under (`""` at root, `/box`
    /// under `--base-path`). Templates emit `{{ base }}/admin/...` so the
    /// HTML is already correct and needs no response-body rewrite (#294).
    base: std::sync::Arc<str>,
    /// Inline error banner key: "" | "wrong-login" | "wrong-token".
    error: &'static str,
    /// `true` ⇒ render the break-glass **token** form (bootstrap or
    /// `?token=1`); `false` ⇒ the username/password form.
    bootstrap: bool,
    /// Validated root-relative app destination carried through the form.
    next: String,
    /// Percent-encoded twin used by the password/token login switch links.
    next_encoded: String,
    /// The portal's own name, logo and colours (#1080) — the sign-in
    /// page looks like the portal the person knows.
    brand_title: String,
    brand_logo: Option<String>,
    theme_style: String,
    /// `card` | `split` | `minimal` (#1083).
    layout: &'static str,
    /// Side image of the split layout.
    side_image: Option<String>,
    /// Set when the person arrived from an SSO client: the system they
    /// are signing in to, so the page can say so.
    sso_client: Option<SsoClientBrand>,
    /// Show "Forgot password" link (when SMTP is enabled).
    show_forgot_password: bool,
    /// Show "Request access" link (when public access requests are enabled).
    show_request_access: bool,
}

/// Name and logo of the SSO client a sign-in is for.
struct SsoClientBrand {
    name: String,
    logo_src: Option<String>,
}

/// The SSO client behind a post-login destination — but only for a
/// request the authorization endpoint itself would accept.
///
/// `/oauth/authorize` deliberately answers the same way for an unknown
/// client, a disabled one and an unregistered redirect URI, so that it
/// tells a prober nothing. This page is reachable without signing in and
/// with any `next`, so it must not undo that: naming a system for a bare
/// `client_id` would let anyone list the registered clients and read
/// the names of internal systems. Hence the same conditions as the
/// endpoint: no repeated parameter, an enabled client, and a
/// `redirect_uri` registered for it — at which point the endpoint would
/// already have sent the browser here.
///
/// Only the client's REGISTERED name and logo are shown, never anything
/// else from the query.
async fn sso_client_brand(state: &AppState, next: &str) -> Option<SsoClientBrand> {
    let query = next.strip_prefix("/oauth/authorize?")?;
    let (client_id, redirect_uri) = super::oidc::client_and_redirect(query)?;
    if !db::oidc_clients::is_valid_client_id(&client_id) {
        return None;
    }
    let client = db::oidc_clients::fetch(state.db.as_ref()?, &client_id)
        .await
        .ok()
        .flatten()
        .filter(|c| c.enabled && c.redirect_uri_registered(&redirect_uri))?;
    Some(SsoClientBrand {
        name: client.name,
        logo_src: client
            .logo
            .map(|f| format!("{}/assets/img/{}", state.base_path, urlencoding::encode(&f))),
    })
}

impl LoginPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

#[derive(Template)]
#[template(path = "admin/setup.html")]
struct SetupPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294); see [`LoginPage`].
    base: std::sync::Arc<str>,
    /// "" | "mismatch" | "short" | "exists" | "db".
    error: &'static str,
}

impl SetupPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

#[derive(Template)]
#[template(path = "admin/account_password.html")]
struct AccountPasswordPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294); see [`LoginPage`].
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    role: Role,
    /// First-login prompt — shows the "keep current password" skip.
    first: bool,
    /// The session is the break-glass token: there is no account, so no
    /// password to change. The page says so and points at Users instead
    /// of showing a form that could not work.
    no_account: bool,
    /// "" | "wrong-current" | "mismatch" | "short".
    error: &'static str,
    /// Validated app destination carried through a mandatory first-login
    /// password change.
    next: String,
    /// The client system the person came from (`?client_id=`), when it is
    /// registered, enabled and has a home address: the page links back to
    /// it. The address comes from the registry, never from the request.
    back: Option<ClientBack>,
    /// The password was just changed (`?changed=1`, only with `back`).
    changed: bool,
}

/// A link back to a client system.
struct ClientBack {
    client_id: String,
    name: String,
    uri: String,
}

impl AccountPasswordPage<'_> {
    /// "Back to <system>", localized.
    fn back_label(&self) -> String {
        let name = self.back.as_ref().map(|b| b.name.clone()).unwrap_or_default();
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("name", name);
        self.locales.t(self.locale, "admin-pw-back-to", Some(&args))
    }
}

/// The link back to `client_id`, if it names a registered, enabled
/// client with a home address.
async fn client_back(state: &AppState, client_id: Option<&str>) -> Option<ClientBack> {
    let id = client_id?;
    if !db::oidc_clients::is_valid_client_id(id) {
        return None;
    }
    let client = db::oidc_clients::fetch(state.db.as_ref()?, id).await.ok()??;
    if !client.enabled {
        return None;
    }
    Some(ClientBack {
        uri: client.client_uri?,
        client_id: client.client_id,
        name: client.name,
    })
}

impl AccountPasswordPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

// ── Handlers ─────────────────────────────────────────────────────

async fn redirect_to_dashboard(session: AdminSession) -> Redirect {
    // A Viewer has no panel (#857) — `/admin` sends it to its home (the
    // portal), not the dashboard it can't open.
    Redirect::to(session.role.home())
}

/// Issue the admin session cookie. 24h lifetime; `Secure` only under
/// TLS (signalled by `X-Forwarded-Proto`, honoured only when the
/// operator trusts forwarded headers — #744) so the plain-HTTP dev
/// server doesn't make the browser drop it. The value is an opaque
/// session id.
fn issue_session_cookie(state: &AppState, cookies: &Cookies, headers: &HeaderMap, session_id: String) {
    let mut c = Cookie::new(COOKIE_NAME, session_id);
    c.set_path("/");
    c.set_http_only(true);
    c.set_same_site(tower_cookies::cookie::SameSite::Strict);
    c.set_secure(crate::auth::request_is_https(
        headers,
        crate::routes::proxy::forward_headers_trusted(&state.config.server),
    ));
    c.set_max_age(Duration::hours(24));
    cookies.add(c);
}

/// Write a correct sign-in to the throttle's own table, so the pair is
/// still known after a restart and on the other nodes. Best effort: a
/// failed write only means the pair is forgotten at the next restart.
///
/// `verified_at` is when the credentials were checked, NOT when this
/// runs. A password can be changed in between — typically because
/// someone else had it — and a row dated after that change would keep
/// that someone's address known. Dated at the check, the row is older
/// than the change and the read leaves it out. And since the pair was
/// also just remembered in memory, the change is looked for once more
/// afterwards ([`forget_if_password_changed`]).
async fn remember_sign_in(
    state: &AppState,
    remembered: Option<crate::auth::RememberedSignIn>,
    verified_at: chrono::DateTime<chrono::Utc>,
) {
    let (Some(r), Some(db)) = (remembered, state.db.as_ref()) else { return };
    if let Err(e) = db::signin_memory::upsert(db, r.kind, &r.username, &r.pair_hash, verified_at).await {
        tracing::warn!(error = ?e, "could not remember the sign-in for the throttle");
    }
}

/// After a correct password sign-in was remembered (in memory, and maybe
/// in the table): if the account's password changed around the time the
/// credentials were checked, forget everything about the account. Closes
/// the gap between "password verified" and "pair remembered", in which a
/// reset on this or another node would otherwise be overtaken.
async fn forget_if_password_changed(state: &AppState, username: &str, verified_at: chrono::DateTime<chrono::Utc>) {
    let Some(db) = state.db.as_ref() else { return };
    // A few seconds of margin for clocks and for the change's own
    // transaction. On an error, forget: the safe side.
    let since = verified_at - chrono::Duration::seconds(10);
    let username = db::users::normalize_username(username);
    if db::signin_memory::password_changed_since(db, &username, since).await.unwrap_or(true) {
        forget_known_sign_ins(state, &username).await;
    }
}

/// Forget where `username` was known to the sign-in throttle, in memory
/// and in its table. For a password change or reset and for a deleted
/// account.
pub(crate) async fn forget_known_sign_ins(state: &AppState, username: &str) {
    state.login_limiter.forget_account(username);
    if let Some(db) = state.db.as_ref() {
        if let Err(e) = db::signin_memory::forget_account(db, &db::users::normalize_username(username)).await {
            tracing::warn!(error = ?e, "could not forget the account's remembered sign-ins");
        }
    }
}

/// 429 + `Retry-After` when the sign-in throttle refuses an attempt:
/// the sign-in page again, saying so, instead of a bare error text.
async fn rate_limited(
    state: &AppState,
    loc: Locale,
    theme: Theme,
    bootstrap: bool,
    next: String,
    wait: std::time::Duration,
) -> Response {
    let mut resp = login_error(state, loc, theme, "too-many", bootstrap, next).await;
    *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    // Whole seconds, rounded up, at least one.
    let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    if let Ok(v) = secs.max(1).to_string().parse() {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, v);
    }
    resp
}

/// Whether `/admin/login` should show the break-glass **token** form
/// rather than username/password: forced via `?token=1`, or because
/// there's no DB / no user accounts yet (fresh install).
async fn show_token_form(state: &AppState, force_token: bool) -> bool {
    if force_token {
        return true;
    }
    match state.db.as_ref() {
        Some(pool) => !db::users::any_user_exists(pool).await.unwrap_or(false),
        None => true,
    }
}

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    /// `?token=1` forces the break-glass token form.
    pub token: Option<String>,
    /// Optional app destination captured by the restricted-app guard.
    pub next: Option<String>,
    /// `signout-unconfirmed`: the last sign-out was not recorded.
    pub error: Option<String>,
}

async fn login_form(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(q): Query<LoginQuery>,
) -> Response {
    let bootstrap = show_token_form(&state, q.token.is_some()).await;
    let next = app_next_path(q.next.as_deref(), &state.base_path).unwrap_or_default();
    // Only known codes — the query string is user input.
    let error = match q.error.as_deref() {
        Some("signout-unconfirmed") => "signout-unconfirmed",
        _ => "",
    };
    let page = login_page(&state, loc, theme, error, bootstrap, next).await;
    render(&page)
}

async fn login_page<'a>(
    state: &'a AppState,
    loc: Locale,
    theme: Theme,
    error: &'static str,
    bootstrap: bool,
    next: String,
) -> LoginPage<'a> {
    let next_encoded = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
    let brand = super::landing::portal_brand(state, loc).await;
    let sso_client = sso_client_brand(state, &next).await;
    let (show_forgot_password, show_request_access) = match state.db.as_ref() {
        Some(db) if !bootstrap => {
            let forgot = crate::mailer::is_enabled(db).await;
            let req_access = db::settings::get(db, db::settings::ACCESS_REQUESTS_ENABLED)
                .await
                .ok()
                .flatten()
                .is_some_and(|v| v == "true");
            (forgot, req_access)
        }
        _ => (false, false),
    };
    LoginPage {
        brand_title: brand.title,
        brand_logo: brand.logo_src,
        theme_style: brand.theme_style,
        layout: brand.login_layout,
        side_image: brand.login_image_src,
        sso_client,
        show_forgot_password,
        show_request_access,
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        error,
        bootstrap,
        next,
        next_encoded,
    }
}

async fn login_error(
    state: &AppState,
    loc: Locale,
    theme: Theme,
    error: &'static str,
    bootstrap: bool,
    next: String,
) -> Response {
    let page = login_page(state, loc, theme, error, bootstrap, next).await;
    let body = match page.render() {
        Ok(s) => s,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "render").into_response(),
    };
    let mut resp = (StatusCode::UNAUTHORIZED, Html(body)).into_response();
    resp.headers_mut()
        .insert("X-Ruscker-Login", "failed".parse().unwrap());
    resp
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    pub username: String,
    pub password: String,
    pub next: Option<String>,
}

/// Refused sign-ins recorded per client address per minute. Enough to
/// show that an address is guessing; more rows would say nothing new.
const LOGIN_FAILED_ROWS_PER_MINUTE: u32 = 10;

/// Primary login: username + password against the `users` table.
async fn login_submit(
    State(state): State<AppState>,
    cookies: Cookies,
    loc: Locale,
    theme: Theme,
    headers: HeaderMap,
    peer: crate::routes::proxy::MaybePeer,
    Form(form): Form<LoginForm>,
) -> Response {
    // Where this attempt came from — recorded with the outcome (#1079).
    let client = crate::activity::ClientInfo::from_request(&state, &headers, peer.0.as_ref());
    if !state.admin_auth.is_configured() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "RUSCKER_ADMIN_TOKEN is not set — admin disabled",
        )
            .into_response();
    }
    let next = app_next_path(form.next.as_deref(), &state.base_path);
    // Throttled per account and per address (see `LoginRateLimiter`).
    // The attempt is counted HERE, before the slow password check, so a
    // burst of parallel requests cannot all slip in first; a correct
    // password gives the slot back below.
    let address = crate::activity::address_bucket(client.ip.as_deref());
    let attempt = match state.login_limiter.begin(&form.username, &address) {
        Ok(attempt) => attempt,
        Err(wait) => {
            return rate_limited(&state, loc, theme, false, next.unwrap_or_default(), wait).await
        }
    };

    // Username/password login needs the user store. Without a DB the
    // only way in is the break-glass token.
    let Some(pool) = state.db.as_ref() else {
        // Already counted by `begin` above (#328) — symmetric with the
        // DB-present and token paths, so a no-DB deploy can't be probed
        // without tripping the same backoff.
        return login_error(
            &state,
            loc,
            theme,
            "wrong-login",
            false,
            next.clone().unwrap_or_default(),
        ).await;
    };

    // Taken BEFORE the password is read: it is the date the sign-in is
    // remembered under, so a password change that lands while this
    // request is still running is "after" it, and wins.
    let verified_at = chrono::Utc::now();
    let (user, epoch) = match db::users::verify_login_with_epoch(pool, &form.username, &form.password).await {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            // Audit the refusal. The typed name is kept only when it is
            // a real account — people do type passwords into the wrong
            // field, and those must not land in a table.
            let known = db::users::fetch(pool, &form.username)
                .await
                .ok()
                .flatten()
                .map(|u| u.username);
            let reason = if known.is_some() { "wrong-password" } else { "unknown-account" };
            // Budgeted per address: this is reachable without an account.
            let key = format!("login.failed|{address}");
            state.activity.record_limited(
                "login.failed",
                &key,
                LOGIN_FAILED_ROWS_PER_MINUTE,
                crate::activity::ActivityEvent::login_failed(known, reason).with_client(client),
            );
            return login_error(
                &state,
                loc,
                theme,
                "wrong-login",
                false,
                next.clone().unwrap_or_default(),
            ).await;
        }
        Err(e) => {
            // The store failed: this was nobody's wrong password.
            state.login_limiter.cancel(attempt);
            tracing::error!(error = ?e, "login lookup failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "login error").into_response();
        }
    };

    // The password is right, but it was a first / temporary one and its
    // validity ran out: no session. The attempt stays counted as a failure.
    // Told only to someone who typed the right password, so it gives a
    // guesser nothing they can use. A failed check refuses (closed).
    if db::users::initial_password_expired(pool, &user.id).await.unwrap_or(true) {
        let key = format!("login.failed|{address}");
        state.activity.record_limited(
            "login.failed",
            &key,
            LOGIN_FAILED_ROWS_PER_MINUTE,
            crate::activity::ActivityEvent::login_failed(
                Some(user.username.clone()),
                "initial-password-expired",
            )
            .with_client(client),
        );
        return login_error(&state, loc, theme, "initial-expired", false, next.clone().unwrap_or_default())
            .await;
    }

    remember_sign_in(&state, state.login_limiter.success(attempt), verified_at).await;
    forget_if_password_changed(&state, &user.username, verified_at).await;
    // Minted at the generation read in the same row as the password and
    // role that were verified: a demotion, reset or delete that landed
    // while the slow check ran has already moved (or removed) it, so this
    // session is refused from its first use (security review 2026-11-19).
    let session_id = state
        .admin_sessions
        .create_at_epoch(user.role, Some(user.username.clone()), epoch, Some(user.id.clone()))
        .await;
    // Record the successful password login (#1021). Non-blocking enqueue;
    // the session id is the dedup key so the same login isn't double-counted
    // across HA instances. (Break-glass token logins are operator emergency
    // access and intentionally not surfaced as user activity.)
    state.activity.record(
        crate::activity::ActivityEvent::login_success(
            user.username.clone(),
            crate::activity::AuthMethod::Password,
            session_id.clone(),
            None,
        )
        .with_client(client),
    );
    issue_session_cookie(&state, &cookies, &headers, session_id);

    // First login with an admin-assigned password ⇒ ask whether to
    // change it.
    if user.must_change_password {
        let target = match next.as_deref() {
            // Already headed for the password page: go there as is.
            Some(next) if next.split(['?', '#']).next() == Some(PASSWORD_PATH) => next.to_string(),
            Some(next) => super::with_next_query(PASSWORD_PATH, next),
            None => PASSWORD_PATH.to_string(),
        };
        return Redirect::to(&target).into_response();
    }

    let target = match next {
        Some(target) => target,
        None => {
            let referer = headers.get(REFERER).and_then(|v| v.to_str().ok());
            let raw_path = super::same_origin_path(referer, user.role.home());
            // Under a base path (#173), referer paths come in as
            // `/box/admin/specs` — strip the prefix before the `/admin/`
            // and `/` checks so a non-admin signing in from `/box/admin/X`
            // returns to `X`, not the dashboard. The response middleware
            // re-prefixes the `Location` on the way out.
            let path = strip_base_prefix(&raw_path, &state.base_path);
            if path == "/" {
                // Signed in from the public landing — return there so the
                // viewer sees the apps their groups unlock (#155), rather
                // than bouncing a non-admin into the panel.
                path.to_string()
            } else if path.starts_with("/admin/")
                && !path.starts_with("/admin/login")
                && user.role.can_access_section(section_for_admin_path(path))
            {
                path.to_string()
            } else {
                user.role.home().to_string()
            }
        }
    };
    Redirect::to(&target).into_response()
}

/// Strip a normalized base-path prefix (e.g. `/box`) from a
/// same-origin path so the `/admin/...` and `/` matchers behave the
/// same with or without subpath mounting. `base` is the already-
/// normalized prefix from `AppState.base_path` (`""` for root —
/// leading slash, no trailing slash for everything else, see
/// [`ruscker_config::normalize_base_path`]).
///
/// Query strings ride along: `strip_base_prefix("/box/x?q=1", "/box")`
/// returns `"/x?q=1"`. Callers that only want the path part should
/// split on `?` themselves; today the matchers use `starts_with` /
/// equality, so the query suffix is just preserved as-is.
fn strip_base_prefix<'a>(path: &'a str, base: &str) -> &'a str {
    if base.is_empty() {
        return path;
    }
    // `base` is the normalized form from `AppState.base_path`. If a
    // caller hands us a trailing-slashed or empty-as-`/` form, the
    // strip logic below silently misbehaves.
    debug_assert!(
        !base.ends_with('/') && base != "/" && base.starts_with('/'),
        "base must be normalized: leading slash, no trailing slash, never bare `/` ({base:?})"
    );
    if let Some(rest) = path.strip_prefix(base) {
        // `/box` → "" (the canonical landing) or `/box/foo` → `/foo`.
        if rest.is_empty() {
            "/"
        } else if rest.starts_with('/') {
            rest
        } else {
            // `/boxes` happens to start with `/box` but isn't under it.
            path
        }
    } else {
        path
    }
}

/// The account's own password page.
const PASSWORD_PATH: &str = "/admin/account/password";

/// Validate an explicit post-login destination and normalize it to the
/// router's base-less form. Deliberately a short allowlist — arbitrary
/// admin paths keep using the existing role-aware Referer fallback:
///
/// * `/app/...`, produced by the restricted-app guard;
/// * exactly `/oauth/authorize`, produced by the OIDC provider when a
///   client sends a user who is not signed in yet. After login the
///   browser returns there and the authorization continues;
/// * exactly [`PASSWORD_PATH`], a client system's "change your password"
///   link: the session extractor sends a signed-out visitor to the login
///   with it, and after login the person lands where they asked.
fn app_next_path(next: Option<&str>, base: &str) -> Option<String> {
    let path = super::local_next_path(next)?;
    let path = strip_base_prefix(path, base);
    let path_only = path.split(['?', '#']).next().unwrap_or(path);
    (path_only.starts_with("/app/")
        || path_only == "/oauth/authorize"
        // A client system's "change your password" link (#1068): after
        // signing in, the person lands on the page they asked for.
        || path_only == PASSWORD_PATH)
        .then(|| path.to_string())
}

#[derive(Debug, Deserialize)]
pub struct TokenForm {
    pub token: String,
    pub next: Option<String>,
}

/// Break-glass login with `RUSCKER_ADMIN_TOKEN`. Always grants an
/// Admin session (actor = `None` ⇒ "token" in the audit log). If no
/// admin account exists yet, it routes to the first-admin setup.
async fn token_login(
    State(state): State<AppState>,
    cookies: Cookies,
    loc: Locale,
    theme: Theme,
    headers: HeaderMap,
    peer: crate::routes::proxy::MaybePeer,
    Form(form): Form<TokenForm>,
) -> Response {
    if !state.admin_auth.is_configured() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "RUSCKER_ADMIN_TOKEN is not set — admin disabled",
        )
            .into_response();
    }
    let next = app_next_path(form.next.as_deref(), &state.base_path);
    // No account here, and one secret that opens everything: the token
    // form has a low ceiling of its own that ignores the address, and
    // shares no counter with the password form.
    let client = crate::activity::ClientInfo::from_request(&state, &headers, peer.0.as_ref());
    let address = crate::activity::address_bucket(client.ip.as_deref());
    let attempt = match state.login_limiter.begin_token(&address) {
        Ok(attempt) => attempt,
        Err(wait) => {
            return rate_limited(&state, loc, theme, true, next.unwrap_or_default(), wait).await
        }
    };
    if !state.admin_auth.matches_token(&form.token) {
        cookies.remove(Cookie::new(COOKIE_NAME, ""));
        return login_error(
            &state,
            loc,
            theme,
            "wrong-token",
            true,
            next.clone().unwrap_or_default(),
        ).await;
    }

    remember_sign_in(&state, state.login_limiter.success(attempt), chrono::Utc::now()).await;
    let session_id = state.admin_sessions.create(Role::Admin, None).await;
    issue_session_cookie(&state, &cookies, &headers, session_id);

    // No admin account yet (and a DB to create one in) ⇒ run setup.
    let need_setup = match state.db.as_ref() {
        Some(pool) => !db::users::any_admin_exists(pool).await.unwrap_or(false),
        None => false,
    };
    if need_setup {
        Redirect::to("/admin/setup").into_response()
    } else {
        Redirect::to(next.as_deref().unwrap_or("/admin/dashboard")).into_response()
    }
}

// ── First-admin setup ────────────────────────────────────────────

async fn setup_form(
    _: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    // Setup is admin-gated and only meaningful before the first admin
    // account exists. Once one does, send the operator to the dashboard.
    if let Some(pool) = state.db.as_ref() {
        if db::users::any_admin_exists(pool).await.unwrap_or(false) {
            return Redirect::to("/admin/dashboard").into_response();
        }
    } else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no database — start with --db",
        )
            .into_response();
    }
    render(&SetupPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        error: "",
    })
}

#[derive(Debug, Deserialize)]
pub struct SetupForm {
    pub username: String,
    pub password: String,
    pub confirm: String,
}

async fn setup_submit(
    _: RequireAdmin,
    State(state): State<AppState>,
    cookies: Cookies,
    loc: Locale,
    theme: Theme,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no database — start with --db",
        )
            .into_response();
    };
    // Guard re-setup: only valid while no admin exists.
    if db::users::any_admin_exists(pool).await.unwrap_or(false) {
        return Redirect::to("/admin/dashboard").into_response();
    }

    let setup_err = |error: &'static str| {
        render(&SetupPage {
            locale: loc,
            theme,
            locales: &state.locales,
            locales_all: &Locale::ALL,
            base: state.base_path.clone(),
            error,
        })
    };
    let username = db::users::normalize_username(&form.username);
    if username.is_empty() {
        return setup_err("exists"); // empty username reuses the generic field error
    }
    if !crate::auth::password_meets_policy(&form.password) {
        return setup_err("short");
    }
    if form.password != form.confirm {
        return setup_err("mismatch");
    }

    if let Err(e) = db::users::create(
        pool,
        &username,
        &form.password,
        Role::Admin,
        false,
        &[],
        Some("token"),
    )
    .await
    {
        tracing::error!(error = ?e, "create first admin failed");
        return setup_err("exists");
    }

    // Swap the break-glass token session for a real account session.
    if let Some(c) = cookies.get(COOKIE_NAME) {
        state.admin_sessions.remove(c.value()).await;
    }
    // Minted against the account just created: its id and generation.
    let Ok(Some((account_id, role, epoch))) = db::users::account_ref(pool, &username).await else {
        return setup_err("exists");
    };
    let session_id = state
        .admin_sessions
        .create_at_epoch(role, Some(username), epoch, Some(account_id))
        .await;
    issue_session_cookie(&state, &cookies, &headers, session_id);
    Redirect::to("/admin/dashboard").into_response()
}

// ── Self-service password change + first-login prompt ─────────────

#[derive(Debug, Deserialize)]
struct PasswordQuery {
    next: Option<String>,
    /// The client system that sent the person here.
    client_id: Option<String>,
    /// `1` right after a successful change.
    changed: Option<String>,
}

async fn password_form(
    session: AdminSession,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(query): Query<PasswordQuery>,
) -> Response {
    // Break-glass token sessions have no account to change. Say so
    // instead of bouncing to the dashboard: an operator who signed in
    // with the token to recover a forgotten password clicks exactly
    // this menu item, and a silent redirect looks like a broken page.
    let Some(actor) = session.actor.clone() else {
        return render(&AccountPasswordPage {
            locale: loc,
            theme,
            locales: &state.locales,
            locales_all: &Locale::ALL,
            base: state.base_path.clone(),
            nav_section: "",
            role: session.role,
            first: false,
            no_account: true,
            error: "",
            next: String::new(),
            back: None,
            changed: false,
        });
    };
    let first = match state.db.as_ref() {
        Some(pool) => db::users::fetch(pool, &actor)
            .await
            .ok()
            .flatten()
            .map(|u| u.must_change_password)
            .unwrap_or(false),
        None => false,
    };
    let next = app_next_path(query.next.as_deref(), &state.base_path).unwrap_or_default();
    let back = client_back(&state, query.client_id.as_deref()).await;
    // `changed=1` is only a hint in the URL, so anyone can put it in a
    // link: it never hides the form from an account that still MUST
    // change its password, and it claims nothing beyond "changed".
    let changed = back.is_some() && query.changed.is_some() && !first;
    render(&AccountPasswordPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "",
        role: session.role,
        first,
        no_account: false,
        error: "",
        next,
        back,
        changed,
    })
}

#[derive(Debug, Deserialize)]
pub struct PasswordForm {
    pub current: String,
    pub new_password: String,
    pub confirm: String,
    pub next: Option<String>,
    /// Carried from the page: the client system to link back to.
    pub client_id: Option<String>,
}

async fn password_submit(
    session: AdminSession,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    cookies: Cookies,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Response {
    let Some(actor) = session.actor.clone() else {
        return Redirect::to("/admin/dashboard").into_response();
    };
    let Some(pool) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no database — start with --db",
        )
            .into_response();
    };
    let next = app_next_path(form.next.as_deref(), &state.base_path);
    let back = client_back(&state, form.client_id.as_deref()).await;

    // First login is mandatory (#454): there is no "keep current"
    // escape — the only way past the prompt is a real password change
    // below, which clears `must_change_password` via `set_password`.
    let first = db::users::fetch(pool, &actor)
        .await
        .ok()
        .flatten()
        .map(|u| u.must_change_password)
        .unwrap_or(false);
    let pw_err = |error: &'static str| {
        render(&AccountPasswordPage {
            locale: loc,
            theme,
            locales: &state.locales,
            locales_all: &Locale::ALL,
            base: state.base_path.clone(),
            nav_section: "",
            role: session.role,
            first,
            no_account: false,
            error,
            next: next.clone().unwrap_or_default(),
            back: back.as_ref().map(|b| ClientBack {
                client_id: b.client_id.clone(),
                name: b.name.clone(),
                uri: b.uri.clone(),
            }),
            changed: false,
        })
    };

    if !crate::auth::password_meets_policy(&form.new_password) {
        return pw_err("short");
    }
    if form.new_password != form.confirm {
        return pw_err("mismatch");
    }
    // The current-password check is a password oracle for whoever holds a
    // session (security review 2026-11-19): it shares the re-authentication
    // budget of the MFA pages, counted BEFORE the slow verification so a
    // parallel burst cannot run past it.
    if !crate::mfa::REAUTH_LIMITER.try_reserve(&actor) {
        let mut resp = pw_err("rate-limited");
        *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, axum::http::HeaderValue::from_static("60"));
        return resp;
    }
    // Verify the current password before allowing a change — and keep
    // WHICH account, at WHICH generation, it verified: the change below is
    // applied only while both still hold.
    let (verified, verified_epoch) =
        match db::users::verify_login_with_epoch(pool, &actor, &form.current).await {
            Ok(Some(pair)) => pair,
            _ => return pw_err("wrong-current"),
        };
    crate::mfa::REAUTH_LIMITER.record_success(&actor);
    // The same password again is not a change — and it would clear a
    // mandatory rotation while keeping the administrator-assigned secret.
    if form.new_password == form.current {
        return pw_err("same");
    }

    // Applied only to the account and generation just verified, which must
    // also be the generation this session was confirmed under; the role
    // and the NEW generation come back from the same statement. If another
    // change got there first (a second password change, a demotion, a
    // delete), nothing is written and this request mints nothing: it must
    // not adopt that change's generation (Codex review of #1123).
    let changed = if verified_epoch == session.epoch {
        db::users::set_own_password(pool, &actor, &form.new_password, &verified.id, verified_epoch).await
    } else {
        Ok(None)
    };
    let (role, epoch) = match changed {
        Ok(Some(pair)) => pair,
        Ok(None) => return Redirect::to("/admin/login").into_response(),
        Err(e) => {
            tracing::error!(error = ?e, "password change failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "save failed").into_response();
        }
    };
    // A new password: forget where the account was known to the sign-in
    // throttle — whoever had the old one must not keep the exemption.
    forget_known_sign_ins(&state, &actor).await;

    // A self-service password change must invalidate every OTHER live
    // session for this account (#739) — changing the password is the
    // natural response to a suspected session compromise, and there is
    // no separate "log out everywhere" control. The admin-reset path
    // already does this (#544); this path was the gap. `revoke_by_actor`
    // also kills the session making this request, so mint a fresh one
    // and re-issue the cookie: every other session dies, the user
    // stays signed in.
    // Only the sessions of earlier generations: one already issued under
    // the new password elsewhere stays.
    state
        .admin_sessions
        .revoke_account_before_epoch(&actor, &verified.id, epoch)
        .await;
    // The new session: the role and generation the change itself returned,
    // for the account it verified. A change landing after it moves the
    // generation again and refuses this session too.
    state.invalidate_identity_cache();
    let session_id = state
        .admin_sessions
        .create_at_epoch(role, Some(actor.clone()), epoch, Some(verified.id.clone()))
        .await;
    issue_session_cookie(&state, &cookies, &headers, session_id);
    // Return to the app that triggered authentication when one was carried
    // through the mandatory password rotation. Sent here by a client
    // system: the page again, saying it is done, with the way back to that
    // system. Otherwise the role home (a Viewer goes to the portal, not
    // the dashboard it cannot open).
    if let Some(next) = next.as_deref() {
        return Redirect::to(next).into_response();
    }
    if let Some(b) = back {
        return Redirect::to(&format!("{PASSWORD_PATH}?client_id={}&changed=1", b.client_id)).into_response();
    }
    Redirect::to(session.role.home()).into_response()
}

/// Map an `/admin/...` path to the `nav_section` it belongs to, for
/// role-gating the post-login redirect. Order matters: the per-replica
/// logs live under `/admin/dashboard/logs`, so that prefix must be
/// checked before the standalone daemon-log `/admin/logs`.
fn section_for_admin_path(path: &str) -> &'static str {
    if path.starts_with("/admin/dashboard") {
        "dashboard"
    } else if path.starts_with("/admin/disk") {
        "disk"
    } else if path.starts_with("/admin/specs") {
        "specs"
    } else if path.starts_with("/admin/media") {
        "images"
    } else if path.starts_with("/admin/sso-") {
        // SSO section: client registry + access log (#1079).
        "sso"
    } else if path.starts_with("/admin/credentials") {
        "credentials"
    } else if path.starts_with("/admin/landing") {
        "landing"
    } else if path.starts_with("/admin/blocks") {
        "blocks"
    } else if path.starts_with("/admin/audit") {
        "audit"
    } else if path.starts_with("/admin/logs") {
        "logs"
    } else if path.starts_with("/admin/schedules") {
        "schedules"
    } else if path.starts_with("/admin/users") {
        "users"
    } else if path.starts_with("/admin/groups") {
        "groups"
    } else {
        // /admin root and anything unrecognised → dashboard (every
        // role can reach it).
        "dashboard"
    }
}

async fn logout(_: MaybeAdminSession, State(state): State<AppState>, cookies: Cookies) -> Redirect {
    // The browser forgets the cookie either way. When the server could not
    // record the sign-out, the login page says so instead of pretending
    // (Codex review of #1123).
    if end_browser_session(&state, &cookies).await {
        Redirect::to("/admin/login")
    } else {
        Redirect::to("/admin/login?error=signout-unconfirmed")
    }
}

/// End this browser's portal session: the admin button and a client
/// system's "sign out everywhere" (`/oauth/logout`) do the same thing.
pub(crate) async fn end_browser_session(state: &AppState, cookies: &Cookies) -> bool {
    // Invalidate the session server-side so a copied cookie is dead too,
    // then clear the browser's copy.
    if let Some(c) = cookies.get(COOKIE_NAME) {
        let sid = c.value().to_string();
        // stop-on-logout (#337): resolve the user *before* invalidating,
        // then end their indexed app sessions (on specs that opted in)
        // right away — the replicas go idle and the scaler reaps them,
        // instead of waiting out the heartbeat timeout.
        // Only a CONFIRMED session may act for its account here: a stale or
        // revoked one must not end the account's live app sessions (Codex
        // review of #1123). Its id is still removed below either way.
        if let Some(info) = crate::auth::confirm_session(state, &sid).await {
            if let Some(user) = info.actor {
                if let Some((_, session_ids)) = state.logout_index.remove(&user) {
                    let n = session_ids.len();
                    for app_sid in session_ids {
                        state.sessions.end_session(&state.replicas, app_sid).await;
                    }
                    if n > 0 {
                        tracing::info!(user = %user, ended = n, "stop-on-logout: ended user's app sessions");
                    }
                }
            }
        }
        let recorded = state.admin_sessions.remove(&sid).await;
        let mut c = Cookie::new(COOKIE_NAME, "");
        c.set_path("/");
        cookies.remove(c);
        return recorded;
    }
    let mut c = Cookie::new(COOKIE_NAME, "");
    c.set_path("/");
    cookies.remove(c);
    true
}

/// Shared `Template → Response` (matches what landing.rs uses).
pub(crate) fn render<T: Template>(t: &T) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(error = ?err, "admin template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "template error").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{app_next_path, strip_base_prefix};
    use super::{LoginPage, SetupPage};
    use crate::i18n::{Locale, Locales};
    use crate::theme::Theme;
    use askama::Template;

    /// Minimal AppState over an in-memory SQLite DB with admin auth
    /// configured — just enough for account-route tests.
    async fn state_with_db() -> crate::AppState {
        use std::sync::Arc;
        let pool = crate::db::ConfigDb::Sqlite(crate::db::open_memory().await.expect("memory db"));
        crate::AppState {
            config: Arc::new(ruscker_config::Config::from_yaml("proxy:\n  specs: []").expect("config")),
            base_path: Arc::from(""),
            locales: Arc::new(Locales::load().expect("load locales")),
            admin_auth: crate::auth::AdminAuth::with_token("break-glass-token"),
            admin_sessions: Arc::new(crate::auth::InMemoryAdminSessionStore::default()),
            log_buffer: None,
            login_limiter: Arc::new(crate::auth::LoginRateLimiter::default_policy()),
            public_forms: Default::default(),
            api_limiter: Arc::new(crate::ratelimit::ApiRateLimiter::new()),
            db: Some(pool),
            images_dir: None,
            master_key: Default::default(),
            backend: None,
            replicas: Arc::new(tokio::sync::RwLock::new(ruscker_core::ReplicaRegistry::new())),
            cookie_key: ruscker_proxy::sticky::CookieKey::random(),
            spawn_locks: Arc::new(dashmap::DashMap::new()),
            sessions: Arc::new(crate::sessions::InMemorySessionStore::new()),
            logout_index: Arc::new(dashmap::DashMap::new()),
            leader: Arc::new(crate::leader::AlwaysLeader),
            metrics: crate::metrics_cache::MetricsCache::new(),
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            spec_cache: Arc::new(dashmap::DashMap::new()),
            identity_cache: Default::default(),
            catalog_cache: Arc::new(tokio::sync::RwLock::new(None)),
            access_counter: Arc::new(crate::access_counter::AccessCounter::default()),
            alerts: crate::alerts::AlertSink::default(),
            mailer: crate::mailer::MailSink::default(),
            activity: crate::activity::ActivitySink::default(),
        }
    }

    // #739: a self-service password change must revoke every OTHER live
    // session for the account (an attacker's stolen session must die),
    // while the user making the change stays signed in on a freshly
    // minted session.
    #[tokio::test]
    async fn self_password_change_revokes_other_sessions_but_keeps_the_user_in() {
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;

        let state = state_with_db().await;
        let pool = state.db.as_ref().unwrap();
        crate::db::users::create(
            pool,
            "alice",
            "old-password-1",
            crate::auth::Role::Editor,
            false,
            &[],
            None,
        )
        .await
        .expect("create user");

        // Two live sessions: the requester's and a second device's
        // (the one a compromise would ride).
        let mine = state
            .admin_sessions
            .create(crate::auth::Role::Editor, Some("alice".into()))
            .await;
        let other = state
            .admin_sessions
            .create(crate::auth::Role::Editor, Some("alice".into()))
            .await;

        let app = axum::Router::new()
            .route(
                "/admin/account/password",
                axum::routing::post(super::password_submit),
            )
            .layer(tower_cookies::CookieManagerLayer::new())
            .with_state(state.clone());
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/account/password")
                    .header(header::COOKIE, format!("{}={}", crate::auth::COOKIE_NAME, mine))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "current=old-password-1&new_password=New!password-2&confirm=New!password-2",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "change accepted");

        // The other device's session is dead; so is the requester's old id.
        assert!(
            state.admin_sessions.validate(&other).await.is_none(),
            "the second session must be revoked by the password change"
        );
        assert!(
            state.admin_sessions.validate(&mine).await.is_none(),
            "the old session id must not survive either"
        );

        // The response re-issues a fresh, VALID session cookie — the
        // user who changed the password stays signed in.
        let set = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("a session cookie is re-issued");
        let new_sid = set
            .split(';')
            .next()
            .and_then(|kv| kv.strip_prefix(&format!("{}=", crate::auth::COOKIE_NAME)))
            .expect("cookie carries the new session id");
        let info = state
            .admin_sessions
            .validate(new_sid)
            .await
            .expect("the fresh session is live");
        assert_eq!(info.actor.as_deref(), Some("alice"));

        // And the new password is the one that verifies.
        assert!(crate::db::users::verify_login(pool, "alice", "New!password-2")
            .await
            .expect("verify")
            .is_some());
    }

    #[test]
    fn strip_base_prefix_root_is_noop() {
        assert_eq!(strip_base_prefix("/admin/specs", ""), "/admin/specs");
        assert_eq!(strip_base_prefix("/", ""), "/");
    }

    #[test]
    fn strip_base_prefix_removes_matching_prefix() {
        assert_eq!(strip_base_prefix("/box/admin/specs", "/box"), "/admin/specs");
        assert_eq!(strip_base_prefix("/box/", "/box"), "/");
        // Bare canonical landing under the prefix.
        assert_eq!(strip_base_prefix("/box", "/box"), "/");
    }

    #[test]
    fn strip_base_prefix_keeps_non_matching_paths() {
        // `/boxes` starts with `/box` but is not under the prefix.
        assert_eq!(strip_base_prefix("/boxes", "/box"), "/boxes");
        assert_eq!(strip_base_prefix("/other/path", "/box"), "/other/path");
    }

    #[test]
    fn strip_base_prefix_preserves_query_strings() {
        // Query strings ride along the suffix — same matcher
        // behavior as a no-base-path deployment.
        assert_eq!(
            strip_base_prefix("/box/admin/specs?page=2", "/box"),
            "/admin/specs?page=2"
        );
        assert_eq!(strip_base_prefix("/box/?theme=dark", "/box"), "/?theme=dark");
    }

    #[test]
    fn app_next_accepts_only_app_paths_and_strips_the_base_path() {
        assert_eq!(
            app_next_path(Some("/box/app/analysts/report?tab=2"), "/box"),
            Some("/app/analysts/report?tab=2".to_string())
        );
        assert_eq!(
            app_next_path(Some("/app/demo/"), ""),
            Some("/app/demo/".to_string())
        );
        assert_eq!(
            app_next_path(Some("https://evil.example/app/demo"), ""),
            None
        );
        assert_eq!(app_next_path(Some("//evil.example/app/demo"), ""), None);
        // The password page, with its query (a client system's link).
        assert_eq!(
            app_next_path(Some("/admin/account/password?client_id=ykatu"), ""),
            Some("/admin/account/password?client_id=ykatu".to_string())
        );
        assert_eq!(app_next_path(Some("/admin/users"), ""), None, "other admin pages are not accepted");
        assert_eq!(app_next_path(Some("/admin/account/password/x"), ""), None);
        assert_eq!(app_next_path(Some("/admin/dashboard"), ""), None);
        // The OIDC authorization endpoint, and only that exact path.
        assert_eq!(
            app_next_path(Some("/box/oauth/authorize?client_id=x&state=1"), "/box"),
            Some("/oauth/authorize?client_id=x&state=1".to_string())
        );
        assert_eq!(app_next_path(Some("/oauth/token"), ""), None);
        assert_eq!(app_next_path(Some("/oauth/authorize/extra"), ""), None);
    }

    /// The login page for a given mode: token form or not, and signing
    /// in for an SSO client or not.
    fn render_login(locales: &Locales, bootstrap: bool, sso: bool) -> String {
        LoginPage {
            locale: Locale::En,
            theme: Theme::Auto,
            locales,
            locales_all: &Locale::ALL,
            base: std::sync::Arc::from(""),
            error: "",
            bootstrap,
            next: "/app/demo/?tab=1".to_string(),
            next_encoded: "%2Fapp%2Fdemo%2F%3Ftab%3D1".to_string(),
            brand_title: "Ruscker".to_string(),
            brand_logo: None,
            theme_style: String::new(),
            layout: "card",
            side_image: None,
            sso_client: sso.then(|| super::SsoClientBrand { name: "Ykatu".into(), logo_src: None }),
            show_forgot_password: false,
            show_request_access: false,
        }
        .render()
        .expect("render login")
    }

    #[test]
    fn login_page_carries_app_next_across_login_modes() {
        let locales = Locales::load().expect("load locales");
        let html = render_login(&locales, false, false);
        assert!(html.contains(r#"name="next" value="/app/demo/?tab=1""#));
        // From the token form, the way back to the password form keeps the
        // destination.
        let html = render_login(&locales, true, false);
        assert!(html.contains(r#"name="next" value="/app/demo/?tab=1""#));
        assert!(html.contains(r#"href="/admin/login?next=%2Fapp%2Fdemo%2F%3Ftab%3D1""#));
    }

    /// The admin token is the operator's break-glass at
    /// `/admin/login?token=1`: the password form does not offer it. And a
    /// sign-in for another system does not point at this portal's catalog.
    #[test]
    fn login_page_offers_no_token_link_and_no_portal_link_for_sso() {
        let locales = Locales::load().expect("load locales");
        let plain = render_login(&locales, false, false);
        assert!(!plain.contains("token=1"), "no token link on the password form");
        assert!(plain.contains(r#"<a href="/">"#), "the portal link stays on a plain login");
        let sso = render_login(&locales, false, true);
        assert!(!sso.contains("token=1"));
        assert!(!sso.contains(r#"<a href="/">"#), "no portal link when signing in for a system");
        assert!(sso.contains("Ykatu"));
    }

    // The favicon set lives in the shared `_favicons.html` partial; the
    // standalone login/setup heads must include it so Safari has the raster
    // .ico/.png to fall back on (Safari can ignore the SVG favicon and
    // otherwise keep a stale origin-root icon when moving admin → landing).
    #[test]
    fn login_page_includes_raster_favicons() {
        let locales = Locales::load().expect("load locales");
        let html = LoginPage {
            locale: Locale::En,
            theme: Theme::Auto,
            locales: &locales,
            locales_all: &Locale::ALL,
            base: std::sync::Arc::from(""),
            error: "",
            bootstrap: false,
            next: String::new(),
            next_encoded: String::new(),
            brand_title: "Ruscker".to_string(),
            brand_logo: None,
            theme_style: String::new(),
            layout: "card",
            side_image: None,
            sso_client: None,
            show_forgot_password: false,
            show_request_access: false,
        }
        .render()
        .expect("render login");
        assert!(html.contains("/favicon.ico"), "login must link /favicon.ico");
        assert!(
            html.contains("/favicon-32.png"),
            "login must link /favicon-32.png"
        );
    }

    #[test]
    fn setup_page_includes_raster_favicons() {
        let locales = Locales::load().expect("load locales");
        let html = SetupPage {
            locale: Locale::En,
            theme: Theme::Auto,
            locales: &locales,
            locales_all: &Locale::ALL,
            base: std::sync::Arc::from(""),
            error: "",
        }
        .render()
        .expect("render setup");
        assert!(html.contains("/favicon.ico"), "setup must link /favicon.ico");
        assert!(
            html.contains("/favicon-32.png"),
            "setup must link /favicon-32.png"
        );
    }

    // The perceived-speed partial (#623) — the top navigation progress bar
    // and its MPA driver script — is included by both admin layouts and the
    // standalone login/setup pages, so every navigable admin page gets it.
    // Login is standalone (own <body>); render it and assert the bar is
    // wired (the `.topbar-progress` primitive itself lives in input.css).
    #[test]
    fn admin_layout_mounts_nav_progress_bar() {
        let locales = Locales::load().expect("load locales");
        let html = LoginPage {
            locale: Locale::En,
            theme: Theme::Auto,
            locales: &locales,
            locales_all: &Locale::ALL,
            base: std::sync::Arc::from(""),
            error: "",
            bootstrap: false,
            next: String::new(),
            next_encoded: String::new(),
            brand_title: "Ruscker".to_string(),
            brand_logo: None,
            theme_style: String::new(),
            layout: "card",
            side_image: None,
            sso_client: None,
            show_forgot_password: false,
            show_request_access: false,
        }
        .render()
        .expect("render login");
        assert!(
            html.contains(r#"id="ruscker-progress""#),
            "admin layout must mount the nav progress bar"
        );
        assert!(
            html.contains("topbar-progress"),
            "nav progress bar must carry the .topbar-progress class"
        );
    }
}
