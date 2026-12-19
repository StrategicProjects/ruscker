//! #451: the admin landing editor's logos field uses the shared image
//! gallery picker (the same one the spec form uses), seeded with the
//! media library filenames — including the built-in logos seeded into
//! the library (#433). This renders `/admin/landing` as an admin and
//! asserts the picker is wired and carries data.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ruscker_admin::auth::{AdminAuth, Role, COOKIE_NAME};
use ruscker_admin::{router, AppState};
use ruscker_config::Config;
use std::sync::Arc;
use tower::ServiceExt;

const YAML: &str = "proxy:\n  title: Test\n  specs: []\n";

async fn state_with_db() -> AppState {
    std::env::set_var("DOCKER_REGISTRY_PASSWORD", "test");
    let path = std::env::temp_dir().join(format!("ruscker-landing-{}.db", uuid::Uuid::new_v4()));
    // `open` runs migrations + seeds the built-in logos into the images
    // table (#433), so the logo picker has a non-empty gallery.
    let pool = ruscker_admin::db::open(&path).await.expect("open db");
    let config = Config::from_yaml(YAML).expect("parse config");
    let locales = ruscker_admin::i18n::Locales::load().expect("load locales");
    AppState {
        config: Arc::new(config),
        base_path: Arc::from(""),
        locales: Arc::new(locales),
        admin_auth: AdminAuth::with_token("break-glass-tok"),
        admin_sessions: Arc::new(ruscker_admin::auth::InMemoryAdminSessionStore::default()),
        log_buffer: None,
        login_limiter: Arc::new(ruscker_admin::auth::LoginRateLimiter::default_policy()),
        public_forms: Default::default(),
        api_limiter: Arc::new(ruscker_admin::ratelimit::ApiRateLimiter::new()),
        db: Some(ruscker_admin::db::ConfigDb::Sqlite(pool)),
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
    }
}

#[tokio::test]
async fn landing_logos_use_the_shared_gallery_picker() {
    let state = state_with_db().await;
    let sid = state.admin_sessions.create(Role::Admin, None).await;
    let cookie = format!("{COOKIE_NAME}={sid}");
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/admin/landing")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = std::str::from_utf8(&bytes).unwrap();

    // The shared modal + per-row "Choose image" wiring is present.
    assert!(
        body.contains("image-picker-overlay"),
        "shared picker modal missing"
    );
    assert!(
        body.contains("openImagePicker"),
        "per-row picker trigger missing"
    );
    // The Alpine factory gets a 2nd argument (the media-library list),
    // and the built-in logos seeded into the library show up there — so
    // the gallery is actually populated.
    assert!(
        body.contains("ruscker-mark.svg"),
        "seeded built-in logos missing from the picker gallery"
    );
    // The old free-text-only datalist is gone.
    assert!(
        !body.contains("builtin-logo-list"),
        "the datalist should be replaced by the gallery picker"
    );
}

/// A same-origin form POST as the admin, the way the browser sends it.
async fn post_form(app: &axum::Router, cookie: &str, uri: &str, body: &str) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("cookie", cookie)
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

/// "Restore defaults" promises to keep titles, logos and texts. Of the
/// banner (#1129) it resets the look only; what the operator WROTE stays.
#[tokio::test]
async fn appearance_reset_keeps_the_banner_content() {
    use ruscker_admin::db;
    let state = state_with_db().await;
    let pool = state.db.clone().unwrap();
    let sid = state.admin_sessions.create(Role::Admin, None).await;
    let cookie = format!("{COOKIE_NAME}={sid}");

    let mut lc = db::landing::fetch(&pool).await.unwrap();
    lc.intro_style = Some("banner".into());
    lc.intro_banner_theme = Some("solid".into());
    lc.intro_banner_size = Some("spacious".into());
    lc.intro_bg_color = Some("#1e3a8a".into());
    lc.intro_text_color = Some("#ffffff".into());
    lc.intro_eyebrow = Some("Analytics".into());
    lc.intro_title = Some("Explore".into());
    lc.intro_cta_label = Some("Browse".into());
    lc.intro_cta_url = Some("#catalog".into());
    lc.intro_logo = Some("ruscker-mark.svg".into());
    lc.intro_top_link_label = Some("Main portal".into());
    lc.intro_top_link_url = Some("https://example.org".into());
    lc.intro_quick_links = vec![ruscker_config::BannerQuickLink {
        label: "Finance".into(),
        url: None,
    }];
    db::landing::update(&pool, &lc, None).await.unwrap();

    let app = router(state);
    let status = post_form(&app, &cookie, "/admin/landing/appearance/reset", "").await;
    assert!(status.is_redirection() || status.is_success(), "reset answered {status}");

    let got = db::landing::fetch(&pool).await.unwrap();
    // The look is back to the defaults…
    assert!(got.intro_style.is_none());
    assert!(got.intro_banner_theme.is_none());
    assert!(got.intro_banner_size.is_none());
    assert!(got.intro_bg_color.is_none());
    assert!(got.intro_text_color.is_none());
    // …and the content is where it was.
    assert_eq!(got.intro_eyebrow.as_deref(), Some("Analytics"));
    assert_eq!(got.intro_title.as_deref(), Some("Explore"));
    assert_eq!(got.intro_cta_label.as_deref(), Some("Browse"));
    assert_eq!(got.intro_cta_url.as_deref(), Some("#catalog"));
    assert_eq!(got.intro_logo.as_deref(), Some("ruscker-mark.svg"));
    assert_eq!(got.intro_top_link_label.as_deref(), Some("Main portal"));
    assert_eq!(got.intro_top_link_url.as_deref(), Some("https://example.org"));
    assert_eq!(got.intro_quick_links.len(), 1);
}

/// The banner's emblem is a Media filename: renaming the image must move
/// the reference, and deleting it must drop the reference — like the
/// banner background and the sign-in image.
#[tokio::test]
async fn media_rename_and_delete_follow_the_banner_emblem() {
    use ruscker_admin::db;
    let state = state_with_db().await;
    let pool = state.db.clone().unwrap();
    let sid = state.admin_sessions.create(Role::Admin, None).await;
    let cookie = format!("{COOKIE_NAME}={sid}");

    let image = db::images::list_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.filename == "ruscker-mark.svg")
        .expect("seeded built-in logo");
    let mut lc = db::landing::fetch(&pool).await.unwrap();
    lc.intro_style = Some("banner".into());
    lc.intro_logo = Some("ruscker-mark.svg".into());
    db::landing::update(&pool, &lc, None).await.unwrap();

    let app = router(state);
    let uri = format!("/admin/media/{}/rename", image.id);
    let status = post_form(&app, &cookie, &uri, "newname=emblem").await;
    assert!(status.is_redirection(), "rename answered {status}");
    let renamed = db::images::filename_for(&pool, &image.id).await.unwrap().unwrap();
    assert_eq!(renamed, "emblem.svg");
    assert_eq!(
        db::landing::fetch(&pool).await.unwrap().intro_logo.as_deref(),
        Some("emblem.svg"),
        "the banner still points at the old filename"
    );

    let uri = format!("/admin/media/{}/delete", image.id);
    let status = post_form(&app, &cookie, &uri, "").await;
    assert!(status.is_redirection() || status.is_success(), "delete answered {status}");
    assert!(
        db::landing::fetch(&pool).await.unwrap().intro_logo.is_none(),
        "a deleted image is still referenced by the banner"
    );
}
