//! Public landing page (`GET /`).
//!
//! Renders `templates/landing.html` with the parsed `Config`, the
//! resolved locale (cookie → Accept-Language → pt-BR), and the
//! user's theme choice (cookie → auto).

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{header, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use fluent_bundle::{FluentArgs, FluentValue};

use crate::auth::{MaybeSession, Role};
use crate::i18n::{Locale, Locales};
use crate::theme::Theme;
use crate::view_model::{
    build_type_chips, sort_by_recent, unique_subjects, CardCtx, DisplayType, TypeChip,
};
use crate::AppState;

/// `POST /favorite/{spec_id}` — toggle the current user's favorite for a
/// card (#858). Returns `{ "favorited": bool }`. Needs a real user
/// account; an anonymous or break-glass-token visitor gets 401 (the star
/// isn't shown to them anyway).
async fn toggle_favorite(
    State(state): State<AppState>,
    MaybeSession(session): MaybeSession,
    Path(spec_id): Path<String>,
) -> Response {
    let Some(username) = session.and_then(|s| s.actor) else {
        return (StatusCode::UNAUTHORIZED, "sign in to favorite").into_response();
    };
    let Some(db) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    match crate::db::user_favorites::toggle(db, &username, &spec_id).await {
        Ok(favorited) => Json(serde_json::json!({ "favorited": favorited })).into_response(),
        Err(e) => {
            tracing::error!(spec_id, error = ?e, "toggle favorite failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "toggle failed").into_response()
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/favorite/{spec_id}", post(toggle_favorite))
        .route("/", get(index))
}

/// The `banner` options that only add CSS classes (#1129): its variant
/// and size, and which operator colours are in effect.
#[derive(Default)]
struct BannerLook<'a> {
    theme: &'a str,
    size: &'a str,
    has_custom_bg: bool,
    /// A text colour is in effect, explicit or chosen from the background.
    has_custom_fg: bool,
    /// …and the colour that reads on it is known (see `contrast_text`).
    has_on_fg: bool,
}

struct BannerQuickLink {
    label: String,
    url: String,
}

#[derive(Template)]
#[template(path = "landing.html")]
struct LandingPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294): templates emit
    /// `{{ base }}/...` so the HTML needs no response-body rewrite.
    base: std::sync::Arc<str>,
    cards: Vec<CardCtx<'a>>,
    type_chips: Vec<TypeChip>,
    /// Unique themes present in this config, alphabetically. Drives
    /// the `<select>` filter at the top of the landing.
    subjects: Vec<&'a str>,
    /// Resolved per-locale intro, rendered through the inline-Markdown
    /// subset (#812: **bold**, *italic*, [links] — escape-first, see
    /// `crate::markdown`). Empty string when no intro is configured;
    /// emitted with `|safe`.
    intro: String,
    /// Modifier classes appended to `.landing-intro` (#1065), each with a
    /// leading space — e.g. ` landing-intro--banner has-image`. EMPTY for
    /// the default `text` style, so that markup stays byte-identical to
    /// the pre-#1065 paragraph. See [`intro_classes`].
    intro_class: String,
    /// Banner background image URL (#1065), mount-prefixed and percent-encoded.
    /// Kept separate from `intro_banner_vars` so the template's literal `'...'`
    /// around `url('{{ intro_bg_url }}')` is not HTML-escaped by Askama.
    intro_bg_url: String,
    /// Optional `--banner-bg` / `--banner-fg` CSS custom properties.
    intro_banner_vars: String,
    /// Optional structured banner content (only populated when `intro_style == "banner"`).
    intro_eyebrows: Vec<String>,
    intro_title: String,
    intro_cta_label: String,
    intro_cta_url: String,
    intro_logo_url: String,
    intro_top_link_label: String,
    intro_top_link_url: String,
    intro_quick_links: Vec<BannerQuickLink>,
    has_banner_extras: bool,
    /// Header title — `landing-customization.title` override, else
    /// `proxy.title`, else the localized `landing-title` (#468).
    header_title: String,
    /// Header subtitle — `landing-customization.subtitle` override, else
    /// the localized `landing-subtitle` (#468).
    header_subtitle: String,
    /// Footer text — `landing-customization.footer` override. Empty ⇒ the
    /// built-in version + wordmark lockup renders unchanged.
    footer: String,
    /// `<style>` body setting the theme CSS variables from the operator's
    /// per-theme color overrides (#475). Empty ⇒ no `<style>` emitted.
    theme_style: String,
    /// CSS rules painting the `#portal-hdr` element from the operator's
    /// custom header colours — per theme since #784 (`header-bg-dark` /
    /// `header-fg-dark` override in dark contexts; unset inherits the
    /// light values). CSS rather than an inline `style` because the
    /// theme toggles client-side via `data-theme`, which an inline
    /// style can't react to. Empty string ⇒ no override.
    header_style: String,
    /// Effective page title — `landing-customization.seo-title` when
    /// set, otherwise the localized `landing-title`. Drives both the
    /// `<title>` tag and `og:title`.
    page_title: String,
    /// `<meta name="description">` / `og:description` — `seo-description`
    /// when set, otherwise the resolved intro. Empty ⇒ tags omitted.
    seo_description: String,
    /// `og:image` URL, or empty ⇒ tag omitted.
    og_image: String,
    /// Operator analytics snippet, injected verbatim into `<head>`
    /// (rendered with `|safe`). Empty ⇒ nothing injected.
    analytics_html: String,
    /// Operator custom CSS (#232), injected as a `<style>` near the end
    /// of `<head>` (rendered with `|safe`). Empty ⇒ nothing injected.
    custom_css: String,
    /// Header/footer logos (admin-managed). Rendered in left/center/right
    /// groups via [`Self::logo_groups`].
    logos: Vec<ruscker_config::LandingLogo>,
    /// Custom HTML blocks rendered after the header (`top` slot) and
    /// after the card grid (`bottom` slot), in `position` order.
    blocks_top: Vec<crate::db::landing_blocks::LandingBlock>,
    blocks_bottom: Vec<crate::db::landing_blocks::LandingBlock>,
    /// True when the request carries a live admin session. Drives the
    /// header affordance: a "go to the panel" link + sign-out instead
    /// of "sign in".
    signed_in: bool,
    /// Display name of the signed-in viewer (username, or empty for a
    /// break-glass token session). Shown next to the panel link.
    viewer_name: String,
    /// Whether the signed-in viewer may reach the admin panel (Editor+).
    /// A **Viewer** logs in only to unlock its group's cards (#155/#857),
    /// so the header shows just change-password + sign-out — no "Panel"
    /// link.
    can_panel: bool,
    /// Show "Request access" in the account menu: a signed-in ACCOUNT (the
    /// break-glass token has none) while access requests are switched on.
    can_request_access: bool,
    /// Whether to render the anonymous "Sign in" entrance (#156). A
    /// deploy policy from `landing-customization.show-admin-link`
    /// (default true); false hides the admin entrance on public portals.
    show_admin_link: bool,
    /// Whether the "Featured" carousel may render (#506). The template
    /// also checks the highlight set is non-empty.
    show_highlights: bool,
    /// The "Featured" section's cards in display order (#858): the
    /// viewer's favorites first, then admin-pinned `featured` cards.
    highlights: Vec<CardCtx<'a>>,
    /// Whether to show the per-card favorite star — only for a logged-in
    /// user account (#858). Anonymous / token visitors don't get stars.
    signed_in_user: bool,
    /// Appearance toggles/options (#623 / ruscker-06), resolved to their
    /// effective values. The templates gate elements and pick CSS classes
    /// from these.
    show_search: bool,
    show_filters: bool,
    /// Header brand: `mark` | `symbol` | `custom`; size/margin in px.
    logo_mode: String,
    logo_size: i64,
    logo_margin: i64,
    /// Header background preset: `flat` | `soft` | `bold`.
    header_preset: String,
    /// Card cover style: `tinted` | `gradient`.
    card_cover: String,
    /// Catalog layout: `grid` | `list` | `sections`; density:
    /// `comfortable` | `compact`.
    catalog_layout: String,
    catalog_density: String,
    /// What the `sections` layout groups by (#1066): `type` | `subject`.
    /// Ignored by `grid`/`list`.
    catalog_sections_by: String,
}

/// A landing logo resolved for rendering: `src` already carries the mount
/// prefix and `height` has its per-slot default applied. Produced by
/// [`LandingPage::logo_view`] and consumed by the template's `logos` macro
/// so the four chrome inserts (#468) share one rendering path.
struct LogoView {
    src: String,
    link: Option<String>,
    height: u32,
    margin: Option<u32>,
}

/// One group of catalog cards for the landing's card area (#701).
///
/// The template renders the card markup exactly once, inside a group;
/// the catalog layouts differ only in how many groups there are:
///   - `grid`/`list` ⇒ a single, unlabeled group with every card;
///   - `sections` by type (default) ⇒ one labeled group per
///     [`DisplayType`], in the canonical type order, empty types omitted;
///   - `sections` by subject (#1066) ⇒ one labeled group per distinct
///     `template-properties.subject`, alphabetical (case-insensitive),
///     then a final localized "Other" group for apps without a subject.
///
/// `key`/`label` are empty for the single grid/list group, which is how
/// the template decides whether to draw a heading and the per-section
/// `x-show` count binding. Cards keep their original recent-first order
/// within each group (the parent `cards` vec is already sorted).
struct CatalogGroup<'r, 'a> {
    /// Key used by the Alpine per-section count lookup
    /// (`sections['app']`) and stamped on each card as `data-section`.
    /// By type it is `DisplayType::key()`; by subject it is a synthetic
    /// ASCII id (`s0`, `s1`, … and `other`) — NEVER the subject text,
    /// which is operator-authored and could carry an apostrophe into the
    /// single-quoted Alpine expression. Empty ⇒ the single grid/list
    /// group.
    key: String,
    /// Heading text, already localized (type labels, "Other") or taken
    /// verbatim from the subject. Empty ⇒ no heading rendered.
    label: String,
    cards: Vec<&'r CardCtx<'a>>,
}

impl<'a> LandingPage<'a> {
    /// Translation helper used by the template as `self.t("key")`.
    /// Centralizing here keeps templates clean of explicit
    /// bundle/locale handling.
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    /// Any logo configured for this `slot`/`align` bucket? Used to decide
    /// whether to render a slot's chrome insert (header-left replaces the
    /// Ruscker mark; header-right sits after the chrome cluster; the
    /// `center` bucket still renders as a separate bar). See #468.
    fn has_logos_at(&self, slot: &str, align: &str) -> bool {
        self.logos.iter().any(|l| l.slot == slot && l.align == align)
    }

    /// Any logo at all in the header (any alignment)? When true the
    /// built-in Ruscker mark steps aside entirely, so an operator logo in
    /// the center/right slot no longer renders alongside the mark (#701
    /// follow-up — "custom logo hides the mark").
    fn has_any_header_logo(&self) -> bool {
        self.logos.iter().any(|l| l.slot == "header")
    }

    /// The header-left "brand" logo(s), sized by the appearance editor's
    /// logo-size / logo-margin rather than each logo's own `height` — so
    /// the size slider that drives the built-in mark also drives the
    /// operator's brand logo (#701 follow-up). Other slots
    /// (center/right/footer) keep their per-logo height via [`logo_view`].
    fn brand_logo_view(&self) -> Vec<LogoView> {
        self.logos
            .iter()
            .filter(|l| l.slot == "header" && l.align == "left")
            .map(|l| LogoView {
                src: self.logo_src(l),
                link: l.link.clone(),
                height: self.logo_size.max(1) as u32,
                margin: Some(self.logo_margin.max(0) as u32),
            })
            .collect()
    }

    /// Group the cards for the catalog area (#701). See [`CatalogGroup`].
    /// In `grid`/`list` layout this is a single unlabeled group holding
    /// every card; in `sections` layout it's one labeled group per
    /// [`DisplayType`] (canonical order, empty types dropped) or, with
    /// `catalog-sections-by: subject`, one per subject (#1066). The card
    /// markup in the template is shared across all of them via this seam.
    fn catalog_groups(&self) -> Vec<CatalogGroup<'_, 'a>> {
        if self.catalog_layout != "sections" {
            return vec![CatalogGroup {
                key: String::new(),
                label: String::new(),
                cards: self.cards.iter().collect(),
            }];
        }
        if self.catalog_sections_by == "subject" {
            return self.subject_groups();
        }
        // Same canonical order as the filter chips (`build_type_chips`)
        // so the sections read top-to-bottom in the same sequence the
        // chip bar reads left-to-right.
        [
            DisplayType::App,
            DisplayType::Talk,
            DisplayType::Report,
            DisplayType::Package,
            DisplayType::Api,
            DisplayType::Link,
        ]
        .into_iter()
        .filter_map(|dt| {
            let cards: Vec<&CardCtx<'a>> =
                self.cards.iter().filter(|c| c.display_type == dt).collect();
            (!cards.is_empty()).then_some(CatalogGroup {
                key: dt.key().to_string(),
                label: self.t(dt.label_key()),
                cards,
            })
        })
        .collect()
    }

    /// `sections` grouped by subject (#1066). A subject is the card's
    /// `template-properties.subject` exactly as written — the same string
    /// the subject filter matches on, so a section and the filter always
    /// agree. A blank/whitespace-only subject counts as none. Sections
    /// sort case-insensitively (`saúde` next to `Saúde`, not after every
    /// capital), ties broken by the raw text so the order is total and
    /// stable; the apps without a subject close the list under a
    /// localized "Other" heading. Only non-empty groups are produced.
    fn subject_groups(&self) -> Vec<CatalogGroup<'_, 'a>> {
        let mut by_subject: std::collections::BTreeMap<(String, &str), Vec<&CardCtx<'a>>> =
            std::collections::BTreeMap::new();
        let mut other: Vec<&CardCtx<'a>> = Vec::new();
        for card in &self.cards {
            match card.subject.filter(|s| !s.trim().is_empty()) {
                Some(subj) => by_subject
                    .entry((subj.to_lowercase(), subj))
                    .or_default()
                    .push(card),
                None => other.push(card),
            }
        }
        let mut groups: Vec<CatalogGroup<'_, 'a>> = by_subject
            .into_iter()
            .enumerate()
            .map(|(i, ((_, subj), cards))| CatalogGroup {
                key: format!("s{i}"),
                label: subj.to_string(),
                cards,
            })
            .collect();
        if !other.is_empty() {
            groups.push(CatalogGroup {
                key: "other".to_string(),
                label: self.t("landing-section-other"),
                cards: other,
            });
        }
        groups
    }

    /// Resolve a logo's `<img src>`: an absolute/protocol-relative URL is
    /// used as-is; a root-absolute path gets the mount prefix (#173).
    fn logo_src(&self, logo: &ruscker_config::LandingLogo) -> String {
        let u = &logo.url;
        if u.starts_with("http://") || u.starts_with("https://") || u.starts_with("//") {
            u.clone()
        } else {
            format!("{}{}", self.base, u)
        }
    }

    /// Render-ready logos for a `slot`/`align` bucket, in insertion order:
    /// `src` is already mount-prefixed and `height` defaults to `default_h`
    /// when the operator left it unset. The template's `logos` macro walks
    /// the returned views (header/footer chrome inserts + the center bar).
    fn logo_view(&self, slot: &str, align: &str, default_h: u32) -> Vec<LogoView> {
        self.logos
            .iter()
            .filter(|l| l.slot == slot && l.align == align)
            .map(|l| LogoView {
                src: self.logo_src(l),
                link: l.link.clone(),
                height: l.height.unwrap_or(default_h),
                margin: l.margin,
            })
            .collect()
    }

    /// Translation with a single Fluent variable (most common case
    /// is `{ $date }`). Avoids dragging the `FluentArgs` builder
    /// into templates.
    fn t_with(&self, key: &str, arg_name: &str, value: &str) -> String {
        let mut args = FluentArgs::new();
        args.set(arg_name.to_string(), FluentValue::from(value.to_string()));
        self.locales.t(self.locale, key, Some(&args))
    }
}

async fn index(
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    MaybeSession(session): MaybeSession,
) -> Response {
    // Resolve the viewer for app-visibility filtering (#155):
    //  - an Admin role (incl. the break-glass token) sees every spec;
    //  - a named login sees open specs plus those matching its username
    //    or any of its groups;
    //  - an anonymous visitor sees only the open specs.
    let is_admin = session.as_ref().map(|s| s.role == Role::Admin).unwrap_or(false);
    let username = session.as_ref().and_then(|s| s.actor.clone());
    // Groups read by name count only for the account the session was
    // confirmed against (a name can be deleted and created again).
    let session_account = session.as_ref().and_then(|s| s.account_id.clone());
    let groups: Vec<String> = match (username.as_deref(), state.db.as_ref()) {
        (Some(user), Some(db)) => crate::db::users::fetch(db, user)
            .await
            .ok()
            .flatten()
            .filter(|row| session_account.as_deref() == Some(row.id.as_str()))
            .map(|row| row.groups)
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    // Specs source: the SAME effective catalog the proxy and the
    // lifecycle loops use (#271) — DB unioned with the YAML
    // `proxy.specs`, the DB shadowing on an id collision; YAML-only
    // when no DB. Routing all surfaces through one resolver keeps the
    // landing, the `/app` guard, the scaler/sweeper, and the dashboard
    // from disagreeing on what specs exist (an earlier "DB-only when
    // non-empty" rule here hid an admin-deleted spec from the landing
    // while `find_spec` still resolved it from the YAML and spawned it).
    let owned_specs = crate::catalog::effective_specs_cached(&state).await;
    let mut cards: Vec<CardCtx<'_>> = owned_specs
        .iter()
        .filter(|spec| spec.access_allows(is_admin, username.as_deref(), &groups))
        .map(|spec| CardCtx::from_spec(spec, &state.base_path))
        .collect();
    sort_by_recent(&mut cards);

    // Per-user favorites (#858): mark the viewer's starred cards, then
    // build the "Featured" order — the viewer's favorites first (in their
    // stored order), then admin-pinned `featured` cards not already
    // starred. Anonymous / break-glass-token visitors get no favorites.
    let favorites: Vec<String> = match (username.as_deref(), state.db.as_ref()) {
        (Some(user), Some(db)) => crate::db::user_favorites::list(db, user)
            .await
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let fav_set: std::collections::HashSet<&str> =
        favorites.iter().map(String::as_str).collect();
    for c in &mut cards {
        c.favorited = fav_set.contains(c.id);
    }
    let mut highlights: Vec<CardCtx<'_>> = Vec::new();
    for fav_id in &favorites {
        if let Some(c) = cards.iter().find(|c| c.id == fav_id.as_str()) {
            highlights.push(c.clone());
        }
    }
    for c in &cards {
        if c.featured && !c.favorited {
            highlights.push(c.clone());
        }
    }
    let signed_in_user = username.is_some();

    let type_chips = build_type_chips(&cards);
    let subjects = unique_subjects(&cards);

    // Landing customization: read from DB when available
    // (admin-editable), fall back to the YAML-derived value
    // otherwise (Phase 1 / no-DB deployments).
    let lc = match state.db.as_ref() {
        Some(db) => crate::db::landing::fetch(db)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(error = ?err, "landing customization fetch failed; using YAML");
                state.config.proxy.landing_customization.clone()
            }),
        None => state.config.proxy.landing_customization.clone(),
    };

    // Sanitize the header colours through the same charset guard as the
    // per-theme palette (#720 audit P5): the editor is Admin-only, but a
    // stray `;`/`}`/`<` in `header-bg`/`header-fg` would corrupt the
    // inline `style`. The charset still passes `linear-gradient(...)`
    // (alphanumerics + `(),%.- `), so the gradient builder keeps working;
    // it only drops values that could break out of the declaration.
    let header_bg = sanitize_css_color(&lc.header_bg);
    let header_fg = sanitize_css_color(&lc.header_fg);
    let header_bg_dark = sanitize_css_color(&lc.header_bg_dark);
    let header_fg_dark = sanitize_css_color(&lc.header_fg_dark);
    let header_style = build_header_style(
        header_bg.as_deref(),
        header_fg.as_deref(),
        header_bg_dark.as_deref(),
        header_fg_dark.as_deref(),
    );
    let intro = lc
        .intro_locales
        .get(loc.code())
        .cloned()
        .or_else(|| lc.intro.clone())
        .unwrap_or_default();

    // Intro presentation (#1065). The image only applies to the banner,
    // and only when it is a bare library filename (`intro_image_filename`
    // already refuses paths on save; YAML-imported values are re-checked
    // here).
    let intro_style = lc.effective_intro_style();
    let intro_bg_url = if intro_style == "banner" {
        lc.effective_intro_image()
            .filter(|f| !f.starts_with('.') && !f.contains(['/', '\\']))
            .map(|f| format!("{}/assets/img/{}", state.base_path, urlencoding::encode(f)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    // Structured banner content (#1129). Everything below is empty unless
    // the style is `banner`, so the other styles render as before.
    let is_banner = intro_style == "banner";
    let banner_bg_color = is_banner
        .then(|| sanitize_css_color(&lc.intro_bg_color))
        .flatten();
    // The custom background is ONE value for both themes, so the text
    // cannot stay on the theme's colour: a light background would get the
    // dark theme's light text. Without an explicit text colour, pick the
    // readable one from the background itself.
    //
    // Not over a photo, though: there the image and its theme-following
    // wash are what is painted, not the colour, and the theme's own text
    // colour is the one made to read on that wash.
    let banner_text_color = is_banner
        .then(|| {
            sanitize_css_color(&lc.intro_text_color).or_else(|| {
                banner_bg_color
                    .as_deref()
                    .filter(|_| intro_bg_url.is_empty())
                    .and_then(contrast_text)
                    .map(str::to_string)
            })
        })
        .flatten();
    // The colour that reads ON the text colour (the action button is
    // filled with the text colour). Unknown for a text colour we cannot
    // judge (`rgb(…)`, a named one): then the button keeps its own look.
    let banner_on_fg = banner_text_color.as_deref().and_then(contrast_text);
    let intro_banner_vars = {
        let mut parts = Vec::new();
        if let Some(bg) = &banner_bg_color {
            parts.push(format!("--banner-bg:{bg}"));
        }
        if let Some(fg) = &banner_text_color {
            parts.push(format!("--banner-fg:{fg}"));
            if let Some(on_fg) = banner_on_fg {
                parts.push(format!("--banner-on-fg:{on_fg}"));
            }
        }
        match (parts.is_empty(), intro_bg_url.is_empty()) {
            (true, _) => String::new(),
            // After the inline `background-image:url(…)`.
            (false, false) => format!(";{}", parts.join(";")),
            (false, true) => parts.join(";"),
        }
    };
    let intro_eyebrows: Vec<String> = if is_banner {
        lc.effective_intro_eyebrows()
            .into_iter()
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let intro_title = is_banner
        .then(|| lc.effective_intro_title())
        .flatten()
        .unwrap_or_default()
        .to_string();
    let (intro_cta_label, intro_cta_url) = is_banner
        .then(|| lc.effective_intro_cta())
        .flatten()
        .map(|(l, u)| (l.to_string(), banner_href(&state.base_path, u)))
        .unwrap_or_default();
    let intro_logo_url = is_banner
        .then(|| lc.effective_intro_logo())
        .flatten()
        .filter(|f| !f.starts_with('.') && !f.contains(['/', '\\']))
        .map(|f| format!("{}/assets/img/{}", state.base_path, urlencoding::encode(f)))
        .unwrap_or_default();
    let (intro_top_link_label, intro_top_link_url) = is_banner
        .then(|| lc.effective_intro_top_link())
        .flatten()
        .map(|(l, u)| (l.to_string(), banner_href(&state.base_path, u)))
        .unwrap_or_default();
    let intro_quick_links: Vec<BannerQuickLink> = if is_banner {
        lc.effective_intro_quick_links()
            .into_iter()
            .map(|(label, url)| BannerQuickLink {
                label: label.to_string(),
                url: url
                    .map(|u| banner_href(&state.base_path, u))
                    .unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let has_banner_extras = !intro_eyebrows.is_empty()
        || !intro_title.is_empty()
        || !intro_cta_url.is_empty()
        || !intro_logo_url.is_empty()
        || !intro_top_link_url.is_empty()
        || !intro_quick_links.is_empty();
    let intro_class = intro_classes(
        intro_style,
        lc.effective_intro_align(),
        !intro_bg_url.is_empty(),
        BannerLook {
            theme: lc.effective_intro_banner_theme(),
            size: lc.effective_intro_banner_size(),
            has_custom_bg: banner_bg_color.is_some(),
            has_custom_fg: banner_text_color.is_some(),
            has_on_fg: banner_on_fg.is_some(),
        },
    );

    // SEO: explicit overrides win; otherwise sensible fallbacks
    // (title → localized `landing-title`, description → intro).
    let not_blank = |s: &Option<String>| {
        s.as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    // Browser-tab `<title>` + `og:title` (#926 pt. 1): the explicit
    // `seo-title` wins; otherwise the SAME chain the header uses —
    // editor title → `proxy.title` → the localized default. This used
    // to skip `proxy.title` entirely, so a YAML `title:` changed the
    // header but never the tab, which read as "title doesn't work".
    let page_title = not_blank(&lc.seo_title)
        .or_else(|| not_blank(&lc.title))
        .unwrap_or_else(|| {
            let cfg = state.config.proxy.title.trim();
            if cfg.is_empty() {
                state.locales.t(loc, "landing-title", None)
            } else {
                cfg.to_string()
            }
        });
    // The meta-description fallback wants PLAIN text — strip the
    // Markdown markers instead of leaking `**` into the tag (#812).
    let seo_description = not_blank(&lc.seo_description)
        .unwrap_or_else(|| crate::markdown::strip_inline(&intro));
    // Social-share image with an auto-default chain: the explicit
    // `og-image` wins; otherwise the operator's header-left brand logo
    // (the one that replaces the Ruscker mark) is reused so a shared link
    // carries the portal's identity without setting it twice; otherwise
    // the built-in Ruscker mark. A root-absolute path carries the base
    // path so it resolves under `--base-path` (#328); a full URL is left
    // untouched. (For best social rendering operators should still upload
    // a ~1200×630 raster — an SVG logo may not render on every platform.)
    let og_raw = not_blank(&lc.og_image)
        .or_else(|| {
            lc.logos
                .iter()
                .find(|l| l.slot == "header" && l.align == "left" && !l.url.trim().is_empty())
                .map(|l| l.url.trim().to_string())
        })
        .unwrap_or_else(|| "/assets/brand/mark.svg".to_string());
    let og_image = if og_raw.starts_with("http://")
        || og_raw.starts_with("https://")
        || og_raw.starts_with("//")
    {
        og_raw
    } else if og_raw.starts_with('/') {
        format!("{}{}", state.base_path, og_raw)
    } else {
        og_raw
    };
    // Analytics: a provider snippet (GA/Plausible/Matomo) built from the
    // picker, prepended to any raw `analytics-html` escape hatch. The
    // provider's CSP origins are folded into `origins` below.
    let mut analytics_html = not_blank(&lc.analytics_html).unwrap_or_default();
    let provider_origins = match analytics_provider_snippet(
        lc.effective_analytics_provider(),
        lc.analytics_key.as_deref().unwrap_or_default(),
    ) {
        Some((snippet, origins)) => {
            analytics_html = if analytics_html.is_empty() {
                snippet
            } else {
                format!("{snippet}\n{analytics_html}")
            };
            origins
        }
        None => String::new(),
    };
    let custom_css = not_blank(&lc.custom_css).unwrap_or_default();

    // Custom HTML blocks (DB-only). Split into the two slots; collect
    // their CSP origins alongside the analytics ones so embedded
    // content can load.
    let (mut blocks_top, mut blocks_bottom) = (Vec::new(), Vec::new());
    let mut origins = not_blank(&lc.analytics_origins).unwrap_or_default();
    if !provider_origins.is_empty() {
        if !origins.is_empty() {
            origins.push(' ');
        }
        origins.push_str(&provider_origins);
    }
    if let Some(db) = state.db.as_ref() {
        match crate::db::landing_blocks::list_enabled(db).await {
            Ok(blocks) => {
                for b in blocks {
                    if !b.csp_origins.trim().is_empty() {
                        origins.push(' ');
                        origins.push_str(b.csp_origins.trim());
                    }
                    match b.slot.as_str() {
                        "bottom" => blocks_bottom.push(b),
                        _ => blocks_top.push(b),
                    }
                }
            }
            Err(err) => tracing::warn!(error = ?err, "landing blocks fetch failed"),
        }
    }
    let analytics_origins = origins.trim().to_string();

    // Header title/subtitle (#468): the editor override wins; otherwise
    // the configured `proxy.title`, then the localized default. This also
    // fixes the header ignoring `proxy.title` (it used to always show the
    // i18n `landing-title`).
    let cfg_title = state.config.proxy.title.trim();
    let header_title = not_blank(&lc.title).unwrap_or_else(|| {
        if cfg_title.is_empty() {
            state.locales.t(loc, "landing-title", None)
        } else {
            cfg_title.to_string()
        }
    });
    // The subtitle is optional (#468): a blank override hides it entirely
    // (the template skips the `<p>` when empty). The localized default is
    // only a placeholder hint in the editor, not a forced fallback.
    let header_subtitle = not_blank(&lc.subtitle).unwrap_or_default();

    // Per-theme color overrides (#475) → a small `<style>` setting the
    // theme CSS variables for light / dark / OS-auto.
    let mut theme_style = build_theme_style(&lc.theme_colors);
    // Portal-wide default cover (#720; per-theme #790): CSS rules on
    // `.rcover-bg.rcover-default` — the class the template gives a
    // cover-less card — instead of the old per-card inline style, so the
    // dark value follows the client-side theme toggle. The 2-class
    // selector deliberately TIES the `.cover-gradient .rcover-bg`
    // overlay's specificity and wins by source order (this <style> comes
    // after the stylesheet), mirroring the inline behaviour: an explicit
    // default cover shows as-is, no overlay (the v0.2.3 grey-wash rule).
    // Values are admin-authored CSS, gated by the same breakout guard a
    // per-app cover gets and base-prefixed for embedded url(/assets/…).
    {
        let guard = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|c| !c.is_empty() && crate::view_model::is_safe_cover_value(c))
                .map(|c| crate::view_model::prefix_css_asset_urls(c, &state.base_path))
        };
        let light = guard(lc.effective_card_cover_default());
        let dark = guard(lc.effective_card_cover_default_dark());
        if let Some(l) = &light {
            theme_style.push_str(&format!(".rcover-bg.rcover-default{{background:{l};}}"));
        }
        if let Some(d) = &dark {
            theme_style.push_str(&format!(
                "@media (prefers-color-scheme:dark){{:root:not([data-theme=\"light\"]) .rcover-bg.rcover-default{{background:{d};}}}}"
            ));
            theme_style.push_str(&format!(
                ":root[data-theme=\"dark\"] .rcover-bg.rcover-default{{background:{d};}}"
            ));
        }
    }

    // Operator default theme for a cookieless visitor: when the request
    // carries no explicit light/dark choice (Auto), honor the configured
    // `default-theme`. The visitor's own toggle still overrides it (it sets
    // the cookie, which makes `theme` non-Auto here).
    let theme = if theme.is_auto() {
        match lc.default_theme.as_deref() {
            Some("light") => Theme::Light,
            Some("dark") => Theme::Dark,
            _ => theme,
        }
    } else {
        theme
    };
    let page = LandingPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        cards,
        type_chips,
        subjects,
        intro: crate::markdown::render_inline(&intro),
        intro_class,
        intro_bg_url,
        intro_banner_vars,
        intro_eyebrows,
        intro_title,
        intro_cta_label,
        intro_cta_url,
        intro_logo_url,
        intro_top_link_label,
        intro_top_link_url,
        intro_quick_links,
        has_banner_extras,
        header_title,
        header_subtitle,
        // Footer override (blank ⇒ the default version+wordmark lockup).
        footer: lc.footer.clone().unwrap_or_default(),
        theme_style,
        header_style,
        page_title,
        seo_description,
        og_image,
        analytics_html,
        custom_css,
        logos: lc.logos.clone(),
        blocks_top,
        blocks_bottom,
        signed_in: session.is_some(),
        viewer_name: username.unwrap_or_default(),
        can_panel: session.as_ref().map(|s| s.role.can_manage()).unwrap_or(false),
        can_request_access: session.as_ref().is_some_and(|s| s.actor.is_some())
            && crate::routes::access_requests::is_public_enabled(&state).await,
        // Deploy policy from YAML config (not the DB editor): whether
        // anonymous visitors see the "Sign in" entrance (#156).
        show_admin_link: state
            .config
            .proxy
            .landing_customization
            .effective_show_admin_link(),
        // Carousel toggle from the DB-backed editor (#506).
        show_highlights: lc.effective_show_highlights(),
        highlights,
        signed_in_user,
        // Appearance options (#623 / ruscker-06).
        show_search: lc.effective_show_search(),
        show_filters: lc.effective_show_filters(),
        logo_mode: lc.effective_logo_mode().to_string(),
        logo_size: lc.effective_logo_size(),
        logo_margin: lc.effective_logo_margin(),
        header_preset: lc.effective_header_preset().to_string(),
        card_cover: lc.effective_card_cover().to_string(),
        catalog_layout: lc.effective_catalog_layout().to_string(),
        catalog_density: lc.effective_catalog_density().to_string(),
        catalog_sections_by: lc.effective_catalog_sections_by().to_string(),
    };
    let mut resp = render(&page);
    // The landing is personalized (cards are access-filtered per viewer)
    // AND admin-mutable (the appearance editor changes it live), so it
    // must never be cached by the browser or a shared proxy/CDN — a
    // cached copy both leaks one viewer's restricted cards to another and
    // makes editor changes appear "not to take" until the cache expires.
    // `private` keeps shared caches from storing it; `no-cache` forces a
    // revalidation (there's no validator, so effectively a refetch). See
    // the `/box`-behind-a-proxy report (#701 follow-up).
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    // Widen *this page's* CSP so the analytics script can load/report.
    // `security_headers` uses `or_insert`, so this handler-set value
    // wins. Only applied when the operator listed origins.
    if !analytics_origins.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&crate::content_security_policy(&analytics_origins)) {
            resp.headers_mut()
                .insert(header::CONTENT_SECURITY_POLICY, v);
        }
    }
    resp
}

/// Modifier classes for the landing intro (#1065), appended to the base
/// `.landing-intro` class (each with a leading space).
///
/// - `text` ⇒ nothing at all: the paragraph renders exactly as before
///   #1065, whatever `intro-align` says (its justified flow IS the
///   "left" of this style).
/// - `card` ⇒ `--card`, plus `--center` when centred.
/// - `banner` ⇒ `--banner` (centred by default in CSS), plus `--left`
///   when left-aligned and `has-image` when a background image is set
///   (which switches on the readability overlay).
fn intro_classes(style: &str, align: &str, has_image: bool, look: BannerLook<'_>) -> String {
    let BannerLook {
        theme: banner_theme,
        size: banner_size,
        has_custom_bg,
        has_custom_fg,
        has_on_fg,
    } = look;
    let mut c = String::new();
    match style {
        "banner" => {
            c.push_str(" landing-intro--banner");
            if align == "left" {
                c.push_str(" landing-intro--left");
            }
            if has_image {
                c.push_str(" has-image");
            }
            match banner_theme {
                "solid" => c.push_str(" landing-intro--banner-solid"),
                "subtle" => c.push_str(" landing-intro--banner-subtle"),
                _ => {}
            }
            match banner_size {
                "compact" => c.push_str(" landing-intro--banner-compact"),
                "spacious" => c.push_str(" landing-intro--banner-spacious"),
                _ => {}
            }
            if has_custom_bg {
                c.push_str(" has-custom-bg");
            }
            if has_custom_fg {
                c.push_str(" has-custom-fg");
            }
            // Only with a known label colour does the action button
            // take the banner's colours.
            if has_on_fg {
                c.push_str(" has-on-fg");
            }
        }
        "card" => {
            c.push_str(" landing-intro--card");
            if align == "center" {
                c.push_str(" landing-intro--center");
            }
        }
        _ => {}
    }
    c
}

/// Centralized `askama::Template` → axum `Response`. Replaces the
/// deprecated `askama_axum` crate.
fn render<T: Template>(t: &T) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(error = ?err, "template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "template error").into_response()
        }
    }
}

/// Build the standard analytics snippet + CSP origins for a provider + site
/// key (appearance editor, ruscker-06). Returns `None` for `none`/blank or
/// a key that fails the provider's charset — the key is admin-trusted but
/// still lands in a `<script>`, so we keep it to the strict shape each
/// provider expects. The raw `analytics-html` escape hatch is unaffected.
fn analytics_provider_snippet(provider: &str, key: &str) -> Option<(String, String)> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    match provider {
        // GA4 measurement id, e.g. G-XXXXXXX.
        "ga" => {
            if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return None;
            }
            let html = format!(
                "<script async src=\"https://www.googletagmanager.com/gtag/js?id={id}\"></script>\
                 <script>window.dataLayer=window.dataLayer||[];function gtag(){{dataLayer.push(arguments);}}\
                 gtag('js',new Date());gtag('config','{id}');</script>",
                id = key
            );
            Some((
                html,
                "https://www.googletagmanager.com https://www.google-analytics.com".into(),
            ))
        }
        // Plausible domain, e.g. example.com.
        "plausible" => {
            if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
                return None;
            }
            let html = format!(
                "<script defer data-domain=\"{d}\" src=\"https://plausible.io/js/script.js\"></script>",
                d = key
            );
            Some((html, "https://plausible.io".into()))
        }
        // Matomo: key is "https://matomo.host|siteId".
        "matomo" => {
            let (url, site) = key.split_once('|')?;
            let url = url.trim().trim_end_matches('/');
            let site = site.trim();
            let clean_url = url.starts_with("https://")
                && !url
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'));
            if !clean_url || site.is_empty() || !site.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let html = format!(
                "<script>var _paq=window._paq=window._paq||[];_paq.push(['trackPageView']);\
                 _paq.push(['enableLinkTracking']);(function(){{var u=\"{url}/\";\
                 _paq.push(['setTrackerUrl',u+'matomo.php']);_paq.push(['setSiteId','{site}']);\
                 var d=document,g=d.createElement('script'),s=d.getElementsByTagName('script')[0];\
                 g.async=true;g.src=u+'matomo.js';s.parentNode.insertBefore(g,s);}})();</script>",
                url = url, site = site
            );
            Some((html, url.to_string()))
        }
        _ => None,
    }
}

