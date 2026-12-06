-- EXP: index that matches the tag list's ORDER BY exactly, so deep pagination
-- (page 500 of 128k tags) becomes an index-only scan instead of a sort.
CREATE INDEX IF NOT EXISTS ix_tags_post_count_lower_name
    ON tags(post_count DESC, lower(name));
