//! Self-service flows end to end through the router (#1136): password
//! recovery by e-mail link and the access-request queue.
//!
//! Real temp-file SQLite and `Router::oneshot`; nothing is sent — the mail
//! queue has no worker in these tests.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ruscker_admin::auth::{AdminAuth, Role};
use ruscker_admin::db::{self, ConfigDb};
use ruscker_admin::{router, AppState};
use ruscker_config::Config;
use std::sync::Arc;
use tower::ServiceExt;

const YAML: &str = "proxy:\n  title: Test\n  specs: []\n";

async fn state_with_db() -> (AppState, sqlx::SqlitePool) {
    std::env::set_var("DOCKER_REGISTRY_PASSWORD", "test");
    let path = std::env::temp_dir().join(format!("ruscker-users-{}.db", uuid::Uuid::new_v4()));
    let pool = ruscker_admin::db::open(&path).await.expect("open db");
    let config = Config::from_yaml(YAML).expect("parse config");
    let locales = ruscker_admin::i18n::Locales::load().expect("load locales");
    let state = AppState {
        config: Arc::new(config),
        base_path: Arc::from(""),
        locales: Arc::new(locales),
        admin_auth: AdminAuth::with_token("break-glass-tok"),
        admin_sessions: Arc::new(ruscker_admin::auth::InMemoryAdminSessionStore::default()),
        log_buffer: None,
        login_limiter: Arc::new(ruscker_admin::auth::LoginRateLimiter::default_policy()),
        api_limiter: Arc::new(ruscker_admin::ratelimit::ApiRateLimiter::new()),
        db: Some(ruscker_admin::db::ConfigDb::Sqlite(pool.clone())),
        images_dir: None,
        master_key: Default::default(),
        backend: None,
        replicas: Arc::new(tokio::sync::RwLock::new(Default::default())),
        cookie_key: ruscker_proxy::sticky::CookieKey::random(),
        spawn_locks: Arc::new(dashmap::DashMap::new()),
        sessions: Arc::new(ruscker_admin::sessions::InMemorySessionStore::new()),
        logout_index: Arc::new(dashmap::DashMap::new()),
        leader: Arc::new(ruscker_admin::leader::AlwaysLeader),
        metrics: ruscker_admin::metrics_cache::MetricsCache::new(),
        draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        spec_cache: std::sync::Arc::new(dashmap::DashMap::new()),
        identity_cache: Default::default(),
        catalog_cache: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        access_counter: std::sync::Arc::new(ruscker_admin::access_counter::AccessCounter::default()),
        alerts: ruscker_admin::alerts::AlertSink::default(),
        mailer: ruscker_admin::mailer::MailSink::default(),
        activity: ruscker_admin::activity::ActivitySink::default(),
    };
    (state, pool)
}

/// One request; returns status, `Location`, the session cookie set (if any)
/// and the body.
async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    body: &str,
    cookie: Option<&str>,
) -> (StatusCode, String, Option<String>, String) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    let resp = router(state.clone())
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let header = |name: &str| {
        resp.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
    };
    let location = header("location");
    let cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(ruscker_admin::auth::COOKIE_NAME))
        .and_then(|v| v.split(';').next())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20).await.unwrap();
    (status, location, cookie, String::from_utf8_lossy(&bytes).into_owned())
}

