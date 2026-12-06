-- Files discovered inside the library (admin "scan for new media") are
-- registered where they already live instead of being copied into
-- original/Images or original/Video. `source_path` marks such items.
ALTER TABLE upload_items ADD COLUMN IF NOT EXISTS source_path TEXT;
