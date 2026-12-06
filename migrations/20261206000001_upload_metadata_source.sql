-- Records where the staged item's metadata came from: sidecar, xmp, exif or none.
ALTER TABLE upload_items ADD COLUMN IF NOT EXISTS metadata_source TEXT;