async fn sign_in(state: &AppState, username: &str, password: &str) -> Option<String> {
    let body = format!("username={username}&password={}", urlencode(password));
    call(state, "POST", "/admin/login", &body, None).await.2
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn account(db: &ConfigDb, name: &str, role: Role, groups: &[&str], email: Option<&str>) {
    let groups: Vec<String> = groups.iter().map(|g| g.to_string()).collect();
    db::users::create_with_profile(
        db,
        name,
        "StartPass1!",
        role,
        false,
        &groups,
        db::users::ProfileInput { email, ..Default::default() },
        None,
    )
    .await
    .unwrap();
}

async fn enable(db: &ConfigDb, mail: bool, requests: bool) {
    let mut pairs = vec![(db::settings::ACCESS_REQUESTS_ENABLED, requests.to_string())];
    if mail {
        pairs.extend([
            (db::settings::SMTP_ENABLED, "true".to_string()),
            (db::settings::SMTP_HOST, "relay.example.org".to_string()),
            (db::settings::SMTP_FROM, "portal@example.org".to_string()),
            (db::settings::SMTP_PUBLIC_URL, "https://portal.example.org".to_string()),
        ]);
    }
    for (k, v) in pairs {
        db::settings::set(db, k, &v, None).await.unwrap();
    }
}

/// The first password shown on the approval page, read out of the notice.
fn shown_password(html: &str) -> String {
    let notice = html.split("data-keep").nth(1).expect("one-time notice on the page");
    let cells: Vec<&str> = notice.split("<span>").skip(1).collect();
    // Two value cells: username, then password.
    let raw = cells[1].split("</span>").next().unwrap();
    raw.replace("&amp;", "&").replace("&#38;", "&")
}

/// A reset link works once, signs the old sessions out, refuses the current
/// password as the "new" one, and is not derailed by a stale cookie.
#[tokio::test]
async fn reset_link_changes_the_password_once() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, true, false).await;
    account(&db, "alice", Role::Viewer, &[], Some("alice@example.org")).await;
    let alice = db::users::fetch(&db, "alice").await.unwrap().unwrap();
    let old_session = sign_in(&state, "alice", "StartPass1!").await.expect("signed in");

    let issue = || db::password_resets::issue(
        &db,
        &alice.id,
        db::password_resets::TokenPurpose::Reset,
        chrono::Duration::minutes(30),
    );
    let token = issue().await.unwrap();

    // The page opens even with a cookie that no longer means anything.
    let (status, _, _, body) = call(
        &state,
        "GET",
        &format!("/admin/reset-password?token={token}"),
        "",
        Some(&format!("{}=stale-or-unknown", ruscker_admin::auth::COOKIE_NAME)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a stale cookie must not bounce the reset page");
    assert!(body.contains(&token));

    // The current password is not a new password.
    let same = format!("token={token}&password={0}&confirm={0}", urlencode("StartPass1!"));
    let (status, location, _, _) = call(&state, "POST", "/admin/reset-password", &same, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(location, "", "no redirect: the reset was refused");
    assert!(sign_in(&state, "alice", "StartPass1!").await.is_some(), "password unchanged");

    let fresh = format!("token={token}&password={0}&confirm={0}", urlencode("BrandNew2@x"));
    let (status, location, _, _) = call(&state, "POST", "/admin/reset-password", &fresh, None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location, "/admin/reset-password?done=1");
    assert!(sign_in(&state, "alice", "StartPass1!").await.is_none());
    assert!(sign_in(&state, "alice", "BrandNew2@x").await.is_some());

    // The session from before the reset is over.
    let (status, location, _, _) =
        call(&state, "GET", "/admin/account/password", "", Some(&old_session)).await;
    assert!(status.is_redirection() && location.starts_with("/admin/login"), "{status} {location}");

    // The link is spent.
    let again = format!("token={token}&password={0}&confirm={0}", urlencode("Another3#y"));
    let (status, location, _, _) = call(&state, "POST", "/admin/reset-password", &again, None).await;
    assert_eq!((status, location.as_str()), (StatusCode::OK, ""));
    assert!(sign_in(&state, "alice", "Another3#y").await.is_none());

    // The audit row is the ordinary password change, with its cause.
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM audit_log WHERE action = 'user.password'
            AND target = 'user:alice' AND diff_json LIKE '%self_service_reset%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
}

/// Forgot-password never issues a link for an account whose e-mail is shared
/// with another account, whichever way it is looked up.
#[tokio::test]
async fn forgot_password_skips_accounts_with_a_shared_address() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, true, false).await;
    account(&db, "solo", Role::Viewer, &[], Some("solo@example.org")).await;
    account(&db, "twin1", Role::Viewer, &[], Some("shared@example.org")).await;
    account(&db, "twin2", Role::Viewer, &[], None).await;
    // A legacy duplicate: written directly, as old data has it.
    sqlx::query("UPDATE users SET email = 'Shared@Example.org' WHERE username = 'twin2'")
        .execute(&pool)
        .await
        .unwrap();

    for id in ["twin1", "twin2", "shared@example.org", "nobody", "solo"] {
        let (status, _, _, _) =
            call(&state, "POST", "/admin/forgot-password", &format!("identifier={id}"), None).await;
        assert_eq!(status, StatusCode::OK, "same answer for {id}");
    }
    let owners: Vec<(String,)> = sqlx::query_as(
        "SELECT u.username FROM password_reset_tokens t JOIN users u ON u.id = t.user_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(owners, vec![("solo".to_string(),)]);
}

/// Approving a new-account request creates ONE account, shows its first
/// password once, and refuses an e-mail address another account has.
#[tokio::test]
async fn approving_a_request_creates_the_account_and_shows_the_password_once() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, false, true).await;
    account(&db, "root", Role::Admin, &[], Some("root@example.org")).await;
    let admin = sign_in(&state, "root", "StartPass1!").await.expect("admin signed in");

    let form = |user: &str, email: &str| {
        format!("username={user}&full_name=N&email={}&setor=S&groups=team-a&justification=please", urlencode(email))
    };
    for (user, email) in [("newbie", "newbie@example.org"), ("thief", "ROOT@example.org")] {
        let (status, _, _, _) = call(&state, "POST", "/request-access", &form(user, email), None).await;
        assert_eq!(status, StatusCode::OK);
    }
    let ids: Vec<(String, String)> =
        sqlx::query_as("SELECT username, id FROM access_requests").fetch_all(&pool).await.unwrap();
    let id = |user: &str| ids.iter().find(|(u, _)| u == user).unwrap().1.clone();

    // Someone else's address: refused, request still pending, no account.
    let (status, location, _, _) = call(
        &state,
        "POST",
        &format!("/admin/access-requests/{}/approve", id("thief")),
        "groups=&note=",
        Some(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(location.ends_with("flash=email-exists"), "{location}");
    assert!(db::users::fetch(&db, "thief").await.unwrap().is_none());
    assert!(db::access_requests::has_pending_for_username(&db, "thief").await.unwrap());

    // A good one: the page answers with the password, never cached.
    let approve = format!("/admin/access-requests/{}/approve", id("newbie"));
    let (status, _, _, body) = call(&state, "POST", &approve, "groups=&note=", Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    let password = shown_password(&body);
    assert!(ruscker_admin::auth::password_meets_policy(&password), "{password:?}");
    let user = db::users::fetch(&db, "newbie").await.unwrap().expect("account created");
    assert_eq!(user.role, Role::Viewer);
    assert_eq!(user.groups, vec!["team-a".to_string()]);
    assert!(user.must_change_password);
    assert!(sign_in(&state, "newbie", &password).await.is_some(), "the shown password signs in");

    // It is shown once: the list no longer has it, and a repeat is stale.
    let (_, _, _, list) = call(&state, "GET", "/admin/access-requests", "", Some(&admin)).await;
    assert!(!list.contains(&password));
    let (_, location, _, _) = call(&state, "POST", &approve, "groups=&note=", Some(&admin)).await;
    assert!(location.ends_with("flash=stale"), "{location}");
    let reject = format!("/admin/access-requests/{}/reject", id("newbie"));
    let (_, location, _, _) = call(&state, "POST", &reject, "note=", Some(&admin)).await;
    assert!(location.ends_with("flash=stale"), "{location}");
}

/// A first password stops working once its validity has passed; a new one
/// from an administrator starts the clock again.
#[tokio::test]
async fn an_expired_first_password_cannot_sign_in() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    account(&db, "root", Role::Admin, &[], None).await;
    db::users::create(&db, "carla", "FirstPass1!", Role::Viewer, true, &[], None).await.unwrap();
    let expiry = |pool: sqlx::SqlitePool| async move {
        let (at,): (Option<chrono::DateTime<chrono::Utc>>,) = sqlx::query_as(
            "SELECT initial_password_expires_at FROM users WHERE username = 'carla'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        at
    };
    let at = expiry(pool.clone()).await.expect("a first password has an expiry");
    let hours = (at - chrono::Utc::now()).num_minutes() as f64 / 60.0;
    assert!((71.0..=72.1).contains(&hours), "expires in {hours} h");
    // An account that does not owe a change has none.
    let (root_at,): (Option<String>,) =
        sqlx::query_as("SELECT initial_password_expires_at FROM users WHERE username = 'root'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(root_at.is_none());

    assert!(sign_in(&state, "carla", "FirstPass1!").await.is_some(), "still valid");

    sqlx::query("UPDATE users SET initial_password_expires_at = ? WHERE username = 'carla'")
        .bind(chrono::Utc::now() - chrono::Duration::minutes(1))
        .execute(&pool)
        .await
        .unwrap();
    let (status, _, cookie, body) =
        call(&state, "POST", "/admin/login", "username=carla&password=FirstPass1%21", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(cookie.is_none(), "no session for an expired first password");
    let locales = ruscker_admin::i18n::Locales::load().unwrap();
    let said = ruscker_admin::i18n::Locale::ALL
        .iter()
        .map(|l| locales.t(*l, "admin-login-error-initial-expired", None))
        .find(|text| body.contains(text.as_str()))
        .expect("the page says why, in the page's language");
    // A wrong password gets the ordinary answer, not the expiry one.
    let (_, _, _, body) =
        call(&state, "POST", "/admin/login", "username=carla&password=Wrong", None).await;
    assert!(!body.contains(&said));

    // The administrator assigns a new one: valid again, for a new period.
    let admin = sign_in(&state, "root", "StartPass1!").await.unwrap();
    let carla = db::users::fetch(&db, "carla").await.unwrap().unwrap();
    let (status, _, _, _) = call(
        &state,
        "POST",
        "/admin/users/carla/password",
        &format!("account_id={}&password=Tuvo-Meka-47", carla.id),
        Some(&admin),
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    assert!(expiry(pool.clone()).await.unwrap() > chrono::Utc::now());
    assert!(sign_in(&state, "carla", "Tuvo-Meka-47").await.is_some());
}

/// A group request belongs to ONE account. If that account is deleted and
/// the username created again, approving the old request grants nothing.
#[tokio::test]
async fn a_group_request_does_not_follow_the_username_to_another_account() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, false, true).await;
    account(&db, "root", Role::Admin, &[], None).await;
    account(&db, "bob", Role::Viewer, &[], None).await;
    let admin = sign_in(&state, "root", "StartPass1!").await.unwrap();
    let bob = sign_in(&state, "bob", "StartPass1!").await.unwrap();

    let (status, _, _, _) = call(
        &state,
        "POST",
        "/account/access-request",
        "groups=finance&justification=need+it",
        Some(&bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (id,): (String,) =
        sqlx::query_as("SELECT id FROM access_requests").fetch_one(&pool).await.unwrap();

    db::users::delete(&db, "bob", None).await.unwrap();
    account(&db, "bob", Role::Viewer, &[], None).await;

    let (_, location, _, _) = call(
        &state,
        "POST",
        &format!("/admin/access-requests/{id}/approve"),
        "groups=&note=",
        Some(&admin),
    )
    .await;
    assert!(location.ends_with("flash=stale"), "{location}");
    let second_bob = db::users::fetch(&db, "bob").await.unwrap().unwrap();
    assert!(second_bob.groups.is_empty(), "the new bob got {:?}", second_bob.groups);
}
