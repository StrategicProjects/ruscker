//! Admin > Dashboard.
//!
//! Read-only monitoring surface. Renders a snapshot of:
//!
//! - Aggregate metric cards (total containers, total active
//!   sessions across the registry, count of specs that have at
//!   least one replica, total tracked sessions in the heartbeat
//!   store).
//! - Per-replica table: spec, state, uptime, sessions, short
//!   container id.
//!
//! ## What's NOT here (yet)
//!
//! - **Per-replica CPU / memory.** Needs a fan-out of
//!   `backend.metrics()` calls; landed in slice 2 with a small
//!   in-memory cache so each request doesn't re-poll Docker.
//! - **Live updates.** The page is a static render; an operator
//!   refreshes manually. Slice 3 adds an SSE endpoint and a
//!   tiny JS subscriber.

use askama::Template;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Redirect, Response,
    },
    routing::{get, post},
    Router,
};
use chrono::Utc;
use ruscker_core::{Replica, ReplicaId, ReplicaState};
use std::convert::Infallible;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::auth::{AdminSession, RequireEditor, Role};
use crate::i18n::{Locale, Locales};
use crate::scope::EditorScope;
use crate::theme::Theme;
use crate::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/dashboard", get(index))
        .route("/admin/dashboard/snapshot", get(snapshot))
        .route(
            "/admin/dashboard/replicas/{replica_id}/history",
            get(replica_history),
        )
        .route("/admin/dashboard/logs/{replica_id}", get(logs))
        .route("/admin/dashboard/logs/{replica_id}/stream", get(logs_stream))
        .route("/admin/dashboard/replicas/{replica_id}/stop", post(stop_replica))
        .route(
            "/admin/dashboard/replicas/{replica_id}/restart",
            post(restart_replica),
        )
}

/// How many trailing log lines the logs page requests. Enough
/// to see a crash traceback without flooding the page; the
/// backend caps harder at its own `MAX_TAIL`.
const LOGS_TAIL: usize = 500;

/// How often the SSE stream emits a snapshot. Same cadence as
/// the metrics cache refresh — emitting more often would show
/// stale CPU/memory values, less often would feel laggy on
/// container state changes.
const SSE_INTERVAL: Duration = Duration::from_secs(5);

