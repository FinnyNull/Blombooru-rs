-- EXP: catalog revision counter + truthful tag post counts + stats indexes.
--
-- 1. `catalog_revision` is the single source of truth for cache validity.
--    Statement-level triggers bump it on every mutation of a catalog table, so
--    cached JSON keyed by the revision can never be served stale - even when a
--    row is changed by psql or another process.
--
-- 2. `tags.post_count` was imported from the upstream booru's global counts
--    (values up to 6.5M with only 3.7k local media). Recompute it from
--    media_tags and keep it correct with a row trigger.
--
-- 3. Composite index makes the admin "top tags by category" query an index
--    scan instead of a 289 ms sort of the whole tag table.

CREATE TABLE IF NOT EXISTS catalog_revision (
    id SMALLINT PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    rev BIGINT NOT NULL DEFAULT 0
);

INSERT INTO catalog_revision (id, rev)
VALUES (1, 0)
ON CONFLICT (id) DO NOTHING;

CREATE OR REPLACE FUNCTION bump_catalog_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE catalog_revision SET rev = rev + 1 WHERE id = 1;
    RETURN NULL;
END;
$$;

DO $$
DECLARE
    table_name text;
BEGIN
    FOREACH table_name IN ARRAY ARRAY[
        'media', 'media_tags', 'tags', 'tag_aliases', 'albums', 'album_media',
        'tag_implications', 'implication_targets', 'implication_implied', 'app_settings'
    ] LOOP
        EXECUTE format('DROP TRIGGER IF EXISTS %I ON %I', 'trg_' || table_name || '_rev', table_name);
        EXECUTE format(
            'CREATE TRIGGER %I AFTER INSERT OR UPDATE OR DELETE ON %I '
            'FOR EACH STATEMENT EXECUTE FUNCTION bump_catalog_revision()',
            'trg_' || table_name || '_rev', table_name
        );
    END LOOP;
END;
$$;

-- Recompute every stored count from actual usage.
UPDATE tags t
SET post_count = counts.n
FROM (SELECT tag_id, count(*)::integer AS n FROM media_tags GROUP BY tag_id) counts
WHERE counts.tag_id = t.id
  AND t.post_count <> counts.n;

UPDATE tags t
SET post_count = 0
WHERE t.post_count <> 0
  AND NOT EXISTS (SELECT 1 FROM media_tags mt WHERE mt.tag_id = t.id);

CREATE OR REPLACE FUNCTION maintain_tag_post_count() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        UPDATE tags SET post_count = post_count + 1 WHERE id = NEW.tag_id;
    ELSIF TG_OP = 'DELETE' THEN
        UPDATE tags SET post_count = GREATEST(post_count - 1, 0) WHERE id = OLD.tag_id;
    ELSIF TG_OP = 'UPDATE' AND OLD.tag_id <> NEW.tag_id THEN
        UPDATE tags SET post_count = GREATEST(post_count - 1, 0) WHERE id = OLD.tag_id;
        UPDATE tags SET post_count = post_count + 1 WHERE id = NEW.tag_id;
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS trg_media_tags_post_count ON media_tags;
CREATE TRIGGER trg_media_tags_post_count
    AFTER INSERT OR DELETE OR UPDATE OF tag_id ON media_tags
    FOR EACH ROW EXECUTE FUNCTION maintain_tag_post_count();

CREATE INDEX IF NOT EXISTS ix_tags_category_post_count
    ON tags(category, post_count DESC, name);

CREATE INDEX IF NOT EXISTS ix_tag_aliases_name_lower
    ON tag_aliases(lower(alias_name));