/// A banner link as written in the page: a site-relative `/path` gets
/// the mount prefix (so it works when Ruscker is served under a
/// subpath); absolute URLs and `#anchors` go out as they are.
///
/// A path that already carries the prefix (copied from the address bar of
/// the deployed portal, `/box/app/demo/`) is left alone instead of
/// becoming `/box/box/…`.
fn banner_href(base_path: &str, url: &str) -> String {
    let already_prefixed = !base_path.is_empty()
        && url
            .strip_prefix(base_path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']));
    if url.starts_with('/') && !already_prefixed {
        format!("{base_path}{url}")
    } else {
        url.to_string()
    }
}

/// The text colour that reads on `css` — near-black or white — judged
/// from the hex colours in it (one colour, or the stops of a gradient,
/// averaged). `None` when it holds no hex colour (`rgb(…)`, a named
/// colour) or a translucent one (`#0000`, `#11223380`): what shows
/// through is the page, which changes with the theme. Then the caller
/// keeps the theme's text colour.
///
/// The cut is the WCAG contrast ratio: whichever of the two candidates
/// contrasts more with the background's relative luminance.
fn contrast_text(css: &str) -> Option<&'static str> {
    const DARK: &str = "#18181b";
    const LIGHT: &str = "#ffffff";
    let stops = hex_colors(css)?;
    if stops.is_empty() {
        return None;
    }
    let lum = stops.iter().map(|c| relative_luminance(*c)).sum::<f64>() / stops.len() as f64;
    let dark_lum = relative_luminance((0x18, 0x18, 0x1b));
    let with_light = 1.05 / (lum + 0.05);
    let with_dark = (lum + 0.05) / (dark_lum + 0.05);
    Some(if with_light >= with_dark { LIGHT } else { DARK })
}

