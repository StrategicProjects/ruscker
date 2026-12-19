//! Landing-page customization repository.
//!
//! Wraps the `landing_customization` singleton (id=1) — header
//! bg/fg, default intro paragraph, and per-locale intro overrides.
//! The same shape as [`ruscker_config::LandingCustomization`] so
//! import/export round-trip without translation gymnastics.

use crate::db::ConfigDb;
use anyhow::{Context, Result};
use chrono::Utc;
use ruscker_config::LandingCustomization;

/// Read the singleton row. Returns the default
/// [`LandingCustomization`] when the row hasn't been initialized
/// yet (which shouldn't normally happen — migration 0001 inserts
/// it — but defensive code keeps tests with a fresh DB happy).
///
/// First repository read ported to dual-dialect (Phase 7c-3): the
/// SELECT carries no placeholders and reads only TEXT columns, so the
/// SQL is identical on both backends — only the pool differs.
pub async fn fetch(db: &ConfigDb) -> Result<LandingCustomization> {
    // A named FromRow struct rather than a tuple: sqlx only implements
    // FromRow for tuples up to 16 columns, and this row has outgrown that.
    // Field names must match the SELECT's column names. The derive is
    // generic over the backend, so one struct serves sqlite + postgres.
    #[derive(sqlx::FromRow)]
    struct Row {
        header_bg: Option<String>,
        header_fg: Option<String>,
        header_bg_dark: Option<String>,
        header_fg_dark: Option<String>,
        intro: Option<String>,
        intro_locales_json: String,
        seo_title: Option<String>,
        seo_description: Option<String>,
        og_image: Option<String>,
        analytics_html: Option<String>,
        analytics_origins: Option<String>,
        custom_css: Option<String>,
        logos_json: Option<String>,
        title: Option<String>,
        subtitle: Option<String>,
        theme_colors_json: Option<String>,
        show_highlights: Option<bool>,
        footer: Option<String>,
        default_theme: Option<String>,
        show_search: Option<bool>,
        show_filters: Option<bool>,
        logo_mode: Option<String>,
        logo_size: Option<i64>,
        logo_margin: Option<i64>,
        header_preset: Option<String>,
        card_cover: Option<String>,
        card_cover_default: Option<String>,
        card_cover_default_dark: Option<String>,
        catalog_layout: Option<String>,
        catalog_density: Option<String>,
        catalog_sections_by: Option<String>,
        intro_style: Option<String>,
        intro_align: Option<String>,
        intro_image: Option<String>,
        intro_eyebrow: Option<String>,
        intro_title: Option<String>,
        intro_cta_label: Option<String>,
        intro_cta_url: Option<String>,
        intro_banner_theme: Option<String>,
        intro_banner_size: Option<String>,
        intro_bg_color: Option<String>,
        intro_text_color: Option<String>,
        intro_logo: Option<String>,
        intro_top_link_label: Option<String>,
        intro_top_link_url: Option<String>,
        intro_quick_links: Option<String>,
        login_layout: Option<String>,
        login_image: Option<String>,
        analytics_provider: Option<String>,
        analytics_key: Option<String>,
    }
    let sql = "SELECT header_bg, header_fg, header_bg_dark, header_fg_dark,
                intro, intro_locales_json,
                seo_title, seo_description, og_image,
                analytics_html, analytics_origins, custom_css, logos_json,
                title, subtitle, theme_colors_json, show_highlights, footer,
                default_theme, show_search, show_filters, logo_mode,
                logo_size, logo_margin, header_preset, card_cover,
                card_cover_default, card_cover_default_dark,
                catalog_layout, catalog_density, catalog_sections_by,
                intro_style, intro_align, intro_image,
                intro_eyebrow, intro_title, intro_cta_label, intro_cta_url,
                intro_banner_theme, intro_banner_size, intro_bg_color, intro_text_color,
                intro_logo, intro_top_link_label, intro_top_link_url, intro_quick_links,
                login_layout, login_image,
                analytics_provider, analytics_key
           FROM landing_customization WHERE id = 1";
    let row: Option<Row> = match db {
        ConfigDb::Sqlite(pool) => sqlx::query_as(sql).fetch_optional(pool).await,
        ConfigDb::Postgres(pool) => sqlx::query_as(sql).fetch_optional(pool).await,
    }
    .context("load landing_customization")?;
    match row {
        None => Ok(LandingCustomization::default()),
        Some(r) => {
            let intro_locales =
                serde_json::from_str(&r.intro_locales_json).context("parse intro_locales_json")?;
            // `logos_json` is NULL on rows created before migration 0010.
            let logos = match r.logos_json {
                Some(j) if !j.trim().is_empty() => {
                    serde_json::from_str(&j).context("parse logos_json")?
                }
                _ => Vec::new(),
            };
            // `theme_colors_json` is NULL before migration 0012.
            let theme_colors = match r.theme_colors_json {
                Some(j) if !j.trim().is_empty() => {
                    serde_json::from_str(&j).context("parse theme_colors_json")?
                }
                _ => Default::default(),
            };
            Ok(LandingCustomization {
                header_bg: r.header_bg,
                header_fg: r.header_fg,
                header_bg_dark: r.header_bg_dark,
                header_fg_dark: r.header_fg_dark,
                intro: r.intro,
                intro_locales,
                intro_style: r.intro_style,
                intro_align: r.intro_align,
                intro_image: r.intro_image,
                intro_eyebrow: r.intro_eyebrow,
                intro_title: r.intro_title,
                intro_cta_label: r.intro_cta_label,
                intro_cta_url: r.intro_cta_url,
                intro_banner_theme: r.intro_banner_theme,
                intro_banner_size: r.intro_banner_size,
                intro_bg_color: r.intro_bg_color,
                intro_text_color: r.intro_text_color,
                intro_logo: r.intro_logo,
                intro_top_link_label: r.intro_top_link_label,
                intro_top_link_url: r.intro_top_link_url,
                // A JSON list. Anything unreadable (NULL, or text from a
                // development build that stored another format) is "no
                // chips": a decoration must never stop the portal loading.
                intro_quick_links: r
                    .intro_quick_links
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default(),
                login_layout: r.login_layout,
                login_image: r.login_image,
                seo_title: r.seo_title,
                seo_description: r.seo_description,
                og_image: r.og_image,
                analytics_html: r.analytics_html,
                analytics_origins: r.analytics_origins,
                custom_css: r.custom_css,
                // Blocks live in their own table; callers that render
                // or export them load via `landing_blocks`.
                blocks: Vec::new(),
                // Deploy policy (#156) read from YAML config, not the
                // DB-backed editable customization.
                show_admin_link: None,
                logos,
                title: r.title,
                subtitle: r.subtitle,
                theme_colors,
                show_highlights: r.show_highlights,
                footer: r.footer,
                default_theme: r.default_theme,
                show_search: r.show_search,
                show_filters: r.show_filters,
                logo_mode: r.logo_mode,
                logo_size: r.logo_size,
                logo_margin: r.logo_margin,
                header_preset: r.header_preset,
                card_cover: r.card_cover,
                card_cover_default: r.card_cover_default,
                card_cover_default_dark: r.card_cover_default_dark,
                catalog_layout: r.catalog_layout,
                catalog_density: r.catalog_density,
                catalog_sections_by: r.catalog_sections_by,
                analytics_provider: r.analytics_provider,
                analytics_key: r.analytics_key,
            })
        }
    }
}

