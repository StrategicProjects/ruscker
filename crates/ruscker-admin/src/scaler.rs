//! Periodic auto-scaler.
//!
//! Walks every spec on each tick and reconciles its replica
//! count toward `[min, max]`. Three reasons to act:
//!
//! 1. **Below min** — bring count up to `effective_min_replicas`
//!    in one tick (no hysteresis; baseline capacity must exist).
//! 2. **All replicas saturated, count < max** — spawn one extra,
//!    but only after [`DEFAULT_SATURATION_GRACE_TICKS`] consecutive
//!    saturated observations. A single tick of saturation can be
//!    a slow request; sustained saturation is a real load signal.
//! 3. **Idle replicas above min** — stop them, but only after
//!    they've been observed idle for [`DEFAULT_IDLE_GRACE_TICKS`]
//!    consecutive ticks.
//!
//! ## Two-sided hysteresis
//!
//! Both scale-up (saturation) and scale-down (idle) wait a few
//! ticks before acting. This buys two things:
//!
//! - **Noise tolerance**: a brief saturation spike or an idle
//!   blip doesn't ping-pong the replica count.
//! - **Flap dampening**: the worst-case flap (one user, one
//!   seat, long sticky session) is stretched by both the
//!   hysteresis windows AND a post-drop cooldown
//!   ([`ruscker_config::DEFAULT_SCALE_DOWN_COOLDOWN_SECS`]) that suppresses
//!   saturation scale-up of a spec right after it was scaled
//!   down. A spec we just dropped a replica from is almost
//!   certainly still saturated (the session that pinned it
//!   didn't leave), so without the cooldown we'd respawn
//!   immediately. With it, the cycle is at least
//!   `idle_grace + cooldown + saturation_grace` ticks.
//!
//! Spawns are funneled through the same per-spec mutex as
//! on-demand spawns. Deliberate scale-up requests add capacity;
//! cold-start splash requests re-check availability under that
//! mutex and coalesce to a single backend spawn.

use crate::AppState;
use dashmap::DashMap;
use ruscker_config::{Spec, SpecKind};
use ruscker_core::{
    ContainerBackend, Replica, ReplicaId, ReplicaLiveness, ReplicaLivenessQuery,
    ReplicaLivenessReport, ReplicaState,
};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Default cadence between ticks. Operators can override per-
/// deployment later once we add a config knob.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(10);

/// Default number of consecutive idle ticks a replica must be
/// observed before scale-down stops it. With the default 10s
/// interval that's ~30s of sustained idleness — long enough to
/// dampen the spawn↔drop flap, short enough that an operator
/// won't be wondering where their idle container went.
///
/// Setting this to 1 (used in unit tests) restores the
/// "drop on first observation" behavior.
pub const DEFAULT_IDLE_GRACE_TICKS: u32 = 3;

/// Default number of consecutive saturated ticks a spec must
/// be observed before scale-up spawns an extra replica. With
/// the default 10s interval that's a ~10–20s wait before
/// reacting to load. Shorter than [`DEFAULT_IDLE_GRACE_TICKS`]
/// because under-provisioning is worse for users than over-
/// provisioning is for the operator.
///
/// Setting this to 1 (used in unit tests) restores the
/// "spawn on first saturated observation" behavior.
pub const DEFAULT_SATURATION_GRACE_TICKS: u32 = 2;

/// A freshly-Ready replica is exempt from the idle counter (and so from
/// idle scale-down) for this long, measured from `started_at` — which the
/// backend stamps the moment the replica became Ready.
///
/// Why this exists: a cold-start visitor sits on the cold-start splash
/// without holding a session until their reload actually forwards and
/// registers one. So a replica just spawned *for that visitor* reads as
/// idle (0 sessions) and, with `min-replicas: 0` + `seats-per-container:
/// 1`, the scaler would reap it within `idle_grace` (~30s) — out from under
/// the arriving visitor, who then hits a dead/again-cold app (the
/// scale-to-zero flap; observed on cast as a phantom replica → connection
/// reset). The grace gives the visitor a window to claim the seat; after
/// it, a still-idle replica counts and reaps normally, so genuine idleness
/// is unaffected.
pub const YOUNG_REPLICA_GRACE_SECS: i64 = 60;

/// How long an externally-stopped container keeps its non-routable registry
/// slot while Docker may be restarting it. Three normal 10-second scaler
/// ticks are enough for Docker's stop/start plus most app boots; readiness
/// still has its own configured budget once the container is running again.
pub const EXTERNAL_RESTART_GRACE_SECS: i64 = 30;

/// Spawn the scaler loop as a detached tokio task. The returned
/// handle is dropped at shutdown — there's no graceful stop
/// because the loop only does idempotent work; an abrupt drop
/// leaves the registry consistent.
/// How long an identical, still-failing spawn stays quiet (logged at
/// `debug`) before we escalate back to a `WARN` so a persistent failure
/// stays visible. A *different* error re-arms immediately.
const FAILURE_WARN_WINDOW: Duration = Duration::from_secs(300);

/// Per-spec spawn-failure log dedup/backoff (#204).
///
/// A spec with a typo'd / unreachable `container-image` is retried every
/// tick; without this every retry emitted a full `WARN`, drowning the
/// log. This logs the **first** occurrence of an error loudly, then
/// keeps the same error quiet (`debug`) for [`FAILURE_WARN_WINDOW`],
/// then escalates back to `WARN` so the operator sees it's still
/// failing. A new error (fixed-then-broke-differently, registry back
/// then down) re-arms at once. It only affects **log volume** — the
/// scaler still retries at the same cadence.
///
/// A process-wide singleton because the scaler is one background task;
/// the state machine itself is pure and unit-tested directly.
#[derive(Default)]
struct FailureLog {
    inner: DashMap<String, FailState>,
}

struct FailState {
    /// Hash of the last error message seen for this spec.
    hash: u64,
    /// Consecutive failures with that same error.
    count: u32,
    /// Earliest instant we'll escalate the same error back to `WARN`.
    next_warn: Instant,
}

/// What [`FailureLog::observe`] decided for one failure.
enum FailVerdict {
    /// Log loudly (first time, changed error, or window elapsed).
    Warn { count: u32 },
    /// Same error within the window — log at `debug` only.
    Quiet { count: u32 },
}

impl FailureLog {
    fn observe(&self, spec_id: &str, error: &str, now: Instant) -> FailVerdict {
        let mut h = DefaultHasher::new();
        error.hash(&mut h);
        let hash = h.finish();

        if let Some(mut st) = self.inner.get_mut(spec_id) {
            if st.hash == hash {
                st.count += 1;
                return if now >= st.next_warn {
                    st.next_warn = now + FAILURE_WARN_WINDOW;
                    FailVerdict::Warn { count: st.count }
                } else {
                    FailVerdict::Quiet { count: st.count }
                };
            }
            // Different error — fall through to re-arm (the `get_mut`
            // guard drops at the end of this block, before `insert`).
        }
        self.inner.insert(
            spec_id.to_string(),
            FailState {
                hash,
                count: 1,
                next_warn: now + FAILURE_WARN_WINDOW,
            },
        );
        FailVerdict::Warn { count: 1 }
    }

    /// Forget a spec's failure history — called after a successful
    /// spawn so the next failure logs fresh.
    fn clear(&self, spec_id: &str) {
        self.inner.remove(spec_id);
    }
}

/// Process-wide spawn-failure log state (see [`FailureLog`]).
static SPAWN_FAILURES: LazyLock<FailureLog> = LazyLock::new(FailureLog::default);

/// Log a spawn failure through the dedup/backoff filter (#204). `phase`
/// is a short tag for the log message ("scale-up", "saturation"). The
/// alert webhook (#930) fires alongside the `Warn` verdict, so it
/// inherits the same dedup — a crash-looping image alerts once per
/// warn window, not once per tick (the sink's own cooldown backstops
/// it further).
fn log_spawn_failure(
    alerts: &crate::alerts::AlertSink,
    spec_id: &str,
    phase: &str,
    err: &anyhow::Error,
) {
    let msg = format!("{err}");
    match SPAWN_FAILURES.observe(spec_id, &msg, Instant::now()) {
        FailVerdict::Warn { count } => {
            warn!(spec = %spec_id, error = %msg, failures = count, "{phase} spawn failed");
            alerts.notify(crate::alerts::AlertEvent {
                kind: crate::alerts::AlertKind::SpawnFailed,
                spec: spec_id.to_string(),
                replica: None,
                message: format!("{phase} spawn failed ({count} failure(s)): {msg}"),
            });
        }
        FailVerdict::Quiet { count } => {
            debug!(spec = %spec_id, error = %msg, failures = count, "{phase} spawn still failing (suppressed)");
        }
    }
}

pub fn spawn(state: AppState, interval: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        info!(
            ?interval,
            idle_grace_ticks = DEFAULT_IDLE_GRACE_TICKS,
            saturation_grace_ticks = DEFAULT_SATURATION_GRACE_TICKS,
            scale_down_cooldown_secs = ruscker_config::DEFAULT_SCALE_DOWN_COOLDOWN_SECS,
            "auto-scaler started"
        );
        // Per-replica idle-tick counter, per-spec saturated-tick
        // counter, and per-spec post-drop cooldown — all kept
        // inside the task so no locking is needed. Each resets
        // when its underlying condition stops holding.
        let mut idle_ticks: HashMap<ReplicaId, u32> = HashMap::new();
        let mut saturation_ticks: HashMap<String, u32> = HashMap::new();
        let mut cooldown: HashMap<String, u32> = HashMap::new();
        let mut ticker = tokio::time::interval(interval);
        // `MissedTickBehavior::Skip` so a long pull doesn't leave
        // a backlog of ticks queued — we just resume on the next
        // boundary.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Tracks leadership across ticks so we log only on change.
        // `None` until the first observation so the first tick always
        // logs this instance's role — a single-node instance logs
        // "acquired leadership" once (confirming the scaler is live);
        // in HA the leader and every standby each announce themselves,
        // which the operator and the HA harness rely on to see who's
        // scaling. Subsequent ticks log only on a leadership change.
        let mut was_leader: Option<bool> = None;
        loop {
            ticker.tick().await;

            // HA: only the leader scales — otherwise every instance
            // would fight over the replica count against the shared
            // backend. Single-node uses `AlwaysLeader`, so this is a
            // free `true`. Stale per-spec/replica counters held in this
            // task are harmless: a new leader rebuilds them from the
            // live registry over the next few ticks.
            let is_leader = state.leader.is_leader().await;
            if was_leader != Some(is_leader) {
                if is_leader {
                    info!("auto-scaler: acquired leadership; scaling active");
                } else {
                    info!("auto-scaler: standing by (another instance leads)");
                }
                was_leader = Some(is_leader);
            }
            if !is_leader {
                continue;
            }

            tick_with_interval(
                &state,
                &mut idle_ticks,
                &mut saturation_ticks,
                &mut cooldown,
                DEFAULT_IDLE_GRACE_TICKS,
                DEFAULT_SATURATION_GRACE_TICKS,
                None,
                interval,
            )
            .await;
        }
    })
}

/// Debounce window for the events watcher: a burst of related events (a
/// `docker restart` emits die+start; a `docker rm -f` emits die+destroy)
/// collapses into a single reconcile once the stream is quiet this long.
const EVENT_DEBOUNCE: Duration = Duration::from_millis(400);
/// Backoff before reopening the events stream after it ends or errors.
const EVENT_RECONNECT_BACKOFF: Duration = Duration::from_secs(3);

/// Run one bidirectional liveness reconcile pass — the #1017 core, factored out
/// so both the periodic scaler tick and the Docker-events watcher (#1018 slice
/// B) take the exact same path: classify known replicas with per-host authority
/// (Missing vs Unknown), prune Missing/Stopped-past-grace, and re-adopt
/// externally-restarted containers. Idempotent and lock-safe, so a periodic
/// tick and an event-triggered pass may run concurrently without conflict — the
/// registry writes are serialized and every action re-checks state under lock.
pub(crate) async fn reconcile_liveness_once(state: &AppState) {
    let Some(backend) = state.backend.clone() else {
        return;
    };
    let specs = crate::catalog::effective_specs(state.db.as_ref(), &state.config).await;
    let registry_snap: Vec<Replica> = {
        let reg = state.replicas.read().await;
        specs.iter().flat_map(|s| reg.replicas_of(&s.id).to_vec()).collect()
    };
    let queries: Vec<ReplicaLivenessQuery> =
        registry_snap.iter().map(ReplicaLivenessQuery::from).collect();
    if let Ok(report) = backend.replica_liveness(&queries).await {
        reconcile_backend_liveness(
            state,
            backend.as_ref(),
            &specs,
            &registry_snap,
            report,
            chrono::Utc::now(),
        )
        .await;
    }
}

/// Watch the backend's Docker event stream and run an immediate liveness
/// reconcile within ~1 s of an external container change (`docker rm -f`,
/// `docker restart`), instead of waiting up to a full scaler tick (#1018 slice
/// B). The reconcile is authoritative and idempotent, so the event is only a
/// "reconcile now" nudge — a missed or duplicated event is always safe, and the
/// periodic tick remains the fallback.
///
/// Leader-gated (HA), like the tick. Reconnects with backoff when the stream
/// drops. Backends without event support yield an empty stream, so this task
/// simply parks on it and relies entirely on the periodic reconcile.
pub fn spawn_event_watcher(state: AppState) -> JoinHandle<()> {
    use futures_util::StreamExt;
    tokio::spawn(async move {
        if state.backend.is_none() {
            return;
        }
        loop {
            let Some(backend) = state.backend.clone() else {
                return;
            };
            match backend.container_events().await {
                Ok(mut stream) => {
                    info!("docker events watcher connected");
                    while let Some(first) = stream.next().await {
                        debug!(
                            kind = ?first.kind, container = %first.container_id,
                            replica = ?first.replica_id, "docker event"
                        );
                        // Coalesce a burst: keep pulling until the stream is
                        // quiet for EVENT_DEBOUNCE (or it ends).
                        let mut ended = false;
                        loop {
                            match tokio::time::timeout(EVENT_DEBOUNCE, stream.next()).await {
                                Ok(Some(ev)) => {
                                    debug!(kind = ?ev.kind, container = %ev.container_id, "docker event (coalesced)");
                                }
                                Ok(None) => {
                                    ended = true;
                                    break;
                                }
                                Err(_) => break, // quiet window elapsed → reconcile
                            }
                        }
                        // Only the leader reconciles — mirrors the tick's gate.
                        if state.leader.is_leader().await {
                            reconcile_liveness_once(&state).await;
                        }
                        if ended {
                            break;
                        }
                    }
                    warn!("docker events stream ended; reconnecting");
                }
                Err(e) => warn!(error = %e, "docker events connect failed; will retry"),
            }
            tokio::time::sleep(EVENT_RECONNECT_BACKOFF).await;
        }
    })
}