/// How often to send a comment-only keep-alive when no real
/// event has fired. Stays under the typical 30-60s reverse-
/// proxy idle timeout. Doesn't trigger the JS `onmessage`
/// handler.
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Memoized dashboard snapshot (#291). Building one reads the registry,
/// fetches the effective spec catalog (a DB query) and assembles the rows;
/// with N open dashboard tabs each running its own [`SSE_INTERVAL`] loop
/// that was N× the work every tick.
///
/// Keyed by locale **and scope** (#990). The snapshot used to be identical
/// for everyone in a locale, but a scoped Editor sees only their groups'
/// rows, so a locale-only key would hand one team's containers to another.
/// Sharing survives where it matters: every Admin/break-glass view shares
/// one entry, and two Editors with the same group set share theirs — which
/// keeps the #291 guarantee for the multi-tab case that made the admin
/// hang on an HTTP/1.1 front end (#1039/#1040) instead of dropping caching
/// for Editors altogether.
static SNAPSHOT_CACHE: LazyLock<DashMap<SnapshotCacheKey, CachedSnapshot>> =
    LazyLock::new(DashMap::new);

/// `(locale, scope)` — see [`SNAPSHOT_CACHE`].
type SnapshotCacheKey = (Locale, ScopeKey);

/// When it was built, and the snapshot itself behind an `Arc` so serving a
/// cache hit clones a pointer rather than the whole row set.
type CachedSnapshot = (Instant, Arc<DashboardSnapshot>);

/// Cache identity of a viewer's authorization scope: `None` for the
/// unscoped Admin/token view, or the caller's groups sorted and joined so
/// two Editors with the same memberships hit the same entry. Sorting
/// matters — `["a","b"]` and `["b","a"]` are the same scope and must not
/// split the cache.
type ScopeKey = Option<String>;

fn scope_key(scope: &EditorScope) -> ScopeKey {
    if scope.unscoped {
        return None;
    }
    let mut groups: Vec<&str> = scope.groups.iter().map(String::as_str).collect();
    groups.sort_unstable();
    groups.dedup();
    // `\u{1f}` (unit separator) can't appear in a group name, so the join is
    // unambiguous where a plain comma would let `["a,b"]` collide with
    // `["a","b"]`.
    Some(groups.join("\u{1f}"))
}

/// One row of the replicas table — flattened for the template
/// and also serialized as JSON over the SSE stream so the
/// client-side patcher can update in place.
///
/// We project `Replica` plus the operator-facing `display_name`
/// resolved from the spec config (replicas only carry `spec_id`).
/// The `replica_id` round-trips as a stringified UUID so the JS
/// can target the right `<tr data-replica-id="…">`.
#[derive(serde::Serialize, Clone)]
struct ReplicaRow {
    replica_id: String,
    spec_id: String,
    /// `display-name` from the spec config, or the spec_id if
    /// the spec was renamed/deleted out from under the registry.
    display_name: String,
    /// Card logo URL (already base-prefixed), or `None` for the
    /// monogram fallback. Serialized so the SSE JS can render it too.
    logo: Option<String>,
    /// Lowercase state string ("ready", "starting", …).
    /// Kept stable across versions — the JS uses it to pick
    /// the dot CSS class and (via the i18n keys baked into the
    /// initial render) the state label.
    state: &'static str,
    /// CSS class for the dot — pre-resolved so the JS doesn't
    /// have to mirror our match.
    state_dot: &'static str,
    /// i18n-translated label — server-translated so the JS
    /// doesn't need its own locale bundle.
    state_label: String,
    /// Pre-formatted "2h 14m" string. Built once at render time
    /// so the template (and the JS) stays declarative.
    uptime: String,
    sessions_active: u32,
    sessions_max: u32,
    /// First 12 chars of the container ID, enough to disambiguate
    /// while staying readable.
    container_short: String,
    /// Pre-formatted "23%" / "n/a" for the CPU column. `None`
    /// when the metrics cache hasn't observed this replica yet
    /// (first 5 s after spawn, before the refresher's first
    /// tick).
    cpu_display: Option<String>,
    /// Pre-formatted "412 MB" / "n/a" for the memory column.
    memory_display: Option<String>,
    /// Recent CPU% / memory samples (oldest first) for the inline
    /// sparklines. Empty until the metrics cache has ≥1 reading.
    cpu_history: Vec<f64>,
    mem_history: Vec<u64>,
    /// Docker host the replica runs on (multi-host, Phase 6). Empty for
    /// the single local daemon — rendered as "local".
    host: String,
}

/// What both the HTML render and the SSE stream consume.
/// Building this once and serializing twice keeps the two
/// surfaces in lockstep — fix a counting bug here, both
/// endpoints get the fix.
#[derive(serde::Serialize, Clone)]
struct DashboardSnapshot {
    /// Seconds between two history samples (the metrics refresh cadence),
    /// so the client can label the sparkline's time axis (#1058).
    history_step_secs: u64,
    backend_connected: bool,
    total_containers: usize,
    total_sessions: u32,
    spec_count: usize,
    tracker_sessions: usize,
    total_memory_bytes: u64,
    total_memory_display: String,
    rows: Vec<ReplicaRow>,
}

/// One app's replicas, grouped for the dashboard's accordion (#623).
/// Built from the flat `rows` for the server-side render; the SSE-driven
/// JS regroups the snapshot itself, so this stays a pure view projection.
struct AppGroup {
    spec_id: String,
    display_name: String,
    /// Single uppercase letter for the avatar tile (monogram fallback).
    initial: String,
    /// Card logo URL (base-prefixed) when the spec has one; the head
    /// renders it instead of the monogram.
    logo: Option<String>,
    /// Replica count.
    n: usize,
    /// The worst replica's dot class + label, so the collapsed head
    /// surfaces an app that needs attention without expanding it.
    state_dot: &'static str,
    state_label: String,
    /// Summed across the app's replicas.
    sessions_active: u32,
    sessions_max: u32,
    /// Aggregate CPU% (sum of the replicas' latest sample) + memory, for the
    /// collapsed head — empty when no metrics yet. `cpu_pct` drives the bar.
    cpu_display: String,
    cpu_pct: f64,
    memory_display: String,
    replicas: Vec<ReplicaRow>,
}

/// Group flat replica rows by spec, preserving first-seen order, and
/// summarise each group (count, worst state, summed sessions).
fn group_rows(rows: &[ReplicaRow]) -> Vec<AppGroup> {
    // Higher = more attention-worthy; the group head shows the max.
    fn severity(state: &str) -> u8 {
        match state {
            "failed" => 4,
            "stopped" => 3,
            "draining" => 2,
            "starting" => 1,
            _ => 0, // ready
        }
    }
    let mut order: Vec<&str> = Vec::new();
    let mut buckets: std::collections::HashMap<&str, Vec<ReplicaRow>> =
        std::collections::HashMap::new();
    for r in rows {
        if !buckets.contains_key(r.spec_id.as_str()) {
            order.push(r.spec_id.as_str());
        }
        buckets.entry(r.spec_id.as_str()).or_default().push(r.clone());
    }
    order
        .into_iter()
        .map(|spec_id| {
            let reps = buckets.remove(spec_id).unwrap_or_default();
            let display_name = reps
                .first()
                .map(|r| r.display_name.clone())
                .unwrap_or_else(|| spec_id.to_string());
            let initial = display_name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default();
            let worst = reps.iter().max_by_key(|r| severity(r.state));
            let state_dot = worst.map(|r| r.state_dot).unwrap_or("dot-off");
            let state_label = worst.map(|r| r.state_label.clone()).unwrap_or_default();
            // Aggregate metrics from each replica's latest sample.
            let has_metrics = reps.iter().any(|r| r.cpu_display.is_some());
            let cpu_sum: f64 = reps.iter().filter_map(|r| r.cpu_history.last().copied()).sum();
            let mem_sum: u64 = reps.iter().filter_map(|r| r.mem_history.last().copied()).sum();
            let logo = reps.first().and_then(|r| r.logo.clone());
            AppGroup {
                spec_id: spec_id.to_string(),
                display_name,
                initial,
                logo,
                n: reps.len(),
                state_dot,
                state_label,
                sessions_active: reps.iter().map(|r| r.sessions_active).sum(),
                sessions_max: reps.iter().map(|r| r.sessions_max).sum(),
                cpu_display: if has_metrics { format!("{cpu_sum:.0}%") } else { String::new() },
                cpu_pct: cpu_sum.clamp(0.0, 100.0),
                memory_display: if mem_sum > 0 { format_bytes(mem_sum) } else { String::new() },
                replicas: reps,
            }
        })
        .collect()
}

#[derive(Template)]
#[template(path = "admin/dashboard.html")]
struct DashboardPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294).
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    /// Current session role — drives nav gating and whether the
    /// per-replica stop/restart action buttons render.
    role: Role,
    /// Inline copy of `DashboardSnapshot` fields. Could be a
    /// nested `snapshot:` field but askama doesn't auto-flatten
    /// and rewriting all `{{ foo }}` to `{{ snapshot.foo }}`
    /// buys no clarity.
    backend_connected: bool,
    total_containers: usize,
    total_sessions: u32,
    spec_count: usize,
    tracker_sessions: usize,
    total_memory_display: String,
    /// The same replicas grouped by app for the accordion render (#623).
    groups: Vec<AppGroup>,
    /// JSON of the same snapshot, embedded in a `<script
    /// type="application/json">` tag so the SSE-driven JS
    /// patcher has a starting state without an immediate
    /// extra HTTP round-trip.
    snapshot_json: String,
}

impl<'a> DashboardPage<'a> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

#[derive(Template)]
#[template(path = "admin/logs.html")]
struct LogsPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294).
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    /// Current session role — drives nav gating.
    role: Role,
    /// Display name resolved from the spec config (or spec_id
    /// fallback) for the page heading.
    display_name: String,
    spec_id: String,
    replica_id: String,
    /// The log lines, oldest-first. Empty vec renders an
    /// "no output" hint.
    lines: Vec<String>,
}

impl<'a> LogsPage<'a> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }
}