/// Replace the singleton with `lc`. Empty strings on the form
/// arrive as `Some("")` from axum's Form extractor; this helper
/// collapses them to `None` so empty values disappear from the
/// exported YAML rather than serializing as `""`.
pub async fn update(
    db: &ConfigDb,
    lc: &LandingCustomization,
    actor: Option<&str>,
) -> Result<()> {
    let now = Utc::now();
    match db {
        ConfigDb::Sqlite(pool) => {
            let mut tx = pool.begin().await.context("begin landing update tx")?;
            update_in_tx(&mut tx, lc, now).await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES (?, 'landing.update', 'landing:customization', NULL, ?)",
            )
            .bind(actor)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit landing.update")?;
            tx.commit().await.context("commit landing update")?;
        }
        ConfigDb::Postgres(pool) => {
            let mut tx = pool.begin().await.context("begin landing update tx")?;
            update_in_tx_pg(&mut tx, lc, now).await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, target, diff_json, occurred_at)
                 VALUES ($1, 'landing.update', 'landing:customization', NULL, $2)",
            )
            .bind(actor)
            .bind(now)
            .execute(&mut *tx)
            .await
            .context("audit landing.update")?;
            tx.commit().await.context("commit landing update")?;
        }
    }
    Ok(())
}

/// Write the singleton's columns inside an existing transaction
/// (shared by [`update`] and the YAML import). Empty strings collapse
/// to NULL so they vanish from the exported YAML rather than
/// serializing as `""`.
pub(crate) async fn update_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    lc: &LandingCustomization,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let intro_locales_json =
        serde_json::to_string(&lc.intro_locales).context("serialize intro_locales")?;
    let logos_json = serde_json::to_string(&lc.logos).context("serialize logos")?;
    let quick_links_json = quick_links_json(lc)?;
    let theme_colors_json = theme_colors_json(lc)?;
    sqlx::query(
        "UPDATE landing_customization
            SET header_bg = ?, header_fg = ?, intro = ?,
                intro_locales_json = ?, seo_title = ?, seo_description = ?,
                og_image = ?, analytics_html = ?, analytics_origins = ?,
                custom_css = ?, logos_json = ?, title = ?, subtitle = ?,
                theme_colors_json = ?, show_highlights = ?, footer = ?,
                default_theme = ?, show_search = ?, show_filters = ?,
                logo_mode = ?, logo_size = ?, logo_margin = ?,
                header_preset = ?, card_cover = ?, card_cover_default = ?,
                catalog_layout = ?, catalog_density = ?,
                analytics_provider = ?, analytics_key = ?,
                header_bg_dark = ?, header_fg_dark = ?,
                card_cover_default_dark = ?, catalog_sections_by = ?,
                intro_style = ?, intro_align = ?, intro_image = ?,
                intro_eyebrow = ?, intro_title = ?,
                intro_cta_label = ?, intro_cta_url = ?,
                intro_banner_theme = ?, intro_banner_size = ?,
                intro_bg_color = ?, intro_text_color = ?,
                intro_logo = ?, intro_top_link_label = ?,
                intro_top_link_url = ?, intro_quick_links = ?,
                login_layout = ?, login_image = ?,
                updated_at = ?
          WHERE id = 1",
    )
    .bind(none_if_empty(&lc.header_bg))
    .bind(none_if_empty(&lc.header_fg))
    .bind(none_if_empty(&lc.intro))
    .bind(&intro_locales_json)
    .bind(none_if_empty(&lc.seo_title))
    .bind(none_if_empty(&lc.seo_description))
    .bind(none_if_empty(&lc.og_image))
    .bind(none_if_empty(&lc.analytics_html))
    .bind(none_if_empty(&lc.analytics_origins))
    .bind(none_if_empty(&lc.custom_css))
    .bind(&logos_json)
    .bind(none_if_empty(&lc.title))
    .bind(none_if_empty(&lc.subtitle))
    .bind(&theme_colors_json)
    .bind(lc.show_highlights)
    .bind(none_if_empty(&lc.footer))
    .bind(none_if_empty(&lc.default_theme))
    .bind(lc.show_search)
    .bind(lc.show_filters)
    .bind(none_if_empty(&lc.logo_mode))
    .bind(lc.logo_size)
    .bind(lc.logo_margin)
    .bind(none_if_empty(&lc.header_preset))
    .bind(none_if_empty(&lc.card_cover))
    .bind(none_if_empty(&lc.card_cover_default))
    .bind(none_if_empty(&lc.catalog_layout))
    .bind(none_if_empty(&lc.catalog_density))
    .bind(none_if_empty(&lc.analytics_provider))
    .bind(none_if_empty(&lc.analytics_key))
    .bind(none_if_empty(&lc.header_bg_dark))
    .bind(none_if_empty(&lc.header_fg_dark))
    .bind(none_if_empty(&lc.card_cover_default_dark))
    .bind(none_if_empty(&lc.catalog_sections_by))
    .bind(none_if_empty(&lc.intro_style))
    .bind(none_if_empty(&lc.intro_align))
    .bind(none_if_empty(&lc.intro_image))
    .bind(none_if_empty(&lc.intro_eyebrow))
    .bind(none_if_empty(&lc.intro_title))
    .bind(none_if_empty(&lc.intro_cta_label))
    .bind(none_if_empty(&lc.intro_cta_url))
    .bind(none_if_empty(&lc.intro_banner_theme))
    .bind(none_if_empty(&lc.intro_banner_size))
    .bind(none_if_empty(&lc.intro_bg_color))
    .bind(none_if_empty(&lc.intro_text_color))
    .bind(none_if_empty(&lc.intro_logo))
    .bind(none_if_empty(&lc.intro_top_link_label))
    .bind(none_if_empty(&lc.intro_top_link_url))
    .bind(quick_links_json.as_deref())
    .bind(none_if_empty(&lc.login_layout))
    .bind(none_if_empty(&lc.login_image))
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("update landing_customization")?;
    Ok(())
}