#[derive(Clone, Copy)]
enum ReplicaDownReason {
    Missing,
    RestartTimedOut,
}

impl ReplicaDownReason {
    fn log_value(self) -> &'static str {
        match self {
            Self::Missing => "missing/removed",
            Self::RestartTimedOut => "stopped (restart timed out)",
        }
    }

    fn alert_text(self) -> &'static str {
        match self {
            Self::Missing => "container is missing/removed",
            Self::RestartTimedOut => "container stayed stopped past the restart grace window",
        }
    }
}

/// Release every process-local association with a replica. Both explicit
/// stops and liveness pruning use this routine so registry/session/metrics /
/// in-flight state cannot drift apart. `pub(crate)` so the proxy's reactive
/// recovery (#1018) reaps a confirmed-dead upstream through the exact same
/// path the periodic reconcile uses.
pub(crate) async fn cleanup_replica_state(
    state: &AppState,
    replica_id: &ReplicaId,
) -> Option<Replica> {
    let removed = state.replicas.write().await.remove(replica_id);
    state.sessions.drop_replica(replica_id).await;
    state.metrics.remove(replica_id);
    crate::routes::proxy::inflight_forget(replica_id);
    removed
}

async fn prune_dead_replica(state: &AppState, replica: &Replica, reason: ReplicaDownReason) {
    if cleanup_replica_state(state, &replica.id).await.is_none() {
        return;
    }
    warn!(
        spec = %replica.spec_id,
        replica = %replica.id,
        container = %replica.container_id,
        reason = reason.log_value(),
        "pruned externally unavailable replica"
    );
    state.alerts.notify(crate::alerts::AlertEvent {
        kind: crate::alerts::AlertKind::ReplicaDown,
        spec: replica.spec_id.clone(),
        replica: Some(replica.id.to_string()),
        message: format!(
            "replica {} of `{}` is gone — {}",
            replica.id,
            replica.spec_id,
            reason.alert_text()
        ),
    });
}

async fn mark_restart_detected(
    state: &AppState,
    replica: &Replica,
    observed_at: chrono::DateTime<chrono::Utc>,
) {
    let marked = state
        .replicas
        .write()
        .await
        .mark_restarting(&replica.id, observed_at);
    if !marked {
        return;
    }
    // A stopped replica is immediately non-routable. Drop its old sticky
    // sessions now rather than waiting for either the restart or grace
    // timeout, so a returning visitor can establish a fresh binding.
    state.sessions.drop_replica(&replica.id).await;
    state.metrics.remove(&replica.id);
    crate::routes::proxy::inflight_forget(&replica.id);
    warn!(
        spec = %replica.spec_id,
        replica = %replica.id,
        container = %replica.container_id,
        "restart detected; replica held out of routing during grace window"
    );
}

async fn readopt_running_replica(
    state: &AppState,
    backend: &dyn ContainerBackend,
    spec: &Spec,
    mut replica: Replica,
) {
    let spec_mutex: std::sync::Arc<tokio::sync::Mutex<()>> = state
        .spawn_locks
        .entry(spec.id.clone())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _guard = spec_mutex.lock().await;

    let (already_ready, same_id_present, live) = {
        let registry = state.replicas.read().await;
        let replicas = registry.replicas_of(&spec.id);
        (
            replicas
                .iter()
                .any(|known| known.id == replica.id && known.state == ReplicaState::Ready),
            replicas.iter().any(|known| known.id == replica.id),
            replicas.len(),
        )
    };
    if already_ready {
        return;
    }

    let max = spec.effective_max_replicas() as usize;
    if !same_id_present && live >= max {
        // The discovered container is definitely real, while every registry
        // slot may also be real (including Unknown hosts). Remove the extra
        // managed orphan instead of exceeding max or spawning another copy.
        warn!(
            spec = %spec.id,
            replica = %replica.id,
            live,
            max,
            "running orphan exceeds max-replicas; removing it"
        );
        if let Err(error) = backend.stop(&replica.id).await {
            warn!(spec = %spec.id, replica = %replica.id, error = %error, "failed to remove excess orphan");
        }
        return;
    }

    if let Err(error) = backend
        .wait_until_ready_with_timeout(&replica, spec.container_wait_time)
        .await
    {
        warn!(
            spec = %spec.id,
            replica = %replica.id,
            container = %replica.container_id,
            error = %error,
            "restart timed out -> pruned"
        );
        // A running container that exhausted the same readiness budget used
        // by spawn must not remain an invisible orphan while a replacement is
        // created. Stop/remove it first, then release the registry slot.
        if let Err(stop_error) = backend.stop(&replica.id).await {
            warn!(spec = %spec.id, replica = %replica.id, error = %stop_error, "failed to remove timed-out restart container");
        }
        if same_id_present {
            prune_dead_replica(state, &replica, ReplicaDownReason::RestartTimedOut).await;
        }
        return;
    }

    replica.state = ReplicaState::Ready;
    replica.sessions_active = 0;
    replica.sessions_max = spec.effective_seats();
    state.replicas.write().await.upsert(replica.clone());
    info!(
        spec = %spec.id,
        replica = %replica.id,
        container = %replica.container_id,
        "replica readopted after readiness"
    );
}

async fn reconcile_backend_liveness(
    state: &AppState,
    backend: &dyn ContainerBackend,
    specs: &[Spec],
    registry_snap: &[Replica],
    report: ReplicaLivenessReport,
    now: chrono::DateTime<chrono::Utc>,
) {
    let ReplicaLivenessReport {
        observations,
        running,
        managed,
    } = report;
    let observations: HashMap<ReplicaId, ReplicaLiveness> = observations
        .into_iter()
        .map(|observation| (observation.replica_id, observation.liveness))
        .collect();
    let mut running: HashMap<ReplicaId, Replica> = running
        .into_iter()
        .map(|replica| (replica.id.clone(), replica))
        .collect();

    for replica in registry_snap {
        // If the managed-container and reconstructable-replica reads raced a
        // Docker restart, prefer the newer positive Running observation.
        let liveness = if running.contains_key(&replica.id) {
            ReplicaLiveness::Running
        } else {
            observations
                .get(&replica.id)
                .copied()
                .unwrap_or(ReplicaLiveness::Unknown)
        };
        match liveness {
            ReplicaLiveness::Running if replica.state == ReplicaState::Stopped => {
                if let (Some(spec), Some(discovered)) = (
                    specs.iter().find(|spec| spec.id == replica.spec_id),
                    running.remove(&replica.id),
                ) {
                    readopt_running_replica(state, backend, spec, discovered).await;
                }
            }
            ReplicaLiveness::Running | ReplicaLiveness::Unknown => {}
            ReplicaLiveness::Missing => {
                prune_dead_replica(state, replica, ReplicaDownReason::Missing).await;
            }
            ReplicaLiveness::Stopped if replica.state != ReplicaState::Stopped => {
                mark_restart_detected(state, replica, now).await;
            }
            ReplicaLiveness::Stopped => {
                let stopped_for = now.signed_duration_since(replica.started_at);
                if stopped_for >= chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS) {
                    warn!(
                        spec = %replica.spec_id,
                        replica = %replica.id,
                        container = %replica.container_id,
                        "restart timed out -> pruned"
                    );
                    if let Err(error) = backend.stop(&replica.id).await {
                        warn!(spec = %replica.spec_id, replica = %replica.id, error = %error, "failed to remove stopped container after restart timeout");
                    }
                    prune_dead_replica(state, replica, ReplicaDownReason::RestartTimedOut).await;
                }
            }
        }
    }

    // Anything still in `running` was not in the in-memory snapshot: a
    // restarted/orphaned Ruscker container. Re-adopt only known, runnable
    // specs; max-replica enforcement happens under the spawn coalescer lock.
    for discovered in running.into_values() {
        let Some(spec) = specs.iter().find(|spec| spec.id == discovered.spec_id) else {
            continue;
        };
        if matches!(spec.kind(), SpecKind::External) || spec.container_image.is_none() {
            continue;
        }
        readopt_running_replica(state, backend, spec, discovered).await;
    }

    // Stopped containers that are no longer in the registry cannot appear in
    // `running`, so without this pass they survive forever. Keep both the
    // snapshot and current registry protected (a concurrent reconcile may
    // have changed it), and only reap containers whose Docker FinishedAt is
    // beyond the same grace used for an external restart.
    let mut registered_containers: HashSet<String> = registry_snap
        .iter()
        .map(|replica| replica.container_id.clone())
        .collect();
    registered_containers.extend(
        state
            .replicas
            .read()
            .await
            .all()
            .map(|replica| replica.container_id.clone()),
    );
    let restart_grace = chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS);
    for container in managed {
        if container.running || registered_containers.contains(&container.id) {
            continue;
        }
        let Some(finished_at) = container.finished_at else {
            continue;
        };
        if now.signed_duration_since(finished_at) < restart_grace {
            continue;
        }
        match backend.remove_container(&container.id).await {
            Ok(()) => info!(
                container = %container.id,
                spec = ?container.spec_id,
                "removed stopped orphan after restart grace"
            ),
            Err(error) => warn!(
                container = %container.id,
                spec = ?container.spec_id,
                error = %error,
                "failed to remove stopped orphan after restart grace"
            ),
        }
    }
}

