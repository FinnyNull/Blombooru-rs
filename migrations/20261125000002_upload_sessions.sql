CREATE TABLE upload_sessions (
    session_id UUID PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE upload_items (
    item_id UUID PRIMARY KEY,
    session_id UUID NOT NULL REFERENCES upload_sessions(session_id) ON DELETE CASCADE,
    filename VARCHAR(255) NOT NULL,
    staged_path TEXT NOT NULL,
    thumbnail_path TEXT,
    hash CHAR(64) NOT NULL,
    file_size BIGINT NOT NULL,
    file_type VARCHAR(16),
    mime_type VARCHAR(100),
    width INTEGER,
    height INTEGER,
    duration DOUBLE PRECISION,
    rating VARCHAR(16) NOT NULL DEFAULT 'safe',
    source TEXT,
    description TEXT,
    tags JSONB NOT NULL DEFAULT '[]'::jsonb,
    album_ids JSONB NOT NULL DEFAULT '[]'::jsonb,
    relative_path TEXT,
    custom_date TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX ix_upload_items_session ON upload_items(session_id);
