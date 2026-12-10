//! Admin > Landing-page editor.
//!
//! MVP scope (matches what `LandingCustomization` already
//! supports): header background + foreground colors, fallback
//! intro paragraph, and per-locale intro overrides for the four
//! shipped languages.
//!
//! The mockup `docs/mockups/admin-landing-editor.html` shows a
//! bigger vision: drag-to-reorder sections, custom HTML blocks,
//! analytics, OG tags. Those need schema additions and ship in
//! later slices on this branch.

use askama::Template;
use axum::{
    extract::{Form, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use ruscker_config::LandingCustomization;
use serde::Deserialize;
use std::collections::HashMap;

use super::blocks::{grouped_blocks, SlotGroup};
use crate::auth::{RequireAdmin, Role};
use crate::db;
use crate::db::landing_blocks;
use crate::i18n::{Locale, Locales};
use crate::theme::Theme;
use crate::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/landing", get(index).post(save))
        .route("/admin/landing/appearance/reset", post(reset_appearance))
}

#[derive(Template)]
#[template(path = "admin/landing.html")]
struct LandingPage<'a> {
    locale: Locale,
    theme: Theme,
    locales: &'a Locales,
    locales_all: &'static [Locale],
    /// Mount prefix for base-path-correct URLs (#294).
    base: std::sync::Arc<str>,
    nav_section: &'static str,
    /// Current session role (always Admin here) - drives nav gating.
    role: Role,
    form: LandingForm,
    flash_saved: bool,
    flash_error: Option<String>,
    /// The portal title (read from config — operator can't change
    /// it through this form yet; it's set in the YAML).
    portal_title: String,
    /// Custom HTML blocks, grouped per slot. The blocks editor is
    /// folded into this page (#242) and rendered below the form.
    groups: Vec<SlotGroup>,
    /// Media-library filenames for the logos picker (#451) — the same
    /// shared gallery the spec form uses (includes the built-in logos
    /// seeded into the library, #433). Empty when no DB is wired.
    logo_images: Vec<String>,
}

impl<'a> LandingPage<'a> {
    fn t(&self, key: &str) -> String {
        self.locales.t(self.locale, key, None)
    }

    /// JSON literal for Alpine x-data. Same trick as the spec
    /// form: don't `|safe` it — Askama auto-escape turns quotes
    /// into `&quot;` so the attribute parses cleanly.
    fn form_initial_json(&self) -> String {
        serde_json::to_string(&self.form).unwrap_or_else(|_| "{}".into())
    }

    /// JSON array of media-library filenames for the logos picker (#451),
    /// passed as the 2nd argument to the Alpine `landingForm` factory —
    /// mirrors the spec form's `logo_images_json`.
    fn logo_images_json(&self) -> String {
        serde_json::to_string(&self.logo_images).unwrap_or_else(|_| "[]".into())
    }
}

