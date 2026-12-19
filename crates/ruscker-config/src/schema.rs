//! Configuration schema definitions.
//!
//! This module models the supported subset of ShinyProxy's `application.yml`
//! plus Ruscker-specific extensions (API specs, replica pools, load
//! balancing).
//!
//! # Field naming
//!
//! ShinyProxy uses kebab-case in YAML. We mirror that with serde renaming
//! at struct boundaries. Rust field names use snake_case as idiomatic.
//!
//! # Optional vs required
//!
//! Every field is optional in the YAML and falls back to a sensible
//! default. The only truly required field is `spec.id`, since you can't
//! route to an anonymous spec.

use ordered_float::OrderedFloat;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

/// Root of the configuration tree, equivalent to the top of `application.yml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: Server,

    #[serde(default)]
    pub proxy: Proxy,

    #[serde(default)]
    pub logging: Logging,

    /// Warnings detected by scanning the raw YAML text before parsing
    /// (e.g. embedded credentials). Populated by `Config::from_yaml`,
    /// merged into [`Config::validate`] output.
    #[serde(skip)]
    pub raw_warnings: Vec<crate::validate::Warning>,
}

/// Spring Boot's `server.*` block. We accept it for compatibility but
/// only some fields actually drive Ruscker's behaviour.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    /// Whether to honour `X-Forwarded-*` headers when computing the
    /// request URL. Maps to ShinyProxy's `server.useForwardHeaders`.
    #[serde(rename = "useForwardHeaders")]
    pub use_forward_headers: bool,

    /// Strategy for trusting forwarded headers. Accepted values mirror
    /// Spring's: `native`, `framework`, `none`.
    #[serde(rename = "forward-headers-strategy")]
    pub forward_headers_strategy: Option<String>,

    /// Whether to set the `Secure` flag on cookies issued by the proxy.
    #[serde(rename = "secure-cookies")]
    pub secure_cookies: bool,

    /// Servlet session timeout in seconds. ShinyProxy emits this as
    /// `server.servlet.session.timeout`; we accept both flat and nested.
    pub servlet: Option<ServletConfig>,

    /// Spring Boot allows `server.servlet.session.timeout: 3600` as a
    /// single dotted key. We accept that form too — it's common in
    /// existing ShinyProxy configs.
    #[serde(rename = "servlet.session.timeout")]
    pub flat_servlet_session_timeout: Option<u64>,

    /// Base path to serve the whole portal under, for mounting behind a
    /// reverse proxy at a subpath (e.g. `/box` ⇒ `example.org/box/`)
    /// when you can't create a subdomain (#173). Maps to ShinyProxy's
    /// `server.servlet.context-path`; we also accept the flat
    /// `server.context-path`. Empty/absent ⇒ served at the root.
    #[serde(rename = "context-path")]
    pub context_path: Option<String>,

    /// ShinyProxy's nested `server.servlet.context-path`. Resolved by
    /// [`Self::effective_base_path`] when the flat form isn't set.
    #[serde(rename = "servlet.context-path")]
    pub flat_servlet_context_path: Option<String>,

    /// IANA timezone name (e.g. `America/Recife`) the **scheduler**
    /// evaluates cron expressions in, and the Schedules page displays
    /// its times in (#1042). An operator writing `0 8 * * *` means
    /// eight in the morning where they live, not 08:00 UTC.
    ///
    /// Absent ⇒ **UTC**, which is the behaviour every existing install
    /// already has: an upgrade must not silently move the firing time
    /// of schedules that are running in production. Unparseable names
    /// also fall back to UTC and raise a validation warning rather
    /// than failing the boot — a typo here must not take the portal
    /// down.
    ///
    /// This does NOT affect the admin tables (audit, activity, …):
    /// those render in each viewer's own browser timezone (#1041).
    /// The scheduler has no viewer, which is why it needs a setting.
    pub timezone: Option<String>,

    /// Optional OpenID Connect provider ("Sign in with Ruscker") for
    /// systems that live outside the portal. Absent ⇒ off: none of its
    /// endpoints exist. See `docs/adr/0005-oidc-provider.md`.
    #[serde(rename = "oidc-provider")]
    pub oidc_provider: Option<OidcProvider>,

    /// How many days of user activity (sign-ins, app accesses, SSO
    /// sign-ins and refusals) to keep. Older rows are deleted
    /// automatically: they hold personal data — who signed in, from
    /// which address and browser. Absent ⇒ 180; `0` keeps everything.
    #[serde(rename = "activity-retention-days")]
    pub activity_retention_days: Option<u32>,

    /// For how many hours a first / temporary password works — one an
    /// administrator assigned and the account must change at sign-in. After
    /// that the account cannot sign in until it gets a new one. Absent ⇒ 72;
    /// `0` ⇒ such passwords never expire.
    #[serde(rename = "initial-password-validity-hours")]
    pub initial_password_validity_hours: Option<u32>,
}

/// `server.oidc-provider` — a Ruscker extension, not a ShinyProxy key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OidcProvider {
    /// Master switch. `false` (the default) ⇒ every provider endpoint
    /// answers 404, exactly as if the feature did not exist.
    pub enabled: bool,

    /// The provider's public base URL, e.g. `https://portal.example.org`
    /// or `https://example.org/box` when mounted under a subpath. It is
    /// written into every token (`iss`) and clients compare it byte for
    /// byte, so it is CONFIGURED, never guessed from the request's Host
    /// header (which a client controls).
    pub issuer: Option<String>,
}

/// Shape an operator-supplied issuer into its canonical form, or `None`
/// when it cannot be one.
///
/// Deliberately strict. Clients compare the issuer byte for byte, so
/// anything a URL library might rewrite on its way to
/// `{issuer}/.well-known/…` is refused rather than normalized:
///
/// * `https://…`, or `http://` only for a loopback host (development);
///   the scheme is lowercase;
/// * host: letters, digits, `.` and `-`, or a bracketed IPv6 literal;
///   an optional `:port` of 1–5 digits and nothing else;
/// * path: no empty segment, no `.`/`..` segment, no percent-encoding;
/// * no query, fragment or userinfo; printable ASCII only.
///
/// Trailing slashes are removed so `{issuer}/.well-known/…` never
/// doubles one.
pub fn normalize_issuer(raw: &str) -> Option<String> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    if s.contains(['?', '#', '@', '\\', '%']) {
        return None;
    }
    let (rest, secure) = if let Some(r) = s.strip_prefix("https://") {
        (r, true)
    } else if let Some(r) = s.strip_prefix("http://") {
        (r, false)
    } else {
        return None;
    };
    // authority = up to the first slash; path = the rest (maybe empty).
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // Split host and optional port, minding an IPv6 literal's brackets.
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let end = inner.find(']')?;
        let literal = &inner[..end];
        if literal.is_empty() || !literal.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return None;
        }
        let after = &inner[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return None, // junk after `]`
        };
        (&authority[..end + 2], port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    let host_ok = host.starts_with('[')
        || (!host.is_empty()
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
    if !host_ok {
        return None;
    }
    if let Some(p) = port {
        if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if !secure && !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
        return None;
    }
    // Every path segment must be a plain, non-empty name.
    if path.split('/').skip(1).any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return None;
    }
    Some(s.to_string())
}

/// The path part of a canonical issuer (as returned by
/// [`normalize_issuer`]): `""` for a root issuer, `/box` for
/// `https://example.org/box`. Same shape as a normalized base path, so
/// the two can be compared directly.
pub fn issuer_path(issuer: &str) -> &str {
    let rest = issuer
        .strip_prefix("https://")
        .or_else(|| issuer.strip_prefix("http://"))
        .unwrap_or(issuer);
    match rest.find('/') {
        Some(i) => &rest[i..],
        None => "",
    }
}

/// Default for `server.initial-password-validity-hours`.
pub const DEFAULT_INITIAL_PASSWORD_VALIDITY_HOURS: u32 = 72;

/// Default for `server.activity-retention-days`.
pub const DEFAULT_ACTIVITY_RETENTION_DAYS: u32 = 180;

impl Server {
    /// Hours a first / temporary password stays valid; `0` means it never
    /// expires. Capped at ten years so a typo cannot overflow date arithmetic.
    pub fn effective_initial_password_validity_hours(&self) -> u32 {
        self.initial_password_validity_hours
            .unwrap_or(DEFAULT_INITIAL_PASSWORD_VALIDITY_HOURS)
            .min(87_600)
    }

    /// Days of user activity to keep; `0` means no automatic purge.
    /// Capped at a century so a typo cannot overflow date arithmetic.
    pub fn effective_activity_retention_days(&self) -> u32 {
        self.activity_retention_days
            .unwrap_or(DEFAULT_ACTIVITY_RETENTION_DAYS)
            .min(36_500)
    }

    /// The issuer URL of the OIDC provider when it is enabled AND has a
    /// usable issuer; `None` otherwise. Callers treat `None` as "the
    /// provider does not exist" — an enabled provider with a broken
    /// issuer must not half-work (`validate` warns about it).
    pub fn oidc_issuer(&self) -> Option<String> {
        let p = self.oidc_provider.as_ref()?;
        if !p.enabled {
            return None;
        }
        normalize_issuer(p.issuer.as_deref()?)
    }

    /// The normalized base path the portal is served under: a leading
    /// slash, no trailing slash, never just `"/"`. Empty string ⇒ root
    /// (the default). Resolves the flat `context-path` first, then the
    /// ShinyProxy `servlet.context-path`. `normalize_base_path` does the
    /// shaping so the CLI `--base-path` override and this agree.
    pub fn effective_base_path(&self) -> String {
        let raw = self
            .context_path
            .as_deref()
            .or(self.flat_servlet_context_path.as_deref())
            .unwrap_or("");
        normalize_base_path(raw)
    }

    /// The zone [`Self::timezone`] names, or UTC when it is unset,
    /// empty or unparseable. Never fails: an invalid name is reported
    /// by `validate` (as [`crate::validate::Warning::UnknownTimezone`])
    /// and behaves as the historical UTC default, so a typo degrades
    /// to "what it did before" instead of wedging the scheduler.
    pub fn effective_timezone(&self) -> chrono_tz::Tz {
        self.timezone
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<chrono_tz::Tz>().ok())
            .unwrap_or(chrono_tz::UTC)
    }
}

/// Shape an operator-supplied base path into the canonical form the
/// router and rewriter expect: trimmed, with exactly one leading slash
/// and no trailing slash; `""` (root) for anything empty or `"/"`.
/// E.g. `"box"`, `"/box/"`, `"box/"` all become `"/box"`.
pub fn normalize_base_path(raw: &str) -> String {
    let t = raw.trim().trim_matches('/');
    if t.is_empty() {
        String::new()
    } else {
        format!("/{t}")
    }
}

impl Server {
    /// Resolved session timeout in seconds, regardless of which YAML
    /// notation the operator used.
    pub fn session_timeout_secs(&self) -> Option<u64> {
        self.servlet
            .as_ref()
            .and_then(|s| s.session.as_ref())
            .and_then(|s| s.timeout)
            .or(self.flat_servlet_session_timeout)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServletConfig {
    pub session: Option<SessionConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionConfig {
    /// Session timeout in seconds.
    pub timeout: Option<u64>,
}

/// The `proxy.*` block — Ruscker's main configuration surface.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Proxy {
    /// Display title for the portal (used in `<title>` tag and header).
    pub title: String,

    /// Where the landing page is mounted. Defaults to `/`.
    #[serde(rename = "landing-page")]
    pub landing_page: String,

    /// Whether to hide the default ShinyProxy/Ruscker navbar in favour of
    /// a custom template.
    #[serde(rename = "hide-navbar")]
    pub hide_navbar: bool,

    /// Path to the Askama template directory (overrides defaults).
    #[serde(rename = "template-path")]
    pub template_path: Option<PathBuf>,

    /// How often the client should send heartbeat pings, in milliseconds.
    #[serde(rename = "heartbeat-rate")]
    pub heartbeat_rate: u64,

    /// How long a session can be inactive (no heartbeats) before its
    /// container is reaped, in milliseconds. `-1` means never expire.
    #[serde(rename = "heartbeat-timeout")]
    pub heartbeat_timeout: i64,

    /// How long to wait for a container to become healthy after start,
    /// in milliseconds.
    #[serde(rename = "container-wait-time")]
    pub container_wait_time: u64,

    /// How long to wait for active sessions to drain on graceful
    /// shutdown (SIGTERM / Ctrl-C) before forcing exit, in
    /// milliseconds. During the drain window `/readyz` reports
    /// `draining` so load balancers stop routing new traffic; the
    /// process exits early once the last session ends. `0` exits
    /// as soon as in-flight HTTP requests finish. Ruscker
    /// extension — not present in ShinyProxy YAML.
    #[serde(rename = "shutdown-grace-ms")]
    pub shutdown_grace_ms: u64,

    /// How often the dashboard metrics cache polls the backend for
    /// per-replica CPU/memory, in **seconds**. Each poll fans out
    /// `stats` round-trips to the Docker daemon, so a busy host may
    /// prefer a slower cadence (10–15 s). `0` falls back to the
    /// 5 s default. Ruscker extension — not present in ShinyProxy YAML.
    #[serde(rename = "metrics-interval", default)]
    pub metrics_interval_secs: u64,

    /// Maximum request body accepted on proxied routes (`/app/*`,
    /// `/api/*`), as a Docker-style size string (`"10m"`, `"1g"`,
    /// or plain bytes). A request whose `Content-Length` exceeds
    /// this — or whose streamed body grows past it — gets
    /// `413 Payload Too Large`. `None` (the default) means no limit.
    /// A per-spec `max-body-size` overrides this for that spec.
    /// Ruscker extension — not present in ShinyProxy YAML.
    #[serde(rename = "max-body-size")]
    pub max_body_size: Option<String>,

    /// Directory to write per-container logs to.
    #[serde(rename = "container-log-path")]
    pub container_log_path: Option<PathBuf>,

    /// HTTP port to bind the proxy on. Defaults to 8080.
    pub port: u16,

    /// IP address to bind on. Defaults to `0.0.0.0` for Ruscker
    /// (ShinyProxy traditionally used 127.0.0.1 behind a reverse proxy).
    #[serde(rename = "bind-address")]
    pub bind_address: String,

    /// Authentication scheme. Only `none` is supported in the MVP — auth
    /// is expected to happen inside individual apps for now.
    pub authentication: AuthScheme,

    /// The list of app/link/api specs available in this Ruscker instance.
    pub specs: Vec<Spec>,

    /// Optional visual customization of the public landing page.
    /// Ruscker extension — not present in ShinyProxy YAML.
    ///
    /// In Phase 1 these fields are operator-edited in the YAML. The
    /// admin landing-page editor in Phase 2 exposes the same knobs
    /// through a UI (see `docs/mockups/admin-landing-editor.html`).
    #[serde(default, rename = "landing-customization")]
    pub landing_customization: LandingCustomization,

    /// Expose a Prometheus `/metrics` endpoint. **Off by default.**
    /// When enabled, `/metrics` is served *unauthenticated* (like
    /// `/healthz`), so only turn it on where the endpoint is reachable
    /// only by your scraper (private network / firewall). Ruscker
    /// extension — not present in ShinyProxy YAML.
    #[serde(rename = "metrics-enabled")]
    pub metrics_enabled: bool,

    /// Docker hosts for multi-host scheduling (Phase 6). **Empty (the
    /// default) ⇒ the single local Docker daemon** — today's behaviour.
    /// When set, Ruscker spawns app containers across these hosts.
    /// Ruscker extension.
    #[serde(default)]
    pub hosts: Vec<Host>,
}

/// A Docker host Ruscker can schedule containers onto (Phase 6).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Host {
    /// Stable identifier — referenced by replicas, placement, and the
    /// dashboard. Required and unique.
    pub id: String,

    /// Daemon address. Supported schemes:
    /// - `ssh://user@host[:port]` — Docker over SSH (simplest to run);
    /// - `tcp://host:port` — Docker over TLS (set `tls`);
    /// - `http://host:port` — Docker over plain TCP (no TLS; trusted
    ///   networks only);
    /// - `unix:///path/to/docker.sock` — a local socket.
    pub address: String,

    /// Client TLS material for `tcp://` mutual TLS. Ignored for other
    /// schemes.
    #[serde(default)]
    pub tls: Option<HostTls>,

    /// Optional hard cap on the number of containers this host runs.
    /// Placement (Phase 6c) won't exceed it.
    #[serde(rename = "max-containers")]
    pub max_containers: Option<u32>,

    /// Relative weight for spread placement. Defaults to 1.
    pub weight: Option<u32>,
}

/// Client TLS paths for a `tcp://` Docker host (mutual TLS).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostTls {
    /// CA certificate that signed the daemon's server cert.
    pub ca: PathBuf,
    /// Client certificate presented to the daemon.
    pub cert: PathBuf,
    /// Client private key.
    pub key: PathBuf,
}