/// Every `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` in a CSS value, as
/// `(r, g, b)`. `None` when any of them is not fully opaque.
fn hex_colors(css: &str) -> Option<Vec<(u8, u8, u8)>> {
    let mut out = Vec::new();
    for chunk in css.split('#').skip(1) {
        let digits: Vec<u8> = chunk
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .filter_map(|c| c.to_digit(16).map(|d| d as u8))
            .collect();
        let opaque = match digits.len() {
            4 => digits[3] == 15,
            8 => digits[6] == 15 && digits[7] == 15,
            _ => true,
        };
        if !opaque {
            return None;
        }
        match digits.len() {
            3 | 4 => out.push((digits[0] * 17, digits[1] * 17, digits[2] * 17)),
            6 | 8 => out.push((
                digits[0] * 16 + digits[1],
                digits[2] * 16 + digits[3],
                digits[4] * 16 + digits[5],
            )),
            _ => {}
        }
    }
    Some(out)
}

/// WCAG relative luminance of an sRGB colour, 0 (black) to 1 (white).
fn relative_luminance((r, g, b): (u8, u8, u8)) -> f64 {
    fn channel(v: u8) -> f64 {
        let c = f64::from(v) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// Accept a CSS colour (or gradient) value only if it can't break out of
/// the declaration / inline `style` it lands in — even though the editor
/// is Admin-only, a stray `}`/`;`/`<`/`:`/quote would corrupt the
/// surrounding `<style>` or `style="…"`. Charset-based: alphanumerics
/// plus `# ( ) , % . - space`, which passes `#rrggbb`, `rgb()/hsl()`,
/// bare keywords AND `linear-/radial-gradient(...)`, while rejecting
/// anything that could escape the value (used for per-theme palette
/// colours and the header background/foreground, #720 P5).
fn sanitize_css_color(s: &Option<String>) -> Option<String> {
    let t = s.as_deref().map(str::trim).filter(|t| !t.is_empty())?;
    let ok = t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '#' | '(' | ')' | ',' | '%' | '.' | ' ' | '-'));
    ok.then(|| t.to_string())
}