/// One pass over every spec. Logs but never panics — a failed
/// spawn or stop is reported and the loop continues with the
/// next spec.
///
/// - `idle_ticks` — per-replica observed-idle counter.
/// - `saturation_ticks` — per-spec observed-saturated counter.
/// - `cooldown` — per-spec remaining post-drop cooldown ticks.
/// - `drop_after_ticks` — hysteresis threshold for scale-down.
/// - `spawn_after_saturated_ticks` — hysteresis threshold for
///   scale-up on saturation. Below-min spawns never use this;
///   they're baseline capacity, not load-driven.
/// - `default_cooldown_ticks` — test-only fallback when the spec leaves
///   `scale-down-cooldown-secs` unset. Production passes `None` and uses
///   the schema default.
/// - `interval` — scaler cadence used to convert per-spec seconds to ticks.
///
/// Scale-up and scale-down are mutually exclusive for a single
/// spec on a single tick: a saturated spec by definition has no
/// idle replicas, and an over-min spec with idle replicas isn't
/// saturated.
#[allow(clippy::too_many_arguments)]
async fn tick_with_interval(
    state: &AppState,
    idle_ticks: &mut HashMap<ReplicaId, u32>,
    saturation_ticks: &mut HashMap<String, u32>,
    cooldown: &mut HashMap<String, u32>,
    drop_after_ticks: u32,
    spawn_after_saturated_ticks: u32,
    default_cooldown_ticks: Option<u32>,
    interval: Duration,
) {
    let Some(backend) = state.backend.clone() else {
        return;
    };
    // DB-first catalog (admin edits + showcase seed), not just the YAML
    // config — otherwise DB-only specs get no min/max-replicas or idle
    // reaping (#257).
    let specs = crate::catalog::effective_specs(state.db.as_ref(), &state.config).await;

    // Build a snapshot of every replica across every spec in one
    // read-lock acquisition. We use it for the idle-tick
    // accounting AND to GC counters for replicas that have left
    // the registry (stopped, crashed, reconciled out).
    let registry_snap: Vec<ruscker_core::Replica> = {
        let reg = state.replicas.read().await;
        specs
            .iter()
            .flat_map(|s| reg.replicas_of(&s.id).to_vec())
            .collect()
    };
    update_idle_ticks(idle_ticks, &registry_snap, chrono::Utc::now());

    // Runtime reconciliation is deliberately bidirectional. The backend
    // classifies known replicas with per-host authority (Missing vs Unknown)
    // and also returns running labelled containers for re-adoption. A total
    // backend error skips the pass, preserving today's fail-safe behaviour.
    let liveness_queries: Vec<ReplicaLivenessQuery> =
        registry_snap.iter().map(ReplicaLivenessQuery::from).collect();
    if let Ok(report) = backend.replica_liveness(&liveness_queries).await {
        reconcile_backend_liveness(
            state,
            backend.as_ref(),
            &specs,
            &registry_snap,
            report,
            chrono::Utc::now(),
        )
        .await;
    }

    // GC the in-flight request gauge (#336) for replicas that have left
    // the registry, so the process-global map can't grow unbounded.
    let alive_replicas: std::collections::HashSet<ReplicaId> = state
        .replicas
        .read()
        .await
        .all()
        .map(|r| r.id.clone())
        .collect();
    crate::routes::proxy::inflight_gc(&alive_replicas);

    // Spec ids present in this tick's config — used to GC
    // stale per-spec counters for deleted/renamed specs.
    let known_spec_ids: std::collections::HashSet<&str> =
        specs.iter().map(|s| s.id.as_str()).collect();
    saturation_ticks.retain(|id, _| known_spec_ids.contains(id.as_str()));
    cooldown.retain(|id, _| known_spec_ids.contains(id.as_str()));
    // GC the per-spec spawn coalescer locks for specs that no longer
    // exist. Removing the Arc from the map is safe even if a task still
    // holds a clone — that clone keeps the mutex alive until it's done.
    state
        .spawn_locks
        .retain(|id, _| known_spec_ids.contains(id.as_str()));

    for spec in &specs {
        let kind = spec.kind();
        if matches!(kind, SpecKind::External) {
            continue;
        }
        if spec.container_image.is_none() {
            continue;
        }

        let min = spec.effective_min_replicas() as usize;
        let max = spec.effective_max_replicas() as usize;
        let cooldown_after_drop = cooldown_ticks_for_spec(spec, interval, default_cooldown_ticks);

        // Read the post-drop cooldown for this spec, then
        // decrement it (creating no entry if absent). `cooling`
        // reflects the pre-decrement value so a cooldown of N
        // suppresses exactly N ticks.
        let cooling = cooldown.get(&spec.id).copied().unwrap_or(0) > 0;
        if let Some(c) = cooldown.get_mut(&spec.id) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                cooldown.remove(&spec.id);
            }
        }

        // Per-spec snapshot — small Vec; not worth threading
        // through the registry-wide snapshot above.
        let mut snap = state.replicas.read().await.replicas_of(&spec.id).to_vec();
        // API capacity is request-based: overlay in-flight requests as
        // seats so all the seat logic below works for APIs too (#336).
        overlay_request_capacity(&mut snap, spec);
        let mut count = snap.len();

        // --- lifetime reap (#334) + drain window (#335) ---
        // Recycle replicas past their configured age BEFORE the scale
        // passes, so a reap that drops us under `min` is refilled by the
        // scale-to-min branch in this same tick. The hard `max-lifetime`
        // cap force-retires busy replicas, but only after the per-spec
        // `drain-timeout` grace (#335) — an idle one is reaped at once.
        // The soft `container-lifetime` cap reaps only idle replicas.
        // `stop_one` also purges the replica's sessions (#324), so no
        // orphan counts linger.
        let aged = lifetime_reap_candidates(
            &snap,
            chrono::Utc::now(),
            spec.effective_max_lifetime_secs(),
            spec.effective_container_lifetime_secs(),
            spec.effective_drain_timeout_secs(),
        );
        if !aged.is_empty() {
            info!(
                spec = %spec.id,
                reaping = aged.len(),
                "recycling replicas past max-/container-lifetime"
            );
            for id in &aged {
                if let Err(e) = stop_one(state, id, backend.as_ref()).await {
                    warn!(spec = %spec.id, replica = ?id, error = ?e, "lifetime reap stop failed");
                }
                idle_ticks.remove(id);
            }
            // Re-read so the scale passes below see the post-reap count.
            snap = state.replicas.read().await.replicas_of(&spec.id).to_vec();
            overlay_request_capacity(&mut snap, spec);
            count = snap.len();
        }

        // --- scale-up pass ---

        // (1) Below min: bring up in one tick. No hysteresis —
        //     baseline capacity is non-negotiable. Also reset
        //     saturation counter; we don't want a below-min
        //     interlude to count toward saturation.
        if count < min {
            let to_spawn = min - count;
            info!(spec = %spec.id, count, min, to_spawn, "scaling up to min-replicas");
            for _ in 0..to_spawn {
                if let Err(e) =
                    spawn_one(state, spec, backend.as_ref(), SpawnIntent::AddCapacity).await
                {
                    log_spawn_failure(&state.alerts, &spec.id, "scale-up", &e);
                    break;
                }
                SPAWN_FAILURES.clear(&spec.id);
            }
            saturation_ticks.remove(&spec.id);
            continue;
        }

        // (2) Saturation hysteresis: track consecutive saturated
        //     ticks. Only spawn once the counter crosses the
        //     threshold; reset on any non-saturated observation.
        //     The trigger is utilization > `scale-up-threshold` when set,
        //     else the original all-saturated rule (#333).
        if count < max && scale_up_triggered(&snap, spec.effective_scale_up_threshold()) {
            // Post-drop cooldown: a spec we just scaled down is
            // very likely still saturated (the long-lived
            // session that pinned it never left). Holding off
            // the saturation spawn here is what actually breaks
            // the flap. Keep the counter at zero so when the
            // cooldown lifts we still require a fresh saturation
            // streak rather than spawning instantly.
            if cooling {
                saturation_ticks.remove(&spec.id);
                continue;
            }
            let n = saturation_ticks
                .entry(spec.id.clone())
                .and_modify(|n| *n += 1)
                .or_insert(1);
            if *n >= spawn_after_saturated_ticks {
                info!(
                    spec = %spec.id,
                    count,
                    max,
                    saturated_ticks = *n,
                    "saturation sustained — scaling up by 1"
                );
                if let Err(e) =
                    spawn_one(state, spec, backend.as_ref(), SpawnIntent::AddCapacity).await
                {
                    log_spawn_failure(&state.alerts, &spec.id, "saturation", &e);
                } else {
                    SPAWN_FAILURES.clear(&spec.id);
                }
                // Reset so the next spawn requires another full
                // grace window of sustained saturation —
                // prevents runaway spawns under brief noise.
                saturation_ticks.remove(&spec.id);
            }
            continue;
        }

        // (2b) Saturated but already at `max-replicas`: Ruscker can't
        //      add capacity, so visitors are being turned away. Worth
        //      an operator alert (#930) — the sink's per-(kind, spec)
        //      cooldown keeps a stuck-saturated spec from alerting on
        //      every tick.
        if count >= max && count > 0 && scale_up_triggered(&snap, spec.effective_scale_up_threshold())
        {
            state.alerts.notify(crate::alerts::AlertEvent {
                kind: crate::alerts::AlertKind::Saturated,
                spec: spec.id.clone(),
                replica: None,
                message: format!(
                    "`{}` is saturated at max-replicas ({max}) — visitors may be turned away",
                    spec.id
                ),
            });
        }

        // Not saturated (or at cap) — clear the counter so a
        // future saturation streak starts from zero.
        saturation_ticks.remove(&spec.id);

        // --- scale-down pass (with hysteresis) ---

        // (3) Above min with idle replicas that have been idle
        //     for at least `drop_after_ticks` consecutive ticks:
        //     stop them. Cap the drop at `count - min` to never
        //     go below min.
        if count > min {
            // Per-spec scale-down grace (#333): a `scale-down-grace`
            // (seconds) overrides the global tick-based grace, converted
            // against the scaler's fixed cadence. Unset ⇒ the default.
            let drop_after = spec
                .scale_down_grace
                .map(|s| grace_secs_to_ticks(s, DEFAULT_INTERVAL))
                .unwrap_or(drop_after_ticks);
            // Optional underutilization gate (#333): with an explicit
            // `scale-down-threshold`, only scale down while the pool sits
            // below it — holds idle replicas during moderate load. Unset
            // ⇒ no gate (the original "retire any idle replica" rule).
            let underutilized = match spec.effective_scale_down_threshold() {
                Some(t) => pool_utilization(&snap) < t,
                None => true,
            };
            let allowed_to_drop = count - min;
            let drop_candidates: Vec<_> = if underutilized {
                snap.iter()
                    .filter(|r| {
                        r.sessions_active == 0
                            && idle_ticks.get(&r.id).copied().unwrap_or(0) >= drop_after
                    })
                    .take(allowed_to_drop)
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            if !drop_candidates.is_empty() {
                info!(
                    spec = %spec.id,
                    count,
                    min,
                    dropping = drop_candidates.len(),
                    grace_ticks = drop_after,
                    "idle replicas past grace — scaling down"
                );
                let mut stopped_any = false;
                for r in drop_candidates {
                    match stop_one(state, &r.id, backend.as_ref()).await {
                        Ok(()) => stopped_any = true,
                        Err(e) => {
                            warn!(
                                spec = %spec.id,
                                replica = ?r.id,
                                error = ?e,
                                "scale-down stop failed"
                            );
                        }
                    }
                    // Removed from registry → forget its counter
                    // so it can't haunt us if the same id
                    // somehow returns (it can't — uuids — but
                    // belt-and-braces).
                    idle_ticks.remove(&r.id);
                }
                // Arm the post-drop cooldown so the next saturation
                // spawn for this spec waits — breaks the flap.
                // Set after this tick's decrement so it lasts the
                // full configured window. `0` disables per spec.
                if stopped_any && cooldown_after_drop > 0 {
                    cooldown.insert(spec.id.clone(), cooldown_after_drop);
                }
            }
        }
    }
}

/// Bump or reset each replica's idle-tick counter based on
/// current `sessions_active`, then GC entries for replicas no
/// longer in the registry. Pure function over the snapshot —
/// no I/O, no locks, easy to test.
fn update_idle_ticks(
    idle_ticks: &mut HashMap<ReplicaId, u32>,
    registry_snap: &[ruscker_core::Replica],
    now: chrono::DateTime<chrono::Utc>,
) {
    use std::collections::HashSet;
    let alive: HashSet<&ReplicaId> = registry_snap.iter().map(|r| &r.id).collect();
    idle_ticks.retain(|id, _| alive.contains(id));
    let grace = chrono::Duration::seconds(YOUNG_REPLICA_GRACE_SECS);
    for r in registry_snap {
        // Exempt a just-Ready replica from the idle counter for a short
        // grace (see `YOUNG_REPLICA_GRACE_SECS`): the cold-start visitor it
        // was spawned for hasn't claimed a seat yet (they're on the splash),
        // so it reads as idle and would otherwise be reaped out from under
        // them. A young idle replica falls to the `else` branch — its
        // counter stays cleared, so it gets a *full* idle_grace once it ages
        // past the window.
        let young = now.signed_duration_since(r.started_at) < grace;
        if r.sessions_active == 0 && !young {
            *idle_ticks.entry(r.id.clone()).or_insert(0) += 1;
        } else {
            idle_ticks.remove(&r.id);
        }
    }
}

/// All replicas hit their seat cap? An empty list reads as
/// "not saturated" — there's nothing TO be saturated.
fn all_saturated(replicas: &[ruscker_core::Replica]) -> bool {
    !replicas.is_empty() && replicas.iter().all(|r| r.available_seats() == 0)
}

/// Pool utilization: total active sessions / total seats across the
/// snapshot. `0.0` when there are no seats (empty pool, or only
/// `Starting` replicas with `sessions_max == 0`). (#333)
fn pool_utilization(replicas: &[ruscker_core::Replica]) -> f64 {
    let seats: u64 = replicas.iter().map(|r| r.sessions_max as u64).sum();
    if seats == 0 {
        return 0.0;
    }
    let active: u64 = replicas.iter().map(|r| r.sessions_active as u64).sum();
    active as f64 / seats as f64
}

/// Whether the spec's pool is hot enough to add a replica (#333). With
/// an explicit `scale-up-threshold`, scale up once utilization exceeds
/// it; otherwise fall back to the original "every replica saturated"
/// rule (which for `seats: 1` specs is the same as utilization `1.0`).
fn scale_up_triggered(replicas: &[ruscker_core::Replica], up_threshold: Option<f64>) -> bool {
    match up_threshold {
        Some(t) => !replicas.is_empty() && pool_utilization(replicas) > t,
        None => all_saturated(replicas),
    }
}

/// Convert a grace window in seconds to whole scaler ticks at the given
/// interval, rounded up, floored at 1 (#333). Used to honour a per-spec
/// `scale-down-grace` against the scaler's fixed tick cadence.
fn grace_secs_to_ticks(secs: u64, interval: Duration) -> u32 {
    let iv = interval.as_secs().max(1);
    secs.div_ceil(iv).max(1).min(u32::MAX as u64) as u32
}

/// Convert the per-spec post-drop cooldown to ticks. Unlike idle grace,
/// zero is meaningful here: it explicitly disables suppression (#936).
fn cooldown_secs_to_ticks(secs: u64, interval: Duration) -> u32 {
    if secs == 0 {
        0
    } else {
        grace_secs_to_ticks(secs, interval)
    }
}

fn cooldown_ticks_for_spec(
    spec: &Spec,
    interval: Duration,
    default_cooldown_ticks: Option<u32>,
) -> u32 {
    match spec.scale_down_cooldown_secs {
        Some(secs) => cooldown_secs_to_ticks(secs, interval),
        None => default_cooldown_ticks.unwrap_or_else(|| {
            cooldown_secs_to_ticks(spec.effective_scale_down_cooldown_secs(), interval)
        }),
    }
}

/// Test wrapper that keeps the existing tick-level tuning surface. An
/// explicit per-spec cooldown still wins over this fallback.
#[cfg(test)]
async fn tick(
    state: &AppState,
    idle_ticks: &mut HashMap<ReplicaId, u32>,
    saturation_ticks: &mut HashMap<String, u32>,
    cooldown: &mut HashMap<String, u32>,
    drop_after_ticks: u32,
    spawn_after_saturated_ticks: u32,
    default_cooldown_ticks: u32,
) {
    tick_with_interval(
        state,
        idle_ticks,
        saturation_ticks,
        cooldown,
        drop_after_ticks,
        spawn_after_saturated_ticks,
        Some(default_cooldown_ticks),
        DEFAULT_INTERVAL,
    )
    .await;
}

/// For API specs, overlay request-based capacity onto the snapshot so the
/// seat-based scale logic applies unchanged (#336): a replica's in-flight
/// request count stands in for `sessions_active`, and
/// `concurrent-requests-per-replica` for `sessions_max`. API replicas
/// carry no sticky sessions, so their registry `sessions_active` is
/// always 0 — without this they'd look permanently idle and never scale
/// on load. No-op for non-API specs. Mutates the scaler's local snapshot
/// only, never the registry.
fn overlay_request_capacity(snap: &mut [ruscker_core::Replica], spec: &Spec) {
    if !matches!(spec.kind(), SpecKind::Api) {
        return;
    }
    let cap = spec.effective_concurrent_requests_per_replica();
    for r in snap.iter_mut() {
        r.sessions_active = crate::routes::proxy::inflight_count(&r.id);
        r.sessions_max = cap;
    }
}

/// Replicas that have outlived their configured lifetime and should be
/// recycled (#334), honouring the per-spec drain window (#335).
///
/// - **hard** cap (`max-lifetime`): an *idle* replica is reaped at once;
///   a *busy* one is granted `drain_secs` of grace past the cap (the
///   `drain-timeout` window) so its in-flight sessions can finish, and
///   is force-killed once `age ≥ cap + drain_secs`. New sessions still
///   route to it during the window (it stays `Ready`), but it can't
///   outlive `cap + drain_secs`.
/// - **soft** cap (`container-lifetime`): reaps only idle replicas — it
///   waits indefinitely for the sessions to leave, never force-killing.
///
/// Pure over the snapshot (`now` injected) — no I/O, easy to test.
/// Returns an empty vec when neither cap is set.
fn lifetime_reap_candidates(
    replicas: &[ruscker_core::Replica],
    now: chrono::DateTime<chrono::Utc>,
    hard_secs: Option<i64>,
    soft_secs: Option<i64>,
    drain_secs: i64,
) -> Vec<ReplicaId> {
    if hard_secs.is_none() && soft_secs.is_none() {
        return Vec::new();
    }
    replicas
        .iter()
        .filter(|r| {
            let age = (now - r.started_at).num_seconds();
            let idle = r.sessions_active == 0;
            let hard = hard_secs.is_some_and(|cap| {
                // Idle ⇒ reap at the cap; busy ⇒ allow the drain window.
                let deadline = if idle { cap } else { cap.saturating_add(drain_secs) };
                age >= deadline
            });
            let soft = soft_secs.is_some_and(|cap| age >= cap && idle);
            hard || soft
        })
        .map(|r| r.id.clone())
        .collect()
}