impl Default for Proxy {
    fn default() -> Self {
        Self {
            title: "Ruscker".to_string(),
            landing_page: "/".to_string(),
            hide_navbar: false,
            template_path: None,
            heartbeat_rate: 10_000,
            heartbeat_timeout: 3_600_000,
            container_wait_time: 60_000,
            shutdown_grace_ms: 30_000,
            metrics_interval_secs: 0,
            max_body_size: None,
            container_log_path: None,
            port: 8080,
            bind_address: "0.0.0.0".to_string(),
            authentication: AuthScheme::None,
            specs: Vec::new(),
            landing_customization: LandingCustomization::default(),
            metrics_enabled: false,
            hosts: Vec::new(),
        }
    }
}

impl Proxy {
    /// Dashboard metrics poll interval in seconds, honoring
    /// `proxy.metrics-interval` (0 ⇒ the 5 s default).
    pub fn effective_metrics_interval_secs(&self) -> u64 {
        if self.metrics_interval_secs == 0 {
            5
        } else {
            self.metrics_interval_secs
        }
    }

    /// Global default max request-body size in bytes, parsed from
    /// `proxy.max-body-size`. `None` (unset or malformed) means no
    /// global default; the validator flags a malformed value.
    pub fn max_body_bytes(&self) -> Option<i64> {
        self.max_body_size.as_deref().and_then(parse_memory_string)
    }
}

/// Visual knobs the operator can twist on the public landing page
/// without writing a custom template. Everything optional — empty
/// values fall back to the built-in design.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandingCustomization {
    /// CSS color (any form `#rrggbb`, `rgb(...)`, named color)
    /// applied to the header background. Useful for branding to
    /// match an organization's primary color.
    #[serde(default, rename = "header-bg")]
    pub header_bg: Option<String>,

    /// CSS color for header text. Override when `header-bg` is
    /// dark and the default `--text` no longer contrasts.
    #[serde(default, rename = "header-fg")]
    pub header_fg: Option<String>,

    /// DARK-theme header background (#784). `header-bg` alone applied
    /// identically to both themes; this overrides it when the visitor
    /// is on the dark theme. None ⇒ inherit `header-bg`.
    #[serde(default, rename = "header-bg-dark")]
    pub header_bg_dark: Option<String>,

    /// DARK-theme header text colour (#784). None ⇒ inherit `header-fg`.
    #[serde(default, rename = "header-fg-dark")]
    pub header_fg_dark: Option<String>,

    /// Portal title shown in the header. Blank ⇒ falls back to
    /// `proxy.title`, then the localized `landing-title` default (#468).
    #[serde(default)]
    pub title: Option<String>,

    /// Portal subtitle shown under the title in the header. Blank ⇒ the
    /// localized `landing-subtitle` default (#468).
    #[serde(default)]
    pub subtitle: Option<String>,

    /// Footer text shown in the public portal footer. Blank ⇒ the
    /// built-in version + "ruscker" lockup. Admin-managed via the
    /// appearance editor; survives import/export.
    #[serde(default)]
    pub footer: Option<String>,

    /// Default portal theme for a visitor with no theme cookie:
    /// `"light"`, `"dark"`, or `"auto"` (let the OS decide). Blank/`auto`
    /// ⇒ OS `prefers-color-scheme`. Admin-managed via the appearance
    /// editor; the visitor's own toggle still overrides it.
    #[serde(default, rename = "default-theme")]
    pub default_theme: Option<String>,

    /// Show the search box in the public portal filter cluster. Default
    /// true. Admin-managed via the appearance editor.
    #[serde(default, rename = "show-search")]
    pub show_search: Option<bool>,

    /// Show the access filter chips (public / restricted) in the public
    /// portal. Default true. Admin-managed via the appearance editor.
    #[serde(default, rename = "show-filters")]
    pub show_filters: Option<bool>,

    /// Header brand presentation: `"mark"` (mark + name, default),
    /// `"symbol"` (mark only) or `"custom"` (operator header logos only).
    #[serde(default, rename = "logo-mode")]
    pub logo_mode: Option<String>,

    /// Header brand mark size in px (default 28). Admin-managed.
    #[serde(default, rename = "logo-size")]
    pub logo_size: Option<i64>,

    /// Header brand mark right margin in px (default 8). Admin-managed.
    #[serde(default, rename = "logo-margin")]
    pub logo_margin: Option<i64>,

    /// Header background preset: `"flat"`, `"soft"` (default) or `"bold"`.
    /// A simple alternative to a hand-built `header-bg` gradient.
    #[serde(default, rename = "header-preset")]
    pub header_preset: Option<String>,

    /// Card cover style on the public portal: `"tinted"` (default) or
    /// `"gradient"`. Admin-managed via the appearance editor.
    #[serde(default, rename = "card-cover")]
    pub card_cover: Option<String>,

    /// Default card-cover CSS (a solid colour or a gradient) applied to
    /// every card without its own `cover`/`accent`. Blank/`None` → keep
    /// the per-kind tint. Admin-managed via the appearance editor (#720).
    #[serde(default, rename = "card-cover-default")]
    pub card_cover_default: Option<String>,

    /// DARK-theme default card cover (#790). `card-cover-default` alone
    /// applied identically to both themes; this overrides it when the
    /// visitor is on the dark theme. None ⇒ inherit the light value.
    #[serde(default, rename = "card-cover-default-dark")]
    pub card_cover_default_dark: Option<String>,

    /// Public portal catalog layout: `"grid"` (default), `"list"` or
    /// `"sections"` (grouped by type). Admin-managed.
    #[serde(default, rename = "catalog-layout")]
    pub catalog_layout: Option<String>,

    /// What the `sections` catalog layout groups by (#1066): `"type"`
    /// (default — one section per app type) or `"subject"` (one section
    /// per distinct `template-properties.subject`, alphabetical, with a
    /// final "Other" section for apps without one). Ignored by the
    /// `grid`/`list` layouts. Admin-managed.
    #[serde(default, rename = "catalog-sections-by")]
    pub catalog_sections_by: Option<String>,

    /// Catalog density: `"comfortable"` (default) or `"compact"`.
    #[serde(default, rename = "catalog-density")]
    pub catalog_density: Option<String>,

    /// Analytics provider for the portal: `"none"` (default), `"ga"`,
    /// `"plausible"` or `"matomo"`. Drives the snippet the portal emits
    /// together with [`Self::analytics_html`] (still honored for raw
    /// snippets). Admin-managed.
    #[serde(default, rename = "analytics-provider")]
    pub analytics_provider: Option<String>,

    /// Site key for the chosen [`Self::analytics_provider`]: a GA4
    /// measurement id (`G-XXXX`), a Plausible domain (`example.com`), or
    /// a Matomo `https://matomo.host|siteId`. The portal builds the
    /// standard snippet from provider + key (raw `analytics-html` still
    /// works for anything else). Admin-managed.
    #[serde(default, rename = "analytics-key")]
    pub analytics_key: Option<String>,

    /// Free-form intro paragraph rendered between the header and
    /// the filter section. Operator-authored, plain text (no HTML).
    ///
    /// For multilingual portals, prefer [`Self::intro_locales`]
    /// which lets you provide per-language strings.
    #[serde(default)]
    pub intro: Option<String>,

    /// Map of locale short code → intro text. When the resolved
    /// request locale matches a key here, its value wins over
    /// [`Self::intro`]. Locales not present fall back to `intro`.
    ///
    /// Example:
    /// ```yaml
    /// landing-customization:
    ///   intro-locales:
    ///     pt: "Bem-vindo ao portal..."
    ///     en: "Welcome to the portal..."
    /// ```
    #[serde(default, rename = "intro-locales")]
    pub intro_locales: std::collections::HashMap<String, String>,

    /// How the intro renders (#1065): `"text"` (default — the plain
    /// justified paragraph), `"banner"` (a hero band: larger type,
    /// generous padding, brand-tinted background that follows the
    /// light/dark theme) or `"card"` (inside a bordered surface).
    /// Admin-managed.
    #[serde(default, rename = "intro-style")]
    pub intro_style: Option<String>,

    /// Intro text alignment for the `banner`/`card` styles (#1065):
    /// `"left"` or `"center"`. Unset ⇒ `center` for `banner`, `left`
    /// for `card` (see [`Self::effective_intro_align`]). The `text`
    /// style ignores it and keeps its historical justified flow.
    #[serde(default, rename = "intro-align")]
    pub intro_align: Option<String>,

    /// Optional background image for the `banner` intro style (#1065): a
    /// Media-library **filename** (e.g. `hero.webp`), served from
    /// `/assets/img/<filename>`. A theme-aware overlay keeps the text
    /// readable. Ignored by the other styles.
    #[serde(default, rename = "intro-image")]
    pub intro_image: Option<String>,

    /// Optional eyebrow / badge text shown above the `banner` title.
    #[serde(default, rename = "intro-eyebrow", skip_serializing_if = "Option::is_none")]
    pub intro_eyebrow: Option<String>,

    /// Optional headline shown inside the `banner` above the intro text.
    #[serde(default, rename = "intro-title", skip_serializing_if = "Option::is_none")]
    pub intro_title: Option<String>,

    /// Optional call-to-action button label inside the `banner`.
    #[serde(default, rename = "intro-cta-label", skip_serializing_if = "Option::is_none")]
    pub intro_cta_label: Option<String>,

    /// Optional call-to-action button URL inside the `banner`
    /// (`http://`, `https://`, `/`, or `#` fragment).
    #[serde(default, rename = "intro-cta-url", skip_serializing_if = "Option::is_none")]
    pub intro_cta_url: Option<String>,

    /// Visual variant for the `banner` intro style: `"accent"` (default),
    /// `"subtle"`, or `"solid"`.
    #[serde(default, rename = "intro-banner-theme", skip_serializing_if = "Option::is_none")]
    pub intro_banner_theme: Option<String>,

    /// Vertical padding preset for the `banner` intro style: `"compact"`,
    /// `"normal"` (default), or `"spacious"`.
    #[serde(default, rename = "intro-banner-size", skip_serializing_if = "Option::is_none")]
    pub intro_banner_size: Option<String>,

    /// Optional custom background color/gradient for the `banner` intro style.
    #[serde(default, rename = "intro-bg-color", skip_serializing_if = "Option::is_none")]
    pub intro_bg_color: Option<String>,

    /// Optional custom text color for the `banner` intro style.
    #[serde(default, rename = "intro-text-color", skip_serializing_if = "Option::is_none")]
    pub intro_text_color: Option<String>,

    /// Optional emblem / side logo for the `banner` intro style: a
    /// Media-library **filename**, served from `/assets/img/<filename>`.
    #[serde(default, rename = "intro-logo", skip_serializing_if = "Option::is_none")]
    pub intro_logo: Option<String>,

    /// Optional top-right pill button label inside the `banner`.
    #[serde(default, rename = "intro-top-link-label", skip_serializing_if = "Option::is_none")]
    pub intro_top_link_label: Option<String>,

    /// Optional top-right pill button URL inside the `banner`.
    #[serde(default, rename = "intro-top-link-url", skip_serializing_if = "Option::is_none")]
    pub intro_top_link_url: Option<String>,

    /// Optional quick-access chips at the bottom of the `banner`: a list
    /// of `{label, url}`. Without `url` the chip fills the catalog search
    /// with its label; with one it is a link. A list (not a delimited
    /// string) so a label can hold any character.
    #[serde(default, rename = "intro-quick-links", skip_serializing_if = "Vec::is_empty")]
    pub intro_quick_links: Vec<BannerQuickLink>,

    /// Layout of the sign-in page (#1083): `"card"` (default — a centred
    /// card), `"split"` (the form beside a panel with the portal's brand
    /// and an optional image) or `"minimal"` (the form alone, no card).
    /// Admin-managed. Presets only: the page receives passwords, so it
    /// takes no free-form HTML or CSS.
    #[serde(default, rename = "login-layout")]
    pub login_layout: Option<String>,

    /// Side image of the `split` sign-in layout (#1083): a Media-library
    /// **filename**, served from `/assets/img/<filename>`. Ignored by the
    /// other layouts.
    #[serde(default, rename = "login-image")]
    pub login_image: Option<String>,

    /// SEO / social-share meta tags for the public landing `<head>`.
    /// Optional page-title override; falls back to `proxy.title`.
    #[serde(default, rename = "seo-title")]
    pub seo_title: Option<String>,

    /// `<meta name="description">` and `og:description`. When empty,
    /// the rendered head falls back to the resolved intro text.
    #[serde(default, rename = "seo-description")]
    pub seo_description: Option<String>,

    /// `og:image` / social-share image — a path (`/assets/img/og.png`)
    /// or an absolute URL. Omitted from the head when unset.
    #[serde(default, rename = "og-image")]
    pub og_image: Option<String>,

    /// Raw analytics snippet (e.g. a Plausible / Matomo / GA
    /// `<script>` tag) injected verbatim into the public landing
    /// `<head>`. Operator-authored and **admin-trusted** — rendered
    /// unescaped, so only set it from a trusted source. External
    /// scripts also need their origin listed in
    /// [`Self::analytics_origins`] (the landing CSP blocks others).
    #[serde(default, rename = "analytics-html")]
    pub analytics_html: Option<String>,

    /// Space-separated origins (e.g. `https://plausible.io`) added to
    /// the landing's CSP `script-src` / `connect-src` / `img-src` so
    /// the analytics script can load and report. Only widens the
    /// public landing's policy, not the admin's.
    #[serde(default, rename = "analytics-origins")]
    pub analytics_origins: Option<String>,

    /// Operator-authored CSS, injected as a `<style>` near the end of
    /// the landing `<head>` so it can override the built-in styles
    /// (#232). Admin-managed via the landing editor. The landing CSP
    /// already allows `style-src 'unsafe-inline'`, so no policy change.
    /// Trusted (admin-only) — like `analytics-html`.
    #[serde(default, rename = "custom-css")]
    pub custom_css: Option<String>,

    /// Custom HTML blocks rendered in the landing slots (`top` /
    /// `bottom`). Admin-managed; this field exists so they survive
    /// `import` / `export` (YAML round-trip). Array order within a
    /// slot is the render order.
    #[serde(default)]
    pub blocks: Vec<LandingBlock>,

    /// Whether the public landing shows the "Sign in" entrance to
    /// `/admin/login` for **anonymous** visitors (#156). Defaults to
    /// `true` (the sign-in affordance from #155). Set `false` on a
    /// fully-public, no-login portal to hide the admin entrance
    /// entirely — logged-in users still see their panel link. A
    /// deploy-level policy, so it lives in YAML config rather than the
    /// live landing editor.
    #[serde(default, rename = "show-admin-link")]
    pub show_admin_link: Option<bool>,

    /// Show the "Featured" carousel of highlighted apps above the filters
    /// (#506). Default true; the carousel still only renders when at least
    /// one spec is `featured`. Admin-managed via the landing editor.
    #[serde(default, rename = "show-highlights")]
    pub show_highlights: Option<bool>,

    /// Logos rendered in the public landing header / footer, each with a
    /// slot, alignment, optional click-through link and per-logo height.
    /// Admin-managed via the landing editor; survives import/export.
    /// Multiple logos sharing a slot+alignment render side by side.
    #[serde(default)]
    pub logos: Vec<LandingLogo>,

    /// Per-theme color overrides for the public landing (#475). Blank
    /// values keep the built-in theme default. Admin-managed; stored as
    /// a JSON blob in the DB and round-trips through import/export.
    #[serde(default, rename = "theme-colors")]
    pub theme_colors: ThemeColors,
}

