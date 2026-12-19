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
        public_forms: Default::default(),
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

/// Wait until `n` recovery links exist (they are issued after the page is
/// answered), then a little longer so a link that should NOT exist would
/// have had time to appear.
async fn wait_for_links(pool: &sqlx::SqlitePool, n: i64) {
    let count = || async {
        let (c,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM password_reset_tokens")
            .fetch_one(pool)
            .await
            .unwrap();
        c
    };
    for _ in 0..200 {
        if count().await >= n {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(count().await, n, "recovery links issued");
}

/// The id of `username`'s request. A public request is stored after the
/// page is answered, so this waits for it to appear.
async fn request_id(pool: &sqlx::SqlitePool, username: &str) -> String {
    for _ in 0..400 {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT id FROM access_requests WHERE username = ?")
                .bind(username)
                .fetch_optional(pool)
                .await
                .unwrap();
        if let Some((id,)) = row {
            return id;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no request of {username} was stored");
}

async fn request_status(pool: &sqlx::SqlitePool, id: &str) -> String {
    let (status,): (String,) = sqlx::query_as("SELECT status FROM access_requests WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    status
}

fn public_form(user: &str, email: &str, groups: &str) -> String {
    format!(
        "username={user}&full_name=Full+Name&email={}&setor=S&groups={groups}&justification=please",
        urlencode(email)
    )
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
    // The link is issued after the answer, in a task of its own.
    wait_for_links(&pool, 1).await;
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
        request_id(&pool, user).await;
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
    // Deleting the account already closed its request (it is not left in
    // the queue for someone to reject by hand).
    assert_eq!(request_status(&pool, &id).await, "rejected");
    let second_bob = db::users::fetch(&db, "bob").await.unwrap().unwrap();
    assert!(second_bob.groups.is_empty(), "the new bob got {:?}", second_bob.groups);
}

/// A request whose account is gone (here: `user_id` lost, as an old row
/// may have it) is closed by the attempt to approve it.
#[tokio::test]
async fn approving_an_orphaned_group_request_closes_it() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, false, true).await;
    account(&db, "root", Role::Admin, &[], None).await;
    account(&db, "bob", Role::Viewer, &[], None).await;
    let admin = sign_in(&state, "root", "StartPass1!").await.unwrap();
    let bob = sign_in(&state, "bob", "StartPass1!").await.unwrap();
    call(&state, "POST", "/account/access-request", "groups=finance&justification=x", Some(&bob)).await;
    let id = request_id(&pool, "bob").await;
    sqlx::query("UPDATE access_requests SET user_id = NULL").execute(&pool).await.unwrap();

    let (_, location, _, _) = call(
        &state,
        "POST",
        &format!("/admin/access-requests/{id}/approve"),
        "groups=&note=",
        Some(&admin),
    )
    .await;
    assert!(location.ends_with("flash=gone"), "{location}");
    assert_eq!(request_status(&pool, &id).await, "rejected");
    assert!(db::users::fetch(&db, "bob").await.unwrap().unwrap().groups.is_empty());
    // The reviewed list shows why, in the page's language (not the stored text).
    let (_, _, _, page) =
        call(&state, "GET", "/admin/access-requests?view=reviewed", "", Some(&admin)).await;
    assert!(!page.contains("account no longer exists"), "the stored note is not shown raw");
}

/// What an Editor may see and do in the queue: requests asking for one of
/// their groups — never an Admin's request, never their own, and never a
/// group outside their scope.
#[tokio::test]
async fn an_editor_reviews_only_inside_their_scope() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, false, true).await;
    account(&db, "root", Role::Admin, &[], None).await;
    account(&db, "boss", Role::Admin, &[], None).await;
    account(&db, "ed", Role::Editor, &["team-a"], None).await;
    account(&db, "ivy", Role::Viewer, &[], None).await;
    account(&db, "joe", Role::Viewer, &[], None).await;
    let ed = sign_in(&state, "ed", "StartPass1!").await.unwrap();

    for (user, groups) in [("inside", "team-a"), ("outside", "team-b"), ("both", "team-a,team-b")] {
        let body = public_form(user, &format!("{user}@example.org"), groups);
        let (status, _, _, _) = call(&state, "POST", "/request-access", &body, None).await;
        assert_eq!(status, StatusCode::OK);
    }
    for who in ["boss", "ed", "ivy", "joe"] {
        let session = sign_in(&state, who, "StartPass1!").await.unwrap();
        let (status, _, _, _) = call(
            &state,
            "POST",
            "/account/access-request",
            "groups=team-a&justification=x",
            Some(&session),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{who}");
    }
    let mut id = std::collections::HashMap::new();
    for user in ["inside", "outside", "both", "boss", "ed", "ivy", "joe"] {
        id.insert(user, request_id(&pool, user).await);
    }
    let act = |verb: &'static str, user: &'static str, body: &'static str| {
        let (state, ed, path) =
            (state.clone(), ed.clone(), format!("/admin/access-requests/{}/{verb}", id[user]));
        async move { call(&state, "POST", &path, body, Some(&ed)).await }
    };

    // The list: exactly the four the Editor may act on.
    let (status, _, _, page) = call(&state, "GET", "/admin/access-requests", "", Some(&ed)).await;
    assert_eq!(status, StatusCode::OK);
    for (user, shown) in [
        ("inside", true), ("both", true), ("ivy", true), ("joe", true),
        ("outside", false), ("boss", false), ("ed", false),
    ] {
        assert_eq!(page.contains(&id[user]), shown, "{user} in the Editor's list");
    }

    // Outside the scope: as if it did not exist, for both actions.
    for user in ["outside", "boss", "ed"] {
        for verb in ["approve", "reject"] {
            let (status, _, _, _) = act(verb, user, "groups=&note=").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{verb} {user}");
        }
        assert_eq!(request_status(&pool, &id[user]).await, "pending");
    }

    // A request that asks for more than the Editor's groups: only the
    // Editor's part can be granted.
    let (_, location, _, _) = act("approve", "both", "groups=&note=").await;
    assert!(location.ends_with("flash=scope-groups"), "{location}");
    let (_, location, _, _) = act("approve", "both", "groups=team-a,team-z&note=").await;
    assert!(location.ends_with("flash=scope-groups"), "{location}");
    assert!(db::users::fetch(&db, "both").await.unwrap().is_none());
    let (status, _, _, _) = act("approve", "both", "groups=team-a&note=").await;
    assert_eq!(status, StatusCode::OK);
    let both = db::users::fetch(&db, "both").await.unwrap().expect("account created");
    assert_eq!(both.groups, vec!["team-a".to_string()]);

    // A group request inside the scope.
    let (_, location, _, _) = act("approve", "ivy", "groups=&note=").await;
    assert!(location.ends_with("flash=approved"), "{location}");
    assert_eq!(db::users::fetch(&db, "ivy").await.unwrap().unwrap().groups, vec!["team-a".to_string()]);

    // The requester becomes an Admin before the review: no longer the
    // Editor's to see or decide.
    db::users::set_role(&db, "joe", Role::Admin, None).await.unwrap();
    let (_, _, _, page) = call(&state, "GET", "/admin/access-requests", "", Some(&ed)).await;
    assert!(!page.contains(&id["joe"]));
    for verb in ["approve", "reject"] {
        let (status, _, _, _) = act(verb, "joe", "groups=&note=").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{verb} promoted account");
    }
    assert!(db::users::fetch(&db, "joe").await.unwrap().unwrap().groups.is_empty());

    // Rejecting inside the scope works, and the reviewed view lists it.
    let (_, location, _, _) = act("reject", "inside", "note=no").await;
    assert!(location.ends_with("flash=rejected"), "{location}");
    let (_, _, _, reviewed) =
        call(&state, "GET", "/admin/access-requests?view=reviewed", "", Some(&ed)).await;
    assert!(reviewed.contains(&"inside@example.org".to_string()));
    assert!(!reviewed.contains("outside@example.org"));

    // A Viewer has no queue at all.
    let ivy = sign_in(&state, "ivy", "StartPass1!").await.unwrap();
    let (status, _, _, _) = call(&state, "GET", "/admin/access-requests", "", Some(&ivy)).await;
    assert_ne!(status, StatusCode::OK);
}

/// The public request form has its own budget and a ceiling on the queue;
/// using them up does not touch sign-in.
#[tokio::test]
async fn the_public_form_is_budgeted_and_the_queue_is_capped() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, false, true).await;
    account(&db, "alice", Role::Viewer, &[], None).await;

    // An over-long username is refused before anything is stored.
    let long = "a".repeat(65);
    let (status, _, _, _) =
        call(&state, "POST", "/request-access", &public_form(&long, "long@example.org", ""), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let ok = "a".repeat(64);
    let (status, _, _, _) =
        call(&state, "POST", "/request-access", &public_form(&ok, "ok@example.org", ""), None).await;
    assert_eq!(status, StatusCode::OK);
    // A NUL in a text field is refused up front — the same for a username
    // that has an account and for one that does not.
    for user in ["alice", "nobody"] {
        let body = public_form(user, "nul@example.org", "").replace("please", "ple%00ase");
        let (status, _, _, _) = call(&state, "POST", "/request-access", &body, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{user}");
    }
    // An existing username gets the ordinary confirmation and stores nothing.
    let (status, _, _, _) =
        call(&state, "POST", "/request-access", &public_form("alice", "al@example.org", ""), None).await;
    assert_eq!(status, StatusCode::OK);

    // The same person again and again: one stored request, then the
    // form's budget for that username refuses — with a time to wait.
    let mut answers = Vec::new();
    for _ in 0..8 {
        let body = public_form("flood", "flood@example.org", "");
        let resp = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/request-access")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        answers.push((resp.status(), resp.headers().contains_key("retry-after")));
    }
    assert_eq!(answers[0], (StatusCode::OK, false));
    assert_eq!(*answers.last().unwrap(), (StatusCode::TOO_MANY_REQUESTS, true));
    request_id(&pool, "flood").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM access_requests WHERE username = 'flood'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 1);
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM access_requests WHERE username = 'alice'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 0);

    // Sign-in has its own throttle: the flood above did not use it.
    assert!(sign_in(&state, "alice", "StartPass1!").await.is_some());

    // A full queue stores nothing more (a fresh state: the budget above is
    // spent for this address).
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, false, true).await;
    for i in 0..500 {
        sqlx::query(
            "INSERT INTO access_requests (id, kind, status, username, created_at)
             VALUES (?, 'new_account', 'pending', ?, ?)",
        )
        .bind(format!("seed-{i}"))
        .bind(format!("seed{i}"))
        .bind(chrono::Utc::now())
        .execute(&pool)
        .await
        .unwrap();
    }
    let (status, _, _, _) =
        call(&state, "POST", "/request-access", &public_form("late", "late@example.org", ""), None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // The same answer for a username that HAS an account: a full queue does
    // not tell the two apart.
    account(&db, "taken", Role::Viewer, &[], None).await;
    let (status, _, _, _) =
        call(&state, "POST", "/request-access", &public_form("taken", "taken@example.org", ""), None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM access_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 500);
    // One is reviewed: there is room again.
    sqlx::query("UPDATE access_requests SET status = 'rejected' WHERE id = 'seed-0'")
        .execute(&pool)
        .await
        .unwrap();
    let (status, _, _, _) =
        call(&state, "POST", "/request-access", &public_form("late", "late@example.org", ""), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(request_status(&pool, &request_id(&pool, "late").await).await, "pending");
}

/// Recovery has its own budget too, and several requests for one account
/// send one link.
#[tokio::test]
async fn recovery_is_budgeted_and_sends_one_link_per_cooldown() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    enable(&db, true, false).await;
    account(&db, "alice", Role::Viewer, &[], Some("alice@example.org")).await;

    let mut statuses = Vec::new();
    for _ in 0..8 {
        let (status, _, _, _) =
            call(&state, "POST", "/admin/forgot-password", "identifier=alice", None).await;
        statuses.push(status);
    }
    assert_eq!(statuses[0], StatusCode::OK);
    assert_eq!(*statuses.last().unwrap(), StatusCode::TOO_MANY_REQUESTS);
    wait_for_links(&pool, 1).await;
    // An identifier longer than any account's gets the ordinary answer and
    // is not kept or looked up (a fresh address: the budget above is spent).
    let long = format!("identifier={}", "x".repeat(5000));
    let (status, _, _, _) = call(&state, "POST", "/admin/forgot-password", &long, None).await;
    assert_eq!(status, StatusCode::OK);
    // The flood did not close sign-in for the account.
    assert!(sign_in(&state, "alice", "StartPass1!").await.is_some());
}

