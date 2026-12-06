-- Hierarchy chosen in the upload editor, applied when the item is committed.
ALTER TABLE upload_items ADD COLUMN IF NOT EXISTS parent_media_id BIGINT;
ALTER TABLE upload_items ADD COLUMN IF NOT EXISTS parent_item_id UUID;
ALTER TABLE upload_items ADD COLUMN IF NOT EXISTS child_media_ids JSONB NOT NULL DEFAULT '[]'::jsonb;
