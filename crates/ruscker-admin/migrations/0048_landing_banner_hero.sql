-- Rich hero banner fields: side emblem/logo, top-right pill link, and quick-access chips.
ALTER TABLE landing_customization ADD COLUMN intro_logo TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_top_link_label TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_top_link_url TEXT;
ALTER TABLE landing_customization ADD COLUMN intro_quick_links TEXT;