/// Operator color overrides for the light and dark themes (#475).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeColors {
    pub light: ThemePalette,
    pub dark: ThemePalette,
}

impl ThemeColors {
    /// True when no override is set in either theme — lets callers skip
    /// emitting an empty `<style>` block.
    pub fn is_empty(&self) -> bool {
        self.light.is_empty() && self.dark.is_empty()
    }
}

/// The handful of theme CSS variables an operator can recolor (#475).
/// Each is an optional CSS color string; blank ⇒ keep the default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemePalette {
    /// Page background (`--bg`).
    pub bg: Option<String>,
    /// Main text color (`--text`).
    pub text: Option<String>,
    /// Brand accent (`--color-teal-600`) — buttons, focus, highlights.
    pub accent: Option<String>,
}

impl ThemePalette {
    pub fn is_empty(&self) -> bool {
        self.bg.is_none() && self.text.is_none() && self.accent.is_none()
    }
}

impl LandingCustomization {
    /// Resolve [`Self::show_highlights`] — defaults to `true`. The carousel
    /// itself only shows when at least one spec is featured (#506).
    pub fn effective_show_highlights(&self) -> bool {
        self.show_highlights.unwrap_or(true)
    }

    /// Resolve [`Self::show_admin_link`] — defaults to `true` so the
    /// landing keeps the anonymous "Sign in" entrance unless an
    /// operator opts out.
    pub fn effective_show_admin_link(&self) -> bool {
        self.show_admin_link.unwrap_or(true)
    }