/// Map a `ReplicaState` enum to the (lowercase id, CSS class)
/// pair used throughout the dashboard. Centralized so the SSE
/// JSON and the server-side HTML render stay consistent.
fn state_codes(s: ReplicaState) -> (&'static str, &'static str) {
    match s {
        ReplicaState::Ready => ("ready", "dot-on"),
        ReplicaState::Starting => ("starting", "dot-pulse"),
        ReplicaState::Draining => ("draining", "dot-warm"),
        ReplicaState::Stopped => ("stopped", "dot-off"),
        ReplicaState::Failed => ("failed", "dot-off"),
    }
}

/// i18n key for each replica state. Kept in Rust (not the
/// template) so a new `ReplicaState` variant produces a
/// compiler error instead of a missing translation at render
/// time.
fn state_label_key(s: ReplicaState) -> &'static str {
    match s {
        ReplicaState::Ready => "admin-dashboard-state-ready",
        ReplicaState::Starting => "admin-dashboard-state-starting",
        ReplicaState::Draining => "admin-dashboard-state-draining",
        ReplicaState::Stopped => "admin-dashboard-state-stopped",
        ReplicaState::Failed => "admin-dashboard-state-failed",
    }
}

/// Serialize `value` to JSON safe to embed in an HTML `<script>` element.
///
/// `serde_json` does not escape `<`, `>`, or `&`, so a string field
/// containing `</script>` would close the element early and the rest
/// would be parsed as live HTML — a stored-XSS hole when fields like a
/// spec's `display_name` or a container `host` label reach the embedded
/// `<script type="application/json">` snapshot (and the SSE frames).
/// Escaping those three to `\uXXXX` keeps the JSON valid (they only ever
/// occur inside string literals) while making `</script>`, `<!--`, etc.
/// inert.
fn json_for_html_script<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

async fn index(
    session: AdminSession,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    // A Viewer has no panel access (#857) — it logs in for portal card
    // visibility, not the dashboard. Send it back to the landing.
    if !session.role.can_access_section("dashboard") {
        return Redirect::to("/").into_response();
    }
    let scope = EditorScope::from_editor(
        RequireEditor {
            role: session.role,
            actor: session.actor,
            account_id: session.account_id,
        },
        state.db.as_ref(),
    )
    .await;
    let snap = build_snapshot(&state, loc, &scope).await;
    let snapshot_json = json_for_html_script(&snap);
    let page = DashboardPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "dashboard",
        role: scope.role,
        backend_connected: snap.backend_connected,
        total_containers: snap.total_containers,
        total_sessions: snap.total_sessions,
        spec_count: snap.spec_count,
        tracker_sessions: snap.tracker_sessions,
        total_memory_display: snap.total_memory_display.clone(),
        groups: group_rows(&snap.rows),
        snapshot_json,
    };
    super::render(&page)
}

/// Build the dashboard data snapshot. Pure(ish) function used
/// by both the initial HTML render and the SSE event stream
/// so they can't drift.
///
/// `locale` is needed to translate the per-state labels server-
/// side; the JS subscriber then just stamps the strings into
/// the DOM without owning a locale bundle of its own.
/// Snapshot for the dashboard + SSE, memoized per locale for one
/// [`SSE_INTERVAL`] (#291) so N concurrent tabs share one build instead
/// of each re-querying the DB every tick.
async fn build_snapshot(
    state: &AppState,
    locale: Locale,
    scope: &EditorScope,
) -> DashboardSnapshot {
    // Keyed by (locale, scope): a scoped Editor must never read an entry
    // built for another group set, but two viewers with the SAME scope
    // still share one build — that's the #291 guarantee for many tabs.
    let key = (locale, scope_key(scope));
    if let Some(entry) = SNAPSHOT_CACHE.get(&key) {
        if entry.0.elapsed() < SSE_INTERVAL {
            return (*entry.1).clone();
        }
    }
    let snap = build_snapshot_uncached(state, locale, scope).await;
    SNAPSHOT_CACHE.insert(key, (Instant::now(), Arc::new(snap.clone())));
    snap
}