/// Build the `<style>` body that recolors the theme CSS variables from
/// the operator's overrides (#475). Light values land on `:root` (the
/// base, which also covers OS-auto-light); dark values land on both the
/// explicit `[data-theme="dark"]` and the OS-auto-dark media query —
/// mirroring the cascade in `input.css`. Empty when nothing is set.
/// Build the `<style>` rules for the operator's custom header colours
/// (#784). Light values land on `#portal-hdr` directly (and, with no
/// dark override, also serve the dark theme — the pre-#784 behaviour);
/// dark values override under the explicit `[data-theme="dark"]` and
/// the OS-auto-dark media query, mirroring `build_theme_style`'s
/// cascade. Inputs are already `sanitize_css_color`-guarded.
fn build_header_style(
    bg: Option<&str>,
    fg: Option<&str>,
    bg_dark: Option<&str>,
    fg_dark: Option<&str>,
) -> String {
    fn decl(bg: Option<&str>, fg: Option<&str>) -> String {
        let mut s = String::new();
        if let Some(b) = bg {
            s.push_str(&format!("background:{b};"));
        }
        if let Some(f) = fg {
            s.push_str(&format!("color:{f};"));
        }
        s
    }
    let light = decl(bg, fg);
    let dark = decl(bg_dark, fg_dark);
    let mut css = String::new();
    if !light.is_empty() {
        css.push_str(&format!("#portal-hdr{{{light}}}"));
    }
    if !dark.is_empty() {
        css.push_str(&format!(
            "@media (prefers-color-scheme:dark){{:root:not([data-theme=\"light\"]) #portal-hdr{{{dark}}}}}"
        ));
        css.push_str(&format!(":root[data-theme=\"dark\"] #portal-hdr{{{dark}}}"));
    }
    css
}