    /// Appearance defaults (#623 / ruscker-06). Each resolves the stored
    /// override to the built-in default when unset/blank.
    pub fn effective_show_search(&self) -> bool {
        self.show_search.unwrap_or(true)
    }
    pub fn effective_show_filters(&self) -> bool {
        self.show_filters.unwrap_or(true)
    }
    /// Header brand mode: `mark` (mark + name), `symbol` (mark only),
    /// `custom` (operator header logos only). Default `mark`.
    pub fn effective_logo_mode(&self) -> &str {
        match self.logo_mode.as_deref() {
            Some("symbol") => "symbol",
            Some("custom") => "custom",
            _ => "mark",
        }
    }
    pub fn effective_logo_size(&self) -> i64 {
        self.logo_size.filter(|n| (12..=64).contains(n)).unwrap_or(28)
    }
    pub fn effective_logo_margin(&self) -> i64 {
        self.logo_margin.filter(|n| (0..=40).contains(n)).unwrap_or(8)
    }
    /// Header background preset: `flat` | `soft` | `bold`. Default `soft`.
    pub fn effective_header_preset(&self) -> &str {
        match self.header_preset.as_deref() {
            Some("flat") => "flat",
            Some("bold") => "bold",
            _ => "soft",
        }
    }
    /// Card cover style: `tinted` (default) | `gradient`.
    pub fn effective_card_cover(&self) -> &str {
        match self.card_cover.as_deref() {
            Some("gradient") => "gradient",
            _ => "tinted",
        }
    }
    /// Default card-cover CSS (solid colour or gradient) for cards with no
    /// `cover`/`accent` of their own, or `None` to keep the per-kind tint
    /// (the editor's "Auto"). Blank strings collapse to `None` (#720).
    pub fn effective_card_cover_default(&self) -> Option<&str> {
        self.card_cover_default
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// Dark-theme default cover (#790); `None` ⇒ inherit the light one.
    pub fn effective_card_cover_default_dark(&self) -> Option<&str> {
        self.card_cover_default_dark
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// Catalog layout: `grid` (default) | `list` | `sections`.
    pub fn effective_catalog_layout(&self) -> &str {
        match self.catalog_layout.as_deref() {
            Some("list") => "list",
            Some("sections") => "sections",
            _ => "grid",
        }
    }
    /// Intro style (#1065): `text` (default) | `banner` | `card`.
    /// Unknown/absent ⇒ `text`, exactly the pre-#1065 rendering.
    pub fn effective_intro_style(&self) -> &str {
        match self.intro_style.as_deref() {
            Some("banner") => "banner",
            Some("card") => "card",
            _ => "text",
        }
    }
    /// Intro alignment (#1065): an explicit `left`/`center` wins;
    /// otherwise the style's natural alignment — `center` for `banner`
    /// (a hero reads centred), `left` for everything else. For `text`
    /// the value is informational only: the paragraph keeps its
    /// historical justified layout.
    pub fn effective_intro_align(&self) -> &str {
        match self.intro_align.as_deref() {
            Some("left") => "left",
            Some("center") => "center",
            _ if self.effective_intro_style() == "banner" => "center",
            _ => "left",
        }
    }
    /// Sign-in page layout (#1083): `card` (default) | `split` |
    /// `minimal`. Unknown/absent ⇒ `card`, the historical page.
    pub fn effective_login_layout(&self) -> &str {
        match self.login_layout.as_deref() {
            Some("split") => "split",
            Some("minimal") => "minimal",
            _ => "card",
        }
    }
    /// Side image of the split sign-in layout, trimmed; `None` when
    /// blank. Callers still validate it before building a URL.
    pub fn effective_login_image(&self) -> Option<&str> {
        self.login_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// Banner background image filename (#1065), trimmed; `None` when
    /// blank. Callers still validate it before building a URL.
    pub fn effective_intro_image(&self) -> Option<&str> {
        self.intro_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// Banner visual variant: `accent` (default) | `subtle` | `solid`.
    pub fn effective_intro_banner_theme(&self) -> &str {
        match self.intro_banner_theme.as_deref() {
            Some("solid") => "solid",
            Some("subtle") => "subtle",
            _ => "accent",
        }
    }
    /// Banner vertical size preset: `compact` | `normal` (default) | `spacious`.
    pub fn effective_intro_banner_size(&self) -> &str {
        match self.intro_banner_size.as_deref() {
            Some("compact") => "compact",
            Some("spacious") => "spacious",
            _ => "normal",
        }
    }
    /// Banner headline, trimmed; `None` when blank.
    pub fn effective_intro_title(&self) -> Option<&str> {
        self.intro_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// Banner CTA `(label, url)` when both are non-empty and the URL uses a
    /// safe scheme (`https://`, `http://`, `/`, or `#`).
    pub fn effective_intro_cta(&self) -> Option<(&str, &str)> {
        let label = self
            .intro_cta_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let url = self
            .intro_cta_url
            .as_deref()
            .map(str::trim)
            .filter(|s| is_safe_cta_url(s))?;
        Some((label, url))
    }
    /// Banner side emblem/logo filename, trimmed; `None` when blank.
    pub fn effective_intro_logo(&self) -> Option<&str> {
        self.intro_logo
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// Banner top-right pill link `(label, url)` when both are non-empty and safe.
    pub fn effective_intro_top_link(&self) -> Option<(&str, &str)> {
        let label = self
            .intro_top_link_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let url = self
            .intro_top_link_url
            .as_deref()
            .map(str::trim)
            .filter(|s| is_safe_cta_url(s))?;
        Some((label, url))
    }
    /// Eyebrow badges split on `|`, trimmed and non-empty.
    pub fn effective_intro_eyebrows(&self) -> Vec<&str> {
        self.intro_eyebrow
            .as_deref()
            .map(|s| {
                s.split('|')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }
    /// Quick-access chips as `(label, Option<safe_url>)`: labels trimmed,
    /// blank ones dropped. A URL that is not [`is_safe_cta_url`] is
    /// discarded, which turns the chip into a catalog filter instead of
    /// rendering a link we would not want to emit.
    pub fn effective_intro_quick_links(&self) -> Vec<(&str, Option<&str>)> {
        self.intro_quick_links
            .iter()
            .filter_map(|q| {
                let label = q.label.trim();
                if label.is_empty() {
                    return None;
                }
                let url = q
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| is_safe_cta_url(u));
                Some((label, url))
            })
            .collect()
    }
    /// Grouping of the `sections` layout (#1066): `type` (default) |
    /// `subject`. Unknown/absent ⇒ `type`, the pre-#1066 behaviour.
    pub fn effective_catalog_sections_by(&self) -> &str {
        match self.catalog_sections_by.as_deref() {
            Some("subject") => "subject",
            _ => "type",
        }
    }
    /// Catalog density: `comfortable` (default) | `compact`.
    pub fn effective_catalog_density(&self) -> &str {
        match self.catalog_density.as_deref() {
            Some("compact") => "compact",
            _ => "comfortable",
        }
    }
    /// Analytics provider: `none` (default) | `ga` | `plausible` | `matomo`.
    pub fn effective_analytics_provider(&self) -> &str {
        match self.analytics_provider.as_deref() {
            Some("ga") => "ga",
            Some("plausible") => "plausible",
            Some("matomo") => "matomo",
            _ => "none",
        }
    }
}

/// Validates a banner CTA URL: permits `https://`, `http://`, single-leading-slash
/// relative paths (`/…`), or in-page anchors (`#…`), rejecting `javascript:`,
/// `data:`, protocol-relative `//…`, and control characters. A backslash
/// is refused anywhere: browsers read `\` as `/`, so `/\host` would be the
/// protocol-relative form again.
pub fn is_safe_cta_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(|c| c.is_control() || c == '\\') {
        return false;
    }
    if s.starts_with("https://") || s.starts_with("http://") {
        return true;
    }
    if s.starts_with('#') && s.len() > 1 {
        return true;
    }
    s.starts_with('/') && !s.starts_with("//")
}

/// One quick-access chip of the `banner` intro. See
/// [`LandingCustomization::intro_quick_links`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BannerQuickLink {
    /// Text on the chip. Without a `url` it is also the search term.
    pub label: String,
    /// Optional link (`https://`, `http://`, `/path` or `#anchor`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A logo rendered in the public landing header or footer. See
/// [`LandingCustomization::logos`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LandingLogo {
    /// Image URL — `/assets/img/...` (uploaded), `/assets/showcase|brand/...`
    /// (built-in), or an absolute URL.
    pub url: String,
    /// Slot: `header` or `footer`. Anything else renders nowhere.
    pub slot: String,
    /// Horizontal alignment within the slot: `left` | `center` | `right`.
    pub align: String,
    /// Optional click-through URL — when set, the logo is an `<a>`.
    pub link: Option<String>,
    /// Render height in pixels (per-logo size). Falls back to a default
    /// when unset.
    pub height: Option<u32>,
    /// Outer margin in pixels applied around the logo, for spacing from
    /// adjacent chrome (the title, the buttons, the version) or from a
    /// neighbouring logo. Unset ⇒ no extra margin.
    pub margin: Option<u32>,
}

/// A custom HTML block on the public landing (admin-authored,
/// rendered verbatim). See [`LandingCustomization::blocks`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LandingBlock {
    /// Where it renders: `top` (after the header) or `bottom` (after
    /// the card grid).
    pub slot: String,
    /// Internal label shown in the admin list (not rendered publicly).
    pub title: String,
    /// The HTML, injected verbatim — admin-trusted.
    pub html: String,
    /// Space-separated CSP origins this block's content needs.
    #[serde(rename = "csp-origins")]
    pub csp_origins: String,
    /// Whether it renders. A block with no `enabled:` key defaults to
    /// enabled (the common case when authoring YAML).
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuthScheme {
    #[default]
    None,
    #[serde(rename = "openid")]
    OpenId,
    Ldap,
    Saml,
    Simple,
}

/// Additional authenticated user attributes a spec may opt in to receive.
///
/// The YAML stores claim names as strings so an older Ruscker can continue
/// loading a config authored with future claim names. Runtime forwarding uses
/// only the recognized variants returned by [`Spec::effective_identity_claims`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityClaim {
    Email,
    Setor,
    /// The user's group roles (#1067) — `X-Ruscker-User-Roles`. Not the
    /// account role (Admin/Editor/Viewer), which is never disclosed.
    Roles,
}

/// A single spec — an app, API, or external link surfaced on the landing
/// page and (if containerized) orchestrated by Ruscker.
///
/// The presence of `container_image` is what distinguishes a runnable
/// spec from a pure link card. We expose this via [`Spec::kind`] for
/// convenience.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    /// Unique identifier. Used as the URL path segment (`/app/<id>/`).
    /// Must be kebab-case-friendly (lowercase, digits, hyphens).
    pub id: String,

    /// Human-readable name shown on the card and inside the app frame.
    #[serde(rename = "display-name")]
    pub display_name: Option<String>,

    /// Description shown on the card. Inline HTML is permitted.
    pub description: Option<String>,

    /// Highlight this app in the landing's "Featured" carousel (#506).
    /// Ruscker extension (not in ShinyProxy). `None`/`false` ⇒ normal card.
    /// The carousel only renders when `landing-customization.show-highlights`
    /// is on AND at least one spec is featured.
    pub featured: Option<bool>,

    /// Docker image reference. If absent, this spec is a "link card"
    /// (external URL only, no container management).
    #[serde(rename = "container-image")]
    pub container_image: Option<String>,

    /// Port the app listens on **inside** the container. Needed for
    /// frameworks that don't use Shiny's 3838 default — Streamlit
    /// (8501), Dash (8050), Bokeh/Panel (5006), Voilà (8866), … .
    /// Accepts ShinyProxy's `port:` as an alias for friction-free
    /// migration. Resolved via [`Spec::effective_inner_port`]; when
    /// unset the runtime falls back to `api.port`, then a kind default
    /// (8080 for APIs), then the backend's 3838.
    #[serde(rename = "container-port", alias = "port")]
    pub container_port: Option<u16>,

    /// Docker target platform for the pull/run, e.g. `linux/amd64` or
    /// `linux/arm64`. Lets an operator on an arm64 host (Apple
    /// Silicon, Graviton) force emulation of an amd64-only image —
    /// Docker Desktop wires that through QEMU/Rosetta transparently.
    /// `None` ⇒ the daemon picks (multi-arch manifest's host match,
    /// otherwise pull fails with `no matching manifest`).
    #[serde(rename = "platform")]
    pub platform: Option<String>,

    /// Maximum number of concurrent sessions on a single container.
    /// When all containers in a spec's pool reach this limit, the
    /// auto-scaler spawns a new replica (if `max_replicas` allows).
    #[serde(rename = "seats-per-container")]
    pub seats_per_container: Option<u32>,

    /// Hard maximum lifetime for a container in minutes. After this,
    /// the container is recycled even if sessions are active.
    #[serde(rename = "max-lifetime")]
    pub max_lifetime: Option<u64>,

    /// Soft lifetime in minutes. Containers older than this are
    /// preferred for replacement during natural turnover.
    #[serde(rename = "container-lifetime")]
    pub container_lifetime: Option<u64>,

    /// Per-spec heartbeat timeout override in milliseconds.
    /// `-1` disables expiration entirely for this spec.
    #[serde(rename = "heartbeat-timeout")]
    pub heartbeat_timeout: Option<i64>,

    /// Per-spec readiness timeout override in milliseconds. `None` or
    /// zero inherits `proxy.container-wait-time`. Ruscker extension —
    /// ShinyProxy only exposes this setting at `proxy.*` level.
    #[serde(rename = "container-wait-time")]
    pub container_wait_time: Option<u64>,

    /// Whether the container should be stopped when its last user logs
    /// out. Only meaningful when authentication is enabled.
    #[serde(rename = "stop-on-logout")]
    pub stop_on_logout: Option<bool>,

    // -- Docker registry credentials --
    #[serde(rename = "docker-registry-username")]
    pub docker_registry_username: Option<String>,

    /// Registry password. Strongly recommended to use `${ENV_VAR}`
    /// interpolation rather than embedding credentials in YAML.
    #[serde(rename = "docker-registry-password")]
    pub docker_registry_password: Option<String>,

    #[serde(rename = "docker-registry-domain")]
    pub docker_registry_domain: Option<String>,

    /// Ruscker extension: name of a credential stored in the
    /// admin's encrypted credential store. When set, the runtime
    /// resolves username/password/registry from the DB (decrypted
    /// with the master key) at pull time, taking precedence over
    /// the inline `docker-registry-*` fields above. Lets operators
    /// keep secrets out of YAML entirely — reference a named
    /// credential instead.
    #[serde(rename = "docker-registry-credential")]
    pub docker_registry_credential: Option<String>,

    // -- Container resource limits (ShinyProxy-compatible) --
    /// CPU hard limit, expressed as a fraction of a single core.
    /// `0.5` = half a core, `2.0` = two cores. Maps to Docker's
    /// `--cpus`. Backend translates to `cpu_period` + `cpu_quota`.
    #[serde(rename = "container-cpu-limit")]
    pub container_cpu_limit: Option<f64>,

    /// CPU soft request. ShinyProxy accepts this but Docker has
    /// no first-class "request" concept; for the local backend
    /// it's accepted-and-ignored. Captured so K8s/Swarm backends
    /// can honor it later without a schema change.
    #[serde(rename = "container-cpu-request")]
    pub container_cpu_request: Option<f64>,

    /// Memory hard limit. Accepts plain bytes ("536870912") or
    /// a suffix-tagged string ("512m", "1g", "1500M"). Suffixes
    /// follow the Docker convention: `b`/none = bytes, `k`/`K` =
    /// 1024, `m`/`M` = 1024², `g`/`G` = 1024³. Parsed lazily by
    /// [`Spec::effective_memory_limit_bytes`].
    #[serde(rename = "container-memory-limit")]
    pub container_memory_limit: Option<String>,

    /// Memory soft request. Same format as the limit. Maps to
    /// Docker `memory_reservation` on the local backend; ignored
    /// elsewhere.
    #[serde(rename = "container-memory-request")]
    pub container_memory_request: Option<String>,

    /// Per-spec override of [`Proxy::max_body_size`]. Same Docker-
    /// style size format (`"10m"`, plain bytes, …). Takes precedence
    /// over the global default for this spec's proxied requests.
    /// Resolved via [`Spec::effective_max_body_bytes`].
    #[serde(rename = "max-body-size")]
    pub max_body_size: Option<String>,

    /// Bind-mount volumes for the container, in Docker syntax —
    /// `"/host:/container"` or `"/host:/container:ro"`. The YAML key is
    /// ShinyProxy's **`container-volumes`** (a list of such strings); the
    /// bare `volumes` is kept as a deserialize alias so older Ruscker
    /// configs still parse. Using the wrong key was why a real ShinyProxy
    /// import silently dropped every mount. The local Docker backend maps
    /// these to `HostConfig.binds`. Bind-mounting host paths is powerful
    /// and admin-only — see SECURITY.md.
    #[serde(rename = "container-volumes", alias = "volumes", default)]
    pub volumes: Option<Vec<String>>,

    /// Environment variables injected into the container, as a map of
    /// `NAME: value` (ShinyProxy `container-env`). Values flow through
    /// the same `${VAR}` interpolation as the rest of the YAML, so
    /// secrets stay out of the file (`container-env: { DB_PASS:
    /// "${DB_PASSWORD}" }`). The local Docker backend passes these as
    /// `Config.Env` (`NAME=value`). A `BTreeMap` so the resulting env
    /// list is deterministically ordered.
    #[serde(rename = "container-env", default)]
    pub container_env: Option<BTreeMap<String, String>>,

    /// Override the container's command (ShinyProxy `container-cmd`),
    /// as an argv list (`["R", "-e", "..."]`). Maps to Docker
    /// `Config.Cmd`. `None` ⇒ the image's baked `CMD` is used.
    #[serde(rename = "container-cmd", default)]
    pub container_cmd: Option<Vec<String>>,

    /// Docker network to attach this spec's containers to (Ruscker
    /// extension). The local Docker backend sets `HostConfig.network_mode`
    /// and **creates the network** (a plain user-defined bridge) if it
    /// doesn't exist yet. `None`/whitespace ⇒ the daemon's default bridge.
    /// Use it to isolate Ruscker's app containers on their own L2 segment
    /// (e.g. `container-network: ruscker_net`) — the ShinyProxy analogue
    /// is the per-spec `network-connections` list, which an operator maps
    /// straight to this single field.
    #[serde(rename = "container-network", default)]
    pub container_network: Option<String>,

    /// Extra Docker labels to stamp on the container (ShinyProxy
    /// `labels`), as a `NAME: value` map. Merged onto the container's
    /// labels at spawn; Ruscker's own `ruscker.*` labels always win on a
    /// key collision (the registry / reconcile / disk panel depend on
    /// them). `None`/empty ⇒ only the internal labels. A `BTreeMap` for a
    /// deterministic order.
    #[serde(rename = "labels", default)]
    pub labels: Option<BTreeMap<String, String>>,

    /// Groups allowed to see and reach this app (ShinyProxy
    /// `access-groups`). A spec with neither `access-groups` nor
    /// `access-users` is **open** (visible to everyone, including
    /// anonymous visitors). Otherwise only matching logged-in users —
    /// and admins always — may see it on the landing and reach `/app`.
    #[serde(rename = "access-groups", default)]
    pub access_groups: Option<Vec<String>>,

    /// Individual usernames allowed to see and reach this app
    /// (ShinyProxy `access-users`). See [`Spec::access_groups`].
    #[serde(rename = "access-users", default)]
    pub access_users: Option<Vec<String>>,

    /// Require a fresh user-owned MFA proof before this app is trusted for
    /// access (#1005). The factor belongs to the user and is enrolled once;
    /// this per-app switch only decides whether that proof is required.
    #[serde(rename = "require-mfa")]
    pub require_mfa: Option<bool>,

    /// Maximum age, in days, of the user-owned MFA proof this app trusts
    /// (#1005). `0` deliberately limits trust to the current login session;
    /// values above [`MAX_MFA_VALIDITY_DAYS`] are clamped.
    #[serde(rename = "mfa-validity-days")]
    pub mfa_validity_days: Option<u16>,

    /// Forward the authenticated user's ShinyProxy-compatible identity
    /// headers to this app. Deliberately defaults to `false`, unlike
    /// ShinyProxy: existing apps must opt in before Ruscker discloses a
    /// username or group membership (#1001).
    #[serde(rename = "add-default-http-headers")]
    pub add_default_http_headers: Option<bool>,

    /// Additional authenticated user attributes disclosed to this app.
    /// Ruscker-native and deliberately empty by default. Unknown strings are
    /// retained in the config but ignored by the runtime for forward
    /// compatibility (#1001).
    #[serde(rename = "identity-claims", default)]
    pub identity_claims: Option<Vec<String>>,

    /// Free-form properties consumed by the landing page template.
    /// Common keys: `logo`, `icon`, `type`, `updated`, `state`, `link`.
    #[serde(rename = "template-properties", default)]
    pub template_properties: TemplateProperties,

    // -- Ruscker extensions: spec type --
    /// Spec type. When absent:
    ///
    /// - `App` if `container_image` is set
    /// - `External` otherwise
    ///
    /// Use this field explicitly to mark a containerized API
    /// (`api`), a Streamlit/Dash app, etc.
    #[serde(rename = "type")]
    pub kind_override: Option<SpecKindOverride>,

    /// API-specific configuration. Used when `type: api`.
    pub api: Option<ApiSpec>,

    // -- Ruscker extensions: load balancing --
    /// Minimum number of container replicas to keep running.
    /// Defaults to 1.
    #[serde(rename = "min-replicas")]
    pub min_replicas: Option<u32>,

    /// Maximum number of container replicas to scale up to.
    /// Defaults to the value of `min-replicas` (no auto-scaling).
    #[serde(rename = "max-replicas")]
    pub max_replicas: Option<u32>,

    /// Utilization fraction at which to spawn a new replica.
    /// Defaults to 0.8 (80%).
    #[serde(rename = "scale-up-threshold")]
    pub scale_up_threshold: Option<OrderedFloat<f64>>,

    /// Utilization fraction at which to retire a replica after the
    /// grace period. Defaults to 0.3 (30%).
    #[serde(rename = "scale-down-threshold")]
    pub scale_down_threshold: Option<OrderedFloat<f64>>,

    /// Seconds a replica must remain below `scale-down-threshold` before
    /// being retired. Defaults to 300 (5 minutes).
    #[serde(rename = "scale-down-grace")]
    pub scale_down_grace: Option<u64>,

    /// Seconds to suppress saturation-driven scale-up after this spec
    /// scales down. Prevents an idle replica from being immediately
    /// respawned while another long-lived session keeps the pool saturated.
    /// Defaults to 60; `0` disables the cooldown.
    #[serde(rename = "scale-down-cooldown-secs")]
    pub scale_down_cooldown_secs: Option<u64>,

    /// Seconds to wait for in-flight sessions to drain before killing
    /// a replica being retired. Defaults to 60.
    #[serde(rename = "drain-timeout")]
    pub drain_timeout: Option<u64>,

    /// Routing strategy for distributing new sessions across replicas.
    #[serde(rename = "routing-strategy")]
    pub routing_strategy: Option<RoutingStrategy>,

    /// Maximum concurrent requests handled by a single API replica.
    /// Only meaningful for `type: api`. Defaults to 100.
    #[serde(rename = "concurrent-requests-per-replica")]
    pub concurrent_requests_per_replica: Option<u32>,

    // -- Ruscker extensions: multi-host placement (Phase 6) --
    /// How to place this spec's replicas across `proxy.hosts`:
    /// `spread` (default — distribute for fault isolation) or
    /// `bin-pack` (fill a host before using the next). Only matters
    /// with multiple hosts configured.
    pub placement: Option<Placement>,

    /// Keep replicas of this spec on **distinct** hosts when possible
    /// (anti-affinity). Defaults to `false`. Best-effort: if every
    /// eligible host already runs the spec, placement falls back to the
    /// strategy above rather than refusing to scale.
    #[serde(rename = "anti-affinity")]
    pub anti_affinity: Option<bool>,

    // -- Ruscker extensions: smart routing --
    /// Whether to inject `<base href>` and rewrite root-relative URLs
    /// in HTML responses on the `/app/{spec}` route — the transform
    /// that lets an app whose templates assume they live at `/`
    /// work behind Ruscker's sub-path mount. Defaults to `true`.
    ///
    /// Set `false` when the upstream app honours the smart-routing
    /// headers Ruscker always forwards (`X-Forwarded-Prefix` /
    /// `X-Script-Name`, plus `X-Forwarded-Proto` / `-Host`) and
    /// builds its own base path — then the HTML rewriting is
    /// redundant (and can interfere). Has no effect on `/api/{spec}`
    /// responses, which are never rewritten. Resolved via
    /// [`Spec::effective_inject_base_href`].
    #[serde(rename = "inject-base-href")]
    pub inject_base_href: Option<bool>,
}

/// Loose key-value bag for `template-properties`.
///
/// We don't enforce a schema here — the template renders whatever keys
/// are present. Known keys used by the current landing template are
/// described in `docs/YAML_SCHEMA.md`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TemplateProperties(pub HashMap<String, serde_yaml_ng::Value>);

impl TemplateProperties {
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.as_str())
    }

    /// Set a string property (e.g. reset a card `logo` to a default).
    pub fn set_str(&mut self, key: &str, value: &str) {
        self.0.insert(
            key.to_string(),
            serde_yaml_ng::Value::String(value.to_string()),
        );
    }

    /// Remove a property (e.g. clear a `cover` whose image was deleted).
    pub fn remove(&mut self, key: &str) {
        self.0.remove(key);
    }

    pub fn type_field(&self) -> Option<&str> {
        self.get_str("type")
    }

    pub fn state(&self) -> &str {
        self.get_str("state").unwrap_or("active")
    }

    pub fn is_active(&self) -> bool {
        self.state() == "active"
    }
}

/// Explicit `type:` field. Overrides the auto-detection from
/// `container_image` presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpecKindOverride {
    Shiny,
    /// Generic interactive container app (Jupyter, RStudio, …) that
    /// isn't Shiny specifically. Maps to [`SpecKind::InteractiveApp`].
    App,
    Streamlit,
    Dash,
    Voila,
    Api,
    External,
}

/// Effective spec kind, computed from `kind_override` and the presence
/// of `container_image`. This is what runtime code dispatches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecKind {
    /// A Shiny-style container with WebSocket reactivity. Requires
    /// sticky sessions and container-per-N-users model.
    Shiny,
    /// Streamlit, Dash, Voilà — also WebSocket-based, similar lifecycle.
    InteractiveApp,
    /// Plumber/FastAPI/etc. — HTTP-only, stateless, round-robin-friendly.
    Api,
    /// External link only, no container management.
    External,
}

/// Global default ceiling for auto-scaling a containerized spec when it
/// doesn't set `max-replicas`. Picked so single-seat interactive apps
/// (RStudio/Jupyter/Shiny) serve a handful of concurrent visitors — one
/// container each — out of the box, rather than locking everyone out after
/// the first. Override per spec with `max-replicas`.
pub const DEFAULT_MAX_REPLICAS: u32 = 5;

/// Default post-scale-down cooldown in seconds. With the scaler's default
/// 10-second cadence this preserves the original six-tick window.
pub const DEFAULT_SCALE_DOWN_COOLDOWN_SECS: u64 = 60;

/// Default `seats-per-container` for web-framework specs (Shiny, Streamlit,
/// Dash, Voilà — `SpecKind::Shiny`/`InteractiveApp`). These frameworks
/// serve many concurrent sessions from one process, so packing ~10 per
/// container is far cheaper than one container per user. A **single-user
/// IDE** (RStudio, Jupyter) is the exception — set `seats-per-container: 1`
/// on those so each visitor gets an isolated container (concurrency then
/// comes from `max-replicas`). APIs keep 100.
pub const DEFAULT_SEATS_PER_APP: u32 = 10;