/// Stop a single replica and remove it from the registry. The backend
/// stop is best-effort: its error is returned for observability, but only
/// after local cleanup, so an already-gone container or network blip can't
/// leave a phantom replica or session behind.
async fn stop_one(
    state: &AppState,
    replica_id: &ruscker_core::ReplicaId,
    backend: &dyn ruscker_core::ContainerBackend,
) -> anyhow::Result<()> {
    let stop_result = backend
        .stop(replica_id)
        .await
        .map_err(|e| anyhow::anyhow!("backend stop: {e}"));
    cleanup_replica_state(state, replica_id).await;
    stop_result
}

/// Stop and remove every replica of `spec_id`, best-effort, and drop
/// their sessions. Called when an app is deleted so its containers don't
/// linger as orphans eating disk (#453) — `LocalDockerBackend::stop`
/// both stops *and* removes the container, so this reclaims the space.
/// Returns the number of replicas reaped; a no-op returning 0 when no
/// backend is wired (landing-only mode) or the spec has no live replica.
pub async fn stop_spec(state: &AppState, spec_id: &str) -> usize {
    let Some(backend) = state.backend.clone() else {
        return 0;
    };
    // Snapshot the ids under the read lock, then stop without holding it
    // (each `stop` is an await on the Docker daemon).
    let ids: Vec<ruscker_core::ReplicaId> = state
        .replicas
        .read()
        .await
        .replicas_of(spec_id)
        .iter()
        .map(|r| r.id.clone())
        .collect();
    for id in &ids {
        if let Err(e) = stop_one(state, id, backend.as_ref()).await {
            // A container already gone / a flaky daemon must not block the
            // delete. `stop_one` already purged local state before returning.
            tracing::warn!(error = ?e, spec_id, replica = ?id, "stop on app delete failed");
        }
    }
    if !ids.is_empty() {
        tracing::info!(spec_id, replicas = ids.len(), "reaped containers for deleted app");
    }
    ids.len()
}

/// Spawn one replica for `spec` using the configured backend.
/// Public entry point for callers outside the scaler loop
/// (e.g. the dashboard's "restart" action). Resolves the
/// backend off `state`; errors if none is wired.
///
/// This is an explicit **add capacity** operation: concurrent
/// calls serialize on the per-spec mutex, but each adds a
/// replica while the spec remains below `max-replicas`.
pub(crate) async fn spawn_replica(state: &AppState, spec: &Spec) -> anyhow::Result<()> {
    let backend = state
        .backend
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no container backend wired"))?;
    spawn_one(state, spec, backend.as_ref(), SpawnIntent::AddCapacity).await
}

/// Ensure the cold-start path has a replica coming up or ready to
/// accept a session. Unlike [`spawn_replica`], concurrent callers
/// coalesce their intent: after taking the per-spec mutex, followers
/// return as soon as the first caller has produced usable capacity.
///
/// A failed first attempt does not leave single-flight state behind.
/// The next waiter acquires the mutex, still sees no capacity, and
/// retries normally.
pub(crate) async fn ensure_replica_available(
    state: &AppState,
    spec: &Spec,
) -> anyhow::Result<()> {
    let backend = state
        .backend
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no container backend wired"))?;
    spawn_one(
        state,
        spec,
        backend.as_ref(),
        SpawnIntent::EnsureAvailable,
    )
    .await
}

#[derive(Clone, Copy)]
enum SpawnIntent {
    /// The scaler or a manual restart deliberately wants one more replica.
    AddCapacity,
    /// The splash only needs one spawn in flight or one accepting replica.
    EnsureAvailable,
}

/// Run one serialized spawn operation for `spec`. `AddCapacity`
/// deliberately adds a replica; `EnsureAvailable` first checks
/// under the mutex whether another caller already satisfied the
/// cold-start request.
///
/// Capping (don't exceed max, don't undershoot min) is the
/// caller's job; this function just performs one spawn.
async fn spawn_one(
    state: &AppState,
    spec: &Spec,
    backend: &dyn ruscker_core::ContainerBackend,
    intent: SpawnIntent,
) -> anyhow::Result<()> {
    let spec_mutex: std::sync::Arc<tokio::sync::Mutex<()>> = state
        .spawn_locks
        .entry(spec.id.clone())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _guard = spec_mutex.lock().await;

    if matches!(intent, SpawnIntent::EnsureAvailable) {
        // This check must happen after acquiring the spec mutex. A burst of
        // splash requests can all observe an empty registry before the first
        // container finishes; followers queued on the mutex must see the
        // capacity that caller created instead of spawning up to `max` (#942).
        let available = state
            .replicas
            .read()
            .await
            .replicas_of(&spec.id)
            .iter()
            .any(|replica| {
                replica.state == ReplicaState::Starting || replica.is_accepting()
            });
        if available {
            tracing::debug!(spec = %spec.id, "cold-start spawn coalesced");
            return Ok(());
        }
    }

    // Defensive cap (#581): re-read the live replica count under the spawn
    // mutex and refuse to exceed `max-replicas`. The scaler already checks
    // `count < max` before calling, but that snapshot is taken before the
    // lock; this backstop also covers a split-brain second leader (HA
    // without a direct Postgres connection, #596). A no-op return is
    // correct — the caller asked to add capacity "if there's room", and
    // there isn't. (Manual restart removes the old replica from the
    // registry before calling here, so it still sees room: count = max-1.)
    let max = spec.effective_max_replicas() as usize;
    let live = state.replicas.read().await.replicas_of(&spec.id).len();
    if live >= max {
        tracing::debug!(spec = %spec.id, live, max, "spawn skipped: already at max-replicas");
        return Ok(());
    }

    let image = spec
        .container_image
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("spec {} has no container-image", spec.id))?;

    let inner_port = spec.effective_inner_port();

    let creds = crate::routes::proxy::resolve_creds(state, spec).await?;
    let limits = crate::routes::proxy::limits_from_spec(spec);
    // Resolve `${VAR}` in container-env at the point of use; an unset var
    // fails the spawn naming it (#314) rather than injecting a literal.
    let mut env = spec
        .resolved_env_pairs()
        .map_err(|e| anyhow::anyhow!("spec {} container-env: {e}", spec.id))?;
    let mut cmd = spec.container_cmd.clone();
    // Resolve the public-path token + inject `SHINYPROXY_PUBLIC_PATH` so a
    // path-sensitive app (Jupyter `--ServerApp.base_url`, Voilà, Streamlit,
    // FastAPI `SCRIPT_NAME`) can self-route behind `--base-path` (#371).
    let public_path = crate::routes::proxy::public_path(&state.base_path, spec);
    crate::routes::proxy::apply_public_path(&mut env, &mut cmd, &public_path);
    let mut req = ruscker_core::SpawnRequest::new(&spec.id, image)
        .with_limits(limits)
        .with_volumes(spec.volumes.clone().unwrap_or_default())
        .with_env(env)
        .with_placement(spec.effective_placement())
        .with_anti_affinity(spec.effective_anti_affinity());
    if let Some(millis) = spec.container_wait_time {
        req = req.with_readiness_timeout_ms(millis);
    }
    if let Some(port) = inner_port {
        req = req.with_port(port);
    }
    if let Some(platform) = spec.platform.as_deref() {
        req = req.with_platform(platform);
    }
    if let Some(cmd) = cmd {
        req = req.with_cmd(cmd);
    }
    if let Some(net) = spec.effective_container_network() {
        req = req.with_network(net);
    }
    let labels = spec.effective_labels();
    if !labels.is_empty() {
        req = req.with_labels(labels);
    }
    if let Some(c) = creds {
        req = req.with_creds(c);
    }
    let mut replica = backend
        .spawn_request(&req)
        .await
        .map_err(|e| anyhow::anyhow!("backend spawn: {e}"))?;
    // The backend doesn't know the spec's seat cap — that lives
    // in config. Enrich so `available_seats()` / `all_saturated`
    // immediately reflect the right capacity.
    replica.sessions_max = spec.effective_seats();

    state.replicas.write().await.add(replica);

    // Best-effort: stamp the card's recency date from the image's
    // publish date when it has none yet (#375). One-time per spec
    // (guarded by an absent `updated`), never clobbers an operator date,
    // and a no-op for YAML-only specs (`set_updated_if_absent`).
    let needs_date = spec
        .template_properties
        .get_str("updated")
        .is_none_or(|s| s.trim().is_empty());
    if needs_date {
        if let Some(db) = state.db.as_ref() {
            if let Some(created) = backend.image_created(image).await {
                if let Some(date) = format_image_date(&created) {
                    if let Err(e) =
                        crate::db::specs::set_updated_if_absent(db, &spec.id, &date, Some("system"))
                            .await
                    {
                        tracing::debug!(spec = %spec.id, error = ?e, "image-date enrich failed");
                    }
                }
            }
        }
    }
    Ok(())
}

/// An image's RFC3339 created timestamp → the showcase `updated` display
/// format (`DD/MM/YYYY`). `None` if it doesn't parse (#375).
fn format_image_date(rfc3339: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .ok()
        .map(|dt| dt.format("%d/%m/%Y").to_string())
}

