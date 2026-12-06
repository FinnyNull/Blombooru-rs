-- Lets existing JWTs be invalidated by bumping the user's version.
ALTER TABLE users ADD COLUMN IF NOT EXISTS token_version INTEGER NOT NULL DEFAULT 0;