/// JSON for the `theme_colors_json` column — `None` (→ SQL NULL) when no
/// override is set, so an all-default palette doesn't litter the row.
fn theme_colors_json(lc: &LandingCustomization) -> Result<Option<String>> {
    if lc.theme_colors.is_empty() {
        Ok(None)
    } else {
        Ok(Some(
            serde_json::to_string(&lc.theme_colors).context("serialize theme_colors")?,
        ))
    }
}

/// Postgres twin of [`update_in_tx`] — `$n` placeholders. Used by the
/// Postgres arm of [`update`]. (`import_all` stays SQLite-only and
/// keeps `update_in_tx`.)
pub(crate) async fn update_in_tx_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    lc: &LandingCustomization,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let intro_locales_json =
        serde_json::to_string(&lc.intro_locales).context("serialize intro_locales")?;
    let logos_json = serde_json::to_string(&lc.logos).context("serialize logos")?;
    let quick_links_json = quick_links_json(lc)?;
    let theme_colors_json = theme_colors_json(lc)?;
    sqlx::query(
        "UPDATE landing_customization
            SET header_bg = $1, header_fg = $2, intro = $3,
                intro_locales_json = $4, seo_title = $5, seo_description = $6,
                og_image = $7, analytics_html = $8, analytics_origins = $9,
                custom_css = $10, logos_json = $11, title = $12,
                subtitle = $13, theme_colors_json = $14,
                show_highlights = $15, footer = $16, default_theme = $17,
                show_search = $18, show_filters = $19, logo_mode = $20,
                logo_size = $21, logo_margin = $22, header_preset = $23,
                card_cover = $24, card_cover_default = $25,
                catalog_layout = $26, catalog_density = $27,
                analytics_provider = $28, analytics_key = $29,
                header_bg_dark = $30, header_fg_dark = $31,
                card_cover_default_dark = $32, catalog_sections_by = $33,
                intro_style = $34, intro_align = $35, intro_image = $36,
                intro_eyebrow = $37, intro_title = $38,
                intro_cta_label = $39, intro_cta_url = $40,
                intro_banner_theme = $41, intro_banner_size = $42,
                intro_bg_color = $43, intro_text_color = $44,
                intro_logo = $45, intro_top_link_label = $46,
                intro_top_link_url = $47, intro_quick_links = $48,
                login_layout = $49, login_image = $50,
                updated_at = $51
          WHERE id = 1",
    )
    .bind(none_if_empty(&lc.header_bg))
    .bind(none_if_empty(&lc.header_fg))
    .bind(none_if_empty(&lc.intro))
    .bind(&intro_locales_json)
    .bind(none_if_empty(&lc.seo_title))
    .bind(none_if_empty(&lc.seo_description))
    .bind(none_if_empty(&lc.og_image))
    .bind(none_if_empty(&lc.analytics_html))
    .bind(none_if_empty(&lc.analytics_origins))
    .bind(none_if_empty(&lc.custom_css))
    .bind(&logos_json)
    .bind(none_if_empty(&lc.title))
    .bind(none_if_empty(&lc.subtitle))
    .bind(&theme_colors_json)
    .bind(lc.show_highlights)
    .bind(none_if_empty(&lc.footer))
    .bind(none_if_empty(&lc.default_theme))
    .bind(lc.show_search)
    .bind(lc.show_filters)
    .bind(none_if_empty(&lc.logo_mode))
    .bind(lc.logo_size)
    .bind(lc.logo_margin)
    .bind(none_if_empty(&lc.header_preset))
    .bind(none_if_empty(&lc.card_cover))
    .bind(none_if_empty(&lc.card_cover_default))
    .bind(none_if_empty(&lc.catalog_layout))
    .bind(none_if_empty(&lc.catalog_density))
    .bind(none_if_empty(&lc.analytics_provider))
    .bind(none_if_empty(&lc.analytics_key))
    .bind(none_if_empty(&lc.header_bg_dark))
    .bind(none_if_empty(&lc.header_fg_dark))
    .bind(none_if_empty(&lc.card_cover_default_dark))
    .bind(none_if_empty(&lc.catalog_sections_by))
    .bind(none_if_empty(&lc.intro_style))
    .bind(none_if_empty(&lc.intro_align))
    .bind(none_if_empty(&lc.intro_image))
    .bind(none_if_empty(&lc.intro_eyebrow))
    .bind(none_if_empty(&lc.intro_title))
    .bind(none_if_empty(&lc.intro_cta_label))
    .bind(none_if_empty(&lc.intro_cta_url))
    .bind(none_if_empty(&lc.intro_banner_theme))
    .bind(none_if_empty(&lc.intro_banner_size))
    .bind(none_if_empty(&lc.intro_bg_color))
    .bind(none_if_empty(&lc.intro_text_color))
    .bind(none_if_empty(&lc.intro_logo))
    .bind(none_if_empty(&lc.intro_top_link_label))
    .bind(none_if_empty(&lc.intro_top_link_url))
    .bind(quick_links_json.as_deref())
    .bind(none_if_empty(&lc.login_layout))
    .bind(none_if_empty(&lc.login_image))
    .bind(now)
    .execute(&mut **tx)
    .await
    .context("update landing_customization")?;
    Ok(())
}