/// Replica ids whose container the backend reports as **stopped** — the
/// liveness-reconcile prune set. Pruning on a reported-stopped container
/// (not on mere absence) keeps backends that don't enumerate containers
/// from wiping the registry, and never races a freshly-created container.
#[cfg(test)]
fn stopped_replica_ids(
    snap: &[ruscker_core::Replica],
    managed: &[ruscker_core::ManagedContainer],
) -> Vec<ReplicaId> {
    let stopped: std::collections::HashSet<&str> = managed
        .iter()
        .filter(|c| !c.running)
        .map(|c| c.id.as_str())
        .collect();
    snap.iter()
        .filter(|r| !r.container_id.is_empty() && stopped.contains(r.container_id.as_str()))
        .map(|r| r.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ruscker_config::Config;
    use ruscker_core::{
        ContainerBackend, CoreError, CoreResult, Replica, ReplicaId, ReplicaMetrics,
        ReplicaRegistry, ReplicaState,
    };
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[test]
    fn format_image_date_rfc3339_to_dmy() {
        // #375: image `.created` (RFC3339) → showcase `updated` format.
        assert_eq!(
            format_image_date("2025-08-22T13:51:37.357298Z").as_deref(),
            Some("22/08/2025")
        );
        assert_eq!(format_image_date("not-a-date"), None);
    }

    // ── #204: spawn-failure log dedup/backoff state machine ─────────

    #[test]
    fn failure_log_dedups_then_escalates_then_rearms() {
        let log = FailureLog::default();
        let t0 = Instant::now();
        let warn = |v: &FailVerdict| matches!(v, FailVerdict::Warn { .. });
        let count = |v: &FailVerdict| match v {
            FailVerdict::Warn { count } | FailVerdict::Quiet { count } => *count,
        };

        // First failure → loud.
        let v = log.observe("app", "pull: not found", t0);
        assert!(warn(&v));

        // Same error, still inside the window → quiet, count climbs.
        let v = log.observe("app", "pull: not found", t0 + Duration::from_secs(10));
        assert!(matches!(v, FailVerdict::Quiet { count: 2 }));
        let v = log.observe("app", "pull: not found", t0 + Duration::from_secs(20));
        assert!(matches!(v, FailVerdict::Quiet { count: 3 }));

        // Same error after the window elapses → escalate back to WARN.
        let v = log.observe("app", "pull: not found", t0 + FAILURE_WARN_WINDOW + Duration::from_secs(1));
        assert!(warn(&v) && count(&v) == 4, "re-warn keeps the running count");

        // A *different* error re-arms immediately, count resets.
        let v = log.observe("app", "network unreachable", t0 + FAILURE_WARN_WINDOW + Duration::from_secs(2));
        assert!(matches!(v, FailVerdict::Warn { count: 1 }));

        // clear() forgets history → next failure is a fresh first.
        log.clear("app");
        let v = log.observe("app", "network unreachable", t0 + FAILURE_WARN_WINDOW + Duration::from_secs(3));
        assert!(matches!(v, FailVerdict::Warn { count: 1 }));
    }

    #[test]
    fn failure_log_tracks_specs_independently() {
        let log = FailureLog::default();
        let t0 = Instant::now();
        assert!(matches!(log.observe("a", "boom", t0), FailVerdict::Warn { count: 1 }));
        // A different spec's first failure is loud even with the same error.
        assert!(matches!(log.observe("b", "boom", t0), FailVerdict::Warn { count: 1 }));
        // And "a" is still deduped.
        assert!(matches!(
            log.observe("a", "boom", t0 + Duration::from_secs(1)),
            FailVerdict::Quiet { count: 2 }
        ));
    }

    struct CountingBackend {
        spawns: AtomicU32,
    }
    #[async_trait]
    impl ContainerBackend for CountingBackend {
        async fn spawn(&self, spec_id: &str, _image: &str) -> CoreResult<Replica> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            Ok(Replica {
                id: ReplicaId(uuid::Uuid::new_v4()),
                spec_id: spec_id.to_string(),
                container_id: "fake".into(),
                upstream: "127.0.0.1:1".parse::<SocketAddr>().unwrap(),
                state: ReplicaState::Ready,
                started_at: chrono::Utc::now(),
                sessions_active: 0,
                sessions_max: 1,
                host: None,
            })
        }
        async fn spawn_with_port(
            &self,
            spec_id: &str,
            image: &str,
            _port: u16,
        ) -> CoreResult<Replica> {
            self.spawn(spec_id, image).await
        }
        async fn stop(&self, _id: &ReplicaId) -> CoreResult<()> {
            Ok(())
        }
        async fn list(&self) -> CoreResult<Vec<Replica>> {
            Ok(vec![])
        }
        async fn metrics(&self, _id: &ReplicaId) -> CoreResult<ReplicaMetrics> {
            Ok(ReplicaMetrics {
                cpu_percent: 0.0,
                memory_bytes: 0,
                network_rx_bytes: 0,
                network_tx_bytes: 0,
            })
        }
    }

    /// Backend whose first spawn stays blocked until the test releases it.
    /// This makes a cold-start burst deterministic: every sibling can queue
    /// behind the same per-spec mutex while the registry is still empty.
    struct GatedColdStartBackend {
        attempts: AtomicU32,
        first_started: tokio::sync::Semaphore,
        release_first: tokio::sync::Semaphore,
        fail_first: bool,
    }

    impl GatedColdStartBackend {
        fn new(fail_first: bool) -> Self {
            Self {
                attempts: AtomicU32::new(0),
                first_started: tokio::sync::Semaphore::new(0),
                release_first: tokio::sync::Semaphore::new(0),
                fail_first,
            }
        }
    }

    #[async_trait]
    impl ContainerBackend for GatedColdStartBackend {
        async fn spawn(&self, spec_id: &str, _image: &str) -> CoreResult<Replica> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                self.first_started.add_permits(1);
                self.release_first
                    .acquire()
                    .await
                    .expect("release semaphore remains open")
                    .forget();
                if self.fail_first {
                    return Err(CoreError::Backend("first spawn failed".into()));
                }
            }
            Ok(fake_replica(spec_id))
        }

        async fn spawn_with_port(
            &self,
            spec_id: &str,
            image: &str,
            _port: u16,
        ) -> CoreResult<Replica> {
            self.spawn(spec_id, image).await
        }

        async fn stop(&self, _id: &ReplicaId) -> CoreResult<()> {
            Ok(())
        }

        async fn list(&self) -> CoreResult<Vec<Replica>> {
            Ok(vec![])
        }

        async fn metrics(&self, _id: &ReplicaId) -> CoreResult<ReplicaMetrics> {
            Ok(ReplicaMetrics {
                cpu_percent: 0.0,
                memory_bytes: 0,
                network_rx_bytes: 0,
                network_tx_bytes: 0,
            })
        }
    }

    struct FailingStopBackend {
        spawns: AtomicU32,
        stops: AtomicU32,
    }

    #[async_trait]
    impl ContainerBackend for FailingStopBackend {
        async fn spawn(&self, spec_id: &str, _image: &str) -> CoreResult<Replica> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            Ok(fake_replica(spec_id))
        }

        async fn spawn_with_port(
            &self,
            spec_id: &str,
            image: &str,
            _port: u16,
        ) -> CoreResult<Replica> {
            self.spawn(spec_id, image).await
        }

        async fn stop(&self, _id: &ReplicaId) -> CoreResult<()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Err(CoreError::Backend("daemon unavailable".into()))
        }

        async fn list(&self) -> CoreResult<Vec<Replica>> {
            Ok(vec![])
        }

        async fn metrics(&self, _id: &ReplicaId) -> CoreResult<ReplicaMetrics> {
            Ok(ReplicaMetrics {
                cpu_percent: 0.0,
                memory_bytes: 0,
                network_rx_bytes: 0,
                network_tx_bytes: 0,
            })
        }
    }

    fn state_with_yaml(yaml: &str, backend: Arc<dyn ContainerBackend>) -> AppState {
        let cfg = Config::from_yaml(yaml).expect("parse config");
        AppState {
            config: Arc::new(cfg),
            base_path: Arc::from(""),
            locales: Arc::new(crate::i18n::Locales::load().expect("load locales")),
            admin_auth: Default::default(),
            admin_sessions: Arc::new(crate::auth::InMemoryAdminSessionStore::default()),
            log_buffer: None,
            login_limiter: Arc::new(crate::auth::LoginRateLimiter::default_policy()),
            public_forms: Default::default(),
            api_limiter: Arc::new(crate::ratelimit::ApiRateLimiter::new()),
            db: None,
            images_dir: None,
            master_key: Default::default(),
            backend: Some(backend),
            replicas: Arc::new(tokio::sync::RwLock::new(ReplicaRegistry::new())),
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

    /// A bare `Ready` replica for `spec_id`, for seeding the registry.
    fn fake_replica(spec_id: &str) -> Replica {
        Replica {
            id: ReplicaId(uuid::Uuid::new_v4()),
            spec_id: spec_id.to_string(),
            container_id: "fake".into(),
            upstream: "127.0.0.1:1".parse::<SocketAddr>().unwrap(),
            state: ReplicaState::Ready,
            started_at: chrono::Utc::now(),
            sessions_active: 0,
            sessions_max: 1,
            host: None,
        }
    }

    #[tokio::test]
    async fn stop_one_cleans_registry_and_sessions_after_success() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml("proxy:\n  specs: []\n", backend.clone());
        let replica = fake_replica("clean-stop");
        let replica_id = replica.id.clone();
        state.replicas.write().await.add(replica);
        state
            .sessions
            .touch_or_register(
                &state.replicas,
                uuid::Uuid::new_v4(),
                "clean-stop",
                &replica_id,
                false,
            )
            .await;

        stop_one(&state, &replica_id, backend.as_ref()).await.unwrap();

        assert!(state.replicas.read().await.replicas_of("clean-stop").is_empty());
        assert_eq!(state.sessions.len(), 0);
    }

    #[tokio::test]
    async fn stop_one_cleans_registry_and_sessions_after_backend_failure() {
        let backend = Arc::new(FailingStopBackend {
            spawns: AtomicU32::new(0),
            stops: AtomicU32::new(0),
        });
        let state = state_with_yaml("proxy:\n  specs: []\n", backend.clone());
        let replica = fake_replica("ghost");
        let replica_id = replica.id.clone();
        state.replicas.write().await.add(replica);
        state
            .sessions
            .touch_or_register(
                &state.replicas,
                uuid::Uuid::new_v4(),
                "ghost",
                &replica_id,
                false,
            )
            .await;
        assert_eq!(state.sessions.len(), 1);

        let err = stop_one(&state, &replica_id, backend.as_ref())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("daemon unavailable"));
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert!(state.replicas.read().await.replicas_of("ghost").is_empty());
        assert_eq!(state.sessions.len(), 0);
    }

    /// #453: deleting an app reaps exactly its containers (via
    /// `backend.stop`, which removes them) and leaves other apps alone.
    #[tokio::test]
    async fn stop_spec_reaps_only_the_targeted_app() {
        use std::sync::Mutex;
        struct Recorder {
            stopped: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl ContainerBackend for Recorder {
            async fn spawn(&self, spec_id: &str, _image: &str) -> CoreResult<Replica> {
                Ok(fake_replica(spec_id))
            }
            async fn spawn_with_port(
                &self,
                spec_id: &str,
                image: &str,
                _port: u16,
            ) -> CoreResult<Replica> {
                self.spawn(spec_id, image).await
            }
            async fn stop(&self, id: &ReplicaId) -> CoreResult<()> {
                self.stopped.lock().unwrap().push(id.0.to_string());
                Ok(())
            }
            async fn list(&self) -> CoreResult<Vec<Replica>> {
                Ok(vec![])
            }
            async fn metrics(&self, _id: &ReplicaId) -> CoreResult<ReplicaMetrics> {
                Ok(ReplicaMetrics {
                    cpu_percent: 0.0,
                    memory_bytes: 0,
                    network_rx_bytes: 0,
                    network_tx_bytes: 0,
                })
            }
        }

        let backend = Arc::new(Recorder {
            stopped: Mutex::new(vec![]),
        });
        let state = state_with_yaml("proxy:\n  title: T\n  specs: []\n", backend.clone());
        // Seed two replicas for "doomed" and one for "keep".
        let doomed_ids: Vec<ReplicaId> = {
            let mut reg = state.replicas.write().await;
            let a = fake_replica("doomed");
            let b = fake_replica("doomed");
            let ids = vec![a.id.clone(), b.id.clone()];
            reg.add(a);
            reg.add(b);
            reg.add(fake_replica("keep"));
            ids
        };

        let n = stop_spec(&state, "doomed").await;
        assert_eq!(n, 2, "both doomed replicas reaped");
        let stopped = backend.stopped.lock().unwrap().clone();
        assert_eq!(stopped.len(), 2, "backend.stop called once per replica");
        for id in &doomed_ids {
            assert!(stopped.contains(&id.0.to_string()), "stop missed a replica");
        }
        assert_eq!(
            state.replicas.read().await.replicas_of("doomed").len(),
            0,
            "registry purged for the deleted app"
        );
        assert_eq!(
            state.replicas.read().await.replicas_of("keep").len(),
            1,
            "other apps untouched"
        );

        // No backend wired (landing-only) ⇒ no-op.
        let mut landing = state_with_yaml("proxy:\n  title: T\n  specs: []\n", backend);
        landing.backend = None;
        assert_eq!(stop_spec(&landing, "anything").await, 0);
    }

    #[tokio::test]
    async fn tick_spawns_up_to_min_replicas() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: warmpool
    display-name: Warm Pool
    container-image: nginx:alpine
    min-replicas: 3
    max-replicas: 5
"#,
            backend.clone(),
        );

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 3, "spawned to min");
        assert_eq!(
            state.replicas.read().await.replicas_of("warmpool").len(),
            3
        );

        // Second tick: already at min, no more spawns.
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 3, "no extra spawns");
    }

    #[tokio::test]
    async fn tick_scales_db_only_spec_to_min() {
        // #257: a spec that lives only in the DB (admin-added / showcase
        // seed), absent from the YAML config, must still get its
        // min-replicas from the background scaler.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let mut state = state_with_yaml("proxy:\n  specs: []\n", backend.clone());
        let pool = crate::db::open_memory().await.unwrap();
        let cdb = crate::db::ConfigDb::Sqlite(pool);
        let spec: ruscker_config::Spec =
            serde_yaml_ng::from_str("id: dbonly\ncontainer-image: nginx:alpine\nmin-replicas: 2")
                .unwrap();
        crate::db::specs::upsert_one(&cdb, &spec, None).await.unwrap();
        state.db = Some(cdb);

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            2,
            "DB-only spec scaled to its min-replicas"
        );
        assert_eq!(state.replicas.read().await.replicas_of("dbonly").len(), 2);
    }

    #[tokio::test]
    async fn spawn_one_refuses_to_exceed_max_replicas() {
        // #581 defensive cap: a spawn attempt while the spec is already at
        // max-replicas is a no-op (re-checked under the spawn mutex), so a
        // raced pre-lock decision can't overshoot the cap.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            "proxy:\n  specs:\n  - id: capped\n    container-image: nginx:alpine\n    min-replicas: 1\n    max-replicas: 2\n",
            backend.clone(),
        );
        // Pre-load the registry to max (2 replicas).
        {
            let mut reg = state.replicas.write().await;
            reg.add(fake_replica("capped"));
            reg.add(fake_replica("capped"));
        }
        let spec: ruscker_config::Spec = serde_yaml_ng::from_str(
            "id: capped\ncontainer-image: nginx:alpine\nmin-replicas: 1\nmax-replicas: 2",
        )
        .unwrap();
        crate::scaler::spawn_replica(&state, &spec).await.unwrap();
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            0,
            "no spawn while already at max-replicas"
        );
        assert_eq!(state.replicas.read().await.replicas_of("capped").len(), 2);
    }

    #[tokio::test]
    async fn explicit_spawn_still_adds_capacity_above_one_replica() {
        // The scaler and dashboard restart use AddCapacity, not the splash's
        // EnsureAvailable intent. A Ready replica must not coalesce this call.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml("proxy:\n  specs: []\n", backend.clone());
        let spec: Spec = serde_yaml_ng::from_str(
            "id: scaleout\ncontainer-image: nginx:alpine\nmax-replicas: 3",
        )
        .unwrap();
        state.replicas.write().await.add(fake_replica("scaleout"));

        spawn_replica(&state, &spec).await.unwrap();

        assert_eq!(backend.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(state.replicas.read().await.replicas_of("scaleout").len(), 2);
    }

    #[tokio::test]
    async fn cold_start_burst_coalesces_to_one_backend_spawn() {
        // #942: every request observes the empty registry before the gated
        // first spawn finishes. The post-lock EnsureAvailable check must make
        // all 19 followers reuse its result, even though max-replicas is 5.
        let backend = Arc::new(GatedColdStartBackend::new(false));
        let state = state_with_yaml("proxy:\n  specs: []\n", backend.clone());
        let spec: Spec = serde_yaml_ng::from_str(
            "id: burst\ncontainer-image: nginx:alpine\nmin-replicas: 0\nmax-replicas: 5",
        )
        .unwrap();

        let mut tasks = Vec::new();
        for _ in 0..20 {
            let state = state.clone();
            let spec = spec.clone();
            tasks.push(tokio::spawn(async move {
                ensure_replica_available(&state, &spec).await
            }));
        }

        backend
            .first_started
            .acquire()
            .await
            .expect("first spawn starts")
            .forget();
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
        backend.release_first.add_permits(1);

        for task in tasks {
            task.await.expect("cold-start task joins").unwrap();
        }
        assert_eq!(
            backend.attempts.load(Ordering::SeqCst),
            1,
            "20 cold starts must issue exactly one backend spawn"
        );
        assert_eq!(state.replicas.read().await.replicas_of("burst").len(), 1);
    }

    #[tokio::test]
    async fn cold_start_can_retry_after_first_spawn_failure() {
        // Single-flight is represented only by the mutex, so a failed leader
        // leaves no stale future/flag suppressing a later request.
        let backend = Arc::new(GatedColdStartBackend::new(true));
        let state = state_with_yaml("proxy:\n  specs: []\n", backend.clone());
        let spec: Spec = serde_yaml_ng::from_str(
            "id: retry\ncontainer-image: nginx:alpine\nmin-replicas: 0\nmax-replicas: 5",
        )
        .unwrap();

        let first_state = state.clone();
        let first_spec = spec.clone();
        let first = tokio::spawn(async move {
            ensure_replica_available(&first_state, &first_spec).await
        });
        backend
            .first_started
            .acquire()
            .await
            .expect("first spawn starts")
            .forget();
        backend.release_first.add_permits(1);
        assert!(first.await.expect("first task joins").is_err());

        ensure_replica_available(&state, &spec)
            .await
            .expect("later cold start retries");
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(state.replicas.read().await.replicas_of("retry").len(), 1);
    }

    #[tokio::test]
    async fn tick_skips_external_specs() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: dashboard
    display-name: Old Dashboard
    type: external
    template-properties:
      link: https://example.com
"#,
            backend.clone(),
        );
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn tick_skips_when_min_is_zero() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: lazyapp
    display-name: Lazy
    container-image: nginx:alpine
    min-replicas: 0
    max-replicas: 4
"#,
            backend.clone(),
        );
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn tick_does_not_double_spawn_when_backend_already_has_replicas() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: warm
    display-name: Warm
    container-image: nginx:alpine
    min-replicas: 2