/// Flat form structure mirroring the customization fields. The
/// 4 named per-locale intros keep the form simple instead of
/// pushing a dynamic key/value table; if a fifth language ever
/// ships, this struct and the template add one field each.
#[derive(Debug, Default, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct LandingForm {
    pub title: String,
    pub subtitle: String,
    pub footer: String,
    pub default_theme: String,
    #[serde(default)]
    pub show_search: String,
    #[serde(default)]
    pub show_filters: String,
    pub logo_mode: String,
    pub logo_size: String,
    pub logo_margin: String,
    pub header_preset: String,
    pub card_cover: String,
    pub card_cover_default: String,
    // Dark-theme default cover (#790); blank ⇒ inherit the light value.
    #[serde(default)]
    pub card_cover_default_dark: String,
    pub catalog_layout: String,
    pub catalog_density: String,
    // Grouping of the `sections` layout (#1066): `type` | `subject`;
    // blank ⇒ `type`.
    #[serde(default)]
    pub catalog_sections_by: String,
    pub analytics_provider: String,
    pub analytics_key: String,
    // Per-theme color overrides (#475); blank ⇒ keep the theme default.
    pub theme_light_bg: String,
    pub theme_light_text: String,
    pub theme_light_accent: String,
    pub theme_dark_bg: String,
    pub theme_dark_text: String,
    pub theme_dark_accent: String,
    pub header_bg: String,
    pub header_fg: String,
    // Dark-theme header colours (#784); blank ⇒ inherit the light values.
    #[serde(default)]
    pub header_bg_dark: String,
    #[serde(default)]
    pub header_fg_dark: String,
    pub intro: String,
    pub intro_pt: String,
    pub intro_en: String,
    pub intro_es: String,
    pub intro_fr: String,
    // Intro presentation (#1065): style `text`|`banner`|`card`, align
    // `left`|`center` (blank ⇒ the style's default), and the banner's
    // optional Media-library background filename.
    #[serde(default)]
    pub intro_style: String,
    #[serde(default)]
    pub intro_align: String,
    #[serde(default)]
    pub intro_image: String,
    #[serde(default)]
    pub intro_eyebrow: String,
    #[serde(default)]
    pub intro_title: String,
    #[serde(default)]
    pub intro_cta_label: String,
    #[serde(default)]
    pub intro_cta_url: String,
    #[serde(default)]
    pub intro_banner_theme: String,
    #[serde(default)]
    pub intro_banner_size: String,
    #[serde(default)]
    pub intro_bg_color: String,
    #[serde(default)]
    pub intro_text_color: String,
    #[serde(default)]
    pub intro_logo: String,
    #[serde(default)]
    pub intro_top_link_label: String,
    #[serde(default)]
    pub intro_top_link_url: String,
    /// Banner quick-access chips as a JSON array of `{label, url}` — the
    /// editor keeps the list in Alpine state and serializes it into this
    /// hidden field, like `logos_json`.
    #[serde(default)]
    pub intro_quick_links_json: String,
    // Sign-in page layout (#1083): ``|`split`|`minimal` (blank ⇒ card)
    // and the split layout's Media-library image filename.
    #[serde(default)]
    pub login_layout: String,
    #[serde(default)]
    pub login_image: String,
    pub seo_title: String,
    pub seo_description: String,
    pub og_image: String,
    pub analytics_html: String,
    pub analytics_origins: String,
    pub custom_css: String,
    /// Header/footer logos as a JSON array (the editor maintains the list
    /// client-side and submits it in one hidden field). Empty/blank ⇒ no
    /// logos.
    #[serde(default)]
    pub logos_json: String,
    /// "Featured" carousel toggle (#506) — an HTML checkbox: present ("on")
    /// when checked, absent when not (hence `#[serde(default)]`).
    #[serde(default)]
    pub show_highlights: String,
}