/// Default age, in days, for an MFA proof trusted by a protected app (#1005).
/// Seven days balances proof freshness with avoiding needless prompts when an
/// operator enables MFA without choosing a custom remembered-device window.
pub const DEFAULT_MFA_VALIDITY_DAYS: u16 = 7;

/// Maximum age, in days, for an MFA proof trusted by a protected app (#1005).
/// Bounding remembered-device trust to 30 days prevents a typo from silently
/// creating a much longer security window.
pub const MAX_MFA_VALIDITY_DAYS: u16 = 30;

impl Spec {
    /// Container environment as Docker `NAME=value` strings, sorted for
    /// determinism (the field is a `BTreeMap`). Empty when no
    /// `container-env` is set. Consumed by the backend at spawn time.
    pub fn env_pairs(&self) -> Vec<String> {
        self.container_env
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| format!("{k}={v}")).collect())
            .unwrap_or_default()
    }

    /// Like [`env_pairs`](Self::env_pairs) but with each value's
    /// `${VAR}` resolved at the point of use (spawn).
    ///
    /// `container-env` values are kept as `${VAR}` literals in the
    /// config/DB (#272) — they're only resolved here, right before the
    /// container is created, so an app secret never lands in the DB.
    /// Idempotent: a value with no `${...}` is unchanged.
    ///
    /// Returns the **real cause** when a referenced env var is unset
    /// (`Error::MissingEnvVar { name }`) instead of silently keeping the
    /// `${VAR}` literal (#314). The spawn path propagates this so the
    /// failure names the missing variable, rather than relying on the
    /// backend scanning the final string for a residual `${` — a scan
    /// that would also reject a legitimately-resolved value that happens
    /// to contain the literal `${`. Use this on the spawn path;
    /// `env_pairs` (raw) is for display.
    pub fn resolved_env_pairs(&self) -> crate::error::Result<Vec<String>> {
        self.env_pairs()
            .into_iter()
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) => Ok(format!("{k}={}", crate::env::interpolate_value(v)?)),
                None => Ok(kv),
            })
            .collect()
    }

    /// Compute the effective [`SpecKind`].
    ///
    /// Priority:
    /// 1. Explicit `type:` field if set
    /// 2. Auto: `Shiny` if `container_image` is set, else `External`
    pub fn kind(&self) -> SpecKind {
        match self.kind_override {
            Some(SpecKindOverride::Api) => SpecKind::Api,
            Some(SpecKindOverride::Shiny) => SpecKind::Shiny,
            Some(
                SpecKindOverride::App
                | SpecKindOverride::Streamlit
                | SpecKindOverride::Dash
                | SpecKindOverride::Voila,
            ) => SpecKind::InteractiveApp,
            Some(SpecKindOverride::External) => SpecKind::External,
            None => {
                if self.container_image.is_some() {
                    SpecKind::Shiny
                } else {
                    SpecKind::External
                }
            }
        }
    }

    /// Effective number of seats per container, falling back to a
    /// sensible default per spec kind.
    pub fn effective_seats(&self) -> u32 {
        self.seats_per_container.unwrap_or_else(|| match self.kind() {
            SpecKind::Api => 100,
            SpecKind::Shiny | SpecKind::InteractiveApp => DEFAULT_SEATS_PER_APP,
            SpecKind::External => 0,
        })
    }

    /// Whether this app is **open** — no access list, so visible and
    /// reachable by everyone (including anonymous visitors). True when
    /// both `access-groups` and `access-users` are absent or empty.
    pub fn is_open(&self) -> bool {
        self.access_groups.as_deref().is_none_or(<[String]>::is_empty)
            && self.access_users.as_deref().is_none_or(<[String]>::is_empty)
    }

    /// Whether this app requires a user-owned MFA proof (#1005).
    pub fn effective_require_mfa(&self) -> bool {
        self.require_mfa.unwrap_or(false)
    }

    /// Maximum age, in days, of the MFA proof this app trusts (#1005).
    /// Unset uses seven days, `0` remains session-only, and larger authored
    /// values are capped at the validated 30-day maximum.
    pub fn effective_mfa_validity_days(&self) -> u16 {
        self.mfa_validity_days
            .unwrap_or(DEFAULT_MFA_VALIDITY_DAYS)
            .min(MAX_MFA_VALIDITY_DAYS)
    }

    /// Whether authenticated identity headers are disclosed to this app.
    ///
    /// ShinyProxy defaults this field to `true`; Ruscker defaults it to
    /// `false` so an existing registered app never starts receiving user
    /// identity merely because the server was upgraded (#1001).
    pub fn effective_add_default_http_headers(&self) -> bool {
        self.add_default_http_headers.unwrap_or(false)
    }

    /// Recognized additional identity claims this app opted in to receive.
    ///
    /// Unknown names are ignored instead of rejecting the whole config. This
    /// lets hand-edited/imported configs carry claims introduced by a newer
    /// Ruscker version without breaking startup.
    pub fn effective_identity_claims(&self) -> Vec<IdentityClaim> {
        let mut claims = Vec::new();
        for name in self.identity_claims.as_deref().unwrap_or_default() {
            let claim = match name.trim() {
                "email" => IdentityClaim::Email,
                "setor" => IdentityClaim::Setor,
                "roles" => IdentityClaim::Roles,
                _ => continue,
            };
            if !claims.contains(&claim) {
                claims.push(claim);
            }
        }
        claims
    }

    /// Decorative "requires login" padlock (#839). Purely informational:
    /// the operator flags an app whose **own** internal auth gates access
    /// (e.g. a Shiny app with its own login screen), so the card shows a
    /// closed lock even though Ruscker itself doesn't restrict it. Stored
    /// as `template-properties.locked`, completely independent of
    /// `access-groups`/`access-users` — it does NOT touch the `/app`
    /// enforcement guard or the landing visibility filter (both key off
    /// `access_allows`), only the card's lock icon + the public/restricted
    /// filter chip. So a `locked` app stays visible to everyone and
    /// reachable through the proxy; the wrapped app decides who gets in.
    pub fn shows_lock_badge(&self) -> bool {
        matches!(
            self.template_properties.get_str("locked"),
            Some("true" | "on" | "1" | "yes")
        )
    }

    /// Whether a viewer may see and reach this app (Phase 8 per-app
    /// access). Pure rule, shared by the landing filter and the `/app`
    /// /`/api` enforcement guard so they can't drift:
    ///
    /// - **open** spec → always;
    /// - **admin** (`is_admin`) → always;
    /// - **logged-in** user → their `username` is in `access-users`, or
    ///   any of their `groups` is in `access-groups`;
    /// - **anonymous** (`username: None`) → only open specs.
    pub fn access_allows(&self, is_admin: bool, username: Option<&str>, groups: &[String]) -> bool {
        if is_admin || self.is_open() {
            return true;
        }
        if let Some(name) = username {
            if self
                .access_users
                .as_deref()
                .is_some_and(|us| us.iter().any(|u| u == name))
            {
                return true;
            }
        }
        self.access_groups
            .as_deref()
            .is_some_and(|gs| gs.iter().any(|g| groups.iter().any(|h| h == g)))
    }

    /// Whether this app is highlighted in the landing's "Featured"
    /// carousel (#506). `None`/`false` ⇒ normal card.
    pub fn is_featured(&self) -> bool {
        self.featured.unwrap_or(false)
    }

    /// Effective minimum replicas. Defaults to **0 (cold-start, spawn on
    /// demand)** when unset — matching ShinyProxy / Shiny Server Free,
    /// which never pre-warm: the container starts when the first visitor
    /// arrives (the splash) and the scaler reaps it once idle. An app you
    /// want kept hot sets `min-replicas: 1` (or more) explicitly. This is
    /// the sane default for a multi-app portal — defaulting to 1 used to
    /// pre-spawn *every* app at boot, which is surprising and heavy when
    /// hosting many apps (e.g. a 24-spec ShinyProxy import). `External`
    /// specs have no container, so 0 is also correct for them.
    pub fn effective_min_replicas(&self) -> u32 {
        self.min_replicas.unwrap_or(0)
    }

    /// Effective maximum replicas. When unset, a containerized spec
    /// defaults to [`DEFAULT_MAX_REPLICAS`] (but never below `min-replicas`),
    /// so apps auto-scale to a few independent containers out of the box —
    /// e.g. a single-seat RStudio/Jupyter then serves up to that many
    /// concurrent visitors, one container each, instead of locking everyone
    /// after the first. The floor also keeps a cold-start app
    /// (`min-replicas: 0`, `max-replicas` unset) from resolving to `max = 0`,
    /// which would make `spawn_one`'s `live >= max` cap refuse to ever start
    /// a container. `External` specs have no container, so they stay at 0.
    /// Set `max-replicas` explicitly to raise or lower this per spec.
    pub fn effective_max_replicas(&self) -> u32 {
        self.max_replicas.unwrap_or_else(|| match self.kind() {
            SpecKind::External => 0,
            _ => self.effective_min_replicas().max(DEFAULT_MAX_REPLICAS),
        })
    }

    /// Hard lifetime cap in **seconds** (`max-lifetime` is authored in
    /// minutes), or `None` when unset. A replica older than this is
    /// recycled by the scaler even while sessions are active (#334).
    pub fn effective_max_lifetime_secs(&self) -> Option<i64> {
        self.max_lifetime.map(|m| (m as i64).saturating_mul(60))
    }

    /// Soft lifetime cap in **seconds** (`container-lifetime` is authored
    /// in minutes), or `None` when unset. A replica older than this is
    /// recycled by the scaler once it goes idle (no active sessions) —
    /// "preferred for replacement during natural turnover" (#334).
    pub fn effective_container_lifetime_secs(&self) -> Option<i64> {
        self.container_lifetime.map(|m| (m as i64).saturating_mul(60))
    }

    /// Grace window, in **seconds**, granted to in-flight sessions on a
    /// replica being force-retired (the hard `max-lifetime` recycle)
    /// before it's killed anyway. Default 60 (#335). A busy replica past
    /// its hard cap isn't killed until it either goes idle or this window
    /// elapses; an idle one is reaped at once.
    pub fn effective_drain_timeout_secs(&self) -> i64 {
        self.drain_timeout.map(|s| s as i64).unwrap_or(60)
    }

    /// Pool-utilization fraction above which the scaler adds a replica,
    /// or `None` to keep the default "scale up only when every replica is
    /// fully saturated" rule (#333). Opt-in: setting it makes scale-up
    /// react before the pool is 100% full (useful for multi-seat specs).
    pub fn effective_scale_up_threshold(&self) -> Option<f64> {
        self.scale_up_threshold.map(|f| f.0)
    }

    /// Pool-utilization fraction below which the scaler is allowed to
    /// retire an idle replica, or `None` to keep the default "retire any
    /// idle replica past its grace" rule (#333). Opt-in: setting it makes
    /// scale-down more conservative — it holds idle replicas while the
    /// pool is still moderately utilized.
    pub fn effective_scale_down_threshold(&self) -> Option<f64> {
        self.scale_down_threshold.map(|f| f.0)
    }

    /// Post-scale-down window during which saturation-driven scale-up is
    /// suppressed for this spec. Default 60 seconds; `0` opts out (#936).
    pub fn effective_scale_down_cooldown_secs(&self) -> u64 {
        self.scale_down_cooldown_secs
            .unwrap_or(DEFAULT_SCALE_DOWN_COOLDOWN_SECS)
    }

    /// Whether a signed-in user's sticky sessions on this spec should be
    /// ended immediately when they log out, instead of waiting for the
    /// heartbeat sweep (#337). Default `false`.
    pub fn effective_stop_on_logout(&self) -> bool {
        self.stop_on_logout.unwrap_or(false)
    }

    /// Per-replica concurrent-request cap for API specs (#336). API
    /// replicas have no sticky sessions, so the scaler meters their
    /// capacity by in-flight requests against this cap instead of seats.
    /// Default 100 (matches the API `seats-per-container` default).
    pub fn effective_concurrent_requests_per_replica(&self) -> u32 {
        self.concurrent_requests_per_replica.unwrap_or(100)
    }

    /// Multi-host placement strategy (default [`Placement::Spread`]).
    pub fn effective_placement(&self) -> Placement {
        self.placement.unwrap_or_default()
    }

    /// Whether replicas should prefer distinct hosts (default false).
    pub fn effective_anti_affinity(&self) -> bool {
        self.anti_affinity.unwrap_or(false)
    }

    /// The Docker network to attach this spec's containers to, trimmed.
    /// `None` or an all-whitespace value ⇒ the daemon's default bridge
    /// (the backend leaves `network_mode` unset).
    pub fn effective_container_network(&self) -> Option<&str> {
        self.container_network
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Extra container labels (`labels`) as cleaned `(key, value)`
    /// pairs — keys trimmed, empty keys dropped. Empty when unset.
    /// Ruscker's internal `ruscker.*` labels are applied separately by
    /// the backend and win on a key collision.
    pub fn effective_labels(&self) -> Vec<(String, String)> {
        self.labels
            .as_ref()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        let k = k.trim();
                        (!k.is_empty()).then(|| (k.to_string(), v.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Effective routing strategy.
    pub fn effective_routing(&self) -> RoutingStrategy {
        self.routing_strategy.unwrap_or_else(|| match self.kind() {
            SpecKind::Api => RoutingStrategy::RoundRobin,
            _ => RoutingStrategy::LeastConnections,
        })
    }

    /// Does this spec need sticky session affinity?
    pub fn needs_sticky_sessions(&self) -> bool {
        matches!(
            self.kind(),
            SpecKind::Shiny | SpecKind::InteractiveApp
        )
    }

    /// Parsed memory hard limit in bytes, or `None` if the spec
    /// didn't set one. A malformed value (e.g. `"500frogs"`)
    /// also yields `None` — the validator catches that at
    /// load time; downstream callers can safely treat parse
    /// failure as "no limit".
    pub fn effective_memory_limit_bytes(&self) -> Option<i64> {
        self.container_memory_limit
            .as_deref()
            .and_then(parse_memory_string)
    }

    /// Parsed memory soft request in bytes (Docker's
    /// `memory_reservation`), or `None`.
    pub fn effective_memory_request_bytes(&self) -> Option<i64> {
        self.container_memory_request
            .as_deref()
            .and_then(parse_memory_string)
    }

    /// Effective max request-body size in bytes for this spec's
    /// proxied requests: the spec's own `max-body-size` if set,
    /// otherwise the `global` default (already parsed from
    /// `proxy.max-body-size`). A malformed spec value falls back to
    /// the global — the validator flags the typo separately.
    /// `None` means no limit.
    pub fn effective_max_body_bytes(&self, global: Option<i64>) -> Option<i64> {
        self.max_body_size
            .as_deref()
            .and_then(parse_memory_string)
            .or(global)
    }

    /// Whether the `/app/{spec}` HTML transform (`<base href>` +
    /// root-relative URL rewriting) runs for this spec. Defaults to
    /// `true` — the historical behaviour, safe for apps that don't
    /// understand the forwarded-prefix headers. Operators opt out
    /// per spec once the upstream self-configures from
    /// `X-Forwarded-Prefix`.
    pub fn effective_inject_base_href(&self) -> bool {
        self.inject_base_href.unwrap_or(true)
    }

    /// The port to forward to **inside** the container, or `None` to
    /// let the backend use its default (3838, the Shiny Server port).
    ///
    /// Precedence: explicit `container-port` (or ShinyProxy `port`) →
    /// `api.port` → the declared framework's well-known port
    /// (`type: streamlit` → 8501, `dash` → 8050, `voila` → 8866) → a
    /// per-kind default (8080 for APIs) → `None` (backend default).
    /// Centralises what the proxy + scaler used to resolve by hand.
    ///
    /// The framework defaults exist because `kind()` collapses those
    /// overrides into [`SpecKind::InteractiveApp`]: without them, a
    /// `type: streamlit` spec with no `container-port` silently
    /// forwarded to Shiny's 3838 and the app was unreachable (#743) —
    /// the ports are the very ones the `container-port` doc cites.
    pub fn effective_inner_port(&self) -> Option<u16> {
        self.container_port
            .or_else(|| self.api.as_ref().and_then(|a| a.port))
            .or(match self.kind_override {
                Some(SpecKindOverride::Streamlit) => Some(8501),
                Some(SpecKindOverride::Dash) => Some(8050),
                Some(SpecKindOverride::Voila) => Some(8866),
                _ => None,
            })
            .or_else(|| match self.kind() {
                SpecKind::Api => Some(8080),
                _ => None,
            })
    }
}

/// Parse Docker-style memory strings: `"512"` (bytes), `"512m"`,
/// `"1g"`, `"1.5G"`. Suffix is single-letter ASCII, case-
/// insensitive: `b` = bytes, `k` = KiB (1024), `m` = MiB,
/// `g` = GiB. Returns `None` on any parse failure or negative
/// result.
///
/// We deliberately use binary (1024-based) units to match the
/// ShinyProxy / Docker convention. Operators who type `512m`
/// expect ~512 MiB, not ~512 MB.
/// Whether `s` parses as a Docker-style memory size (`"512m"`, `"1.5g"`,
/// plain bytes). Public so the admin form can validate the field with
/// the same rules the runtime uses, instead of silently accepting a
/// typo like `512mb`.
pub fn is_valid_memory_size(s: &str) -> bool {
    parse_memory_string(s).is_some()
}

fn parse_memory_string(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let last = s.chars().last()?;
    let (num_part, multiplier) = match last.to_ascii_lowercase() {
        'b' => (&s[..s.len() - 1], 1_i64),
        'k' => (&s[..s.len() - 1], 1024_i64),
        'm' => (&s[..s.len() - 1], 1024_i64 * 1024),
        'g' => (&s[..s.len() - 1], 1024_i64 * 1024 * 1024),
        'a'..='z' => return None, // unknown suffix
        _ => (s, 1_i64),           // plain bytes, no suffix
    };
    let n: f64 = num_part.trim().parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    // Multiply in f64 then cast — handles "1.5g" cleanly.
    let bytes = (n * multiplier as f64) as i64;
    Some(bytes).filter(|&b| b >= 0)
}

#[cfg(test)]
mod parse_memory_tests {
    use super::parse_memory_string;

    #[test]
    fn plain_bytes() {
        assert_eq!(parse_memory_string("1024"), Some(1024));
        assert_eq!(parse_memory_string("0"), Some(0));
    }

    #[test]
    fn kilo_mega_giga_binary() {
        assert_eq!(parse_memory_string("1k"), Some(1024));
        assert_eq!(parse_memory_string("1m"), Some(1024 * 1024));
        assert_eq!(parse_memory_string("1g"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_memory_string("512m"), Some(512 * 1024 * 1024));
    }

    #[test]
    fn case_insensitive_suffix() {
        assert_eq!(parse_memory_string("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_memory_string("256M"), Some(256 * 1024 * 1024));
    }

    #[test]
    fn fractional_values() {
        assert_eq!(parse_memory_string("1.5g"), Some(1610612736)); // 1.5 * 1024^3
        assert_eq!(parse_memory_string("0.5m"), Some(524288));
    }

    #[test]
    fn explicit_byte_suffix() {
        assert_eq!(parse_memory_string("100b"), Some(100));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_memory_string(""), None);
        assert_eq!(parse_memory_string("abc"), None);
        assert_eq!(parse_memory_string("500frogs"), None);
        assert_eq!(parse_memory_string("-1g"), None);
        assert_eq!(parse_memory_string("1.5x"), None); // unknown suffix
    }

    #[test]
    fn whitespace_tolerated() {
        assert_eq!(parse_memory_string("  512m  "), Some(512 * 1024 * 1024));
    }

    #[test]
    fn metrics_interval_defaults_to_5s_else_honors_config() {
        // Unset / 0 ⇒ 5 s default. (`Proxy` lives in the parent module;
        // this test mod only imports `parse_memory_string`.)
        assert_eq!(super::Proxy::default().effective_metrics_interval_secs(), 5);
        // `proxy.metrics-interval: 12` is honored.
        let cfg = crate::Config::from_yaml("proxy:\n  metrics-interval: 12\n").unwrap();
        assert_eq!(cfg.proxy.metrics_interval_secs, 12);
        assert_eq!(cfg.proxy.effective_metrics_interval_secs(), 12);
    }
}

#[cfg(test)]
mod max_body_size_tests {
    use super::*;

    fn spec_with_max(max: Option<&str>) -> Spec {
        let mut s: Spec =
            serde_yaml_ng::from_str("id: x\ncontainer-image: a:1\n").expect("parse");
        s.max_body_size = max.map(|m| m.to_string());
        s
    }

    #[test]
    fn spec_override_wins_over_global() {
        let s = spec_with_max(Some("10m"));
        assert_eq!(
            s.effective_max_body_bytes(Some(1024)),
            Some(10 * 1024 * 1024)
        );
    }

    #[test]
    fn lifetime_caps_convert_minutes_to_seconds() {
        // #334: both fields are authored in minutes; the scaler wants
        // seconds. Unset ⇒ None (no cap).
        let s: Spec = serde_yaml_ng::from_str(
            "id: x\ncontainer-image: a:1\nmax-lifetime: 60\ncontainer-lifetime: 30\n",
        )
        .expect("parse");
        assert_eq!(s.effective_max_lifetime_secs(), Some(3600));
        assert_eq!(s.effective_container_lifetime_secs(), Some(1800));

        let none: Spec =
            serde_yaml_ng::from_str("id: y\ncontainer-image: a:1\n").expect("parse");
        assert_eq!(none.effective_max_lifetime_secs(), None);
        assert_eq!(none.effective_container_lifetime_secs(), None);
    }

    #[test]
    fn volumes_parse_from_shinyproxy_container_volumes_key() {
        // Real ShinyProxy configs author bind mounts under
        // `container-volumes`; a bare `volumes` was never the SP key, so
        // an import silently dropped every mount. Accept the SP key, and
        // keep `volumes` as a back-compat alias.
        let sp: Spec = serde_yaml_ng::from_str(
            "id: x\ncontainer-image: a:1\ncontainer-volumes:\n  - /srv/data:/data\n  - /srv/www:/www:ro\n",
        )
        .expect("parse");
        assert_eq!(
            sp.volumes,
            Some(vec!["/srv/data:/data".into(), "/srv/www:/www:ro".into()])
        );

        let legacy: Spec = serde_yaml_ng::from_str(
            "id: y\ncontainer-image: a:1\nvolumes:\n  - /srv/old:/old\n",
        )
        .expect("parse");
        assert_eq!(legacy.volumes, Some(vec!["/srv/old:/old".into()]));
    }

    #[test]
    fn stop_on_logout_defaults_false() {
        // #337: default false; explicit true honoured.
        let off: Spec =
            serde_yaml_ng::from_str("id: a\ncontainer-image: x:1\n").expect("parse");
        assert!(!off.effective_stop_on_logout());
        let on: Spec =
            serde_yaml_ng::from_str("id: b\ncontainer-image: x:1\nstop-on-logout: true\n")
                .expect("parse");
        assert!(on.effective_stop_on_logout());
    }

    #[test]
    fn falls_back_to_global_when_spec_unset() {
        let s = spec_with_max(None);
        assert_eq!(s.effective_max_body_bytes(Some(2048)), Some(2048));
    }

    #[test]
    fn none_when_neither_set() {
        let s = spec_with_max(None);
        assert_eq!(s.effective_max_body_bytes(None), None);
    }

    #[test]
    fn malformed_spec_value_falls_back_to_global() {
        // A typo in the spec value isn't a hard error — it falls
        // back to the global default (and is flagged by validate).
        let s = spec_with_max(Some("500frogs"));
        assert_eq!(s.effective_max_body_bytes(Some(4096)), Some(4096));
    }

    #[test]
    fn proxy_global_parses() {
        let cfg: Config =
            serde_yaml_ng::from_str("proxy:\n  max-body-size: 1g\n").expect("parse");
        assert_eq!(cfg.proxy.max_body_bytes(), Some(1024 * 1024 * 1024));
    }

    #[test]
    fn proxy_global_malformed_is_none() {
        let cfg: Config =
            serde_yaml_ng::from_str("proxy:\n  max-body-size: huge\n").expect("parse");
        assert_eq!(cfg.proxy.max_body_bytes(), None);
        // ...but the field round-trips so the validator can flag it.
        assert_eq!(cfg.proxy.max_body_size.as_deref(), Some("huge"));
    }
}

#[cfg(test)]
mod parse_rate_limit_tests {
    use super::{parse_rate_limit, RatePolicy};
    use std::time::Duration;

    #[test]
    fn canonical_forms() {
        assert_eq!(
            parse_rate_limit("100/min"),
            Some(RatePolicy {
                max: 100,
                window: Duration::from_secs(60)
            })
        );
        assert_eq!(
            parse_rate_limit("5/s"),
            Some(RatePolicy {
                max: 5,
                window: Duration::from_secs(1)
            })
        );
        assert_eq!(
            parse_rate_limit("1000/hour"),
            Some(RatePolicy {
                max: 1000,
                window: Duration::from_secs(3600)
            })
        );
    }

    #[test]
    fn unit_aliases_and_case() {
        for unit in ["s", "sec", "secs", "second", "seconds", "S", "SEC"] {
            assert_eq!(
                parse_rate_limit(&format!("3/{unit}")).map(|p| p.window),
                Some(Duration::from_secs(1)),
                "unit `{unit}`"
            );
        }
        for unit in ["m", "min", "mins", "minute", "minutes", "Min"] {
            assert_eq!(
                parse_rate_limit(&format!("3/{unit}")).map(|p| p.window),
                Some(Duration::from_secs(60)),
                "unit `{unit}`"
            );
        }
        for unit in ["h", "hr", "hrs", "hour", "hours", "HOUR"] {
            assert_eq!(
                parse_rate_limit(&format!("3/{unit}")).map(|p| p.window),
                Some(Duration::from_secs(3600)),
                "unit `{unit}`"
            );
        }
    }

    #[test]
    fn whitespace_tolerated() {
        assert_eq!(
            parse_rate_limit("  100 / min  "),
            Some(RatePolicy {
                max: 100,
                window: Duration::from_secs(60)
            })
        );
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_rate_limit(""), None);
        assert_eq!(parse_rate_limit("100"), None); // no unit
        assert_eq!(parse_rate_limit("/min"), None); // no count
        assert_eq!(parse_rate_limit("0/min"), None); // zero is not a limit
        assert_eq!(parse_rate_limit("-5/min"), None); // negative
        assert_eq!(parse_rate_limit("ten/min"), None); // non-numeric
        assert_eq!(parse_rate_limit("100/fortnight"), None); // unknown unit
        assert_eq!(parse_rate_limit("100/"), None); // empty unit
    }
}

/// Configuration block for `type: api` specs (Plumber, FastAPI, etc.).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiSpec {
    /// Container port the API listens on. Defaults to 8080.
    pub port: Option<u16>,

    /// Path where auto-generated OpenAPI docs live. Defaults to
    /// `/__docs__`. Used by the landing page to link to the docs UI.
    #[serde(rename = "docs-path")]
    pub docs_path: Option<String>,

    /// Path to hit for readiness checks before adding the replica to
    /// the pool. Defaults to `/__healthz__`.
    #[serde(rename = "health-path")]
    pub health_path: Option<String>,

    /// Rate limit applied at the proxy layer, e.g. `100/min`.
    /// `None` disables limiting.
    #[serde(rename = "rate-limit")]
    pub rate_limit: Option<String>,

    /// Whether to add permissive CORS headers. Defaults to false.
    pub cors: bool,
}

impl ApiSpec {
    /// Parsed `rate-limit` policy, or `None` if unset or malformed.
    ///
    /// Returning `None` for a malformed value means the proxy
    /// silently applies *no* limit rather than failing the request;
    /// the operator is told about the typo separately via
    /// [`crate::validate`] (`Warning::InvalidRateLimit`), which is
    /// the right place to surface authoring mistakes.
    pub fn rate_policy(&self) -> Option<RatePolicy> {
        self.rate_limit.as_deref().and_then(parse_rate_limit)
    }
}

/// A parsed proxy-side rate limit: at most `max` requests per
/// `window`. Produced from the `api.rate-limit` string (e.g.
/// `100/min`) by [`parse_rate_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RatePolicy {
    /// Maximum number of requests allowed within `window`.
    pub max: u32,
    /// The sliding window the `max` count applies over.
    pub window: std::time::Duration,
}

/// Parse a `"N/unit"` rate-limit string into a [`RatePolicy`].
///
/// The format mirrors what operators expect from API gateways:
/// a positive integer, a slash, and a time unit. Accepted units
/// (case-insensitive, with common aliases):
///
/// - `s`, `sec`, `secs`, `second`, `seconds`
/// - `m`, `min`, `mins`, `minute`, `minutes`
/// - `h`, `hr`, `hrs`, `hour`, `hours`
///
/// Whitespace around each part is tolerated (`"100 / min"` works).
/// Returns `None` for anything malformed — an empty count, a zero
/// or negative count, an unknown unit, or a missing slash — so the
/// caller can treat "no valid limit" uniformly. The validator
/// re-checks and warns so the operator learns about the typo.
pub fn parse_rate_limit(raw: &str) -> Option<RatePolicy> {
    use std::time::Duration;
    let (count, unit) = raw.split_once('/')?;
    let max: u32 = count.trim().parse().ok()?;
    if max == 0 {
        return None;
    }
    let window = match unit.trim().to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => Duration::from_secs(1),
        "m" | "min" | "mins" | "minute" | "minutes" => Duration::from_secs(60),
        "h" | "hr" | "hrs" | "hour" | "hours" => Duration::from_secs(3600),
        _ => return None,
    };
    Some(RatePolicy { max, window })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutingStrategy {
    /// Pick the replica with the most available capacity. Best default
    /// for Shiny/interactive apps with seat limits.
    LeastConnections,
    /// Cycle through replicas evenly. Good for stateless APIs.
    RoundRobin,
    /// Random pick weighted by remaining capacity.
    WeightedRandom,
    /// Pick based on actual CPU/memory utilization (requires metrics).
    ResourceAware,
}

/// How to place a spec's replicas across multiple Docker hosts
/// (Phase 6). Default [`Placement::Spread`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// Distribute replicas across hosts (weighted by `host.weight`) for
    /// fault isolation. The default.
    #[default]
    Spread,
    /// Fill one host before using the next (better density / cost).
    BinPack,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Logging {
    pub file: Option<LoggingFile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingFile {
    pub name: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_path_canonicalizes() {
        assert_eq!(normalize_base_path(""), "");
        assert_eq!(normalize_base_path("/"), "");
        assert_eq!(normalize_base_path("   "), "");
        assert_eq!(normalize_base_path("box"), "/box");
        assert_eq!(normalize_base_path("/box"), "/box");
        assert_eq!(normalize_base_path("/box/"), "/box");
        assert_eq!(normalize_base_path("  box/  "), "/box");
        assert_eq!(normalize_base_path("a/b"), "/a/b");
    }

    #[test]
    fn server_resolves_base_path_flat_then_servlet() {
        let flat = Server {
            context_path: Some("/box/".into()),
            ..Default::default()
        };
        assert_eq!(flat.effective_base_path(), "/box");
        let nested = Server {
            flat_servlet_context_path: Some("portal".into()),
            ..Default::default()
        };
        assert_eq!(nested.effective_base_path(), "/portal");
        // Flat wins when both present.
        let both = Server {
            context_path: Some("/a".into()),
            flat_servlet_context_path: Some("/b".into()),
            ..Default::default()
        };
        assert_eq!(both.effective_base_path(), "/a");
        assert_eq!(Server::default().effective_base_path(), "");
    }

    /// Activity retention: 180 days unless set, and `0` turns the purge off.
    #[test]
    fn initial_password_validity_defaults_to_72_hours_and_zero_disables() {
        assert_eq!(Server::default().effective_initial_password_validity_hours(), 72);
        let cfg = Config::from_yaml("server:\n  initial-password-validity-hours: 24\nproxy:\n  specs: []\n").unwrap();
        assert_eq!(cfg.server.effective_initial_password_validity_hours(), 24);
        let cfg = Config::from_yaml("server:\n  initial-password-validity-hours: 0\nproxy:\n  specs: []\n").unwrap();
        assert_eq!(cfg.server.effective_initial_password_validity_hours(), 0);
    }

    #[test]
    fn activity_retention_defaults_to_180_days_and_zero_disables() {
        assert_eq!(Server::default().effective_activity_retention_days(), 180);
        let cfg = Config::from_yaml("server:\n  activity-retention-days: 30\nproxy:\n  specs: []\n").unwrap();
        assert_eq!(cfg.server.effective_activity_retention_days(), 30);
        let cfg = Config::from_yaml("server:\n  activity-retention-days: 0\nproxy:\n  specs: []\n").unwrap();
        assert_eq!(cfg.server.effective_activity_retention_days(), 0);
    }

    /// The OIDC provider is on only with the switch AND a usable issuer;
    /// anything else reads as "the provider does not exist".
    #[test]
    fn oidc_issuer_requires_the_switch_and_a_sound_url() {
        let server = |enabled: bool, issuer: Option<&str>| Server {
            oidc_provider: Some(OidcProvider {
                enabled,
                issuer: issuer.map(str::to_string),
            }),
            ..Default::default()
        };
        // Off by default, and off without the switch even with an issuer.
        assert_eq!(Server::default().oidc_issuer(), None);
        assert_eq!(server(false, Some("https://p.example")).oidc_issuer(), None);
        // Enabled but unusable ⇒ still off (never half-working).
        assert_eq!(server(true, None).oidc_issuer(), None);
        for bad in [
            "",
            "p.example",
            "http://p.example",          // plain http off loopback
            "http://localhost.evil.example",
            "https://p.example/?x=1",
            "https://p.example/#f",
            "https://user@p.example",
            "https://p.example/a b",
            "https://",
            "ftp://p.example",
            "HTTPS://p.example",                  // scheme is lowercase
            "http://localhost:80.evil.example",   // port must be digits
            "https://p.example:abc",
            "https://p.example:",
            "https://p.example:123456",
            "http://[::1]evil.example",           // junk after the bracket
            "https://[garbage]",
            "https://[::1",
            "https://p.example/a/../b",
            "https://p.example/./b",
            "https://p.example//box",
            "https://p.example/%2e%2e/x",
            "https://p_x.example",
        ] {
            assert_eq!(server(true, Some(bad)).oidc_issuer(), None, "{bad:?}");
        }
        // Canonical form: trimmed, no trailing slash, subpath kept.
        assert_eq!(
            server(true, Some(" https://p.example/box/ ")).oidc_issuer().as_deref(),
            Some("https://p.example/box")
        );
        for ok in ["http://localhost:8090", "http://127.0.0.1:8090/box", "http://[::1]:8090"] {
            assert_eq!(server(true, Some(ok)).oidc_issuer().as_deref(), Some(ok));
        }
        assert_eq!(
            server(true, Some("https://p.example:8443/a/b")).oidc_issuer().as_deref(),
            Some("https://p.example:8443/a/b")
        );
        // The path part, in base-path shape.
        assert_eq!(issuer_path("https://p.example"), "");
        assert_eq!(issuer_path("https://p.example:8443/box"), "/box");
        assert_eq!(issuer_path("http://[::1]:8090/a/b"), "/a/b");
        // And it parses from YAML under the documented key.
        let cfg = Config::from_yaml(
            "server:\n  oidc-provider:\n    enabled: true\n    issuer: https://p.example\nproxy:\n  specs: []\n",
        )
        .unwrap();
        assert_eq!(cfg.server.oidc_issuer().as_deref(), Some("https://p.example"));
    }

    /// `server.timezone` resolves to an IANA zone, and every way of NOT
    /// naming one lands on UTC — the historical default, so an upgrade
    /// can't move a production schedule's firing time (#1042).
    #[test]
    fn server_timezone_falls_back_to_utc() {
        let named = Server {
            timezone: Some("America/Recife".into()),
            ..Default::default()
        };
        assert_eq!(named.effective_timezone(), chrono_tz::America::Recife);

        assert_eq!(Server::default().effective_timezone(), chrono_tz::UTC);
        for absent in ["", "   ", "BRT", "Mars/Olympus_Mons"] {
            let s = Server {
                timezone: Some(absent.into()),
                ..Default::default()
            };
            assert_eq!(
                s.effective_timezone(),
                chrono_tz::UTC,
                "`{absent}` must degrade to UTC, not panic"
            );
        }
        // Surrounding whitespace is an editing artefact, not a new zone.
        let padded = Server {
            timezone: Some("  America/Recife  ".into()),
            ..Default::default()
        };
        assert_eq!(padded.effective_timezone(), chrono_tz::America::Recife);
    }

    #[test]
    fn server_timezone_parses_from_yaml() {
        let cfg: Config = serde_yaml_ng::from_str(
            "server:\n  timezone: America/Recife\nproxy:\n  specs: []\n",
        )
        .expect("parse");
        assert_eq!(
            cfg.server.effective_timezone(),
            chrono_tz::America::Recife
        );
    }

    #[test]
    fn parses_minimal_config() {
        let yaml = r#"
proxy:
  title: Test
  specs:
    - id: hello
      display-name: Hello
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(config.proxy.title, "Test");
        assert_eq!(config.proxy.specs.len(), 1);
        assert_eq!(config.proxy.specs[0].id, "hello");
    }

    #[test]
    fn scale_down_cooldown_defaults_parses_and_allows_zero() {
        let yaml = r#"
proxy:
  specs:
    - id: default
      container-image: nginx
    - id: tuned
      container-image: nginx
      scale-down-cooldown-secs: 25
    - id: disabled
      container-image: nginx
      scale-down-cooldown-secs: 0
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let specs = &config.proxy.specs;
        assert_eq!(
            specs[0].effective_scale_down_cooldown_secs(),
            DEFAULT_SCALE_DOWN_COOLDOWN_SECS
        );
        assert_eq!(specs[1].scale_down_cooldown_secs, Some(25));
        assert_eq!(specs[1].effective_scale_down_cooldown_secs(), 25);
        assert_eq!(specs[2].effective_scale_down_cooldown_secs(), 0);
    }

    #[test]
    fn cold_start_spec_still_scales_to_one() {
        // A cold-start app sets `min-replicas: 0` (don't pre-spawn) and
        // usually leaves `max-replicas` unset. effective-max must NOT
        // resolve to 0 — that would make the on-demand spawn a no-op
        // (`spawn_one`'s `live >= max` cap) and hang the cold-start splash
        // forever. A containerized spec floors at the global default.
        let yaml = "proxy:\n  specs:\n    - id: cold\n      container-image: nginx:alpine\n      min-replicas: 0\n";
        let spec = &serde_yaml_ng::from_str::<Config>(yaml).unwrap().proxy.specs[0];
        assert_eq!(spec.effective_min_replicas(), 0, "cold start: no pre-spawn");
        assert_eq!(
            spec.effective_max_replicas(),
            DEFAULT_MAX_REPLICAS,
            "but can scale on demand up to the global default"
        );

        // Default ceiling when nothing is set, and an explicit max is still
        // honoured. With `min-replicas` unset the default is now 0 (cold
        // start) — we never pre-spawn an app the operator didn't ask to
        // keep hot, matching ShinyProxy. It still scales on demand.
        let dflt = "proxy:\n  specs:\n    - id: d\n      container-image: nginx\n";
        let s = &serde_yaml_ng::from_str::<Config>(dflt).unwrap().proxy.specs[0];
        assert_eq!(
            s.effective_min_replicas(),
            0,
            "unset min-replicas defaults to cold-start, not pre-warm"
        );
        assert_eq!(s.effective_max_replicas(), DEFAULT_MAX_REPLICAS);
        let cap = "proxy:\n  specs:\n    - id: c\n      container-image: nginx\n      min-replicas: 0\n      max-replicas: 4\n";
        let s = &serde_yaml_ng::from_str::<Config>(cap).unwrap().proxy.specs[0];
        assert_eq!(s.effective_max_replicas(), 4, "explicit max is honoured");
    }

    #[test]
    fn parses_landing_seo_fields() {
        let yaml = r#"
proxy:
  landing-customization:
    seo-title: My Portal
    seo-description: A short summary
    og-image: /assets/img/og.png
"#;
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let lc = &config.proxy.landing_customization;
        assert_eq!(lc.seo_title.as_deref(), Some("My Portal"));
        assert_eq!(lc.seo_description.as_deref(), Some("A short summary"));
        assert_eq!(lc.og_image.as_deref(), Some("/assets/img/og.png"));
    }

    // #1066: `catalog-sections-by` defaults to `type`; only the exact
    // `subject` switches it, so a typo keeps the historical grouping.
    #[test]
    fn catalog_sections_by_defaults_and_unknowns() {
        let lc = LandingCustomization::default();
        assert_eq!(lc.effective_catalog_sections_by(), "type");
        for (raw, want) in [("type", "type"), ("subject", "subject"), ("Subject", "type"), ("bogus", "type"), ("", "type")] {
            let lc = LandingCustomization {
                catalog_sections_by: Some(raw.into()),
                ..Default::default()
            };
            assert_eq!(lc.effective_catalog_sections_by(), want, "raw {raw:?}");
        }
    }

    // #1065: intro style/align defaults, unknown values, and the
    // style-dependent alignment default.
    #[test]
    fn intro_style_defaults_and_unknowns() {
        let lc = LandingCustomization::default();
        assert_eq!(lc.effective_intro_style(), "text");
        assert_eq!(lc.effective_intro_align(), "left");
        assert_eq!(lc.effective_intro_image(), None);
        for (raw, want) in [("text", "text"), ("banner", "banner"), ("card", "card"), ("Banner", "text"), ("hero", "text")] {
            let lc = LandingCustomization {
                intro_style: Some(raw.into()),
                ..Default::default()
            };
            assert_eq!(lc.effective_intro_style(), want, "raw {raw:?}");
        }
        let with = |style: Option<&str>, align: Option<&str>| LandingCustomization {
            intro_style: style.map(Into::into),
            intro_align: align.map(Into::into),
            ..Default::default()
        };
        assert_eq!(with(Some("banner"), None).effective_intro_align(), "center");
        assert_eq!(with(Some("banner"), Some("left")).effective_intro_align(), "left");
        assert_eq!(with(Some("banner"), Some("bogus")).effective_intro_align(), "center");
        assert_eq!(with(Some("card"), None).effective_intro_align(), "left");
        assert_eq!(with(Some("card"), Some("center")).effective_intro_align(), "center");
        let lc = LandingCustomization {
            intro_image: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(lc.effective_intro_image(), None, "blank image collapses");
    }

    #[test]
    fn cta_url_accepts_only_web_paths_and_anchors() {
        for ok in ["https://example.org/x", "http://example.org", "/docs", "#catalog", " /docs "] {
            assert!(is_safe_cta_url(ok), "should accept {ok:?}");
        }
        for bad in [
            "",
            "#",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,x",
            "//evil.example",
            "evil.example",
            "mailto:a@example.org",
            "/\\evil.example/path",
            "https://example.org\\@evil.example",
            "/a\nb",
        ] {
            assert!(!is_safe_cta_url(bad), "should refuse {bad:?}");
        }
    }

    #[test]
    fn banner_cta_needs_label_and_safe_url() {
        let mut lc = LandingCustomization {
            intro_cta_label: Some(" Browse ".into()),
            intro_cta_url: Some("#catalog".into()),
            ..Default::default()
        };
        assert_eq!(lc.effective_intro_cta(), Some(("Browse", "#catalog")));
        lc.intro_cta_url = Some("javascript:alert(1)".into());
        assert_eq!(lc.effective_intro_cta(), None);
        lc.intro_cta_url = Some("#catalog".into());
        lc.intro_cta_label = Some("   ".into());
        assert_eq!(lc.effective_intro_cta(), None);
    }

    #[test]
    fn banner_eyebrows_split_on_pipe() {
        let lc = LandingCustomization {
            intro_eyebrow: Some(" Analytics | | Open data ".into()),
            ..Default::default()
        };
        assert_eq!(lc.effective_intro_eyebrows(), vec!["Analytics", "Open data"]);
        assert!(LandingCustomization::default().effective_intro_eyebrows().is_empty());
    }

    #[test]
    fn banner_quick_links_yaml_and_sanitizing() {
        let yaml = "proxy:\n  landing-customization:\n    intro-style: banner\n    intro-quick-links:\n      - label: Finance\n      - label: \"A | B => C\"\n        url: https://example.org/docs\n      - label: Bad\n        url: javascript:alert(1)\n      - label: \"  \"\n";
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let lc = &cfg.proxy.landing_customization;
        assert_eq!(
            lc.effective_intro_quick_links(),
            vec![
                ("Finance", None),
                // Any character is fine in a label: it is a list, not a
                // delimited string.
                ("A | B => C", Some("https://example.org/docs")),
                // An unsafe URL is dropped; the chip falls back to a filter.
                ("Bad", None),
            ]
        );
        // Nothing set ⇒ the key is not written on export.
        let out = serde_yaml_ng::to_string(&LandingCustomization::default()).unwrap();
        assert!(!out.contains("intro-quick-links"));
    }

    #[test]
    fn intro_style_yaml_round_trip() {
        let yaml = "proxy:\n  landing-customization:\n    intro: Hi\n    intro-style: banner\n    intro-align: left\n    intro-image: hero.webp\n";
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let lc = &config.proxy.landing_customization;
        assert_eq!(lc.effective_intro_style(), "banner");
        assert_eq!(lc.effective_intro_align(), "left");
        assert_eq!(lc.effective_intro_image(), Some("hero.webp"));
        let out = serde_yaml_ng::to_string(lc).unwrap();
        for key in ["intro-style: banner", "intro-align: left", "intro-image: hero.webp"] {
            assert!(out.contains(key), "{key} missing from {out}");
        }
        let back: LandingCustomization = serde_yaml_ng::from_str(&out).unwrap();
        assert_eq!(back.intro_image.as_deref(), Some("hero.webp"));
    }

    #[test]
    fn catalog_sections_by_yaml_round_trip() {
        let yaml = "proxy:\n  landing-customization:\n    catalog-layout: sections\n    catalog-sections-by: subject\n";
        let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let lc = &config.proxy.landing_customization;
        assert_eq!(lc.catalog_sections_by.as_deref(), Some("subject"));
        let out = serde_yaml_ng::to_string(lc).unwrap();
        assert!(out.contains("catalog-sections-by: subject"), "{out}");
        let back: LandingCustomization = serde_yaml_ng::from_str(&out).unwrap();
        assert_eq!(back.effective_catalog_sections_by(), "subject");
    }

    #[test]
    fn auto_classifies_external_when_no_image() {
        let spec = Spec {
            id: "pkg".to_string(),
            display_name: None,
            description: None,
            featured: None,
            container_image: None,
            seats_per_container: None,
            max_lifetime: None,
            container_lifetime: None,
            heartbeat_timeout: None,
            container_wait_time: None,
            stop_on_logout: None,
            docker_registry_username: None,
            docker_registry_password: None,
            docker_registry_domain: None,
            docker_registry_credential: None,
            container_cpu_limit: None,
            container_cpu_request: None,
            container_memory_limit: None,
            container_memory_request: None,
            max_body_size: None,
            volumes: None,
            container_env: None,
            container_cmd: None,
            container_network: None,
            labels: None,
            access_groups: None,
            access_users: None,
            require_mfa: None,
            mfa_validity_days: None,
            add_default_http_headers: None,
            identity_claims: None,
            template_properties: TemplateProperties::default(),
            kind_override: None,
            api: None,
            min_replicas: None,
            max_replicas: None,
            scale_up_threshold: None,
            scale_down_threshold: None,
            scale_down_grace: None,
            scale_down_cooldown_secs: None,
            drain_timeout: None,
            routing_strategy: None,
            inject_base_href: None,
            container_port: None,
            placement: None,
            anti_affinity: None,
            concurrent_requests_per_replica: None,
            platform: None,
        };
        assert_eq!(spec.kind(), SpecKind::External);
        assert!(!spec.needs_sticky_sessions());
    }

    #[test]
    fn auto_classifies_shiny_when_image_present() {
        let spec = Spec {
            id: "app".to_string(),
            display_name: None,
            description: None,
            featured: None,
            container_image: Some("foo/bar:latest".to_string()),
            seats_per_container: None,
            max_lifetime: None,
            container_lifetime: None,
            heartbeat_timeout: None,
            container_wait_time: None,
            stop_on_logout: None,
            docker_registry_username: None,
            docker_registry_password: None,
            docker_registry_domain: None,
            docker_registry_credential: None,
            container_cpu_limit: None,
            container_cpu_request: None,
            container_memory_limit: None,
            container_memory_request: None,
            max_body_size: None,
            volumes: None,
            container_env: None,
            container_cmd: None,
            container_network: None,
            labels: None,
            access_groups: None,
            access_users: None,
            require_mfa: None,
            mfa_validity_days: None,
            add_default_http_headers: None,
            identity_claims: None,
            template_properties: TemplateProperties::default(),
            kind_override: None,
            api: None,
            min_replicas: None,
            max_replicas: None,
            scale_up_threshold: None,
            scale_down_threshold: None,
            scale_down_grace: None,
            scale_down_cooldown_secs: None,
            drain_timeout: None,
            routing_strategy: None,
            inject_base_href: None,
            container_port: None,
            placement: None,
            anti_affinity: None,
            concurrent_requests_per_replica: None,
            platform: None,
        };
        assert_eq!(spec.kind(), SpecKind::Shiny);
        assert!(spec.needs_sticky_sessions());
    }

    #[test]
    fn api_routing_default_is_round_robin() {
        let mut spec = Spec {
            id: "api".to_string(),
            display_name: None,
            description: None,
            featured: None,
            container_image: Some("foo/api:latest".to_string()),
            seats_per_container: None,
            max_lifetime: None,
            container_lifetime: None,
            heartbeat_timeout: None,
            container_wait_time: None,
            stop_on_logout: None,
            docker_registry_username: None,
            docker_registry_password: None,
            docker_registry_domain: None,
            docker_registry_credential: None,
            container_cpu_limit: None,
            container_cpu_request: None,
            container_memory_limit: None,
            container_memory_request: None,
            max_body_size: None,
            volumes: None,
            container_env: None,
            container_cmd: None,
            container_network: None,
            labels: None,
            access_groups: None,
            access_users: None,
            require_mfa: None,
            mfa_validity_days: None,
            add_default_http_headers: None,
            identity_claims: None,
            template_properties: TemplateProperties::default(),
            kind_override: Some(SpecKindOverride::Api),
            api: None,
            min_replicas: None,
            max_replicas: None,
            scale_up_threshold: None,
            scale_down_threshold: None,
            scale_down_grace: None,
            scale_down_cooldown_secs: None,
            drain_timeout: None,
            routing_strategy: None,
            inject_base_href: None,
            container_port: None,
            placement: None,
            anti_affinity: None,
            concurrent_requests_per_replica: None,
            platform: None,
        };
        spec.kind_override = Some(SpecKindOverride::Api);
        assert_eq!(spec.kind(), SpecKind::Api);
        assert_eq!(spec.effective_routing(), RoutingStrategy::RoundRobin);
        assert!(!spec.needs_sticky_sessions());
    }

    fn parse_spec(yaml: &str) -> Spec {
        serde_yaml_ng::from_str(yaml).expect("parse spec")
    }

    #[test]
    fn parses_per_spec_container_wait_time() {
        let spec = parse_spec(
            "id: slow\ncontainer-image: example/slow\ncontainer-wait-time: 120000\n",
        );
        assert_eq!(spec.container_wait_time, Some(120_000));

        let inherited = parse_spec(
            "id: inherited\ncontainer-image: example/app\ncontainer-wait-time: 0\n",
        );
        assert_eq!(inherited.container_wait_time, Some(0));
    }

    #[test]
    fn parses_container_env_and_cmd() {
        let s = parse_spec(
            "\
id: nb
container-image: jupyter/minimal-notebook
container-env:
  JUPYTER_TOKEN: ''
  GRANT_SUDO: 'yes'
container-cmd:
- start-notebook.sh
- --ServerApp.base_url=/
",
        );
        // BTreeMap ⇒ env_pairs() is sorted (G before J), deterministic.
        assert_eq!(s.env_pairs(), vec!["GRANT_SUDO=yes", "JUPYTER_TOKEN="]);
        assert_eq!(
            s.container_cmd.as_deref(),
            Some(&["start-notebook.sh".to_string(), "--ServerApp.base_url=/".to_string()][..])
        );
    }

    #[test]
    fn env_pairs_empty_when_unset() {
        let s = parse_spec("id: a\ncontainer-image: x");
        assert!(s.env_pairs().is_empty());
        assert!(s.container_cmd.is_none());
    }

    #[test]
    fn parses_container_network_and_trims() {
        let s = parse_spec("id: a\ncontainer-image: x\ncontainer-network: ruscker_net");
        assert_eq!(s.effective_container_network(), Some("ruscker_net"));

        // Whitespace-only ⇒ treated as unset (default bridge).
        let blank = parse_spec("id: a\ncontainer-image: x\ncontainer-network: '   '");
        assert_eq!(blank.effective_container_network(), None);

        // Absent ⇒ None.
        let none = parse_spec("id: a\ncontainer-image: x");
        assert_eq!(none.effective_container_network(), None);
    }

    #[test]
    fn parses_labels_map() {
        let s = parse_spec(
            "\
id: a
container-image: x
labels:
  team: data
  '  ': dropped
  cost-center: GAPE
",
        );
        // BTreeMap order; blank keys dropped, values kept verbatim.
        assert_eq!(
            s.effective_labels(),
            vec![
                ("cost-center".to_string(), "GAPE".to_string()),
                ("team".to_string(), "data".to_string()),
            ]
        );
        // Absent ⇒ empty.
        let none = parse_spec("id: a\ncontainer-image: x");
        assert!(none.effective_labels().is_empty());
    }

    #[test]
    fn container_env_secret_is_literal_at_parse_resolved_at_use() {
        // #272: a `${VAR}` in a container-env value is preserved verbatim
        // at parse — so an app secret never sits in the config/DB — and
        // resolved only at the point of use (spawn) via
        // `resolved_env_pairs`. Same model as the registry password (#260).
        // SAFETY: single-threaded test; unique var name; set/unset around use.
        unsafe { std::env::set_var("RUSCKER_TEST_DB_PASS", "s3cret") };
        let cfg = crate::Config::from_yaml(
            "\
proxy:
  specs:
  - id: db
    container-image: x
    container-env:
      DB_PASSWORD: ${RUSCKER_TEST_DB_PASS}
",
        )
        .expect("parse config");
        let spec = &cfg.proxy.specs[0];
        // Literal preserved at parse — the resolved secret never reaches
        // the Spec (and thus never the DB on import).
        assert_eq!(spec.env_pairs(), vec!["DB_PASSWORD=${RUSCKER_TEST_DB_PASS}"]);
        // Resolved only at use.
        assert_eq!(spec.resolved_env_pairs().unwrap(), vec!["DB_PASSWORD=s3cret"]);
        unsafe { std::env::remove_var("RUSCKER_TEST_DB_PASS") };
    }

    #[test]
    fn access_open_when_no_acl() {
        let s = parse_spec("id: a\ncontainer-image: x");
        assert!(s.is_open());
        // open → everyone, including anonymous.
        assert!(s.access_allows(false, None, &[]));
        assert!(s.access_allows(false, Some("u"), &["g".into()]));
        // empty lists are also "open".
        let e = parse_spec("id: a\ncontainer-image: x\naccess-groups: []");
        assert!(e.is_open());
    }

    #[test]
    fn parses_identity_header_opt_in_and_defaults_off() {
        let default = parse_spec("id: a\ncontainer-image: x");
        assert_eq!(default.add_default_http_headers, None);
        assert!(!default.effective_add_default_http_headers());

        let enabled = parse_spec(
            "id: a\ncontainer-image: x\nadd-default-http-headers: true",
        );
        assert_eq!(enabled.add_default_http_headers, Some(true));
        assert!(enabled.effective_add_default_http_headers());
    }

    #[test]
    fn parses_mfa_policy_defaults_and_bounds() {
        let default = parse_spec("id: a\ncontainer-image: x");
        assert_eq!(default.require_mfa, None);
        assert!(!default.effective_require_mfa());
        assert_eq!(default.mfa_validity_days, None);
        assert_eq!(default.effective_mfa_validity_days(), DEFAULT_MFA_VALIDITY_DAYS);

        let session_only = parse_spec(
            "id: a\ncontainer-image: x\nrequire-mfa: true\nmfa-validity-days: 0",
        );
        assert_eq!(session_only.require_mfa, Some(true));
        assert!(session_only.effective_require_mfa());
        assert_eq!(session_only.mfa_validity_days, Some(0));
        assert_eq!(session_only.effective_mfa_validity_days(), 0);

        let clamped = parse_spec("id: a\ncontainer-image: x\nmfa-validity-days: 31");
        assert_eq!(clamped.mfa_validity_days, Some(31));
        assert_eq!(clamped.effective_mfa_validity_days(), MAX_MFA_VALIDITY_DAYS);
    }

    #[test]
    fn identity_claims_parse_recognized_values_and_ignore_unknown_ones() {
        let default = parse_spec("id: a\ncontainer-image: x");
        assert_eq!(default.identity_claims, None);
        assert!(default.effective_identity_claims().is_empty());

        let spec = parse_spec(
            "id: a\ncontainer-image: x\nidentity-claims: [email, future-claim, setor, email, roles]",
        );
        assert_eq!(
            spec.identity_claims.as_deref(),
            Some(&[
                "email".to_string(),
                "future-claim".to_string(),
                "setor".to_string(),
                "email".to_string(),
                "roles".to_string(),
            ][..])
        );
        assert_eq!(
            spec.effective_identity_claims(),
            vec![IdentityClaim::Email, IdentityClaim::Setor, IdentityClaim::Roles]
        );
    }

    #[test]
    fn access_restricted_by_group() {
        let s = parse_spec("id: a\ncontainer-image: x\naccess-groups: [staff, ops]");
        assert!(!s.is_open());
        assert!(!s.access_allows(false, None, &[]), "anonymous denied");
        assert!(
            !s.access_allows(false, Some("u"), &["other".into()]),
            "non-matching group denied"
        );
        assert!(
            s.access_allows(false, Some("u"), &["ops".into()]),
            "matching group allowed"
        );
        assert!(s.access_allows(true, None, &[]), "admin always allowed");
    }

    #[test]
    fn access_restricted_by_user() {
        let s = parse_spec("id: a\ncontainer-image: x\naccess-users: [alice]");
        assert!(!s.is_open());
        assert!(s.access_allows(false, Some("alice"), &[]), "named user allowed");
        assert!(!s.access_allows(false, Some("bob"), &[]), "other user denied");
        assert!(!s.access_allows(false, None, &[]), "anonymous denied");
        assert!(s.access_allows(true, Some("bob"), &[]), "admin always allowed");
    }

    #[test]
    fn container_port_explicit_wins() {
        let s = parse_spec("id: st\ncontainer-image: x:1\ntype: streamlit\ncontainer-port: 8501\n");
        assert_eq!(s.container_port, Some(8501));
        assert_eq!(s.effective_inner_port(), Some(8501));
    }

    #[test]
    fn shinyproxy_port_aliases_to_container_port() {
        // ShinyProxy's spec-level `port:` migrates cleanly.
        let s = parse_spec("id: legacy\ncontainer-image: rocker/shiny\nport: 3838\n");
        assert_eq!(s.container_port, Some(3838));
        assert_eq!(s.effective_inner_port(), Some(3838));
    }

    #[test]
    fn effective_inner_port_precedence_and_defaults() {
        // container-port beats api.port.
        let s = parse_spec(
            "id: a\ncontainer-image: x:1\ntype: api\ncontainer-port: 9000\napi:\n  port: 8000\n",
        );
        assert_eq!(s.effective_inner_port(), Some(9000));
        // api.port when no container-port.
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: api\napi:\n  port: 8000\n");
        assert_eq!(s.effective_inner_port(), Some(8000));
        // API kind with nothing set → 8080 default.
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: api\n");
        assert_eq!(s.effective_inner_port(), Some(8080));
        // A Shiny-ish app with nothing set → None (backend default 3838).
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: shiny\n");
        assert_eq!(s.effective_inner_port(), None);
    }

    // #743: a framework `type:` without `container-port` forwards to the
    // framework's well-known port — before this, `kind()` collapsed the
    // override into InteractiveApp and the backend defaulted to Shiny's
    // 3838, leaving the app unreachable.
    #[test]
    fn effective_inner_port_uses_framework_well_known_ports() {
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: streamlit\n");
        assert_eq!(s.effective_inner_port(), Some(8501));
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: dash\n");
        assert_eq!(s.effective_inner_port(), Some(8050));
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: voila\n");
        assert_eq!(s.effective_inner_port(), Some(8866));
        // An explicit container-port still wins.
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: streamlit\ncontainer-port: 9000\n");
        assert_eq!(s.effective_inner_port(), Some(9000));
        // The generic `app` override keeps the backend default.
        let s = parse_spec("id: a\ncontainer-image: x:1\ntype: app\n");
        assert_eq!(s.effective_inner_port(), None);
    }
}
