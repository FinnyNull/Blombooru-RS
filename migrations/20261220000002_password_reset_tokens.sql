-- Logged-out password reset tokens: one-time tokens issued by
-- POST /api/admin/request-password-reset. Only the SHA-256 hash of the
-- token is stored; the plaintext token is written to
-- password-reset-token.txt in the data directory (0600) for the server
-- operator to redeem on /forgot-password. Tokens expire (30 minutes)
-- and are deleted after 5 failed attempts or successful use, which also
-- bumps blombooru_users.token_version to revoke existing sessions.
CREATE TABLE IF NOT EXISTS blombooru_password_reset_tokens (
    id SERIAL PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES blombooru_users(id) ON DELETE CASCADE,
    username VARCHAR(50) NOT NULL,
    token_hash VARCHAR(64) NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ix_blombooru_password_reset_tokens_user_id
    ON blombooru_password_reset_tokens(user_id);