/// What identifies THIS portal to a visitor: its name, its logo and its
/// colours, as set in the Appearance editor. The sign-in page uses it so
/// a person entering a password sees the portal they know, not a generic
/// product screen (#1080).
pub(crate) struct PortalBrand {
    /// Editor title → `proxy.title` → the localized default (the same
    /// chain as the landing header).
    pub title: String,
    /// The first header-left logo, mount-prefixed; `None` ⇒ built-in mark.
    pub logo_src: Option<String>,
    /// CSS that recolours the theme variables (per-theme palette); may
    /// be empty. Already sanitized by [`build_theme_style`].
    pub theme_style: String,
    /// Sign-in page layout (#1083): `card` | `split` | `minimal`.
    pub login_layout: &'static str,
    /// Side image of the split layout, mount-prefixed; only ever a file
    /// of the Media library.
    pub login_image_src: Option<String>,
}

/// Resolve the portal's brand from the database (or the YAML when there
/// is none). Never fails: on any error it degrades to the defaults.
pub(crate) async fn portal_brand(state: &AppState, loc: Locale) -> PortalBrand {
    let lc = match state.db.as_ref() {
        Some(db) => crate::db::landing::fetch(db)
            .await
            .unwrap_or_else(|_| state.config.proxy.landing_customization.clone()),
        None => state.config.proxy.landing_customization.clone(),
    };
    let title = lc
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let cfg = state.config.proxy.title.trim();
            if cfg.is_empty() {
                state.locales.t(loc, "landing-title", None)
            } else {
                cfg.to_string()
            }
        });
    // Only a logo served by this portal (a root-absolute path, i.e. a
    // Media-library file). An external URL would be blocked by the page's
    // CSP anyway — a broken image next to a password field — and a
    // relative one would resolve under `/admin/`. Anything else falls
    // back to the built-in mark.
    let logo_src = lc
        .logos
        .iter()
        .find(|l| l.slot == "header" && l.align == "left")
        .filter(|l| l.url.starts_with('/') && !l.url.starts_with("//"))
        .map(|l| format!("{}{}", state.base_path, l.url));
    let login_layout = match lc.effective_login_layout() {
        "split" => "split",
        "minimal" => "minimal",
        _ => "card",
    };
    // Re-validated here (bare filename) even though the editor already
    // normalises it: the value may also come from YAML.
    let login_image_src = lc
        .effective_login_image()
        .and_then(crate::routes::admin::landing::intro_image_filename)
        .map(|f| format!("{}/assets/img/{}", state.base_path, urlencoding::encode(&f)));
    PortalBrand {
        title,
        logo_src,
        theme_style: build_theme_style(&lc.theme_colors),
        login_layout,
        login_image_src,
    }
}

