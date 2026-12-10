-- Direct banner customization fields: eyebrow, title, CTA button,
-- variant (`accent` | `subtle` | `solid`), size (`compact` | `normal` |
-- `spacious`), and optional custom background/text colors.
ALTER TABLE landing_customization ADD COLUMN intro_eyebrow TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_title TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_cta_label TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_cta_url TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_banner_theme TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_banner_size TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_bg_color TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_text_color TEXT;
