-- Perceptual hash cache used by near-duplicate detection/backfill.
ALTER TABLE media ADD COLUMN IF NOT EXISTS phash TEXT;
CREATE INDEX IF NOT EXISTS ix_media_phash ON media(phash) WHERE phash IS NOT NULL;