"#,
            backend.clone(),
        );
        // Pre-populate registry as if reconcile had picked up 2.
        let pre1 = Replica {
            id: ReplicaId(uuid::Uuid::new_v4()),
            spec_id: "warm".into(),
            container_id: "x".into(),
            upstream: "127.0.0.1:1".parse().unwrap(),
            state: ReplicaState::Ready,
            started_at: chrono::Utc::now(),
            sessions_active: 0,
            sessions_max: 1,
            host: None,
        };
        let pre2 = Replica {
            id: ReplicaId(uuid::Uuid::new_v4()),
            ..pre1.clone()
        };
        {
            let mut reg = state.replicas.write().await;
            reg.add(pre1);
            reg.add(pre2);
        }

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            0,
            "reconciled replicas count toward min — no extra spawns"
        );
    }

    // Helper: build a Replica with explicit session counts so we
    // can exercise the saturation / idle branches without driving
    // the proxy.
    fn replica_with_sessions(spec: &str, active: u32, max: u32) -> Replica {
        Replica {
            id: ReplicaId(uuid::Uuid::new_v4()),
            spec_id: spec.into(),
            container_id: "x".into(),
            upstream: "127.0.0.1:1".parse().unwrap(),
            state: ReplicaState::Ready,
            // Established replica: born well before the young-replica grace
            // (`YOUNG_REPLICA_GRACE_SECS`), so idle-reaping tests exercise
            // steady-state behaviour. The cold-start exemption is covered by
            // `update_idle_ticks_exempts_young_replicas`, which overrides
            // `started_at` to "just now".
            started_at: chrono::Utc::now() - chrono::Duration::seconds(YOUNG_REPLICA_GRACE_SECS + 60),
            sessions_active: active,
            sessions_max: max,
            host: None,
        }
    }

    #[test]
    fn lifetime_reap_picks_aged_replicas_by_cap() {
        use chrono::{Duration, Utc};
        let now = Utc::now();
        let mk = |active: u32, age_secs: i64| Replica {
            id: ReplicaId(uuid::Uuid::new_v4()),
            spec_id: "s".into(),
            container_id: "c".into(),
            upstream: "127.0.0.1:1".parse().unwrap(),
            state: ReplicaState::Ready,
            started_at: now - Duration::seconds(age_secs),
            sessions_active: active,
            sessions_max: 5,
            host: None,
        };
        let young_idle = mk(0, 60);
        let young_busy = mk(2, 60);
        let old_idle = mk(0, 4000);
        let old_busy = mk(3, 4000);
        let snap = vec![
            young_idle.clone(),
            young_busy.clone(),
            old_idle.clone(),
            old_busy.clone(),
        ];

        // drain_secs = 0 here: no grace, so the hard cap behaves like a
        // plain age check (the drain window is exercised separately).

        // No caps → nothing reaped.
        assert!(lifetime_reap_candidates(&snap, now, None, None, 0).is_empty());

        // Hard cap (3600s) reaps BOTH old replicas — active included.
        let hard = lifetime_reap_candidates(&snap, now, Some(3600), None, 0);
        assert_eq!(hard.len(), 2);
        assert!(hard.contains(&old_idle.id) && hard.contains(&old_busy.id));

        // Soft cap (3600s) reaps only the idle old one.
        let soft = lifetime_reap_candidates(&snap, now, None, Some(3600), 0);
        assert_eq!(soft, vec![old_idle.id.clone()]);

        // Both set: the hard cap still reaps the busy old replica.
        let both = lifetime_reap_candidates(&snap, now, Some(3600), Some(3600), 0);
        assert_eq!(both.len(), 2);

        // A cap longer than any age reaps nothing.
        assert!(lifetime_reap_candidates(&snap, now, Some(99_999), Some(99_999), 0).is_empty());
    }

    #[test]
    fn drain_window_delays_force_kill_of_busy_replica() {
        // #335: past the hard cap, an idle replica is reaped at once, but
        // a busy one gets `drain_secs` of grace before the force-kill.
        use chrono::{Duration, Utc};
        let now = Utc::now();
        let mk = |active: u32, age_secs: i64| Replica {
            id: ReplicaId(uuid::Uuid::new_v4()),
            spec_id: "s".into(),
            container_id: "c".into(),
            upstream: "127.0.0.1:1".parse().unwrap(),
            state: ReplicaState::Ready,
            started_at: now - Duration::seconds(age_secs),
            sessions_active: active,
            sessions_max: 5,
            host: None,
        };
        let cap = 3600;
        let drain = 300;
        // Just past the cap (age 3700): idle → reaped; busy → still in
        // its drain window (3700 < 3600+300), so NOT yet reaped.
        let idle_past = mk(0, 3700);
        let busy_in_window = mk(2, 3700);
        let r1 = lifetime_reap_candidates(
            &[idle_past.clone(), busy_in_window.clone()],
            now,
            Some(cap),
            None,
            drain,
        );
        assert_eq!(r1, vec![idle_past.id.clone()], "idle reaped, busy still draining");

        // Once the busy replica passes cap + drain (age 4000 ≥ 3900) it's
        // force-killed regardless of its sessions.
        let busy_expired = mk(2, 4000);
        let r2 = lifetime_reap_candidates(
            std::slice::from_ref(&busy_expired),
            now,
            Some(cap),
            None,
            drain,
        );
        assert_eq!(r2, vec![busy_expired.id.clone()], "drain window elapsed → force-kill");
    }

    #[test]
    fn pool_utilization_and_scale_up_trigger() {
        let r = |a, m| replica_with_sessions("s", a, m);
        // 3 active across 10 seats = 0.3.
        let snap = [r(1, 5), r(2, 5)];
        assert!((pool_utilization(&snap) - 0.3).abs() < 1e-9);
        // No seats ⇒ 0.0 (empty pool, or Starting-only).
        assert_eq!(pool_utilization(&[]), 0.0);

        // With a threshold: 0.3 is not > 0.8, but 0.9 is.
        assert!(!scale_up_triggered(&snap, Some(0.8)));
        assert!(scale_up_triggered(&[r(9, 10)], Some(0.8)));
        // Without a threshold: falls back to all-saturated.
        assert!(scale_up_triggered(&[r(5, 5), r(5, 5)], None));
        assert!(!scale_up_triggered(&snap, None));
        // seats=1 with a threshold behaves like saturation.
        assert!(scale_up_triggered(&[r(1, 1)], Some(0.8)));
        assert!(!scale_up_triggered(&[r(0, 1)], Some(0.8)));
    }

    #[test]
    fn grace_secs_to_ticks_rounds_up_and_floors_at_one() {
        let iv = Duration::from_secs(10);
        assert_eq!(grace_secs_to_ticks(300, iv), 30);
        assert_eq!(grace_secs_to_ticks(25, iv), 3); // ceil(2.5)
        assert_eq!(grace_secs_to_ticks(5, iv), 1); // round up
        assert_eq!(grace_secs_to_ticks(0, iv), 1); // floor at 1
    }

    #[test]
    fn cooldown_secs_to_ticks_allows_zero_and_rounds_up() {
        let iv = Duration::from_secs(10);
        assert_eq!(cooldown_secs_to_ticks(60, iv), 6);
        assert_eq!(cooldown_secs_to_ticks(25, iv), 3);
        assert_eq!(cooldown_secs_to_ticks(1, iv), 1);
        assert_eq!(cooldown_secs_to_ticks(0, iv), 0);
        assert_eq!(cooldown_secs_to_ticks(u64::MAX, iv), u32::MAX);
    }

    #[test]
    fn overlay_request_capacity_maps_inflight_for_api_only() {
        let api: Spec = serde_yaml_ng::from_str(
            "id: api1\ncontainer-image: a:1\ntype: api\nconcurrent-requests-per-replica: 50\n",
        )
        .expect("parse api spec");
        let shiny: Spec =
            serde_yaml_ng::from_str("id: app1\ncontainer-image: a:1\n").expect("parse shiny spec");

        // API, no in-flight yet → (0, cap).
        let mut snap = vec![replica_with_sessions("api1", 0, 5)];
        let rid = snap[0].id.clone();
        overlay_request_capacity(&mut snap, &api);
        assert_eq!(snap[0].sessions_active, 0);
        assert_eq!(snap[0].sessions_max, 50, "cap overlaid as seats");

        // Two in-flight requests on that replica → overlay reflects them.
        let _g1 = crate::routes::proxy::InflightGuard::new(rid.clone());
        let _g2 = crate::routes::proxy::InflightGuard::new(rid.clone());
        let mut snap2 = vec![replica_with_sessions("api1", 0, 5)];
        snap2[0].id = rid.clone();
        overlay_request_capacity(&mut snap2, &api);
        assert_eq!(snap2[0].sessions_active, 2, "in-flight overlaid as active");
        assert_eq!(snap2[0].sessions_max, 50);

        // Non-API spec → untouched (real seats kept).
        let mut snap3 = vec![replica_with_sessions("app1", 3, 5)];
        overlay_request_capacity(&mut snap3, &shiny);
        assert_eq!(snap3[0].sessions_active, 3);
        assert_eq!(snap3[0].sessions_max, 5);
    }

    #[tokio::test]
    async fn scale_up_threshold_spawns_before_full_saturation() {
        // #333: a multi-seat spec over its `scale-up-threshold` scales up
        // even though it isn't fully saturated (the old all-saturated
        // rule would not have).
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: multi
    display-name: Multi
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
    seats-per-container: 10
    scale-up-threshold: 0.5
"#,
            backend.clone(),
        );
        // One replica at 6/10 = 0.6 util — NOT saturated, but over 0.5.
        state
            .replicas
            .write()
            .await
            .add(replica_with_sessions("multi", 6, 10));
        // Saturation grace = 1 ⇒ act on the first observation.
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            1,
            "util 0.6 > threshold 0.5 → scale up before saturation"
        );
    }

    #[tokio::test]
    async fn tick_scales_up_one_on_saturation() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: hot
    display-name: Hot
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
"#,
            backend.clone(),
        );
        // One replica, fully saturated (1/1).
        state
            .replicas
            .write()
            .await
            .add(replica_with_sessions("hot", 1, 1));

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            1,
            "saturated → one extra spawn"
        );
        assert_eq!(state.replicas.read().await.replicas_of("hot").len(), 2);
    }

    #[tokio::test]
    async fn tick_caps_scale_up_at_max() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: capped
    display-name: Capped
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 2
"#,
            backend.clone(),
        );
        // Two saturated replicas; max is 2 — must NOT spawn.
        let r1 = replica_with_sessions("capped", 1, 1);
        let r2 = replica_with_sessions("capped", 1, 1);
        {
            let mut reg = state.replicas.write().await;
            reg.add(r1);
            reg.add(r2);
        }
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn tick_scales_up_one_per_tick_not_to_max() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: gradual
    display-name: Gradual
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 5
"#,
            backend.clone(),
        );
        state
            .replicas
            .write()
            .await
            .add(replica_with_sessions("gradual", 1, 1));
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            1,
            "one tick = at most one saturation spawn"
        );
    }

    #[tokio::test]
    async fn tick_scales_down_idle_above_min() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: shrink
    display-name: Shrink
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 5
"#,
            backend.clone(),
        );
        // Three replicas: one busy, two idle. min=1 → drop both
        // idle ones, keeping the busy one.
        let busy = replica_with_sessions("shrink", 1, 5);
        let idle1 = replica_with_sessions("shrink", 0, 5);
        let idle2 = replica_with_sessions("shrink", 0, 5);
        {
            let mut reg = state.replicas.write().await;
            reg.add(busy);
            reg.add(idle1);
            reg.add(idle2);
        }
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        let remaining = state.replicas.read().await.replicas_of("shrink").to_vec();
        assert_eq!(remaining.len(), 1, "two idle stopped, busy stays");
        assert_eq!(remaining[0].sessions_active, 1);
    }

    #[tokio::test]
    async fn tick_does_not_scale_down_below_min() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: floor
    display-name: Floor
    container-image: nginx:alpine
    min-replicas: 2
    max-replicas: 4