impl LandingForm {
    pub fn from_customization(lc: &LandingCustomization) -> Self {
        let g = |code: &str| lc.intro_locales.get(code).cloned().unwrap_or_default();
        let tc = &lc.theme_colors;
        let s = |o: &Option<String>| o.clone().unwrap_or_default();
        Self {
            title: lc.title.clone().unwrap_or_default(),
            subtitle: lc.subtitle.clone().unwrap_or_default(),
            footer: lc.footer.clone().unwrap_or_default(),
            default_theme: lc.default_theme.clone().unwrap_or_default(),
            // Checkboxes: default-on, so a missing stored value pre-checks.
            show_search: if lc.show_search.unwrap_or(true) { "on".into() } else { String::new() },
            show_filters: if lc.show_filters.unwrap_or(true) { "on".into() } else { String::new() },
            logo_mode: lc.logo_mode.clone().unwrap_or_else(|| "mark".into()),
            // Defaulted so the editor sliders show the effective value.
            logo_size: lc.logo_size.unwrap_or(28).to_string(),
            logo_margin: lc.logo_margin.unwrap_or(8).to_string(),
            header_preset: lc.header_preset.clone().unwrap_or_default(),
            card_cover: lc.card_cover.clone().unwrap_or_default(),
            card_cover_default: lc.card_cover_default.clone().unwrap_or_default(),
            card_cover_default_dark: lc.card_cover_default_dark.clone().unwrap_or_default(),
            catalog_layout: lc.catalog_layout.clone().unwrap_or_default(),
            catalog_density: lc.catalog_density.clone().unwrap_or_default(),
            catalog_sections_by: lc.catalog_sections_by.clone().unwrap_or_default(),
            analytics_provider: lc.analytics_provider.clone().unwrap_or_default(),
            analytics_key: lc.analytics_key.clone().unwrap_or_default(),
            theme_light_bg: s(&tc.light.bg),
            theme_light_text: s(&tc.light.text),
            theme_light_accent: s(&tc.light.accent),
            theme_dark_bg: s(&tc.dark.bg),
            theme_dark_text: s(&tc.dark.text),
            theme_dark_accent: s(&tc.dark.accent),
            header_bg: lc.header_bg.clone().unwrap_or_default(),
            header_fg: lc.header_fg.clone().unwrap_or_default(),
            header_bg_dark: lc.header_bg_dark.clone().unwrap_or_default(),
            header_fg_dark: lc.header_fg_dark.clone().unwrap_or_default(),
            intro: lc.intro.clone().unwrap_or_default(),
            intro_pt: g("pt"),
            intro_en: g("en"),
            intro_es: g("es"),
            intro_fr: g("fr"),
            intro_style: lc.intro_style.clone().unwrap_or_default(),
            intro_align: lc.intro_align.clone().unwrap_or_default(),
            intro_image: lc.intro_image.clone().unwrap_or_default(),
            intro_eyebrow: lc.intro_eyebrow.clone().unwrap_or_default(),
            intro_title: lc.intro_title.clone().unwrap_or_default(),
            intro_cta_label: lc.intro_cta_label.clone().unwrap_or_default(),
            intro_cta_url: lc.intro_cta_url.clone().unwrap_or_default(),
            intro_banner_theme: lc.intro_banner_theme.clone().unwrap_or_default(),
            intro_banner_size: lc.intro_banner_size.clone().unwrap_or_default(),
            intro_bg_color: lc.intro_bg_color.clone().unwrap_or_default(),
            intro_text_color: lc.intro_text_color.clone().unwrap_or_default(),
            intro_logo: lc.intro_logo.clone().unwrap_or_default(),
            intro_top_link_label: lc.intro_top_link_label.clone().unwrap_or_default(),
            intro_top_link_url: lc.intro_top_link_url.clone().unwrap_or_default(),
            intro_quick_links_json: serde_json::to_string(&lc.intro_quick_links)
                .unwrap_or_else(|_| "[]".into()),
            login_layout: lc.login_layout.clone().unwrap_or_default(),
            login_image: lc.login_image.clone().unwrap_or_default(),
            seo_title: lc.seo_title.clone().unwrap_or_default(),
            seo_description: lc.seo_description.clone().unwrap_or_default(),
            og_image: lc.og_image.clone().unwrap_or_default(),
            analytics_html: lc.analytics_html.clone().unwrap_or_default(),
            analytics_origins: lc.analytics_origins.clone().unwrap_or_default(),
            custom_css: lc.custom_css.clone().unwrap_or_default(),
            logos_json: serde_json::to_string(&lc.logos).unwrap_or_else(|_| "[]".into()),
            // Pre-check the box from the stored value (defaults to on).
            show_highlights: if lc.effective_show_highlights() {
                "on".into()
            } else {
                String::new()
            },
        }
    }

