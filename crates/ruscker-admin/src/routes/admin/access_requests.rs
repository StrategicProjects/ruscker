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

/// Requests shown per page of the queue.
const PAGE_SIZE: i64 = 50;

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
    /// `"pending"` or `"reviewed"`: the part of the queue on this page.
    view: &'static str,
    page: i64,
    pages: i64,
    pending_count: i64,
    reviewed_count: i64,
    flash: &'static str,
    /// Set only on the response to an approval that created an account:
    /// its username and first password, shown ONCE to the reviewer (the
    /// server keeps only the hash). Whether it was also queued for e-mail.
    new_account: Option<NewAccount>,
}

struct NewAccount {
    username: String,
    password: String,
    /// The welcome e-mail was handed to the delivery queue. Not "sent" and
    /// not "delivered": the page says exactly this much.
    mail_queued: bool,
}

impl AccessRequestsPage<'_> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    /// "This first password stops working in N hours" — `None` when first
    /// passwords have no validity configured.
    fn expires_note(&self) -> Option<String> {
        let hours = db::users::initial_password_validity_hours();
        (hours > 0).then(|| {
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("hours", hours);
            self.locales.t(self.locale, "admin-req-new-account-expires", Some(&args))
        })
    }

    fn kpis(&self) -> [KpiMetric; 2] {
        [
            KpiMetric::new("ti-clock", "admin-req-kpi-pending", self.pending_count),
            KpiMetric::new("ti-users", "admin-req-kpi-total", self.pending_count + self.reviewed_count),
        ]
    }

    fn format_groups(groups: &[String]) -> String {
        groups.join(", ")
    }

    /// The status, in the viewer's language.
    fn status_label(&self, status: &db::access_requests::RequestStatus) -> String {
        self.t(match status {
            db::access_requests::RequestStatus::Pending => "admin-req-status-pending",
            db::access_requests::RequestStatus::Approved => "admin-req-status-approved",
            db::access_requests::RequestStatus::Rejected => "admin-req-status-rejected",
        })
    }

    /// A reviewer's note as written — except the two notes the portal
    /// itself leaves, which are shown in the viewer's language.
    fn note_label(&self, note: &str) -> String {
        match note {
            db::access_requests::NOTE_ACCOUNT_DELETED => self.t("admin-req-note-account-deleted"),
            NOTE_ACCOUNT_GONE => self.t("admin-req-note-account-gone"),
            other => other.to_string(),
        }
    }

    fn pager_status(&self) -> String {
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("page", self.page);
        args.set("pages", self.pages);
        self.locales.t(self.locale, "admin-req-pager", Some(&args))
    }
}

/// Note left on a group request that could not be approved because its
/// account no longer exists (see [`approve`]).
const NOTE_ACCOUNT_GONE: &str = "account no longer exists";

#[derive(Debug, Deserialize)]
struct ListQuery {
    flash: Option<String>,
    view: Option<String>,
    page: Option<i64>,
}

async fn index(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Query(q): Query<ListQuery>,
) -> Response {
    let flash = match q.flash.as_deref() {
        Some("approved") => "approved",
        Some("rejected") => "rejected",
        Some("scope-groups") => "scope-groups",
        Some("exists") => "exists",
        Some("email-exists") => "email-exists",
        Some("stale") => "stale",
        Some("gone") => "gone",
        _ => "",
    };
    let view = match q.view.as_deref() {
        Some("reviewed") => db::access_requests::QueueView::Reviewed,
        _ => db::access_requests::QueueView::Pending,
    };
    render_queue(&scope, &state, loc, theme, flash, None, view, q.page.unwrap_or(1)).await
}