/// The pages a signed-out person needs are reachable while their feature is
/// on (and absent while it is off); an account that still owes its first
/// password change is sent to do that before asking for groups.
#[tokio::test]
async fn self_service_pages_follow_their_switches() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    account(&db, "bob", Role::Viewer, &[], None).await;
    db::users::create(&db, "fresh", "FirstPass1!", Role::Viewer, true, &[], None).await.unwrap();
    let bob = sign_in(&state, "bob", "StartPass1!").await.unwrap();

    // Everything off: the pages do not exist, and the portal does not link.
    for path in ["/request-access", "/admin/forgot-password", "/account/access-request"] {
        let (status, _, _, _) = call(&state, "GET", path, "", Some(&bob)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path} while off");
    }
    let (_, _, _, home) = call(&state, "GET", "/", "", Some(&bob)).await;
    assert!(!home.contains("/account/access-request"));

    enable(&db, true, true).await;
    for path in ["/request-access", "/admin/forgot-password", "/admin/reset-password?token=x"] {
        let (status, location, _, _) = call(&state, "GET", path, "", None).await;
        assert_eq!((status, location.as_str()), (StatusCode::OK, ""), "{path} signed out");
    }
    // Signed out, the account form is not a public page.
    let (status, _, _, _) = call(&state, "GET", "/account/access-request", "", None).await;
    assert_ne!(status, StatusCode::OK);
    // Signed in: the page opens, and the portal's account menu links to it.
    let (status, _, _, _) = call(&state, "GET", "/account/access-request", "", Some(&bob)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, _, home) = call(&state, "GET", "/", "", Some(&bob)).await;
    assert!(home.contains("/account/access-request"), "link in the account menu");
    let (_, _, _, home) = call(&state, "GET", "/", "", None).await;
    assert!(!home.contains("/account/access-request"), "no link when signed out");

    // An account that owes its first password change does that first.
    let fresh = sign_in(&state, "fresh", "FirstPass1!").await.unwrap();
    let (status, location, _, _) = call(
        &state,
        "POST",
        "/account/access-request",
        "groups=team-a&justification=x",
        Some(&fresh),
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(location, "/admin/account/password");
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM access_requests").fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0);
}

