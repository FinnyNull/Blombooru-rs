CREATE TYPE rating_enum AS ENUM ('safe', 'questionable', 'explicit');
CREATE TYPE tag_category_enum AS ENUM ('general', 'artist', 'character', 'copyright', 'meta');
CREATE TYPE media_type_enum AS ENUM ('image', 'gif', 'video');

CREATE TABLE users (
    id BIGSERIAL PRIMARY KEY,
    username VARCHAR(50) NOT NULL UNIQUE,
    password_hash VARCHAR(255) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE app_settings (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    data JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE media (
    id BIGSERIAL PRIMARY KEY,
    filename VARCHAR(255) NOT NULL,
    path TEXT NOT NULL UNIQUE,
    transcoded_path TEXT,
    thumbnail_path TEXT,
    hash CHAR(64) NOT NULL UNIQUE,
    file_type media_type_enum NOT NULL,
    mime_type VARCHAR(100) NOT NULL,
    file_size BIGINT NOT NULL,
    width INTEGER,
    height INTEGER,
    duration DOUBLE PRECISION,
    rating rating_enum NOT NULL DEFAULT 'safe',
    uploaded_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    custom_date TIMESTAMPTZ NOT NULL DEFAULT now(),
    is_shared BOOLEAN NOT NULL DEFAULT false,
    share_uuid UUID UNIQUE,
    share_ai_metadata BOOLEAN NOT NULL DEFAULT false,
    share_language VARCHAR(10),
    source TEXT,
    description TEXT,
    parent_id BIGINT REFERENCES media(id) ON DELETE SET NULL,
    parent_sort_position INTEGER,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX ix_media_uploaded_at ON media(uploaded_at DESC);
CREATE INDEX ix_media_custom_date ON media(custom_date DESC);
CREATE INDEX ix_media_rating ON media(rating);
CREATE INDEX ix_media_parent_id ON media(parent_id);

CREATE TABLE tags (
    id BIGSERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL UNIQUE,
    category tag_category_enum NOT NULL DEFAULT 'general',
    rating rating_enum,
    post_count INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX ix_tags_name_lower ON tags(lower(name));
CREATE INDEX ix_tags_category ON tags(category);
CREATE INDEX ix_tags_post_count ON tags(post_count DESC);

CREATE TABLE media_tags (
    media_id BIGINT NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    tag_id BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    implied BOOLEAN NOT NULL DEFAULT false,
    implied_by JSONB,
    PRIMARY KEY (media_id, tag_id)
);

CREATE INDEX ix_media_tags_tag_id ON media_tags(tag_id);

CREATE TABLE tag_aliases (
    id BIGSERIAL PRIMARY KEY,
    alias_name VARCHAR(255) NOT NULL UNIQUE,
    target_tag_id BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE
);

CREATE TABLE tag_implications (
    id BIGSERIAL PRIMARY KEY,
    target_tag_patterns JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE implication_targets (
    implication_id BIGINT NOT NULL REFERENCES tag_implications(id) ON DELETE CASCADE,
    tag_id BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (implication_id, tag_id)
);

CREATE TABLE implication_implied (
    implication_id BIGINT NOT NULL REFERENCES tag_implications(id) ON DELETE CASCADE,
    tag_id BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (implication_id, tag_id)
);

CREATE TABLE albums (
    id BIGSERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_modified TIMESTAMPTZ NOT NULL DEFAULT now(),
    cached_rating rating_enum NOT NULL DEFAULT 'safe',
    cached_media_count INTEGER NOT NULL DEFAULT 0,
    cached_direct_media_count INTEGER NOT NULL DEFAULT 0,
    sort_position INTEGER,
    default_sort VARCHAR(32),
    default_order VARCHAR(8)
);

CREATE INDEX ix_albums_name ON albums(name);
CREATE INDEX ix_albums_last_modified ON albums(last_modified DESC);

CREATE TABLE album_media (
    album_id BIGINT NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    media_id BIGINT NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    added_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    sort_position INTEGER,
    PRIMARY KEY (album_id, media_id)
);

CREATE INDEX ix_album_media_media_id ON album_media(media_id);

CREATE TABLE album_hierarchy (
    parent_album_id BIGINT NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    child_album_id BIGINT NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    sort_position INTEGER,
    PRIMARY KEY (parent_album_id, child_album_id),
    CHECK (parent_album_id <> child_album_id)
);

CREATE INDEX ix_album_hierarchy_child ON album_hierarchy(child_album_id);

CREATE TABLE api_keys (
    id BIGSERIAL PRIMARY KEY,
    key_hash CHAR(64) NOT NULL UNIQUE,
    key_prefix VARCHAR(12) NOT NULL,
    name VARCHAR(64),
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ,
    is_active BOOLEAN NOT NULL DEFAULT true,
    permission VARCHAR(16) NOT NULL DEFAULT 'read' CHECK (permission IN ('read', 'write', 'admin'))
);

CREATE INDEX ix_api_keys_user_id ON api_keys(user_id);