async fn build_snapshot_uncached(
    state: &AppState,
    locale: Locale,
    scope: &EditorScope,
) -> DashboardSnapshot {
    let backend_connected = state.backend.is_some();

    // Snapshot the registry once. Cloning `Replica` is cheap
    // (a few strings + a SocketAddr + small ints) and keeps the
    // read-lock window tight.
    //
    // Iterate the registry itself, not `config.proxy.specs` — replicas
    // can belong to specs that live only in the DB (the showcase seed
    // #202 / admin-added specs), which aren't in the YAML config. The
    // old config-keyed walk silently dropped every such replica from
    // the dashboard even though it was running.
    let mut snap: Vec<Replica> = {
        let reg = state.replicas.read().await;
        reg.all().cloned().collect()
    };

    let catalog = crate::catalog::effective_specs_cached(state).await;
    if !scope.unscoped {
        snap.retain(|replica| {
            // Replica rows carry only a spec id. Missing catalog metadata is
            // never equivalent to an open app: scoped Editors fail closed.
            catalog
                .iter()
                .find(|spec| spec.id == replica.spec_id)
                .is_some_and(|spec| scope.may_touch_spec(spec))
        });
    }

    let total_containers = snap.len();
    let total_sessions: u32 = snap.iter().map(|r| r.sessions_active).sum();
    let spec_count: usize = snap
        .iter()
        .map(|r| r.spec_id.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();
    let tracker_sessions = if scope.unscoped {
        state.sessions.len()
    } else {
        // SessionStore exposes only a global length. For a scoped dashboard,
        // use the visible replicas' committed counts rather than leaking the
        // global tracker cardinality through a KPI.
        total_sessions as usize
    };

    // Resolve display names from the effective catalog (DB ∪ YAML,
    // DB-first) fetched **once** per snapshot — not a `find_spec` DB
    // round-trip per spec, which on the 5s SSE tick (× every open tab)
    // hammered the DB (#281). Still DB-first, so a renamed-in-admin spec
    // shows its current name (#275).
    let name_of: std::collections::HashMap<String, String> = snap
        .iter()
        .map(|r| r.spec_id.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .map(|sid| {
            let name = catalog
                .iter()
                .find(|s| s.id == sid)
                .and_then(|s| s.display_name.clone())
                .unwrap_or_else(|| sid.clone());
            (sid, name)
        })
        .collect();

    // Card logo per spec (#dashboard-logo): the same
    // `template-properties.logo` the landing + apps list show. Root-
    // absolute values are base-prefixed here so the URL is correct under
    // `--base-path` (and ready for the SSE JS to use verbatim); an `http`
    // logo is left as-is.
    let logo_of: std::collections::HashMap<String, String> = name_of
        .keys()
        .filter_map(|sid| {
            catalog
                .iter()
                .find(|s| &s.id == sid)
                .and_then(|s| s.template_properties.get_str("logo"))
                .map(|l| {
                    let url = if l.starts_with("http") {
                        l.to_string()
                    } else {
                        format!("{}{}", state.base_path, l)
                    };
                    (sid.clone(), url)
                })
        })
        .collect();

    let mut total_memory_bytes: u64 = 0;
    let rows: Vec<ReplicaRow> = snap
        .into_iter()
        .map(|r| {
            let display_name = name_of
                .get(&r.spec_id)
                .cloned()
                .unwrap_or_else(|| r.spec_id.clone());
            let container_short = r.container_id.chars().take(12).collect();
            let uptime = format_uptime(Utc::now() - r.started_at);
            let cached = state.metrics.get(&r.id);
            let cpu_display = cached.as_ref().map(|c| format!("{:.0}%", c.metrics.cpu_percent));
            let memory_display = cached.as_ref().map(|c| format_bytes(c.metrics.memory_bytes));
            // Inline sparklines only need the tail; the full window is one
            // on-demand fetch away (`replica_history`, #1058).
            let cpu_history = cached
                .as_ref()
                .map(|c| tail(&c.cpu_history, SPARK_LEN))
                .unwrap_or_default();
            let mem_history = cached
                .as_ref()
                .map(|c| tail(&c.mem_history, SPARK_LEN))
                .unwrap_or_default();
            if let Some(c) = cached.as_ref() {
                total_memory_bytes = total_memory_bytes.saturating_add(c.metrics.memory_bytes);
            }
            let (state_code, state_dot) = state_codes(r.state);
            let state_label = state.locales.t(locale, state_label_key(r.state), None);
            let logo = logo_of.get(&r.spec_id).cloned();
            ReplicaRow {
                replica_id: r.id.0.to_string(),
                spec_id: r.spec_id,
                display_name,
                logo,
                state: state_code,
                state_dot,
                state_label,
                uptime,
                sessions_active: r.sessions_active,
                sessions_max: r.sessions_max,
                container_short,
                cpu_display,
                memory_display,
                cpu_history,
                mem_history,
                host: r.host.unwrap_or_default(),
            }
        })
        .collect();
    let total_memory_display = if total_memory_bytes > 0 {
        format_bytes(total_memory_bytes)
    } else {
        "—".to_string()
    };

    DashboardSnapshot {
        history_step_secs: crate::metrics_cache::REFRESH_INTERVAL.as_secs(),
        backend_connected,
        total_containers,
        total_sessions,
        spec_count,
        tracker_sessions,
        total_memory_bytes,
        total_memory_display,
        rows,
    }
}

/// Render a byte count as a short human string with binary
/// units (KiB / MiB / GiB) and one decimal place at GB. Used
/// for the dashboard memory column and the aggregate memory
/// metric card.
///
/// "412 MB" reads better than "432211456 bytes". One-decimal
/// at GB keeps small fluctuations legible without going to
/// "412.345678 MB".
fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{} KB", bytes / KIB)
    } else if bytes < GIB {
        format!("{} MB", bytes / MIB)
    } else {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    }
}

/// Headers that keep an SSE response *streaming* through a reverse proxy
/// instead of being buffered (still used by the live **logs** stream).
/// `X-Accel-Buffering: no` tells nginx not to buffer; `Cache-Control:
/// no-cache` keeps intermediaries from caching the stream.
fn sse_no_buffer_headers() -> [(axum::http::HeaderName, &'static str); 2] {
    use axum::http::header::{HeaderName, CACHE_CONTROL};
    [
        (CACHE_CONTROL, "no-cache"),
        (HeaderName::from_static("x-accel-buffering"), "no"),
    ]
}

/// JSON dashboard snapshot for the live view's poller. The dashboard page
/// fetches this every few seconds (`GET /admin/dashboard/snapshot`) rather
/// than holding a long-lived SSE stream: a persistent `EventSource` keeps
/// one HTTP/1.1 connection open, which over a shared-origin reverse proxy
/// (nginx fronting Ruscker AND a side-by-side ShinyProxy) starves the
/// browser's ~6-per-host connection pool and stalls **every** request to
/// that origin — both apps freeze until the stream is dropped (#852
/// follow-up). A short poll returns and frees the connection between
/// ticks; the snapshot is memoized for [`SSE_INTERVAL`] server-side, so
/// concurrent tabs share one build and the cost is tiny.
///
/// `no-store` so the browser always re-polls (freshness comes from the
/// server-side cache, not the HTTP cache).
async fn snapshot(
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
) -> Response {
    let snap = build_snapshot(&state, loc, &scope).await;
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(snap),
    )
        .into_response()
}

/// Per-replica logs page. Fetches the last [`LOGS_TAIL`] lines
/// of combined stdout+stderr via the backend and renders them
/// in a `<pre>`. One-shot — no live follow yet (that's a
/// future slice that would reuse the SSE machinery).
///
/// `replica_id` is the stringified UUID from the dashboard
/// row's `data-replica-id`. A malformed id → 400; a valid id
/// that no longer maps to a container → the backend returns an
/// error which we surface as 404.
async fn logs(
    // Container logs can carry sensitive data — gate behind Editor+
    // (Viewers can see the dashboard, not the logs). #261
    scope: EditorScope,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Path(replica_id): Path<String>,
) -> Response {
    let Ok(uuid) = uuid::Uuid::parse_str(&replica_id) else {
        return (StatusCode::BAD_REQUEST, "invalid replica id").into_response();
    };
    let rid = ReplicaId(uuid);

    let (_, scoped_spec) = match scoped_replica_spec(&state, &scope, &rid).await {
        Ok(found) => found,
        Err(response) => return response,
    };

    let Some(backend) = state.backend.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no container backend — start with --docker",
        )
            .into_response();
    };

    // Resolve display_name + spec_id for the heading. Read the spec id
    // from the registry under the lock, then drop it before the DB-first
    // name lookup (#275) so we never hold the registry lock across I/O.
    let (display_name, spec_id) = match scoped_spec {
        Some(spec) => {
            let display_name = spec.display_name.clone().unwrap_or_else(|| spec.id.clone());
            (display_name, spec.id)
        }
        // Replica not in registry — still try to fetch logs (it may have
        // just been dropped from the registry but the container lingers).
        // Heading falls back to the raw id.
        None => (replica_id.clone(), String::new()),
    };

    let lines = match backend.logs(&rid, LOGS_TAIL).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(replica = %replica_id, error = ?e, "fetch logs failed");
            return (
                StatusCode::NOT_FOUND,
                format!("could not fetch logs for replica {replica_id}: {e}"),
            )
                .into_response();
        }
    };

    let page = LogsPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "dashboard",
        role: scope.role,
        display_name,
        spec_id,
        replica_id,
        lines,
    };
    super::render(&page)
}

