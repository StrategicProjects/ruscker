-- Postgres twin of migrations/0048: rich hero banner fields.
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_logo TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_top_link_label TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_top_link_url TEXT;
ALTER TABLE landing_customization ADD COLUMN IF NOT EXISTS intro_quick_links TEXT;
