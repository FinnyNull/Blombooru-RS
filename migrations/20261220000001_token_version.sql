-- Token revocation version (M2): JWTs carry a `ver` claim that must equal
-- this column; bumping it (e.g. on password change) revokes all previously
-- issued session tokens. Additive and idempotent: existing users default
-- to 0, matching legacy tokens that carry no `ver` claim. No data changed.
ALTER TABLE blombooru_users ADD COLUMN IF NOT EXISTS token_version INTEGER NOT NULL DEFAULT 0;