/// The SMTP settings through the form: saved together, shown back, the
/// password never echoed, and the certificate exception not carried over to
/// another server.
#[tokio::test]
async fn smtp_settings_round_trip_through_the_form() {
    let (mut state, pool) = state_with_db().await;
    state.master_key = ruscker_admin::crypto::MasterKey::parse(&"ab".repeat(32)).unwrap();
    let db = ConfigDb::Sqlite(pool.clone());
    account(&db, "root", Role::Admin, &[], None).await;
    account(&db, "ed", Role::Editor, &["team-a"], None).await;
    let admin = sign_in(&state, "root", "StartPass1!").await.unwrap();
    let form = |host: &str, extra: &str| {
        format!(
            "smtp_enabled=1&smtp_host={host}&smtp_port=2525&smtp_tls=starttls&smtp_from={}&smtp_username=mailer&smtp_public_url={}&smtp_welcome_notice=Ol%C3%A1&access_requests_enabled=1{extra}",
            urlencode("portal@example.org"),
            urlencode("https://portal.example.org"),
        )
    };

    // Only an Admin saves them.
    let ed = sign_in(&state, "ed", "StartPass1!").await.unwrap();
    let (status, _, _, _) =
        call(&state, "POST", "/admin/system/smtp", &form("relay.example.org", ""), Some(&ed)).await;
    assert_ne!(status, StatusCode::SEE_OTHER);
    assert!(!ruscker_admin::mailer::is_enabled(&db).await);

    let first = form("relay.example.org", "&smtp_password=s3cr3t%2B&smtp_accept_invalid_certs=1");
    let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &first, Some(&admin)).await;
    assert_eq!(location, "/admin/system?flash=smtp-saved");
    let cfg = ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap();
    assert!(cfg.enabled && cfg.accept_invalid_certs && cfg.has_password);
    assert_eq!((cfg.host.as_str(), cfg.port, cfg.username.as_str()), ("relay.example.org", 2525, "mailer"));
    assert_eq!(cfg.password.as_str(), "s3cr3t+");
    assert_eq!(cfg.welcome_notice, "Olá");
    assert!(ruscker_admin::mailer::is_enabled(&db).await);

    // The page shows the values back — never the password.
    let (_, _, _, page) = call(&state, "GET", "/admin/system", "", Some(&admin)).await;
    assert!(page.contains("relay.example.org") && page.contains("portal@example.org"));
    assert!(!page.contains("s3cr3t"));
    let (stored,): (String,) =
        sqlx::query_as("SELECT value FROM settings WHERE key = 'smtp.password_enc'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!stored.contains("s3cr3t"), "stored encrypted");

    // Same server, form sent again without a password: everything is kept.
    let again = form("RELAY.example.org", "&smtp_accept_invalid_certs=1");
    let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &again, Some(&admin)).await;
    assert_eq!(location, "/admin/system?flash=smtp-saved");
    let cfg = ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap();
    assert!(cfg.accept_invalid_certs);
    assert_eq!(cfg.password.as_str(), "s3cr3t+");

    // Another server, with the box still ticked from before and no password
    // typed: neither the exception nor the stored password follows (a
    // password the admin never shows must not be handed to a server someone
    // just typed), and the page says so.
    let moved = form("other.example.org", "&smtp_accept_invalid_certs=1");
    let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &moved, Some(&admin)).await;
    assert_eq!(location, "/admin/system?flash=smtp-saved-host-changed");
    let cfg = ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap();
    assert_eq!(cfg.host, "other.example.org");
    assert!(!cfg.accept_invalid_certs);
    assert!(!cfg.has_password && cfg.password.is_empty());
    // Ticked and typed again for the new server: now both are kept.
    let retyped = form("other.example.org", "&smtp_accept_invalid_certs=1&smtp_password=n3w");
    let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &retyped, Some(&admin)).await;
    assert_eq!(location, "/admin/system?flash=smtp-saved");
    let cfg = ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap();
    assert!(cfg.accept_invalid_certs);
    assert_eq!(cfg.password.as_str(), "n3w");
    // A move WITH the password typed keeps what was typed.
    let third = form("third.example.org", "&smtp_password=thr33");
    let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &third, Some(&admin)).await;
    assert_eq!(location, "/admin/system?flash=smtp-saved");
    assert_eq!(
        ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap().password.as_str(),
        "thr33"
    );
    call(&state, "POST", "/admin/system/smtp", &retyped, Some(&admin)).await;
    // Same server, but another port, another TLS mode, or the certificate
    // check switched off where it was on: the password is asked again too.
    let plain = form("other.example.org", "&smtp_password=n3w");
    for changed in [
        retyped.replace("&smtp_password=n3w", "").replace("smtp_port=2525", "smtp_port=2526"),
        retyped.replace("&smtp_password=n3w", "").replace("smtp_tls=starttls", "smtp_tls=tls"),
        form("other.example.org", "&smtp_accept_invalid_certs=1"),
    ] {
        // Start from a stored password, exception as the case needs it.
        let start = if changed.contains("smtp_port=2525") && changed.contains("smtp_tls=starttls") {
            &plain
        } else {
            &retyped
        };
        call(&state, "POST", "/admin/system/smtp", start, Some(&admin)).await;
        assert!(ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap().has_password);
        let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &changed, Some(&admin)).await;
        assert_eq!(location, "/admin/system?flash=smtp-saved-host-changed", "{changed}");
        assert!(!ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap().has_password);
    }
    call(&state, "POST", "/admin/system/smtp", &retyped, Some(&admin)).await;

    // A refused save changes nothing at all.
    let bad = form("third.example.org", "").replace("smtp_port=2525", "smtp_port=99999");
    let (_, location, _, _) = call(&state, "POST", "/admin/system/smtp", &bad, Some(&admin)).await;
    assert_eq!(location, "/admin/system?flash=smtp-bad-port");
    assert_eq!(
        ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap().host,
        "other.example.org"
    );

    // The notices the redirects point to are really shown (an unknown
    // flash shows nothing).
    for (flash, class, shown) in [
        ("smtp-saved-host-changed", "status", true),
        ("smtp-stale", "alert", true),
        ("no-such-notice", "status", false),
        ("no-such-notice", "alert", false),
    ] {
        let (_, _, _, page) =
            call(&state, "GET", &format!("/admin/system?flash={flash}"), "", Some(&admin)).await;
        assert_eq!(page.contains(&format!("mb-3\" role=\"{class}\"")), shown, "{flash} / {class}");
    }

    // Clearing the password.
    let clear = form("other.example.org", "&smtp_clear_password=1");
    call(&state, "POST", "/admin/system/smtp", &clear, Some(&admin)).await;
    assert!(!ruscker_admin::mailer::load_config(&db, &state.master_key).await.unwrap().has_password);
}

