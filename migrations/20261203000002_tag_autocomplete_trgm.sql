-- Tag autocomplete and tag-list filters use lower(name) LIKE '%...%', which
-- cannot use the existing btree index. A trigram GIN index makes substring
-- search fast for a large tag table.
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE INDEX IF NOT EXISTS ix_tags_name_lower_trgm
    ON tags USING gin (lower(name) gin_trgm_ops);

ANALYZE tags;