fn build_theme_style(tc: &ruscker_config::ThemeColors) -> String {
    fn vars(p: &ruscker_config::ThemePalette) -> String {
        let mut s = String::new();
        if let Some(c) = sanitize_css_color(&p.bg) {
            s.push_str(&format!("--bg:{c};"));
        }
        if let Some(c) = sanitize_css_color(&p.text) {
            s.push_str(&format!("--text:{c};"));
        }
        if let Some(c) = sanitize_css_color(&p.accent) {
            s.push_str(&format!("--color-teal-600:{c};"));
        }
        s
    }
    let light = vars(&tc.light);
    let dark = vars(&tc.dark);
    let mut css = String::new();
    if !light.is_empty() {
        css.push_str(&format!(":root{{{light}}}"));
    }
    if !dark.is_empty() {
        css.push_str(&format!(
            "@media (prefers-color-scheme:dark){{:root:not([data-theme=\"light\"]){{{dark}}}}}"
        ));
        css.push_str(&format!(":root[data-theme=\"dark\"]{{{dark}}}"));
    }
    css
}

#[cfg(test)]
mod analytics_tests {
    use super::analytics_provider_snippet;

    #[test]
    fn ga_snippet_built_from_measurement_id() {
        let (html, origins) = analytics_provider_snippet("ga", "G-ABC123").unwrap();
        assert!(html.contains("gtag/js?id=G-ABC123"));
        assert!(origins.contains("googletagmanager.com"));
    }