/// A failed test e-mail shows WHY on the page (the reason used to be only
/// in the log).
#[tokio::test]
async fn a_failed_smtp_test_shows_the_reason() {
    let (state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    account(&db, "root", Role::Admin, &[], None).await;
    let admin = sign_in(&state, "root", "StartPass1!").await.unwrap();
    // A port nobody listens on: bound, then released.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    for (key, value) in [
        (db::settings::SMTP_ENABLED, "true".to_string()),
        (db::settings::SMTP_HOST, "127.0.0.1".to_string()),
        (db::settings::SMTP_PORT, port.to_string()),
        (db::settings::SMTP_TLS, "none".to_string()),
        (db::settings::SMTP_FROM, "portal@example.org".to_string()),
        (db::settings::SMTP_PUBLIC_URL, "https://portal.example.org".to_string()),
    ] {
        db::settings::set(&db, key, &value, None).await.unwrap();
    }
    let (status, location, _, page) = call(
        &state,
        "POST",
        "/admin/system/smtp/test",
        &format!("test_to={}", urlencode("someone@example.org")),
        Some(&admin),
    )
    .await;
    assert_eq!((status, location.as_str()), (StatusCode::OK, ""));
    let reason = page.split("data-smtp-test-error>").nth(1).expect("the reason is on the page");
    let reason = reason.split("</div>").next().unwrap();
    assert!(reason.to_lowercase().contains("connect") || reason.to_lowercase().contains("refused"), "{reason}");
}

