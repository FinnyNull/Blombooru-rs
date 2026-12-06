-- Indexes matching the default gallery sort and file-type filter.
CREATE INDEX IF NOT EXISTS ix_media_file_type ON media(file_type);
CREATE INDEX IF NOT EXISTS ix_media_uploaded_at_id ON media(uploaded_at DESC, id DESC);