/// The banner's quick-access chips as stored: a JSON list, or NULL when
/// there are none (so an untouched portal keeps an empty column).
fn quick_links_json(lc: &LandingCustomization) -> Result<Option<String>> {
    if lc.intro_quick_links.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(&lc.intro_quick_links)
        .map(Some)
        .context("serialize intro_quick_links")
}

fn none_if_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().and_then(|x| {
        let t = x.trim();
        if t.is_empty() { None } else { Some(t) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;

    #[tokio::test]
    async fn defaults_on_fresh_db() {
        let pool = open_memory().await.unwrap();
        let lc = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert!(lc.header_bg.is_none());
        assert!(lc.intro.is_none());
        assert!(lc.intro_locales.is_empty());
    }

    #[tokio::test]
    async fn update_then_fetch_roundtrip() {
        let pool = open_memory().await.unwrap();
        let mut intro_locales = std::collections::HashMap::new();
        intro_locales.insert("pt".into(), "Bem-vindo".into());
        intro_locales.insert("en".into(), "Welcome".into());
        let lc = LandingCustomization {
            header_bg: Some("#0f6e56".into()),
            header_fg: Some("#ffffff".into()),
            intro: Some("Welcome".into()),
            intro_locales,
            ..Default::default()
        };

        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(got.header_bg.as_deref(), Some("#0f6e56"));
        assert_eq!(got.header_fg.as_deref(), Some("#ffffff"));
        assert_eq!(got.intro.as_deref(), Some("Welcome"));
        assert_eq!(got.intro_locales.get("pt").map(String::as_str), Some("Bem-vindo"));
        assert_eq!(got.intro_locales.get("en").map(String::as_str), Some("Welcome"));

        // audit captured the event
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM audit_log WHERE action='landing.update'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn seo_fields_roundtrip() {
        let pool = open_memory().await.unwrap();
        let lc = LandingCustomization {
            seo_title: Some("Demo Portal".into()),
            seo_description: Some("Demo portal description".into()),
            og_image: Some("/assets/img/og.png".into()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(got.seo_title.as_deref(), Some("Demo Portal"));
        assert_eq!(
            got.seo_description.as_deref(),
            Some("Demo portal description")
        );
        assert_eq!(got.og_image.as_deref(), Some("/assets/img/og.png"));
    }

    #[tokio::test]
    async fn analytics_fields_roundtrip() {
        let pool = open_memory().await.unwrap();
        let snippet = "<script src=\"https://plausible.io/js/script.js\"></script>";
        let origins = "https://plausible.io";
        let lc = LandingCustomization {
            analytics_html: Some(snippet.into()),
            analytics_origins: Some(origins.into()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(got.analytics_html.as_deref(), Some(snippet));
        assert_eq!(got.analytics_origins.as_deref(), Some(origins));
    }

    #[tokio::test]
    async fn footer_roundtrips() {
        let pool = open_memory().await.unwrap();
        let lc = LandingCustomization {
            footer: Some("© 2026 Acme".into()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(got.footer.as_deref(), Some("© 2026 Acme"));
    }

    #[tokio::test]
    async fn default_theme_roundtrips() {
        let pool = open_memory().await.unwrap();
        let lc = LandingCustomization {
            default_theme: Some("dark".into()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(got.default_theme.as_deref(), Some("dark"));
    }

    #[tokio::test]
    async fn appearance_fields_roundtrip() {
        let pool = open_memory().await.unwrap();
        let lc = LandingCustomization {
            show_search: Some(false),
            show_filters: Some(true),
            logo_mode: Some("symbol".into()),
            logo_size: Some(40),
            logo_margin: Some(12),
            header_preset: Some("bold".into()),
            card_cover: Some("gradient".into()),
            catalog_layout: Some("list".into()),
            catalog_density: Some("compact".into()),
            catalog_sections_by: Some("subject".into()),
            intro_style: Some("banner".into()),
            intro_align: Some("left".into()),
            intro_image: Some("hero.webp".into()),
            login_layout: Some("split".into()),
            login_image: Some("side.webp".into()),
            analytics_provider: Some("plausible".into()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(got.show_search, Some(false));
        assert_eq!(got.show_filters, Some(true));
        assert_eq!(got.logo_mode.as_deref(), Some("symbol"));
        assert_eq!(got.logo_size, Some(40));
        assert_eq!(got.logo_margin, Some(12));
        assert_eq!(got.header_preset.as_deref(), Some("bold"));
        assert_eq!(got.card_cover.as_deref(), Some("gradient"));
        assert_eq!(got.catalog_layout.as_deref(), Some("list"));
        assert_eq!(got.catalog_density.as_deref(), Some("compact"));
        assert_eq!(got.catalog_sections_by.as_deref(), Some("subject"));
        assert_eq!(got.intro_style.as_deref(), Some("banner"));
        assert_eq!(got.intro_align.as_deref(), Some("left"));
        assert_eq!(got.intro_image.as_deref(), Some("hero.webp"));
        assert_eq!(got.login_layout.as_deref(), Some("split"));
        assert_eq!(got.login_image.as_deref(), Some("side.webp"));
        assert_eq!(got.analytics_provider.as_deref(), Some("plausible"));
    }

    // #784: the dark theme's own header colours round-trip; unset stays
    // None (→ the portal inherits the light values).
    #[tokio::test]
    async fn per_theme_header_roundtrips() {
        let pool = open_memory().await.unwrap();
        let lc = LandingCustomization {
            header_bg: Some("linear-gradient(135deg, #ffffff 0%, #eeeeee 100%)".into()),
            header_bg_dark: Some("linear-gradient(135deg, #111111 0%, #222222 100%)".into()),
            header_fg_dark: Some("#f0f0f0".into()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, Some("admin")).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert_eq!(
            got.header_bg_dark.as_deref(),
            Some("linear-gradient(135deg, #111111 0%, #222222 100%)")
        );
        assert_eq!(got.header_fg_dark.as_deref(), Some("#f0f0f0"));
        assert!(got.header_fg.is_none(), "unset light fg stays None");
        assert!(got.card_cover_default_dark.is_none());
    }

    #[tokio::test]
    async fn empty_strings_collapse_to_none() {
        let pool = open_memory().await.unwrap();
        let lc = LandingCustomization {
            header_bg: Some("   ".into()), // whitespace only
            intro: Some(String::new()),
            ..Default::default()
        };
        update(&ConfigDb::Sqlite(pool.clone()), &lc, None).await.unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool.clone())).await.unwrap();
        assert!(got.header_bg.is_none(), "whitespace-only becomes None");
        assert!(got.intro.is_none());
    }

    /// Every banner field set (#1129), shared by the SQLite and Postgres
    /// round-trips so the two `UPDATE` statements are held to one list.
    fn banner_fixture() -> LandingCustomization {
        LandingCustomization {
            intro_style: Some("banner".into()),
            intro_eyebrow: Some("Analytics | Open data".into()),
            intro_title: Some("Explore the catalog".into()),
            intro_cta_label: Some("Browse".into()),
            intro_cta_url: Some("#catalog".into()),
            intro_banner_theme: Some("solid".into()),
            intro_banner_size: Some("spacious".into()),
            intro_bg_color: Some("#f95b0d".into()),
            intro_text_color: Some("#ffffff".into()),
            intro_logo: Some("emblem.svg".into()),
            intro_top_link_label: Some("Main portal".into()),
            intro_top_link_url: Some("https://example.org".into()),
            intro_quick_links: vec![
                ruscker_config::BannerQuickLink { label: "Finance".into(), url: None },
                ruscker_config::BannerQuickLink {
                    label: "Docs | guides".into(),
                    url: Some("https://example.org/docs".into()),
                },
            ],
            // Written last in both statements: a shifted placeholder would
            // land a banner value here.
            login_layout: Some("split".into()),
            login_image: Some("side.webp".into()),
            ..Default::default()
        }
    }

    fn assert_banner_roundtrip(got: &LandingCustomization) {
        let want = banner_fixture();
        assert_eq!(got.intro_eyebrow, want.intro_eyebrow);
        assert_eq!(got.intro_title, want.intro_title);
        assert_eq!(got.intro_cta_label, want.intro_cta_label);
        assert_eq!(got.intro_cta_url, want.intro_cta_url);
        assert_eq!(got.intro_banner_theme, want.intro_banner_theme);
        assert_eq!(got.intro_banner_size, want.intro_banner_size);
        assert_eq!(got.intro_bg_color, want.intro_bg_color);
        assert_eq!(got.intro_text_color, want.intro_text_color);
        assert_eq!(got.intro_logo, want.intro_logo);
        assert_eq!(got.intro_top_link_label, want.intro_top_link_label);
        assert_eq!(got.intro_top_link_url, want.intro_top_link_url);
        assert_eq!(got.intro_quick_links, want.intro_quick_links);
        assert_eq!(got.login_layout, want.login_layout);
        assert_eq!(got.login_image, want.login_image);
    }

    #[tokio::test]
    async fn banner_fields_roundtrip() {
        let pool = open_memory().await.unwrap();
        let db = ConfigDb::Sqlite(pool.clone());
        update(&db, &banner_fixture(), Some("admin")).await.unwrap();
        assert_banner_roundtrip(&fetch(&db).await.unwrap());

        // Saving without chips clears the column instead of keeping "[]".
        update(&db, &LandingCustomization::default(), None).await.unwrap();
        let raw: Option<String> =
            sqlx::query_scalar("SELECT intro_quick_links FROM landing_customization WHERE id = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(raw.is_none());
    }

    #[tokio::test]
    async fn unreadable_quick_links_do_not_break_the_portal() {
        let pool = open_memory().await.unwrap();
        sqlx::query("UPDATE landing_customization SET intro_quick_links = 'A | B => https://x' WHERE id = 1")
            .execute(&pool)
            .await
            .unwrap();
        let got = fetch(&ConfigDb::Sqlite(pool)).await.unwrap();
        assert!(got.intro_quick_links.is_empty());
    }

    // Proves the ported `fetch` runs against a real Postgres through
    // the `ConfigDb::Postgres` arm. Gated:
    //   RUSCKER_TEST_PG_URL=postgres://… \
    //     cargo test -p ruscker-admin --features postgres-it -- --nocapture
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn fetch_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let pool = crate::db::open_pg(&url).await.unwrap();
        let db = ConfigDb::Postgres(pool);
        // The test database is shared and kept between runs, and other
        // tests import a configuration that fills this row: start from a
        // cleared row instead of assuming nobody wrote to it yet.
        update(&db, &LandingCustomization::default(), None).await.unwrap();
        let lc = fetch(&db).await.unwrap();
        assert!(lc.header_bg.is_none());
        assert!(lc.intro.is_none());
        assert!(lc.intro_locales.is_empty());
    }

    // Writes the singleton through the Postgres arm, then reads it
    // back (and confirms empty-string collapse). Gated on `postgres-it`.
    #[cfg(feature = "postgres-it")]
    #[tokio::test]
    async fn update_then_fetch_against_real_postgres() {
        let _guard = crate::db::pg_test_lock().lock().await;
        let url = std::env::var("RUSCKER_TEST_PG_URL")
            .expect("set RUSCKER_TEST_PG_URL to a reachable postgres:// DSN");
        let db = ConfigDb::Postgres(crate::db::open_pg(&url).await.unwrap());

        let mut lc = LandingCustomization::default();
        lc.header_bg = Some("#0f6e56".into());
        lc.intro = Some("Bem-vindo".into());
        lc.seo_title = Some("Portal".into());
        lc.intro_locales.insert("pt".into(), "Olá".into());
        lc.catalog_sections_by = Some("subject".into());
        lc.intro_style = Some("card".into());
        lc.intro_align = Some("center".into());
        lc.intro_image = Some("hero.webp".into());
        lc.login_layout = Some("minimal".into());
        lc.login_image = Some("side.webp".into());
        update(&db, &lc, Some("admin")).await.unwrap();

        let got = fetch(&db).await.unwrap();
        assert_eq!(got.header_bg.as_deref(), Some("#0f6e56"));
        assert_eq!(got.intro.as_deref(), Some("Bem-vindo"));
        assert_eq!(got.seo_title.as_deref(), Some("Portal"));
        assert_eq!(got.intro_locales.get("pt").map(String::as_str), Some("Olá"));
        assert_eq!(got.catalog_sections_by.as_deref(), Some("subject"));
        assert_eq!(got.intro_style.as_deref(), Some("card"));
        assert_eq!(got.intro_align.as_deref(), Some("center"));
        assert_eq!(got.login_layout.as_deref(), Some("minimal"));
        assert_eq!(got.login_image.as_deref(), Some("side.webp"));
        assert_eq!(got.intro_image.as_deref(), Some("hero.webp"));

        // The banner fields, through the Postgres statement (its
        // placeholders are numbered by hand).
        update(&db, &banner_fixture(), Some("admin")).await.unwrap();
        assert_banner_roundtrip(&fetch(&db).await.unwrap());

        // Whitespace-only collapses to NULL on write.
        let mut empty = LandingCustomization::default();
        empty.header_bg = Some("   ".into());
        update(&db, &empty, None).await.unwrap();
        assert!(fetch(&db).await.unwrap().header_bg.is_none());
    }
}
