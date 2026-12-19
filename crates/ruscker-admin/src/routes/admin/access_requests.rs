//! Admin/Editor queue for reviewing self-service access requests.

use askama::Template;
use axum::{
    extract::{Form, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;

use crate::auth::Role;
use crate::db;
use crate::i18n::{Locale, Locales};
use crate::mailer::{portal_link, MailMessage};
use crate::scope::EditorScope;
use crate::theme::Theme;
use crate::AppState;

use super::KpiMetric;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/access-requests", get(index))
        .route("/admin/access-requests/{id}/approve", post(approve))
        .route("/admin/access-requests/{id}/reject", post(reject))
}

#[derive(Template)]
#[template(path = "admin/access_requests.html")]
struct AccessRequestsPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    role: Role,
    requests: Vec<db::access_requests::AccessRequestRow>,
    pending_count: i64,
    total_count: i64,
    flash: &'static str,
}

impl AccessRequestsPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    fn kpis(&self) -> [KpiMetric; 2] {
        [
            KpiMetric::new("ti-clock", "admin-req-kpi-pending", self.pending_count),
            KpiMetric::new("ti-users", "admin-req-kpi-total", self.total_count),
        ]
    }

    fn format_groups(groups: &[String]) -> String {
        groups.join(", ")
    }
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    flash: Option<String>,
}

async fn index(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(q): Query<ListQuery>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let visible = (!scope.unscoped).then_some(scope.groups.as_slice());
    let requests = match db::access_requests::list(db, None, visible).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = ?e, "list access requests failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let pending_count = requests
        .iter()
        .filter(|r| r.status == db::access_requests::RequestStatus::Pending)
        .count() as i64;
    let total_count = requests.len() as i64;
    let flash = match q.flash.as_deref() {
        Some("approved") => "approved",
        Some("rejected") => "rejected",
        Some("scope-groups") => "scope-groups",
        Some("exists") => "exists",
        Some("email-exists") => "email-exists",
        Some("no-mail") => "no-mail",
        Some("stale") => "stale",
        _ => "",
    };

    let page = AccessRequestsPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "access-requests",
        role: scope.role,
        requests,
        pending_count,
        total_count,
        flash,
    };
    super::render(&page)
}

#[derive(Debug, Deserialize)]
struct ReviewForm {
    #[serde(default)]
    groups: String,
    #[serde(default)]
    note: String,
}

/// A random initial password that satisfies the password policy. `None`
/// when the system's random source fails — never a predictable fallback.
fn generate_policy_password() -> Option<String> {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGIT: &[u8] = b"23456789";
    const SYM: &[u8] = b"!@#$%&*-_";
    const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%&*-_";

    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).ok()?;

    let mut out = Vec::with_capacity(14);
    out.push(UPPER[bytes[0] as usize % UPPER.len()]);
    out.push(LOWER[bytes[1] as usize % LOWER.len()]);
    out.push(DIGIT[bytes[2] as usize % DIGIT.len()]);
    out.push(SYM[bytes[3] as usize % SYM.len()]);
    for &b in &bytes[4..14] {
        out.push(ALL[b as usize % ALL.len()]);
    }
    String::from_utf8(out)
        .ok()
        .filter(|p| crate::auth::password_meets_policy(p))
}

/// Whether a scoped Editor may review this request at all (an Admin always
/// may). The request must ask for one of the Editor's groups, and — when it
/// is about an existing account — that account must not be an Admin nor the
/// Editor's own: an Editor never changes an Admin, nor approves themself.
async fn editor_may_review(
    scope: &EditorScope,
    db: &db::ConfigDb,
    req: &db::access_requests::AccessRequestRow,
) -> bool {
    if scope.unscoped {
        return true;
    }
    if !req.requested_groups.iter().any(|g| scope.groups.iter().any(|s| s == g)) {
        return false;
    }
    if req.kind != db::access_requests::RequestKind::GroupAccess {
        return true;
    }
    let Some(uid) = req.user_id.as_deref() else {
        // The account is gone; nothing to protect, and approval refuses it.
        return true;
    };
    match db::users::fetch_by_id(db, uid).await {
        Ok(Some(user)) => user.role != Role::Admin && user.username != scope.actor(),
        Ok(None) => true,
        // Could not read the account: closed.
        Err(_) => false,
    }
}