/// SSE stream of live log lines for a replica. The logs page's
/// "Live" toggle opens an `EventSource` against this; each new
/// line from the container becomes one SSE `data:` event. The
/// stream ends when the container stops (bollard's follow
/// stream completes), which the browser sees as the source
/// closing.
///
/// Seeded with the last 100 lines so turning Live on shows
/// recent context, not just lines that arrive after connect.
async fn logs_stream(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(replica_id): Path<String>,
) -> Response {
    let rid = match parse_replica_id(&replica_id) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    if let Err(response) = scoped_replica_spec(&state, &scope, &rid).await {
        return response;
    }
    let Some(backend) = state.backend.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no backend").into_response();
    };

    let line_stream = match backend.logs_follow(&rid, 100).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(replica = %replica_id, error = ?e, "logs_follow failed");
            return (StatusCode::NOT_FOUND, format!("could not follow logs: {e}")).into_response();
        }
    };

    use futures_util::StreamExt;
    let event_stream = line_stream.map(|line| Ok::<_, Infallible>(Event::default().data(line)));
    let sse = Sse::new(event_stream).keep_alive(KeepAlive::new().interval(SSE_KEEPALIVE_INTERVAL));
    (sse_no_buffer_headers(), sse).into_response()
}

/// Resolve a `{replica_id}` path param to a `ReplicaId`,
/// 400ing on a malformed UUID. Shared by the action handlers.
///
/// The `Err` is `Box<Response>` so the happy-path `Result` stays a
/// thin pointer-sized value — axum's `Response` is ~heavy and clippy
/// flagged the `Err` variant size otherwise. Callers `return *boxed`.
fn parse_replica_id(s: &str) -> Result<ReplicaId, Box<Response>> {
    uuid::Uuid::parse_str(s)
        .map(ReplicaId)
        .map_err(|_| Box::new((StatusCode::BAD_REQUEST, "invalid replica id").into_response()))
}

/// Resolve a replica through the effective app catalog and enforce its scope.
///
/// A scoped Editor gets 404 both when the replica/spec is missing and when
/// the spec belongs to another group. This is intentionally checked before
/// backend access so a guessed UUID cannot reveal a foreign container through
/// a 503/transport error. Admin and break-glass callers remain unrestricted,
/// including the historical best-effort access to a just-orphaned container.
async fn scoped_replica_spec(
    state: &AppState,
    scope: &EditorScope,
    replica_id: &ReplicaId,
) -> Result<(Option<String>, Option<ruscker_config::Spec>), Response> {
    let spec_id = {
        let registry = state.replicas.read().await;
        let found = registry
            .all()
            .find(|replica| replica.id == *replica_id)
            .map(|replica| replica.spec_id.clone());
        found
    };

    let Some(spec_id) = spec_id else {
        return if scope.unscoped {
            Ok((None, None))
        } else {
            Err((StatusCode::NOT_FOUND, "replica not found").into_response())
        };
    };
    let catalog = crate::catalog::effective_specs_cached(state).await;
    let spec = catalog.iter().find(|spec| spec.id == spec_id).cloned();
    if !scope.unscoped
        && !spec
            .as_ref()
            .is_some_and(|spec| scope.may_touch_spec(spec))
    {
        // Missing effective metadata also fails closed; it does not make the
        // replica's app "open".
        return Err((StatusCode::NOT_FOUND, "replica not found").into_response());
    }
    Ok((Some(spec_id), spec))
}

/// How many trailing samples the 5 s snapshot carries per replica for
/// the inline sparklines (#1058): 30 × 5 s = 2.5 min. The metrics cache
/// keeps [`crate::metrics_cache::HISTORY_LEN`]; the expanded chart fetches
/// that full window for ONE replica through [`replica_history`] instead of
/// every replica shipping 30 min of samples on every poll.
pub const SPARK_LEN: usize = 30;
// The inline sparkline must never ship the whole cache window.
const _: () = assert!(SPARK_LEN < crate::metrics_cache::HISTORY_LEN);

/// Last `n` items of `v` (all of them when shorter), oldest first.
fn tail<T: Clone>(v: &[T], n: usize) -> Vec<T> {
    v[v.len().saturating_sub(n)..].to_vec()
}

/// JSON body of `GET /admin/dashboard/replicas/{id}/history` (#1058): the
/// full CPU/memory sample window for one replica, oldest first.
#[derive(serde::Serialize)]
struct ReplicaHistory {
    replica_id: String,
    spec_id: String,
    display_name: String,
    /// Seconds between samples — `cpu.len() × step_secs` is the window.
    step_secs: u64,
    cpu: Vec<f64>,
    mem: Vec<u64>,
}

/// `GET /admin/dashboard/replicas/{id}/history` — the expanded chart's
/// data (#1058). Same authorization as logs/stop/restart: the replica must
/// resolve to a spec inside the caller's scope, else **404** (an
/// out-of-scope id must not be confirmable, #990). A replica the metrics
/// cache hasn't sampled yet answers with empty series, not an error.
async fn replica_history(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(replica_id): Path<String>,
) -> Response {
    let Ok(uuid) = uuid::Uuid::parse_str(&replica_id) else {
        return (StatusCode::BAD_REQUEST, "invalid replica id").into_response();
    };
    let rid = ReplicaId(uuid);
    let (spec_id, spec) = match scoped_replica_spec(&state, &scope, &rid).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    // Unknown to the registry (only an unscoped Admin gets here with None):
    // nothing to chart.
    let Some(spec_id) = spec_id else {
        return (StatusCode::NOT_FOUND, "replica not found").into_response();
    };
    let display_name = spec
        .and_then(|s| s.display_name)
        .unwrap_or_else(|| spec_id.clone());
    let (cpu, mem) = state
        .metrics
        .get(&rid)
        .map(|c| (c.cpu_history, c.mem_history))
        .unwrap_or_default();
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(ReplicaHistory {
            replica_id,
            spec_id,
            display_name,
            step_secs: crate::metrics_cache::REFRESH_INTERVAL.as_secs(),
            cpu,
            mem,
        }),
    )
        .into_response()
}