"#,
            backend.clone(),
        );
        // Two idle replicas, min=2 → drop nothing.
        {
            let mut reg = state.replicas.write().await;
            reg.add(replica_with_sessions("floor", 0, 5));
            reg.add(replica_with_sessions("floor", 0, 5));
        }
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(
            state.replicas.read().await.replicas_of("floor").len(),
            2,
            "min is a hard floor"
        );
    }

    #[tokio::test]
    async fn tick_does_not_scale_down_busy_replica() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: half
    display-name: Half busy
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 5
"#,
            backend.clone(),
        );
        // 2 replicas, both have 1 active session each (below seat
        // cap of 5). Neither is idle → no scale-down.
        {
            let mut reg = state.replicas.write().await;
            reg.add(replica_with_sessions("half", 1, 5));
            reg.add(replica_with_sessions("half", 1, 5));
        }
        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(state.replicas.read().await.replicas_of("half").len(), 2);
    }

    #[test]
    fn all_saturated_helper() {
        assert!(!all_saturated(&[]));
        assert!(all_saturated(&[replica_with_sessions("a", 1, 1)]));
        assert!(!all_saturated(&[
            replica_with_sessions("a", 1, 1),
            replica_with_sessions("a", 0, 1),
        ]));
        assert!(all_saturated(&[
            replica_with_sessions("a", 5, 5),
            replica_with_sessions("a", 3, 3),
        ]));
    }

    // -------------------------------------------------------------
    // Post-drop cooldown — suppress saturation respawn after a drop
    // -------------------------------------------------------------

    #[tokio::test]
    async fn cooldown_suppresses_saturation_respawn_after_drop() {
        // The flap scenario: seats=1, one pinned session keeps
        // replica A saturated forever; replica B is idle. With a
        // cooldown armed, after B is dropped the next ticks must
        // NOT respawn despite A staying saturated — until the
        // cooldown expires.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: flappy
    display-name: Flappy
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
    scale-down-cooldown-secs: 25
"#,
            backend.clone(),
        );
        // A: saturated (1/1). B: idle (0/1). count=2, min=1.
        let busy = replica_with_sessions("flappy", 1, 1);
        let idle = replica_with_sessions("flappy", 0, 1);
        let _idle_id = idle.id.clone();
        {
            let mut reg = state.replicas.write().await;
            reg.add(busy);
            reg.add(idle);
        }

        let mut idle_ticks = HashMap::new();
        let mut sat = HashMap::new();
        let mut cooldown = HashMap::new();
        // idle grace = 1 (drop immediately), saturation grace = 1
        // (would respawn immediately if not for cooldown),
        // The per-spec 25-second cooldown rounds up to 3 ticks and wins
        // over the test fallback of 99 ticks.
        let (drop_after, sat_after, fallback_cd) = (1u32, 1u32, 99u32);

        // Tick 1: B is idle past grace → drop B → count=1, cooldown armed.
        tick(&state, &mut idle_ticks, &mut sat, &mut cooldown, drop_after, sat_after, fallback_cd)
            .await;
        assert_eq!(state.replicas.read().await.replicas_of("flappy").len(), 1);
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0, "drop only, no spawn yet");
        assert!(cooldown.contains_key("flappy"), "cooldown armed after drop");

        // Ticks 2-4: A still saturated (1/1), count=1<max, but
        // cooldown suppresses the saturation spawn.
        for t in 0..3 {
            tick(&state, &mut idle_ticks, &mut sat, &mut cooldown, drop_after, sat_after, fallback_cd)
                .await;
            assert_eq!(
                backend.spawns.load(Ordering::SeqCst),
                0,
                "no respawn during cooldown (sub-tick {t})"
            );
        }

        // Cooldown now expired → saturation spawn allowed again.
        tick(&state, &mut idle_ticks, &mut sat, &mut cooldown, drop_after, sat_after, fallback_cd)
            .await;
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            1,
            "saturation respawn resumes after cooldown lifts"
        );
    }

    #[tokio::test]
    async fn failed_scale_down_cleans_local_state_without_arming_cooldown() {
        let backend = Arc::new(FailingStopBackend {
            spawns: AtomicU32::new(0),
            stops: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: recover
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
"#,
            backend.clone(),
        );
        {
            let mut reg = state.replicas.write().await;
            reg.add(replica_with_sessions("recover", 1, 1));
            reg.add(replica_with_sessions("recover", 0, 1));
        }
        let mut idle_ticks = HashMap::new();
        let mut saturation_ticks = HashMap::new();
        let mut cooldown = HashMap::new();

        tick(
            &state,
            &mut idle_ticks,
            &mut saturation_ticks,
            &mut cooldown,
            1,
            1,
            3,
        )
        .await;

        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert_eq!(state.replicas.read().await.replicas_of("recover").len(), 1);
        assert!(!cooldown.contains_key("recover"));

        // The remaining replica is saturated. Without a false cooldown, the
        // next tick can restore capacity immediately despite the stop error.
        tick(
            &state,
            &mut idle_ticks,
            &mut saturation_ticks,
            &mut cooldown,
            1,
            1,
            3,
        )
        .await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cooldown_zero_disables_suppression() {
        // With cooldown=0, the old behavior holds: saturated
        // spec respawns right after a drop.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: nocd
    display-name: NoCooldown
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
    scale-down-cooldown-secs: 0
"#,
            backend.clone(),
        );
        let busy = replica_with_sessions("nocd", 1, 1);
        let idle = replica_with_sessions("nocd", 0, 1);
        {
            let mut reg = state.replicas.write().await;
            reg.add(busy);
            reg.add(idle);
        }
        let mut idle_ticks = HashMap::new();
        let mut sat = HashMap::new();
        let mut cooldown = HashMap::new();

        // Tick 1: the explicit per-spec zero wins over the six-tick test
        // fallback, so dropping the idle replica does not arm cooldown.
        tick(&state, &mut idle_ticks, &mut sat, &mut cooldown, 1, 1, 6).await;
        assert!(!cooldown.contains_key("nocd"));
        // Tick 2: A saturated, count=1<max → respawn immediately.
        tick(&state, &mut idle_ticks, &mut sat, &mut cooldown, 1, 1, 6).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 1);
    }

    // -------------------------------------------------------------
    // Hysteresis tests — drop only after N consecutive idle ticks
    // -------------------------------------------------------------

    #[test]
    fn update_idle_ticks_increments_for_idle_resets_for_active() {
        let mut counts: HashMap<ReplicaId, u32> = HashMap::new();
        let idle = replica_with_sessions("x", 0, 1);
        let busy = replica_with_sessions("x", 1, 1);
        let snap = vec![idle.clone(), busy.clone()];
        // Evaluate well past the young-replica grace so the idle counter
        // actually advances (a just-Ready replica is exempt — covered
        // separately in `update_idle_ticks_exempts_young_replicas`).
        let later = chrono::Utc::now() + chrono::Duration::seconds(YOUNG_REPLICA_GRACE_SECS + 60);

        update_idle_ticks(&mut counts, &snap, later);
        assert_eq!(counts.get(&idle.id), Some(&1));
        assert!(!counts.contains_key(&busy.id), "active replicas have no entry");

        update_idle_ticks(&mut counts, &snap, later);
        assert_eq!(counts.get(&idle.id), Some(&2));

        // Idle replica goes active → counter resets (removed).
        let now_active = ruscker_core::Replica {
            sessions_active: 1,
            ..idle.clone()
        };
        update_idle_ticks(&mut counts, &[now_active], later);
        assert!(!counts.contains_key(&idle.id), "active replicas drop the counter");
    }

    #[test]
    fn update_idle_ticks_exempts_young_replicas() {
        // A just-Ready replica (started_at ≈ now) is idle (0 sessions) but
        // must NOT accrue idle ticks — the cold-start visitor it was spawned
        // for hasn't claimed its seat yet. An otherwise-identical replica
        // that's already past the grace does accrue.
        let mut counts: HashMap<ReplicaId, u32> = HashMap::new();
        let now = chrono::Utc::now();
        let young = ruscker_core::Replica {
            started_at: now,
            ..replica_with_sessions("x", 0, 1)
        };
        let old = ruscker_core::Replica {
            started_at: now - chrono::Duration::seconds(YOUNG_REPLICA_GRACE_SECS + 30),
            ..replica_with_sessions("x", 0, 1)
        };

        update_idle_ticks(&mut counts, &[young.clone(), old.clone()], now);
        assert!(
            !counts.contains_key(&young.id),
            "a young idle replica is exempt from the idle counter"
        );
        assert_eq!(
            counts.get(&old.id),
            Some(&1),
            "an idle replica past the grace counts normally"
        );
    }

    #[test]
    fn update_idle_ticks_gcs_disappeared_replicas() {
        let mut counts: HashMap<ReplicaId, u32> = HashMap::new();
        let gone = replica_with_sessions("x", 0, 1);
        counts.insert(gone.id.clone(), 42);
        // The new snapshot doesn't include `gone` → it must be
        // garbage-collected so we don't leak counters.
        update_idle_ticks(&mut counts, &[], chrono::Utc::now());
        assert!(counts.is_empty());
    }

    #[tokio::test]
    async fn tick_holds_idle_replica_through_grace_then_drops() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: graceful
    display-name: Graceful
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 5
"#,
            backend.clone(),
        );
        // Two replicas: one busy, one idle. min=1 so dropping the
        // idle one is allowed, but only after 3 consecutive idle
        // ticks under the chosen threshold.
        let busy = replica_with_sessions("graceful", 1, 1);
        let idle = replica_with_sessions("graceful", 0, 1);
        let idle_id = idle.id.clone();
        {
            let mut reg = state.replicas.write().await;
            reg.add(busy);
            reg.add(idle);
        }
        let mut counts: HashMap<ReplicaId, u32> = HashMap::new();
        let threshold = 3;

        // Tick 1 + 2: idle counter is 1, then 2 — both under
        // threshold, replica stays.
        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        assert_eq!(state.replicas.read().await.replicas_of("graceful").len(), 2);
        assert_eq!(counts.get(&idle_id), Some(&1));

        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        assert_eq!(state.replicas.read().await.replicas_of("graceful").len(), 2);
        assert_eq!(counts.get(&idle_id), Some(&2));

        // Tick 3: counter reaches 3 = threshold → drop.
        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        assert_eq!(state.replicas.read().await.replicas_of("graceful").len(), 1);
        assert!(!counts.contains_key(&idle_id), "dropped replica's counter GC'd");
    }

    // -------------------------------------------------------------
    // Saturation hysteresis — wait N saturated ticks before spawn
    // -------------------------------------------------------------

    #[tokio::test]
    async fn saturation_hysteresis_holds_first_observation_then_spawns() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: hot
    display-name: Hot
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
"#,
            backend.clone(),
        );
        // 1 saturated replica
        state
            .replicas
            .write()
            .await
            .add(replica_with_sessions("hot", 1, 1));
        let mut idle_counts = HashMap::new();
        let mut sat_counts = HashMap::new();
        let sat_threshold = 3;

        // Tick 1: saturated, counter=1, no spawn yet.
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, sat_threshold, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0);
        assert_eq!(sat_counts.get("hot"), Some(&1));

        // Tick 2: saturated, counter=2, still no spawn.
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, sat_threshold, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0);
        assert_eq!(sat_counts.get("hot"), Some(&2));

        // Tick 3: counter reaches 3 → spawn → counter resets.
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, sat_threshold, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 1);
        assert!(!sat_counts.contains_key("hot"), "counter resets after spawn");
        assert_eq!(state.replicas.read().await.replicas_of("hot").len(), 2);
    }

    #[tokio::test]
    async fn saturation_hysteresis_resets_when_saturation_lifts() {
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: bursty
    display-name: Bursty
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
"#,
            backend.clone(),
        );
        let r = replica_with_sessions("bursty", 1, 1);
        let rid = r.id.clone();
        state.replicas.write().await.add(r);
        let mut idle_counts = HashMap::new();
        let mut sat_counts = HashMap::new();

        // Two saturated ticks (counter goes to 2).
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, 3, 0).await;
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, 3, 0).await;
        assert_eq!(sat_counts.get("bursty"), Some(&2));

        // Session drops — replica no longer saturated.
        state.replicas.write().await.dec_sessions(&rid);

        // Next tick: not saturated → counter cleared.
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, 3, 0).await;
        assert!(
            !sat_counts.contains_key("bursty"),
            "counter clears the instant saturation lifts"
        );
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            0,
            "no spawn because the streak was interrupted"
        );

        // Session comes back — must wait the full grace again.
        state.replicas.write().await.inc_sessions(&rid);
        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, 3, 0).await;
        assert_eq!(sat_counts.get("bursty"), Some(&1));
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn saturation_hysteresis_threshold_one_spawns_immediately() {
        // Threshold=1 preserves the pre-hysteresis behavior.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: eager
    display-name: Eager
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 3
"#,
            backend.clone(),
        );
        state
            .replicas
            .write()
            .await
            .add(replica_with_sessions("eager", 1, 1));
        let mut idle_counts = HashMap::new();
        let mut sat_counts = HashMap::new();

        tick(&state, &mut idle_counts, &mut sat_counts, &mut HashMap::new(), 1, 1, 0).await;
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tick_resets_grace_counter_when_replica_becomes_active() {
        // The flap-prevention scenario in miniature: an idle
        // replica builds up grace, then a request lands on it
        // and resets it. The replica must NOT be dropped on the
        // tick where the reset happens or the one right after.
        let backend = Arc::new(CountingBackend {
            spawns: AtomicU32::new(0),
        });
        // max=2 so saturation scale-up can't fire and confound
        // the grace-reset assertion — this test is about the
        // counter behavior, not about scale-up.
        let state = state_with_yaml(
            r#"
proxy:
  specs:
  - id: bouncy
    display-name: Bouncy
    container-image: nginx:alpine
    min-replicas: 1
    max-replicas: 2
"#,
            backend.clone(),
        );
        let busy = replica_with_sessions("bouncy", 1, 1);
        let idle = replica_with_sessions("bouncy", 0, 1);
        let idle_id = idle.id.clone();
        {
            let mut reg = state.replicas.write().await;
            reg.add(busy);
            reg.add(idle);
        }
        let mut counts: HashMap<ReplicaId, u32> = HashMap::new();
        let threshold = 3;

        // Two idle ticks accumulate grace=2.
        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        assert_eq!(counts.get(&idle_id), Some(&2));

        // Replica gets a session — reset to active.
        {
            let mut reg = state.replicas.write().await;
            reg.inc_sessions(&idle_id);
        }
        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        assert!(!counts.contains_key(&idle_id), "active replica's grace resets");
        assert_eq!(
            state.replicas.read().await.replicas_of("bouncy").len(),
            2,
            "active replica must not be dropped"
        );

        // Replica goes idle again — grace starts from 1, not 3.
        {
            let mut reg = state.replicas.write().await;
            reg.dec_sessions(&idle_id);
        }
        tick(&state, &mut counts, &mut HashMap::new(), &mut HashMap::new(), threshold, 1, 0).await;
        assert_eq!(
            counts.get(&idle_id),
            Some(&1),
            "grace counter starts fresh after activity"
        );
        assert_eq!(state.replicas.read().await.replicas_of("bouncy").len(), 2);
    }

    #[test]
    fn liveness_reconcile_prunes_only_stopped_containers() {
        use ruscker_core::{ManagedContainer, Replica, ReplicaId, ReplicaState};
        fn rep(cid: &str) -> Replica {
            Replica {
                id: ReplicaId::new(),
                spec_id: "shiny".into(),
                container_id: cid.into(),
                upstream: "127.0.0.1:8000".parse().unwrap(),
                state: ReplicaState::Ready,
                started_at: chrono::Utc::now(),
                sessions_active: 1,
                sessions_max: 1,
                host: None,
            }
        }
        fn mc(id: &str, running: bool) -> ManagedContainer {
            ManagedContainer {
                id: id.into(),
                name: id.into(),
                image: "img".into(),
                spec_id: Some("shiny".into()),
                status: if running { "Up 1s".into() } else { "Exited (0)".into() },
                running,
                finished_at: None,
            }
        }
        let alive = rep("c-alive");
        let dead = rep("c-dead");
        let snap = [alive.clone(), dead.clone()];
        // c-alive running, c-dead stopped → only c-dead is pruned.
        let pruned = stopped_replica_ids(&snap, &[mc("c-alive", true), mc("c-dead", false)]);
        assert_eq!(pruned, vec![dead.id.clone()], "only the stopped container's replica");
        // Empty backend listing (the test mocks) prunes nothing.
        assert!(stopped_replica_ids(&snap, &[]).is_empty(), "absence is not stopped");
    }

    struct ScriptedLivenessBackend {
        reports: std::sync::Mutex<std::collections::VecDeque<ReplicaLivenessReport>>,
        spawns: AtomicU32,
        readiness_checks: AtomicU32,
        removed_containers: std::sync::Mutex<Vec<String>>,
    }

    impl ScriptedLivenessBackend {
        fn new(reports: Vec<ReplicaLivenessReport>) -> Self {
            Self {
                reports: std::sync::Mutex::new(reports.into()),
                spawns: AtomicU32::new(0),
                readiness_checks: AtomicU32::new(0),
                removed_containers: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ContainerBackend for ScriptedLivenessBackend {
        async fn spawn(&self, spec_id: &str, _image: &str) -> CoreResult<Replica> {
            let n = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Replica {
                container_id: format!("replacement-{n}"),
                ..fake_replica(spec_id)
            })
        }

        async fn stop(&self, _id: &ReplicaId) -> CoreResult<()> {
            Ok(())
        }

        async fn list(&self) -> CoreResult<Vec<Replica>> {
            Ok(Vec::new())
        }

        async fn metrics(&self, _id: &ReplicaId) -> CoreResult<ReplicaMetrics> {
            Ok(ReplicaMetrics {
                cpu_percent: 0.0,
                memory_bytes: 0,
                network_rx_bytes: 0,
                network_tx_bytes: 0,
            })
        }

        async fn replica_liveness(
            &self,
            known: &[ReplicaLivenessQuery],
        ) -> CoreResult<ReplicaLivenessReport> {
            Ok(self
                .reports
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ReplicaLivenessReport::unknown(known)))
        }

        async fn wait_until_ready(&self, _replica: &Replica) -> CoreResult<()> {
            self.readiness_checks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn remove_container(&self, container_id: &str) -> CoreResult<()> {
            self.removed_containers.lock().unwrap().push(container_id.into());
            Ok(())
        }
    }

    fn one_liveness(
        id: &ReplicaId,
        liveness: ReplicaLiveness,
        running: Vec<Replica>,
    ) -> ReplicaLivenessReport {
        ReplicaLivenessReport {
            observations: vec![ruscker_core::ReplicaLivenessObservation {
                replica_id: id.clone(),
                liveness,
            }],
            running,
            managed: Vec::new(),
        }
    }

    /// #1031: an exited managed container can already be absent from the
    /// registry (for example after its replacement was spawned). The liveness
    /// inventory must reap that orphan after the restart grace, while keeping
    /// both a recent orphan and a registered stopped replica intact.
    #[tokio::test]
    async fn stopped_orphan_is_removed_only_after_restart_grace() {
        use ruscker_core::{ManagedContainer, ReplicaLivenessObservation};

        let now = chrono::Utc::now();
        let registered = Replica {
            container_id: "registered-stopped".into(),
            state: ReplicaState::Stopped,
            started_at: now,
            ..fake_replica("app")
        };
        let stopped = |id: &str, finished_at| ManagedContainer {
            id: id.into(),
            name: id.into(),
            image: "img".into(),
            spec_id: Some("app".into()),
            status: "Exited (137)".into(),
            running: false,
            finished_at,
        };
        let report = ReplicaLivenessReport {
            observations: vec![ReplicaLivenessObservation {
                replica_id: registered.id.clone(),
                liveness: ReplicaLiveness::Stopped,
            }],
            running: Vec::new(),
            managed: vec![
                stopped(
                    "old-orphan",
                    Some(now - chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS + 1)),
                ),
                stopped("recent-orphan", Some(now)),
                stopped("unknown-age-orphan", None),
                stopped(
                    "registered-stopped",
                    Some(now - chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS + 1)),
                ),
            ],
        };
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![report]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 0\n",
            backend.clone(),
        );
        state.replicas.write().await.add(registered.clone());

        reconcile_liveness_once(&state).await;

        assert_eq!(
            backend.removed_containers.lock().unwrap().as_slice(),
            ["old-orphan"],
            "only an unregistered stopped container older than the grace is removable"
        );
        assert_eq!(
            state.replicas.read().await.replicas_of("app")[0].id,
            registered.id,
            "the registered stopped replica remains protected during its restart grace"
        );
    }

    #[tokio::test]
    async fn missing_prunes_replica_and_drops_its_sessions() {
        let replica = Replica {
            container_id: "externally-removed".into(),
            ..fake_replica("app")
        };
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![one_liveness(
            &replica.id,
            ReplicaLiveness::Missing,
            Vec::new(),
        )]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 0\n",
            backend,
        );
        state.replicas.write().await.add(replica.clone());
        state
            .sessions
            .touch_or_register(
                &state.replicas,
                uuid::Uuid::new_v4(),
                "app",
                &replica.id,
                false,
            )
            .await;

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;

        assert!(state.replicas.read().await.replicas_of("app").is_empty());
        assert_eq!(state.sessions.len(), 0, "missing cleanup releases sticky sessions");
    }

    /// #1018 slice B: the events watcher runs `reconcile_liveness_once`, which
    /// must take the same authoritative path as the tick — a Missing replica is
    /// pruned. This is the entry the watcher nudges on a `docker rm -f` event.
    #[tokio::test]
    async fn reconcile_liveness_once_prunes_missing_replica() {
        let replica = Replica {
            container_id: "gone".into(),
            ..fake_replica("app")
        };
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![one_liveness(
            &replica.id,
            ReplicaLiveness::Missing,
            Vec::new(),
        )]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 0\n",
            backend,
        );
        state.replicas.write().await.add(replica.clone());

        reconcile_liveness_once(&state).await;

        assert!(
            state.replicas.read().await.replicas_of("app").is_empty(),
            "event-triggered reconcile prunes a Missing replica just like the tick"
        );
    }

    #[tokio::test]
    async fn unknown_keeps_replica_sessions_and_blocks_duplicate_spawn() {
        let replica = fake_replica("app");
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![one_liveness(
            &replica.id,
            ReplicaLiveness::Unknown,
            Vec::new(),
        )]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 1\n      max-replicas: 1\n",
            backend.clone(),
        );
        state.replicas.write().await.add(replica.clone());
        state
            .sessions
            .touch_or_register(
                &state.replicas,
                uuid::Uuid::new_v4(),
                "app",
                &replica.id,
                false,
            )
            .await;

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;

        assert_eq!(state.replicas.read().await.replicas_of("app").len(), 1);
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0, "Unknown still counts at max");
    }

    #[tokio::test]
    async fn running_stopped_running_readopts_same_container_once() {
        let replica = Replica {
            container_id: "same-docker-container".into(),
            ..fake_replica("app")
        };
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![
            one_liveness(
                &replica.id,
                ReplicaLiveness::Running,
                vec![replica.clone()],
            ),
            one_liveness(&replica.id, ReplicaLiveness::Stopped, Vec::new()),
            one_liveness(
                &replica.id,
                ReplicaLiveness::Running,
                vec![replica.clone()],
            ),
        ]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 0\n      max-replicas: 1\n",
            backend.clone(),
        );
        state.replicas.write().await.add(replica.clone());
        let mut idle = HashMap::new();
        let mut saturated = HashMap::new();
        let mut cooldown = HashMap::new();

        tick(&state, &mut idle, &mut saturated, &mut cooldown, 3, 2, 0).await;
        tick(&state, &mut idle, &mut saturated, &mut cooldown, 3, 2, 0).await;
        assert_eq!(
            state.replicas.read().await.replicas_of("app")[0].state,
            ReplicaState::Stopped,
            "restart detection removes the replica from routing"
        );
        tick(&state, &mut idle, &mut saturated, &mut cooldown, 3, 2, 0).await;

        let registry = state.replicas.read().await;
        let replicas = registry.replicas_of("app");
        assert_eq!(replicas.len(), 1);
        assert_eq!(replicas[0].id, replica.id);
        assert_eq!(replicas[0].container_id, "same-docker-container");
        assert_eq!(replicas[0].state, ReplicaState::Ready);
        assert_eq!(backend.readiness_checks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0, "restart must not duplicate");
    }

    #[tokio::test]
    async fn stopped_past_restart_grace_is_pruned_and_replaced() {
        let stopped = Replica {
            container_id: "never-returned".into(),
            state: ReplicaState::Stopped,
            started_at: chrono::Utc::now()
                - chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS + 1),
            ..fake_replica("app")
        };
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![one_liveness(
            &stopped.id,
            ReplicaLiveness::Stopped,
            Vec::new(),
        )]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 1\n      max-replicas: 1\n",
            backend.clone(),
        );
        state.replicas.write().await.add(stopped.clone());

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;

        let registry = state.replicas.read().await;
        let replicas = registry.replicas_of("app");
        assert_eq!(replicas.len(), 1, "min-replicas is restored in the same tick");
        assert_ne!(replicas[0].id, stopped.id);
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 1);
    }

    /// #1016 acceptance: a normal restart (Stopped observed, then the same
    /// container returns) must NOT spawn a duplicate while the replica sits in
    /// the grace window. The restarting replica keeps its registry slot, so
    /// `min-replicas: 1` stays satisfied and no replacement is created — then
    /// the same container is readopted once it reports Running again.
    #[tokio::test]
    async fn restart_within_grace_does_not_duplicate_spawn() {
        let replica = Replica {
            container_id: "restarting-container".into(),
            ..fake_replica("app")
        };
        let backend = Arc::new(ScriptedLivenessBackend::new(vec![
            // Tick 1: the scaler observes the container stopped (restart in
            // progress) — well within the grace window.
            one_liveness(&replica.id, ReplicaLiveness::Stopped, Vec::new()),
            // Tick 2: the same container is back and running.
            one_liveness(&replica.id, ReplicaLiveness::Running, vec![replica.clone()]),
        ]));
        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 1\n      max-replicas: 1\n",
            backend.clone(),
        );
        state.replicas.write().await.add(replica.clone());
        let mut idle = HashMap::new();
        let mut saturated = HashMap::new();
        let mut cooldown = HashMap::new();

        // Tick 1: restart detected — held out of routing, no replacement.
        tick(&state, &mut idle, &mut saturated, &mut cooldown, 1, 1, 0).await;
        {
            let registry = state.replicas.read().await;
            let replicas = registry.replicas_of("app");
            assert_eq!(replicas.len(), 1, "the restarting replica keeps its slot");
            assert_eq!(replicas[0].id, replica.id);
            assert_eq!(replicas[0].state, ReplicaState::Stopped);
        }
        assert_eq!(
            backend.spawns.load(Ordering::SeqCst),
            0,
            "min-replicas must not spawn a duplicate during a normal restart"
        );

        // Tick 2: the same container returns and is readopted, not replaced.
        tick(&state, &mut idle, &mut saturated, &mut cooldown, 1, 1, 0).await;
        let registry = state.replicas.read().await;
        let replicas = registry.replicas_of("app");
        assert_eq!(replicas.len(), 1);
        assert_eq!(replicas[0].id, replica.id);
        assert_eq!(replicas[0].container_id, "restarting-container");
        assert_eq!(replicas[0].state, ReplicaState::Ready);
        assert_eq!(backend.spawns.load(Ordering::SeqCst), 0, "readopt, never duplicate");
    }

    // #735: the liveness prune must also purge the dead replica's
    // tracked sessions, mirroring `stop_one` — otherwise they linger
    // until the idle sweep (and forever under `heartbeat-timeout: -1`),
    // keeping `sessions.len()` inflated so graceful shutdown waits out
    // the whole grace window, and leaking `proxy_sessions` rows in HA.
    #[tokio::test]
    async fn tick_prune_drops_sessions_of_dead_replicas() {
        use ruscker_core::ManagedContainer;

        /// Backend that reports the registry's container as exited.
        struct DeadReporter;
        #[async_trait]
        impl ContainerBackend for DeadReporter {
            async fn spawn(&self, _spec_id: &str, _image: &str) -> CoreResult<Replica> {
                Err(ruscker_core::CoreError::Backend("no spawns in this test".into()))
            }
            async fn spawn_with_port(
                &self,
                spec_id: &str,
                image: &str,
                _port: u16,
            ) -> CoreResult<Replica> {
                self.spawn(spec_id, image).await
            }
            async fn stop(&self, _id: &ReplicaId) -> CoreResult<()> {
                Ok(())
            }
            async fn list(&self) -> CoreResult<Vec<Replica>> {
                Ok(vec![])
            }
            async fn metrics(&self, _id: &ReplicaId) -> CoreResult<ReplicaMetrics> {
                Ok(ReplicaMetrics {
                    cpu_percent: 0.0,
                    memory_bytes: 0,
                    network_rx_bytes: 0,
                    network_tx_bytes: 0,
                })
            }
            async fn list_managed_containers(&self) -> CoreResult<Vec<ManagedContainer>> {
                Ok(vec![ManagedContainer {
                    id: "c-dead".into(),
                    name: "c-dead".into(),
                    image: "img".into(),
                    spec_id: Some("app".into()),
                    status: "Exited (137) 2 seconds ago".into(),
                    running: false,
                    finished_at: Some(
                        chrono::Utc::now()
                            - chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS + 1),
                    ),
                }])
            }
            async fn replica_liveness(
                &self,
                known: &[ReplicaLivenessQuery],
            ) -> CoreResult<ReplicaLivenessReport> {
                Ok(ReplicaLivenessReport {
                    observations: known
                        .iter()
                        .map(|query| ruscker_core::ReplicaLivenessObservation {
                            replica_id: query.replica_id.clone(),
                            liveness: ReplicaLiveness::Stopped,
                        })
                        .collect(),
                    running: Vec::new(),
                    managed: Vec::new(),
                })
            }
        }

        let state = state_with_yaml(
            "proxy:\n  specs:\n    - id: app\n      container-image: t:1\n      min-replicas: 0\n",
            Arc::new(DeadReporter),
        );
        let dead = Replica {
            container_id: "c-dead".into(),
            state: ReplicaState::Stopped,
            started_at: chrono::Utc::now()
                - chrono::Duration::seconds(EXTERNAL_RESTART_GRACE_SECS + 1),
            ..fake_replica("app")
        };
        state.replicas.write().await.add(dead.clone());
        state
            .sessions
            .touch_or_register(&state.replicas, uuid::Uuid::new_v4(), "app", &dead.id, false)
            .await;
        assert_eq!(state.sessions.len(), 1, "session registered on the doomed replica");

        tick(&state, &mut HashMap::new(), &mut HashMap::new(), &mut HashMap::new(), 1, 1, 0).await;

        assert!(
            state.replicas.read().await.replicas_of("app").is_empty(),
            "dead replica pruned from the registry"
        );
        assert_eq!(
            state.sessions.len(),
            0,
            "the pruned replica's sessions must be purged with it (#735)"
        );
    }
}