/// The periodic cleanup removes dead recovery links and old decided
/// requests, and leaves what is still in use.
#[tokio::test]
async fn cleanup_removes_only_what_is_dead_and_old() {
    let (_state, pool) = state_with_db().await;
    let db = ConfigDb::Sqlite(pool.clone());
    account(&db, "alice", Role::Viewer, &[], Some("alice@example.org")).await;
    let alice = db::users::fetch(&db, "alice").await.unwrap().unwrap();
    let issue = |ttl| db::password_resets::issue(&db, &alice.id, db::password_resets::TokenPurpose::Reset, ttl);
    issue(chrono::Duration::minutes(30)).await.unwrap();
    issue(chrono::Duration::days(-30)).await.unwrap();
    for (id, status, age_days) in [("old", "approved", 400), ("new", "rejected", 1), ("wait", "pending", 400)] {
        let at = chrono::Utc::now() - chrono::Duration::days(age_days);
        sqlx::query(
            "INSERT INTO access_requests (id, kind, status, username, created_at, reviewed_at)
             VALUES (?, 'new_account', ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(status)
        .bind(id)
        .bind(at)
        .bind((status != "pending").then_some(at))
        .execute(&pool)
        .await
        .unwrap();
    }

    ruscker_admin::activity::self_service_cleanup_once(&db, 180, chrono::Utc::now()).await;
    let left = |table: &'static str| {
        let pool = pool.clone();
        async move {
            let (n,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&pool)
                .await
                .unwrap();
            n
        }
    };
    assert_eq!(left("password_reset_tokens").await, 1);
    assert_eq!(left("access_requests").await, 2);
    // Retention 0 keeps decided requests forever.
    sqlx::query("UPDATE access_requests SET reviewed_at = ? WHERE id = 'new'")
        .bind(chrono::Utc::now() - chrono::Duration::days(4000))
        .execute(&pool)
        .await
        .unwrap();
    ruscker_admin::activity::self_service_cleanup_once(&db, 0, chrono::Utc::now()).await;
    assert_eq!(left("access_requests").await, 2);
}