    pub fn into_customization(self) -> LandingCustomization {
        let mut intro_locales: HashMap<String, String> = HashMap::new();
        for (code, val) in [
            ("pt", self.intro_pt),
            ("en", self.intro_en),
            ("es", self.intro_es),
            ("fr", self.intro_fr),
        ] {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                intro_locales.insert(code.into(), trimmed.to_string());
            }
        }
        let theme_colors = ruscker_config::ThemeColors {
            light: ruscker_config::ThemePalette {
                bg: empty_to_none(self.theme_light_bg),
                text: empty_to_none(self.theme_light_text),
                accent: empty_to_none(self.theme_light_accent),
            },
            dark: ruscker_config::ThemePalette {
                bg: empty_to_none(self.theme_dark_bg),
                text: empty_to_none(self.theme_dark_text),
                accent: empty_to_none(self.theme_dark_accent),
            },
        };
        LandingCustomization {
            title: empty_to_none(self.title),
            subtitle: empty_to_none(self.subtitle),
            footer: empty_to_none(self.footer),
            // Only an explicit light/dark is a real override; auto/blank
            // means "let the OS decide", stored as NULL.
            default_theme: match self.default_theme.trim() {
                "light" => Some("light".into()),
                "dark" => Some("dark".into()),
                _ => None,
            },
            // Default-on checkboxes: store the explicit bool so an unchecked
            // box (absent ⇒ "") persists as false.
            show_search: Some(!self.show_search.trim().is_empty()),
            show_filters: Some(!self.show_filters.trim().is_empty()),
            logo_mode: empty_to_none(self.logo_mode),
            logo_size: self.logo_size.trim().parse::<i64>().ok(),
            logo_margin: self.logo_margin.trim().parse::<i64>().ok(),
            header_preset: empty_to_none(self.header_preset),
            card_cover: empty_to_none(self.card_cover),
            card_cover_default: empty_to_none(self.card_cover_default),
            card_cover_default_dark: empty_to_none(self.card_cover_default_dark),
            catalog_layout: empty_to_none(self.catalog_layout),
            catalog_density: empty_to_none(self.catalog_density),
            // Only the non-default value is stored; `type`/blank/unknown
            // collapse to NULL (the effective default).
            catalog_sections_by: match self.catalog_sections_by.trim() {
                "subject" => Some("subject".into()),
                _ => None,
            },
            analytics_provider: empty_to_none(self.analytics_provider),
            analytics_key: empty_to_none(self.analytics_key),
            theme_colors,
            header_bg: empty_to_none(self.header_bg),
            header_fg: empty_to_none(self.header_fg),
            header_bg_dark: empty_to_none(self.header_bg_dark),
            header_fg_dark: empty_to_none(self.header_fg_dark),
            intro: empty_to_none(self.intro),
            intro_locales,
            // Closed sets: `text` (the default) and anything unknown are
            // stored as NULL, like an unset key.
            intro_style: match self.intro_style.trim() {
                "banner" => Some("banner".into()),
                "card" => Some("card".into()),
                _ => None,
            },
            intro_align: match self.intro_align.trim() {
                "left" => Some("left".into()),
                "center" => Some("center".into()),
                _ => None,
            },
            intro_image: intro_image_filename(&self.intro_image),
            intro_eyebrow: empty_to_none(self.intro_eyebrow),
            intro_title: empty_to_none(self.intro_title),
            intro_cta_label: empty_to_none(self.intro_cta_label),
            intro_cta_url: empty_to_none(self.intro_cta_url)
                .filter(|u| ruscker_config::schema::is_safe_cta_url(u)),
            intro_banner_theme: match self.intro_banner_theme.trim() {
                "solid" => Some("solid".into()),
                "subtle" => Some("subtle".into()),
                _ => None,
            },
            intro_banner_size: match self.intro_banner_size.trim() {
                "compact" => Some("compact".into()),
                "spacious" => Some("spacious".into()),
                _ => None,
            },
            intro_bg_color: empty_to_none(self.intro_bg_color),
            intro_text_color: empty_to_none(self.intro_text_color),
            intro_logo: intro_image_filename(&self.intro_logo),
            intro_top_link_label: empty_to_none(self.intro_top_link_label),
            intro_top_link_url: empty_to_none(self.intro_top_link_url)
                .filter(|u| ruscker_config::schema::is_safe_cta_url(u)),
            intro_quick_links: parse_quick_links(&self.intro_quick_links_json),
            login_layout: match self.login_layout.trim() {
                "split" => Some("split".into()),
                "minimal" => Some("minimal".into()),
                _ => None,
            },
            login_image: intro_image_filename(&self.login_image),
            seo_title: empty_to_none(self.seo_title),
            seo_description: empty_to_none(self.seo_description),
            og_image: empty_to_none(self.og_image),
            analytics_html: empty_to_none(self.analytics_html),
            analytics_origins: empty_to_none(self.analytics_origins),
            custom_css: empty_to_none(self.custom_css),
            // The landing editor doesn't manage blocks (their own
            // screen does); `landing::update` ignores this field, so
            // an empty Vec here never clobbers stored blocks.
            blocks: Vec::new(),
            // `show-admin-link` is a YAML deploy policy (#156), not an
            // editor field — never persisted from the form.
            show_admin_link: None,
            // "Featured" carousel toggle (#506) — checkbox present ⇒ on.
            show_highlights: Some(!self.show_highlights.trim().is_empty()),
            logos: parse_logos(&self.logos_json),
        }
    }
}

fn empty_to_none(s: String) -> Option<String> {
    let t = s.trim();
    if t.is_empty() { None } else { Some(t.to_string()) }
}