/// POST `/admin/dashboard/replicas/{id}/stop` — stop a replica
/// and drop it from the registry. The auto-scaler will respawn
/// it to `min-replicas` on its next tick if the spec demands a
/// baseline, so for a `min-replicas: 1` spec this reads as
/// "recycle this container".
///
/// Safe against CSRF by the admin cookie being SameSite=Strict.
/// Redirects back to the dashboard so the browser lands on a
/// fresh render.
async fn stop_replica(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(replica_id): Path<String>,
) -> Response {
    let rid = match parse_replica_id(&replica_id) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    if let Err(response) = scoped_replica_spec(&state, &scope, &rid).await {
        return response;
    }
    let Some(backend) = state.backend.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no backend").into_response();
    };

    if let Err(e) = backend.stop(&rid).await {
        tracing::warn!(replica = %replica_id, error = ?e, "stop replica failed");
        // Fall through to remove it from the registry anyway —
        // a stop that errored usually means the container is
        // already gone, and we don't want a phantom row.
    }
    state.replicas.write().await.remove(&rid);
    // Drop the replica's sessions too, or `len()` stays inflated until
    // the idle sweep (forever under `heartbeat-timeout: -1`) (#324).
    state.sessions.drop_replica(&rid).await;
    // Destructive operational action → audit row (#745); config
    // mutations were audited, replica stop/restart only hit the log.
    record_replica_action(&state, scope.actor(), "replica.stop", &replica_id).await;
    tracing::info!(replica = %replica_id, "replica stopped via dashboard");
    Redirect::to("/admin/dashboard").into_response()
}

/// Best-effort audit row for a dashboard replica action (#745) — a
/// missing DB or a write error must not fail the action itself.
async fn record_replica_action(state: &AppState, actor: &str, action: &str, replica_id: &str) {
    let Some(db) = state.db.as_ref() else { return };
    if let Err(e) =
        crate::db::audit::record(db, actor, action, &format!("replica:{replica_id}"), None).await
    {
        tracing::warn!(error = ?e, action, replica = %replica_id, "audit write failed");
    }
}

/// POST `/admin/dashboard/replicas/{id}/restart` — stop the
/// replica, then immediately spawn a fresh one for the same
/// spec. Unlike plain stop (which leans on the scaler to
/// respawn ~one tick later), restart brings capacity back
/// right away.
async fn restart_replica(
    scope: EditorScope,
    State(state): State<AppState>,
    Path(replica_id): Path<String>,
) -> Response {
    let rid = match parse_replica_id(&replica_id) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let (spec_id, scoped_spec) = match scoped_replica_spec(&state, &scope, &rid).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some(backend) = state.backend.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no backend").into_response();
    };

    // Resolve the spec before stopping so a restart of a
    // since-deleted spec fails cleanly without first killing
    // the running container.
    let Some(spec_id) = spec_id else {
        return (StatusCode::NOT_FOUND, "replica not found").into_response();
    };
    // DB-first (admin edits + showcase seed), not just the YAML config —
    // otherwise a DB-only spec's replica couldn't be restarted (#257).
    let Some(spec) = scoped_spec else {
        return (
            StatusCode::CONFLICT,
            format!("spec `{spec_id}` no longer exists; cannot restart"),
        )
            .into_response();
    };

    if let Err(e) = backend.stop(&rid).await {
        tracing::warn!(replica = %replica_id, error = ?e, "restart: stop phase failed");
    }
    state.replicas.write().await.remove(&rid);
    // The old replica's sessions are dead; purge them so the fresh
    // replica's sticky sessions aren't shadowed by ghost counts (#324).
    state.sessions.drop_replica(&rid).await;

    if let Err(e) = crate::scaler::spawn_replica(&state, &spec).await {
        tracing::error!(spec = %spec.id, error = ?e, "restart: spawn phase failed");
        return (
            StatusCode::BAD_GATEWAY,
            format!("stopped old replica but failed to spawn a new one: {e}"),
        )
            .into_response();
    }
    record_replica_action(&state, scope.actor(), "replica.restart", &replica_id).await;
    tracing::info!(replica = %replica_id, spec = %spec.id, "replica restarted via dashboard");
    Redirect::to("/admin/dashboard").into_response()
}