/// The queue page. `new_account` is the one-time notice of an approval.
#[allow(clippy::too_many_arguments)]
async fn render_queue(
    scope: &EditorScope,
    state: &AppState,
    loc: Locale,
    theme: Theme,
    flash: &'static str,
    new_account: Option<NewAccount>,
    view: db::access_requests::QueueView,
    page: i64,
) -> Response {
    use db::access_requests::{EditorView, QueueView};
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    // An Editor sees exactly the requests they may act on — the rule of
    // `editor_may_review`, applied by the database so the queue can be
    // counted and paged there.
    let editor = (!scope.unscoped).then(|| EditorView {
        groups: scope.groups.as_slice(),
        username: scope.actor(),
    });
    let counts = async {
        let pending = db::access_requests::count(db, QueueView::Pending, editor).await?;
        let reviewed = db::access_requests::count(db, QueueView::Reviewed, editor).await?;
        anyhow::Ok((pending, reviewed))
    };
    let (pending_count, reviewed_count) = match counts.await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = ?e, "count access requests failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    let total = if view == QueueView::Pending { pending_count } else { reviewed_count };
    let pages = ((total + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
    let page = page.clamp(1, pages);
    let requests =
        match db::access_requests::list_page(db, view, editor, PAGE_SIZE, (page - 1) * PAGE_SIZE).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = ?e, "list access requests failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
            }
        };
    // The same rule once more, row by row, by the function the two actions
    // use: if the SQL above ever drifted from it, a row could be missing
    // here but never be shown to someone who may not act on it.
    let requests = if scope.unscoped {
        requests
    } else {
        let mut mine = Vec::with_capacity(requests.len());
        for r in requests {
            if editor_may_review(scope, db, &r).await {
                mine.push(r);
            }
        }
        mine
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
        view: if view == QueueView::Pending { "pending" } else { "reviewed" },
        page,
        pages,
        pending_count,
        reviewed_count,
        flash,
        new_account,
    };
    let mut resp = super::render(&page);
    if page.new_account.is_some() {
        // The page carries a password: never cached, never stored.
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    resp
}

#[derive(Debug, Deserialize)]
struct ReviewForm {
    #[serde(default)]
    groups: String,
    #[serde(default)]
    note: String,
}

/// An easy-to-type first password such as `Tuvo-Meka-47`: two made-up
/// consonant-vowel words, hyphens, two digits. People type it by hand from
/// a message or a slip of paper, so it avoids look-alike characters and
/// symbols that are hard to find on a keyboard.
///
/// It satisfies the password policy (upper, lower, digit, symbol, 12
/// characters) and has about a billion combinations. That is far fewer than
/// a fully random password; it is acceptable only for a FIRST password —
/// the account must replace it at the first sign-in, and guesses are
/// throttled. `None` when the system's random source fails: never a
/// predictable fallback.
fn generate_simple_password() -> Option<String> {
    const CONS: &[u8] = b"bdfgkmnprstvz";
    const VOWEL: &[u8] = b"aeiou";
    const DIGIT: &[u8] = b"23456789";

    // Made-up words now and then spell a real one: these are drawn again.
    // (The same list is in the two Users templates' generator.)
    const AVOID: &[&str] = &["puta", "puto", "puti", "foda", "fode", "fodi", "fodo", "teta", "piru", "pika", "piku", "pedo", "nazi", "gozo", "goza", "gozi", "kaka", "koko", "pipi", "fede", "fedo", "nabo", "tara", "sida", "zika", "rabo", "buzu", "peni", "peba", "dadu"];

    let rng = SystemRandom::new();
    let pick = |set: &[u8], byte: u8| set[byte as usize % set.len()] as char;
    // A handful of tries is plenty: the list is a tiny part of the space.
    for _ in 0..32 {
        let mut r = [0u8; 10];
        rng.fill(&mut r).ok()?;
        let word = |o: usize| -> String {
            [pick(CONS, r[o]), pick(VOWEL, r[o + 1]), pick(CONS, r[o + 2]), pick(VOWEL, r[o + 3])]
                .iter()
                .collect()
        };
        let (w1, w2) = (word(0), word(4));
        if AVOID.contains(&w1.as_str()) || AVOID.contains(&w2.as_str()) {
            continue;
        }
        let cap = |w: &str| {
            let mut c = w.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        };
        let out = format!("{}-{}-{}{}", cap(&w1), cap(&w2), pick(DIGIT, r[8]), pick(DIGIT, r[9]));
        return Some(out).filter(|p| crate::auth::password_meets_policy(p));
    }
    None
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
    theme: Theme,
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
    // A delegated approval always grants at least one of the Editor's
    // groups (an empty list would pass the "all inside my scope" test).
    if !scope.unscoped && approved_groups.is_empty() {
        return Redirect::to("/admin/access-requests?flash=scope-groups").into_response();
    }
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
            // The first password is generated here and shown ONCE to the
            // reviewer on the page that answers this request; it also goes
            // out by e-mail when e-mail is working and the request has an
            // address. Either way the account must change it at first sign-in.
            let Some(initial_password) = generate_simple_password() else {
                return (StatusCode::INTERNAL_SERVER_ERROR, "random source failed").into_response();
            };
            let profile = db::users::ProfileInput {
                setor: req.setor.as_deref(),
                email: email.as_deref(),
                celular: req.celular.as_deref(),
            };
            // Hashed BEFORE the transaction: the slow part must not hold the
            // database's write lock.
            let prepared = match db::users::prepare_new_user(
                &req.username,
                &initial_password,
                Role::Viewer,
                true,
                &approved_groups,
                profile,
                req.full_name.as_deref(),
                Some(scope.actor()),
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(error = ?e, "prepare account for approval failed");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "hash error").into_response();
                }
            };
            // ONE transaction: the decision and the account. Of two reviewers
            // (or an approval and a rejection) exactly one gets the request;
            // and a failure to create the account leaves the request pending
            // — never "approved" without an account.
            match db::access_requests::approve_new_account(
                db,
                &id,
                scope.actor(),
                Some(&form.note),
                &prepared,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => return Redirect::to("/admin/access-requests?flash=stale").into_response(),
                Err(e) => {
                    tracing::warn!(error = ?e, username = %req.username, "approve access request create user failed");
                    return Redirect::to("/admin/access-requests?flash=exists").into_response();
                }
            }

            state.invalidate_identity_cache();
            let mut mail_queued = false;
            if let Some(to_email) = email.as_deref() {
                if crate::mailer::is_enabled(db).await {
                    mail_queued = crate::routes::recovery::send_welcome_email(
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
            }
            // Answer with the page itself (no redirect): the password exists
            // only in this response.
            let notice = NewAccount {
                username: req.username.clone(),
                password: initial_password,
                mail_queued,
            };
            return render_queue(
                &scope,
                &state,
                loc,
                theme,
                "approved",
                Some(notice),
                db::access_requests::QueueView::Pending,
                1,
            )
            .await;
        }
        db::access_requests::RequestKind::GroupAccess => {
            // The request is for ONE account, by its id. If that account
            // was deleted the request is void — never fall back to whoever
            // holds the username now — and it is closed here, so it does not
            // sit in the queue until someone rejects it by hand.
            let by_id = match req.user_id.as_deref() {
                Some(uid) => db::users::fetch_by_id(db, uid).await,
                None => Ok(None),
            };
            let by_id = match by_id {
                Ok(Some(u)) => u,
                Ok(None) => {
                    let closed = db::access_requests::mark_rejected(
                        db,
                        &id,
                        scope.actor(),
                        Some(NOTE_ACCOUNT_GONE),
                        None,
                    )
                    .await;
                    if let Err(e) = closed {
                        tracing::error!(error = ?e, request = %id, "close orphaned request failed");
                    }
                    return Redirect::to("/admin/access-requests?flash=gone").into_response();
                }
                Err(e) => {
                    tracing::error!(error = ?e, "account lookup on approval failed");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
                }
            };
            // Read again with a snapshot, and write only while the row is
            // still that same account with those same groups.
            let (user, snapshot) =
                match db::users::fetch_with_snapshot(db, &by_id.username).await {
                    Ok(Some((u, snap))) if u.id == by_id.id => (u, snap),
                    _ => return Redirect::to("/admin/access-requests?flash=stale").into_response(),
                };
            // The scope decision at the top read this account BEFORE the
            // snapshot. Decide again on the row the write will claim (the
            // claim refuses if role or groups change after this): an Editor
            // never changes an Admin — not even one promoted a moment ago —
            // nor themself.
            if !scope.unscoped && (user.role == Role::Admin || user.username == scope.actor()) {
                return (StatusCode::NOT_FOUND, "not found").into_response();
            }
            let mut merged = user.groups.clone();
            for g in &approved_groups {
                if !merged.iter().any(|existing| existing == g) {
                    merged.push(g.clone());
                }
            }
            // ONE transaction: the membership and the decision.
            match db::access_requests::approve_group_access(
                db,
                &id,
                scope.actor(),
                Some(&form.note),
                &user.username,
                &merged,
                &snapshot,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => return Redirect::to("/admin/access-requests?flash=stale").into_response(),
                Err(e) => {
                    tracing::warn!(error = ?e, username = %user.username, "approve group access failed");
                    return Redirect::to("/admin/access-requests?flash=stale").into_response();
                }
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
                        follows: None,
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

    // For an Editor the write re-checks who the request belongs to.
    let editor = (!scope.unscoped).then(|| scope.actor());
    let Ok(true) =
        db::access_requests::mark_rejected(db, &id, scope.actor(), Some(&form.note), editor).await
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
                follows: None,
            });
        }
    }

    Redirect::to("/admin/access-requests?flash=rejected").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The simple first password keeps its shape and stays inside the
    /// password policy, every time.
    #[test]
    fn simple_password_is_typable_and_meets_the_policy() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let p = generate_simple_password().expect("random source");
            assert!(crate::auth::password_meets_policy(&p), "{p}");
            let parts: Vec<&str> = p.split('-').collect();
            assert_eq!(parts.len(), 3, "{p}");
            assert!(parts[..2].iter().all(|w| w.len() == 4
                && w.chars().next().unwrap().is_ascii_uppercase()
                && w.chars().skip(1).all(|c| c.is_ascii_lowercase())), "{p}");
            assert!(parts[2].len() == 2 && parts[2].chars().all(|c| ('2'..='9').contains(&c)), "{p}");
            assert!(!p.contains(['l', 'I', 'O', '0', '1']), "{p}");
            seen.insert(p);
        }
        assert!(seen.len() > 190, "values repeat: {}", seen.len());
    }
}