/// Normalize the banner background (#1065) to a bare Media-library
/// filename. The picker hands back `/assets/img/<name>`, so that prefix
/// is stripped; anything that still looks like a path (a `/` or `\`,
/// or a leading dot) is refused — the value only ever names a file in
/// the library, never a URL or a traversal.
pub(crate) fn intro_image_filename(raw: &str) -> Option<String> {
    let t = raw.trim();
    let name = t.strip_prefix("/assets/img/").unwrap_or(t);
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
        return None;
    }
    Some(name.to_string())
}

/// Most chips a banner keeps. They sit on one wrapping row; past this the
/// row stops being "quick".
const MAX_QUICK_LINKS: usize = 12;

/// Parse + sanitize the editor's quick-access chips: trim, drop rows
/// without a label, keep a URL only when it is one the portal would
/// render ([`ruscker_config::schema::is_safe_cta_url`]) and cap the
/// count. Malformed JSON ⇒ no chips.
fn parse_quick_links(json: &str) -> Vec<ruscker_config::BannerQuickLink> {
    let raw: Vec<ruscker_config::BannerQuickLink> =
        serde_json::from_str(json.trim()).unwrap_or_default();
    raw.into_iter()
        .filter_map(|q| {
            let label = q.label.trim().to_string();
            if label.is_empty() {
                return None;
            }
            let url = q
                .url
                .map(|u| u.trim().to_string())
                .filter(|u| ruscker_config::schema::is_safe_cta_url(u));
            Some(ruscker_config::BannerQuickLink { label, url })
        })
        .take(MAX_QUICK_LINKS)
        .collect()
}

/// Parse + sanitize the editor's logos JSON: drop entries without a URL,
/// normalize `slot`/`align` to known values (default `header`/`left`), and
/// collapse blank links to `None`. Malformed JSON ⇒ no logos.
fn parse_logos(json: &str) -> Vec<ruscker_config::LandingLogo> {
    let raw: Vec<ruscker_config::LandingLogo> =
        serde_json::from_str(json.trim()).unwrap_or_default();
    raw.into_iter()
        .filter(|l| !l.url.trim().is_empty())
        .map(|mut l| {
            l.url = l.url.trim().to_string();
            l.slot = if l.slot == "footer" { "footer" } else { "header" }.to_string();
            l.align = match l.align.as_str() {
                "center" => "center",
                "right" => "right",
                _ => "left",
            }
            .to_string();
            l.link = l.link.and_then(|s| {
                let t = s.trim().to_string();
                (!t.is_empty()).then_some(t)
            });
            l
        })
        .collect()
}


async fn index(
    _: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    render(&state, loc, theme, None, false, None).await
}

async fn save(
    admin: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
    Form(form): Form<LandingForm>,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let lc = form.into_customization();
    match db::landing::update(pool, &lc, Some(admin.actor())).await {
        Ok(_) => render(&state, loc, theme, Some(LandingForm::from_customization(&lc)), true, None).await,
        Err(err) => {
            tracing::error!(error = ?err, "landing update failed");
            render(
                &state,
                loc,
                theme,
                Some(LandingForm::from_customization(&lc)),
                false,
                Some(err.to_string()),
            )
            .await
        }
    }
}