    #[test]
    fn plausible_snippet_built_from_domain() {
        let (html, origins) = analytics_provider_snippet("plausible", "example.com").unwrap();
        assert!(html.contains("data-domain=\"example.com\""));
        assert_eq!(origins, "https://plausible.io");
    }

    #[test]
    fn matomo_needs_url_and_numeric_site() {
        let (html, origins) =
            analytics_provider_snippet("matomo", "https://m.example.com|7").unwrap();
        assert!(html.contains("setSiteId','7'"));
        assert_eq!(origins, "https://m.example.com");
        // Bad shapes are rejected.
        assert!(analytics_provider_snippet("matomo", "https://m.example.com|abc").is_none());
        assert!(analytics_provider_snippet("matomo", "ftp://x|1").is_none());
    }

    #[test]
    fn rejects_blank_and_injection_chars() {
        assert!(analytics_provider_snippet("ga", "").is_none());
        assert!(analytics_provider_snippet("ga", "G-X\"><script>").is_none());
        assert!(analytics_provider_snippet("none", "x").is_none());
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::{banner_href, contrast_text, hex_colors, sanitize_css_color};

    #[test]
    fn contrast_text_picks_the_readable_colour() {
        assert_eq!(contrast_text("#ffffff"), Some("#18181b"));
        assert_eq!(contrast_text("#fef3c7"), Some("#18181b"));
        assert_eq!(contrast_text("#000"), Some("#ffffff"));
        assert_eq!(contrast_text("#0f6e56"), Some("#ffffff"));
        assert_eq!(
            contrast_text("linear-gradient(135deg, #1e3a8a 0%, #0f172a 100%)"),
            Some("#ffffff")
        );
        // No hex colour to judge from: the caller keeps the theme's text.
        assert_eq!(contrast_text("rgb(15, 110, 86)"), None);
        assert_eq!(contrast_text("teal"), None);
        assert_eq!(
            hex_colors("#abc, #112233ff and #12 #zzz"),
            Some(vec![(170, 187, 204), (17, 34, 51)])
        );
        // Translucent: the page shows through, so there is no one answer.
        assert_eq!(contrast_text("#0000"), None);
        assert_eq!(contrast_text("linear-gradient(90deg, #000 0%, #00000080 100%)"), None);
        assert_eq!(contrast_text("#000f"), Some("#ffffff"));
    }

    #[test]
    fn banner_href_prefixes_only_site_relative_paths() {
        assert_eq!(banner_href("/box", "/docs"), "/box/docs");
        assert_eq!(banner_href("", "/docs"), "/docs");
        assert_eq!(banner_href("/box", "#catalog"), "#catalog");
        // Already carrying the prefix: not doubled. A mere look-alike is.
        assert_eq!(banner_href("/box", "/box/app/demo/"), "/box/app/demo/");
        assert_eq!(banner_href("/box", "/box"), "/box");
        assert_eq!(banner_href("/box", "/boxes"), "/box/boxes");
        assert_eq!(banner_href("/box", "https://example.org/x"), "https://example.org/x");
    }

    fn san(s: &str) -> Option<String> {
        sanitize_css_color(&Some(s.to_string()))
    }

    #[test]
    fn passes_colours_and_gradients() {
        assert_eq!(san("#0f6e56").as_deref(), Some("#0f6e56"));
        assert_eq!(san("rgb(15, 110, 86)").as_deref(), Some("rgb(15, 110, 86)"));
        assert!(san("linear-gradient(135deg, #ff0000 0%, #0000ff 100%)").is_some());
        assert!(san("radial-gradient(circle, #fff 0%, #000 100%)").is_some());
    }

    #[test]
    fn rejects_declaration_breakouts() {
        // `;`/`}`/`<`/`:`/quotes can't escape the inline style — all dropped.
        assert!(san("red; } body { display:none").is_none());
        assert!(san("#fff\"></style><script>alert(1)</script>").is_none());
        assert!(san("url('/x.png')").is_none()); // `/` + `:` + quote rejected
        assert!(san("expression(alert(1))").is_some()); // harmless: no breakout chars, and `expression()` is dead in modern browsers
    }
}
