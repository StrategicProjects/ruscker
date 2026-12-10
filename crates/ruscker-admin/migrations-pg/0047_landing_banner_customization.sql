-- Postgres twin of migrations/0047: direct banner customization fields.
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_eyebrow TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_title TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_cta_label TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_cta_url TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_banner_theme TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_banner_size TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_bg_color TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_text_color TEXT;