/// `POST /admin/landing/appearance/reset` — restore the portal's
/// default look (#783). Resets the STYLE knobs only: header preset/
/// background/text colour, per-theme palettes, default theme, card
/// cover style + default cover, catalog layout/density/sections-by, the
/// intro style/alignment/banner image (#1065), and the logo
/// mode/size/margin. Content and identity survive: title/subtitle/
/// footer, the logos list, intro texts, SEO/analytics, custom CSS and
/// HTML blocks are untouched. Confirmed client-side via `data-confirm`;
/// audited as `landing.appearance_reset` on top of the update's own row.
async fn reset_appearance(
    admin: RequireAdmin,
    State(state): State<AppState>,
    loc: Locale,
    theme: Theme,
) -> Response {
    let Some(pool) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let mut lc = match db::landing::fetch(pool).await {
        Ok(lc) => lc,
        Err(err) => {
            tracing::error!(error = ?err, "landing fetch for reset failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    lc.header_preset = None;
    lc.header_bg = None;
    lc.header_fg = None;
    lc.header_bg_dark = None;
    lc.header_fg_dark = None;
    lc.theme_colors = Default::default();
    lc.default_theme = None;
    lc.card_cover = None;
    lc.card_cover_default = None;
    lc.card_cover_default_dark = None;
    lc.catalog_layout = None;
    lc.catalog_density = None;
    lc.catalog_sections_by = None;
    lc.intro_style = None;
    lc.intro_align = None;
    lc.intro_image = None;
    lc.intro_eyebrow = None;
    lc.intro_title = None;
    lc.intro_cta_label = None;
    lc.intro_cta_url = None;
    lc.intro_banner_theme = None;
    lc.intro_banner_size = None;
    lc.intro_bg_color = None;
    lc.intro_text_color = None;
    lc.intro_logo = None;
    lc.intro_top_link_label = None;
    lc.intro_top_link_url = None;
    lc.intro_quick_links = Vec::new();
    lc.login_layout = None;
    lc.login_image = None;
    lc.logo_mode = None;
    lc.logo_size = None;
    lc.logo_margin = None;
    if let Err(err) = db::landing::update(pool, &lc, Some(admin.actor())).await {
        tracing::error!(error = ?err, "appearance reset failed");
        return render(
            &state,
            loc,
            theme,
            Some(LandingForm::from_customization(&lc)),
            false,
            Some(err.to_string()),
        )
        .await;
    }
    if let Err(err) = db::audit::record(
        pool,
        admin.actor(),
        "landing.appearance_reset",
        "landing",
        None,
    )
    .await
    {
        tracing::warn!(error = ?err, "audit appearance reset failed");
    }
    render(&state, loc, theme, None, true, None).await
}

async fn render(
    state: &AppState,
    loc: Locale,
    theme: Theme,
    preset_form: Option<LandingForm>,
    flash_saved: bool,
    flash_error: Option<String>,
) -> Response {
    let Some(database) = state.db.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no db").into_response();
    };
    let form = match preset_form {
        Some(f) => f,
        None => match db::landing::fetch(database).await {
            Ok(lc) => LandingForm::from_customization(&lc),
            Err(err) => {
                tracing::error!(error = ?err, "landing fetch failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
            }
        },
    };
    // Custom HTML blocks live in their own table; the editor is folded
    // into this page (#242), so load + group them here. `list_all`
    // already orders by (slot, position).
    let groups = match landing_blocks::list_all(database).await {
        Ok(blocks) => grouped_blocks(&blocks),
        Err(err) => {
            tracing::error!(error = ?err, "list blocks failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    // Media-library filenames for the shared logos picker (#451).
    // Non-fatal: a listing failure just leaves the gallery empty, the
    // manual URL field still works.
    let logo_images = match db::images::list_all(database).await {
        Ok(imgs) => imgs.into_iter().map(|i| i.filename).collect(),
        Err(err) => {
            tracing::warn!(error = ?err, "landing: list images for logo picker failed");
            Vec::new()
        }
    };
    let page = LandingPage {
        locale: loc,
        theme,
        locales: &state.locales,
        locales_all: &Locale::ALL,
        base: state.base_path.clone(),
        nav_section: "landing",
        role: Role::Admin,
        form,
        flash_saved,
        flash_error,
        portal_title: state.config.proxy.title.trim().to_string(),
        groups,
        logo_images,
    };
    super::render(&page)
}

#[cfg(test)]
mod logo_tests {
    use super::{parse_logos, parse_quick_links, LandingForm, MAX_QUICK_LINKS};

    #[test]
    fn parse_quick_links_sanitizes() {
        let json = r#"[
            {"label":"  Finance  "},
            {"label":"Docs","url":" https://example.org/docs "},
            {"label":"Bad","url":"javascript:alert(1)"},
            {"label":"   ","url":"https://example.org"},
            {"label":"Blank url","url":"  "}
        ]"#;
        let out = parse_quick_links(json);
        assert_eq!(out.len(), 4);
        assert_eq!((out[0].label.as_str(), out[0].url.as_deref()), ("Finance", None));
        assert_eq!(
            (out[1].label.as_str(), out[1].url.as_deref()),
            ("Docs", Some("https://example.org/docs"))
        );
        // An unsafe or blank URL is dropped; the chip stays, as a filter.
        assert_eq!((out[2].label.as_str(), out[2].url.as_deref()), ("Bad", None));
        assert_eq!((out[3].label.as_str(), out[3].url.as_deref()), ("Blank url", None));

        assert!(parse_quick_links("not json").is_empty());
        assert!(parse_quick_links("").is_empty());

        let many: Vec<_> = (0..40).map(|i| format!(r#"{{"label":"c{i}"}}"#)).collect();
        assert_eq!(parse_quick_links(&format!("[{}]", many.join(","))).len(), MAX_QUICK_LINKS);
    }

    /// What the editor posts is what the next visit to the editor shows:
    /// form → customization → form, for every banner field.
    #[test]
    fn banner_form_round_trips_and_refuses_bad_values() {
        let form = LandingForm {
            intro_style: "banner".into(),
            intro_eyebrow: "Analytics | Open data".into(),
            intro_title: "Explore".into(),
            intro_cta_label: "Browse".into(),
            intro_cta_url: "#catalog".into(),
            intro_banner_theme: "solid".into(),
            intro_banner_size: "compact".into(),
            intro_bg_color: "#f95b0d".into(),
            intro_text_color: "#ffffff".into(),
            intro_logo: "emblem.svg".into(),
            intro_top_link_label: "Main portal".into(),
            intro_top_link_url: "https://example.org".into(),
            intro_quick_links_json: r#"[{"label":"Finance"},{"label":"Docs","url":"/docs"}]"#.into(),
            ..Default::default()
        };
        let lc = form.into_customization();
        let back = LandingForm::from_customization(&lc);
        assert_eq!(back.intro_eyebrow, "Analytics | Open data");
        assert_eq!(back.intro_title, "Explore");
        assert_eq!(back.intro_cta_label, "Browse");
        assert_eq!(back.intro_cta_url, "#catalog");
        assert_eq!(back.intro_banner_theme, "solid");
        assert_eq!(back.intro_banner_size, "compact");
        assert_eq!(back.intro_bg_color, "#f95b0d");
        assert_eq!(back.intro_text_color, "#ffffff");
        assert_eq!(back.intro_logo, "emblem.svg");
        assert_eq!(back.intro_top_link_label, "Main portal");
        assert_eq!(back.intro_top_link_url, "https://example.org");
        assert_eq!(
            back.intro_quick_links_json,
            r#"[{"label":"Finance"},{"label":"Docs","url":"/docs"}]"#
        );

        let bad = LandingForm {
            intro_cta_url: "javascript:alert(1)".into(),
            intro_top_link_url: "//evil.example".into(),
            intro_banner_theme: "neon".into(),
            intro_banner_size: "huge".into(),
            intro_logo: "../secret.png".into(),
            ..Default::default()
        }
        .into_customization();
        assert!(bad.intro_cta_url.is_none());
        assert!(bad.intro_top_link_url.is_none());
        assert!(bad.intro_banner_theme.is_none());
        assert!(bad.intro_banner_size.is_none());
        assert!(bad.intro_logo.is_none());
    }

    #[test]
    fn parse_logos_sanitizes() {
        let json = r#"[
            {"url":" /assets/brand/mark.svg ","slot":"footer","align":"right","link":" ","height":40},
            {"url":"","slot":"header","align":"left"},
            {"url":"/x.png","slot":"bogus","align":"bogus"}
        ]"#;
        let out = parse_logos(json);
        assert_eq!(out.len(), 2, "empty-url entry dropped");
        assert_eq!(out[0].url, "/assets/brand/mark.svg");
        assert_eq!(out[0].slot, "footer");
        assert_eq!(out[0].align, "right");
        assert_eq!(out[0].link, None, "blank link → None");
        assert_eq!(out[0].height, Some(40));
        assert_eq!(out[1].slot, "header", "unknown slot → header");
        assert_eq!(out[1].align, "left", "unknown align → left");
    }

    #[test]
    fn intro_image_filename_keeps_only_library_names() {
        use super::intro_image_filename as f;
        assert_eq!(f("/assets/img/hero.webp").as_deref(), Some("hero.webp"));
        assert_eq!(f("  hero banner.png ").as_deref(), Some("hero banner.png"));
        assert_eq!(f(""), None);
        assert_eq!(f("/assets/img/"), None);
        assert_eq!(f("https://evil.example/x.png"), None);
        assert_eq!(f("../secret.png"), None);
        assert_eq!(f(".hidden"), None);
        assert_eq!(f("a\\b.png"), None);
    }

    #[test]
    fn parse_logos_malformed_is_empty() {
        assert!(parse_logos("not json").is_empty());
        assert!(parse_logos("").is_empty());
    }
}