/// Format a chrono `Duration` as a short uptime: "45s", "12m",
/// "2h 14m", "3d 7h". One-line because that's how the table
/// renders it; longer formats land in the per-replica detail
/// view (future).
fn format_uptime(d: chrono::Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    let leftover_min = mins % 60;
    if hours < 24 {
        return format!("{hours}h {leftover_min:02}m");
    }
    let days = hours / 24;
    let leftover_h = hours % 24;
    format!("{days}d {leftover_h}h")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_for_html_script_neutralizes_script_breakout() {
        // A spec display_name / container host carrying `</script>` must
        // not break out of the embedded <script> island (stored XSS).
        #[derive(serde::Serialize)]
        struct Row {
            display_name: String,
        }
        let evil = Row {
            display_name: "</script><img src=x onerror=alert(1)>".into(),
        };
        let out = json_for_html_script(&evil);
        assert!(
            !out.contains("</script>"),
            "literal </script> must not survive: {out}"
        );
        assert!(!out.contains("<img"), "literal < must be escaped: {out}");
        assert!(out.contains("\\u003c/script\\u003e"), "got: {out}");
        // Still valid JSON that round-trips to the original string.
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["display_name"], "</script><img src=x onerror=alert(1)>",
            "JSON.parse must recover the original value"
        );
    }

    #[test]
    fn format_uptime_picks_the_right_unit() {
        use chrono::Duration as D;
        assert_eq!(format_uptime(D::seconds(0)), "0s");
        assert_eq!(format_uptime(D::seconds(45)), "45s");
        assert_eq!(format_uptime(D::seconds(60)), "1m");
        assert_eq!(format_uptime(D::minutes(45)), "45m");
        assert_eq!(format_uptime(D::minutes(60)), "1h 00m");
        assert_eq!(format_uptime(D::minutes(134)), "2h 14m");
        assert_eq!(format_uptime(D::hours(24)), "1d 0h");
        assert_eq!(format_uptime(D::hours(79)), "3d 7h");
    }

    #[test]
    fn format_uptime_treats_negative_as_zero() {
        // Clock skew between the server and Docker should never
        // produce a "-5s" label.
        use chrono::Duration as D;
        assert_eq!(format_uptime(D::seconds(-30)), "0s");
    }

    #[test]
    fn tail_keeps_the_most_recent_samples() {
        assert_eq!(tail(&[1, 2, 3, 4, 5], 3), vec![3, 4, 5]);
        assert_eq!(tail(&[1, 2], 3), vec![1, 2]);
        assert_eq!(tail::<i32>(&[], 3), Vec::<i32>::new());
    }

    #[test]
    fn format_bytes_picks_the_right_unit() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(2_000_000), "1 MB");
        assert_eq!(format_bytes(512 * 1024 * 1024), "512 MB");
        assert_eq!(format_bytes(1_500_000_000), "1.4 GB");
    }

    // -------------------------------------------------------------
    // Template rendering — fake data, no DB / backend / HTTP.
    // Catches template-side regressions (missing field, wrong
    // helper signature, malformed loop) at unit-test speed.
    // -------------------------------------------------------------

    use crate::i18n::Locales;
    use crate::theme::Theme;

    fn load_locales() -> Locales {
        Locales::load().expect("load locales")
    }

    fn fake_row(spec: &str, name: &str, st: ReplicaState, active: u32, max: u32) -> ReplicaRow {
        let (state_code, state_dot) = state_codes(st);
        ReplicaRow {
            replica_id: uuid::Uuid::new_v4().to_string(),
            spec_id: spec.into(),
            display_name: name.into(),
            logo: None,
            state: state_code,
            state_dot,
            // Hard-coded pt labels — keeps the test independent
            // of the live locale bundle for these specific keys.
            state_label: match st {
                ReplicaState::Ready => "pronto",
                ReplicaState::Starting => "iniciando",
                ReplicaState::Draining => "drenando",
                ReplicaState::Stopped => "parado",
                ReplicaState::Failed => "falhou",
            }
            .into(),
            uptime: "2h 14m".into(),
            sessions_active: active,
            sessions_max: max,
            container_short: "abc123def456".into(),
            cpu_display: None,
            memory_display: None,
            cpu_history: Vec::new(),
            mem_history: Vec::new(),
            host: String::new(),
        }
    }

    fn render_with(rows: Vec<ReplicaRow>, backend_connected: bool) -> String {
        let locales = load_locales();
        let page = DashboardPage {
            locale: Locale::Pt,
            theme: Theme::Auto,
            locales: &locales,
            locales_all: &Locale::ALL,
            base: std::sync::Arc::from(""),
            nav_section: "dashboard",
            role: Role::Admin,
            backend_connected,
            total_containers: rows.len(),
            total_sessions: rows.iter().map(|r| r.sessions_active).sum(),
            spec_count: rows
                .iter()
                .map(|r| r.spec_id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            tracker_sessions: 0,
            total_memory_display: "—".to_string(),
            groups: group_rows(&rows),
            snapshot_json: "{}".to_string(),
        };
        page.render().expect("render dashboard")
    }

    fn render_logs(lines: Vec<String>) -> String {
        let locales = load_locales();
        let page = LogsPage {
            locale: Locale::Pt,
            theme: Theme::Auto,
            locales: &locales,
            locales_all: &Locale::ALL,
            base: std::sync::Arc::from(""),
            nav_section: "dashboard",
            role: Role::Admin,
            display_name: "Aurora Prime".into(),
            spec_id: "sales-dashboard".into(),
            replica_id: "11111111-2222-3333-4444-555555555555".into(),
            lines,
        };
        page.render().expect("render logs")
    }

    #[test]
    fn logs_page_renders_each_line() {
        let html = render_logs(vec![
            "2026-05-24 starting nginx".into(),
            "worker process 1 started".into(),
        ]);
        assert!(html.contains("Aurora Prime"));
        assert!(html.contains("sales-dashboard"));
        assert!(html.contains("11111111-2222-3333-4444-555555555555"));
        assert!(html.contains("starting nginx"));
        assert!(html.contains("worker process 1 started"));
        assert!(html.contains("últimas linhas"));
        // The empty hint div is always in the DOM now (the
        // follow-mode JS toggles it), but with lines present it
        // must be hidden with `display:none`.
        assert!(
            html.contains(r#"id="logs-empty" class="logs-empty" style="display:none""#),
            "empty hint should be present-but-hidden when lines exist"
        );
        // The <pre> is visible (no inline display:none on it).
        assert!(html.contains(r#"id="logs-pre">"#));
    }

    #[test]
    fn logs_page_renders_empty_hint() {
        let html = render_logs(vec![]);
        // With no lines the empty hint is visible (no display:none).
        assert!(html.contains(r#"id="logs-empty" class="logs-empty">"#));
        assert!(html.contains("Sem saída de log"));
        // ...and the <pre> + note are hidden.
        assert!(html.contains(r#"id="logs-pre" style="display:none""#));
    }

    #[test]
    fn logs_page_escapes_html_in_log_lines() {
        // A log line containing HTML must not break out of the
        // <pre>. Askama auto-escapes by default. We don't assert
        // the exact entity form (askama may emit `&lt;` or
        // `&#60;`) — only that the raw injectable form is gone
        // and the `<` got encoded to *some* entity.
        let html = render_logs(vec!["<script>alert(1)</script>".into()]);
        assert!(
            !html.contains("<script>alert(1)</script>"),
            "raw script tag must not survive: {html}"
        );
        // The literal payload's `<` must be entity-encoded.
        assert!(
            html.contains("&lt;script&gt;") || html.contains("&#60;script&#62;"),
            "escaped form not found in: {html}"
        );
    }

    #[test]
    fn renders_empty_state_when_no_replicas() {
        let html = render_with(vec![], true);
        assert!(!html.contains("admin-dashboard-no-replicas"),
            "raw key must be translated, not echoed");
        // pt-BR empty-state line is present
        assert!(html.contains("Nenhuma réplica em execução"));
        assert!(!html.contains("backend-missing"));
    }

    #[test]
    fn renders_backend_missing_banner_when_disconnected() {
        let html = render_with(vec![], false);
        assert!(html.contains("backend Docker não está conectado"));
    }

    #[test]
    fn renders_each_row_with_its_state_dot_and_label() {
        let html = render_with(
            vec![
                fake_row("alpha", "Alpha App", ReplicaState::Ready, 3, 10),
                fake_row("beta", "Beta App", ReplicaState::Starting, 0, 5),
                fake_row("gamma", "Gamma App", ReplicaState::Draining, 1, 1),
            ],
            true,
        );
        assert!(html.contains("Alpha App"));
        assert!(html.contains("Beta App"));
        assert!(html.contains("Gamma App"));
        // pt-BR state labels
        assert!(html.contains("pronto"));
        assert!(html.contains("iniciando"));
        assert!(html.contains("drenando"));
        // dot classes
        assert!(html.contains("dot-on"));
        assert!(html.contains("dot-pulse"));
        assert!(html.contains("dot-warm"));
        // sessions column
        assert!(html.contains("3</span>") || html.contains(">3<"));
    }

    // #740: the stop/restart confirmation must ride a `data-confirm`
    // attribute consumed by the delegated submit listener — NEVER an
    // inline onsubmit handler. An inline handler interpolating a
    // localized message breaks at the message's own quotes (the
    // JSON.stringify-in-double-quoted-attribute variant shipped with NO
    // confirmation at all), so the rendered page must not contain
    // `onsubmit` anywhere — including inside the SSE row-builder script.
    #[test]
    fn replica_actions_use_data_confirm_not_inline_onsubmit() {
        let html = render_with(
            vec![fake_row("alpha", "Alpha App", ReplicaState::Ready, 1, 1)],
            true,
        );
        assert!(
            html.contains("data-confirm="),
            "action forms must carry the confirm message via data-confirm"
        );
        assert!(
            html.contains("addEventListener('submit'"),
            "the delegated confirm listener must be wired on the container"
        );
        // Every <form …> opening tag on the page — server-rendered AND the
        // ones built as string literals inside the SSE row script — must be
        // free of inline onsubmit. (A page-wide substring check would trip
        // on the _perceived_speed.html comment that *mentions* onsubmit.)
        for chunk in html.split("<form").skip(1) {
            let tag = &chunk[..chunk.find('>').unwrap_or(chunk.len())];
            assert!(
                !tag.contains("onsubmit"),
                "a form still carries an inline onsubmit handler: <form{tag}>"
            );
        }
    }

    // #742: the SSE apply must (a) skip the innerHTML rebuild when the
    // markup is unchanged and (b) restore keyboard focus to the
    // equivalent element after a real rebuild — otherwise focus was
    // thrown back to <body> every tick, making the replica actions
    // unreachable by keyboard. Structural guard on the wiring.
    #[test]
    fn sse_apply_carries_the_focus_preservation_wiring() {
        let html = render_with(
            vec![fake_row("alpha", "Alpha App", ReplicaState::Ready, 1, 1)],
            true,
        );
        assert!(html.contains("lastGroupsHtml"), "identical-snapshot skip missing");
        assert!(html.contains("function focusKey"), "focus capture missing");
        assert!(html.contains("function refocus"), "focus restore missing");
    }

    #[test]
    fn renders_replicas_grouped_by_app_in_accordion_cards() {
        // #623 redesign: each app is one expandable `.app-group` card with
        // its replicas as `.replica-row`s — not a flat table. Two replicas
        // of one spec collapse into a single group (n = 2).
        let html = render_with(
            vec![
                fake_row("shiny", "Shiny One", ReplicaState::Ready, 2, 5),
                fake_row("shiny", "Shiny One", ReplicaState::Starting, 0, 5),
                fake_row("api", "API Two", ReplicaState::Ready, 9, 100),
            ],
            true,
        );
        // Grouped structure, not the old table.
        assert!(html.contains("app-group__head"), "uses accordion heads");
        assert!(html.contains("replica-row"), "uses replica rows");
        assert!(!html.contains("dash-table"), "old flat table is gone");
        // Two specs → two groups; the worst state (starting) surfaces on the
        // shiny group's head, and its summed sessions are 2/10.
        assert_eq!(html.matches("class=\"app-group ").count(), 2, "one card per app");
        assert!(html.contains(">2<span class=\"faint\">/10<"), "summed sessions on the head");
    }

    /// The snapshot cache is keyed by scope as well as locale (#990): two
    /// Editors with the same groups must share an entry (that's the #291
    /// many-tabs guarantee), while a different group set — or the unscoped
    /// Admin view — must never read someone else's rows.
    #[test]
    fn snapshot_cache_key_separates_scopes_but_shares_equal_ones() {
        let scoped = |groups: &[&str]| EditorScope {
            role: Role::Editor,
            actor: Some("editor".into()),
            groups: groups.iter().map(|g| (*g).to_string()).collect(),
            unscoped: false,
        };
        let admin = EditorScope {
            role: Role::Admin,
            actor: Some("admin".into()),
            groups: Vec::new(),
            unscoped: true,
        };

        assert_eq!(scope_key(&admin), None, "the unscoped view is one entry");
        assert_ne!(scope_key(&scoped(&["a"])), scope_key(&admin));
        assert_ne!(scope_key(&scoped(&["a"])), scope_key(&scoped(&["b"])));
        // Order and duplicates are not different scopes.
        assert_eq!(
            scope_key(&scoped(&["a", "b"])),
            scope_key(&scoped(&["b", "a"]))
        );
        assert_eq!(scope_key(&scoped(&["a", "a"])), scope_key(&scoped(&["a"])));
        // A group name containing the separator we join on can't forge
        // another scope's key.
        assert_ne!(
            scope_key(&scoped(&["a", "b"])),
            scope_key(&scoped(&["a,b"]))
        );
    }

    #[test]
    fn metric_cards_show_aggregated_counts() {
        let html = render_with(
            vec![
                fake_row("alpha", "Alpha", ReplicaState::Ready, 2, 5),
                fake_row("beta", "Beta", ReplicaState::Ready, 4, 10),
            ],
            true,
        );
        // 2 containers
        assert!(html.contains(">2</div>"));
        // 6 total sessions
        assert!(html.contains(">6</div>"));
    }
}