async fn approve(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    Path(id): Path<String>,
    Form(form): Form<ReviewForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let Some(req) = db::access_requests::fetch(db, &id).await.ok().flatten() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !editor_may_review(&scope, db, &req).await {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    if req.status != db::access_requests::RequestStatus::Pending {
        return Redirect::to("/admin/access-requests?flash=stale").into_response();
    }

    let approved_groups = if form.groups.trim().is_empty() {
        req.requested_groups.clone()
    } else {
        db::users::parse_groups(&form.groups)
    };
    if !scope.may_assign_groups(&approved_groups) {
        return Redirect::to("/admin/access-requests?flash=scope-groups").into_response();
    }

    match req.kind {
        db::access_requests::RequestKind::NewAccount => {
            // The same rule as creating an account by hand: a new account
            // never takes an e-mail that is invalid or already in use (the
            // request came from an anonymous visitor who typed it freely).
            let email = req.email.as_deref().and_then(db::users::normalize_email);
            if let Some(email) = email.as_deref() {
                if !db::users::is_valid_email(email) {
                    return Redirect::to("/admin/access-requests?flash=email-exists").into_response();
                }
                match db::users::find_by_email(db, email, None).await {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        return Redirect::to("/admin/access-requests?flash=email-exists")
                            .into_response();
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "e-mail lookup on approval failed");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
                    }
                }
            }
            // The initial password only ever reaches the person by e-mail:
            // without working e-mail the account would be unusable.
            let Some(to_email) = email.as_deref() else {
                return Redirect::to("/admin/access-requests?flash=no-mail").into_response();
            };
            if !crate::mailer::is_enabled(db).await {
                return Redirect::to("/admin/access-requests?flash=no-mail").into_response();
            }
            let Some(initial_password) = generate_policy_password() else {
                return (StatusCode::INTERNAL_SERVER_ERROR, "random source failed").into_response();
            };
            // Claim the request FIRST: of two reviewers (or an approval and
            // a rejection) exactly one gets past this line, so a rejected
            // request can never end up with an account.
            let Ok(true) =
                db::access_requests::mark_approved(db, &id, scope.actor(), Some(&form.note)).await
            else {
                return Redirect::to("/admin/access-requests?flash=stale").into_response();
            };
            let profile = db::users::ProfileInput {
                setor: req.setor.as_deref(),
                email: Some(to_email),
                celular: req.celular.as_deref(),
            };
            if let Err(e) = db::users::create_with_profile(
                db,
                &req.username,
                &initial_password,
                Role::Viewer,
                true,
                &approved_groups,
                profile,
                Some(scope.actor()),
            )
            .await
            {
                tracing::warn!(error = ?e, username = %req.username, "approve access request create user failed");
                // Could not create the account: back to the queue.
                let _ = db::access_requests::reopen(db, &id, scope.actor()).await;
                return Redirect::to("/admin/access-requests?flash=exists").into_response();
            }

            state.invalidate_identity_cache();
            crate::routes::recovery::send_welcome_email(
                &state,
                loc,
                &req.username,
                &initial_password,
                Role::Viewer,
                &approved_groups,
                to_email,
            )
            .await;
        }
        db::access_requests::RequestKind::GroupAccess => {
            // The request is for ONE account, by its id. If that account
            // was deleted the request is void — never fall back to whoever
            // holds the username now.
            let Some(uid) = req.user_id.as_deref() else {
                return Redirect::to("/admin/access-requests?flash=stale").into_response();
            };
            let Some(by_id) = db::users::fetch_by_id(db, uid).await.ok().flatten() else {
                return Redirect::to("/admin/access-requests?flash=stale").into_response();
            };
            // Read again with a snapshot, and write only while the row is
            // still that same account with those same groups.
            let (user, snapshot) =
                match db::users::fetch_with_snapshot(db, &by_id.username).await {
                    Ok(Some((u, snap))) if u.id == by_id.id => (u, snap),
                    _ => return Redirect::to("/admin/access-requests?flash=stale").into_response(),
                };
            let mut merged = user.groups.clone();
            for g in &approved_groups {
                if !merged.iter().any(|existing| existing == g) {
                    merged.push(g.clone());
                }
            }
            // Claim first (see the new-account branch).
            let Ok(true) =
                db::access_requests::mark_approved(db, &id, scope.actor(), Some(&form.note)).await
            else {
                return Redirect::to("/admin/access-requests?flash=stale").into_response();
            };
            if let Err(e) = db::users::set_groups_checked(
                db,
                &user.username,
                &merged,
                Some(scope.actor()),
                &snapshot,
            )
            .await
            {
                tracing::warn!(error = ?e, username = %user.username, "approve group access failed");
                let _ = db::access_requests::reopen(db, &id, scope.actor()).await;
                return Redirect::to("/admin/access-requests?flash=stale").into_response();
            }
            state.invalidate_identity_cache();

            if let Some(to_email) = user.email.as_deref().or(req.email.as_deref()) {
                if crate::mailer::is_enabled(db).await {
                    let cfg = crate::mailer::load_config(db, &state.master_key)
                        .await
                        .unwrap_or_default();
                    let portal_url = portal_link(&cfg.public_url, &state.base_path, "/");
                    let subject = state.locales.t(loc, "mail-req-group-approved-subject", None);
                    let mut args = fluent_bundle::FluentArgs::new();
                    args.set("username", user.username);
                    args.set("groups", approved_groups.join(", "));
                    args.set("portal_url", portal_url);
                    let body = state
                        .locales
                        .t(loc, "mail-req-group-approved-body", Some(&args));
                    state.mailer.send(MailMessage {
                        to: to_email.to_string(),
                        subject,
                        body,
                    });
                }
            }
        }
    }

    Redirect::to("/admin/access-requests?flash=approved").into_response()
}

async fn reject(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    Path(id): Path<String>,
    Form(form): Form<ReviewForm>,
) -> Response {
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let Some(req) = db::access_requests::fetch(db, &id).await.ok().flatten() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !editor_may_review(&scope, db, &req).await {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }

    let Ok(true) =
        db::access_requests::mark_rejected(db, &id, scope.actor(), Some(&form.note)).await
    else {
        return Redirect::to("/admin/access-requests?flash=stale").into_response();
    };

    if let Some(to_email) = req.email.as_deref() {
        if crate::mailer::is_enabled(db).await {
            let subject = state.locales.t(loc, "mail-req-rejected-subject", None);
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("username", req.username);
            let note = if form.note.trim().is_empty() {
                "-".to_string()
            } else {
                form.note.trim().to_string()
            };
            args.set("note", note);
            let body = state.locales.t(loc, "mail-req-rejected-body", Some(&args));
            state.mailer.send(MailMessage {
                to: to_email.to_string(),
                subject,
                body,
            });
        }
    }

    Redirect::to("/admin/access-requests?flash=rejected").into_response()
}
