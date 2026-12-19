-- Self-service password reset tokens + access-request queue.

CREATE TABLE IF NOT EXISTS password_reset_tokens (
    id          TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash  TEXT NOT NULL UNIQUE,
    purpose     TEXT NOT NULL,
    -- The account's state when the link was issued. The link only works
    -- while the account still has this sign-in generation and this e-mail:
    -- a password change, a role change or a new address kills it.
    auth_epoch  BIGINT NOT NULL,
    email       TEXT,
    expires_at  TIMESTAMPTZ NOT NULL,
    used_at     TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_password_reset_tokens_user_id
    ON password_reset_tokens(user_id);
CREATE INDEX IF NOT EXISTS idx_password_reset_tokens_expires_at
    ON password_reset_tokens(expires_at);

CREATE TABLE IF NOT EXISTS access_requests (
    id                TEXT PRIMARY KEY,
    kind              TEXT NOT NULL,
    status            TEXT NOT NULL,
    username          TEXT NOT NULL,
    full_name         TEXT,
    email             TEXT,
    setor             TEXT,
    celular           TEXT,
    requested_groups  TEXT NOT NULL DEFAULT '',
    requested_spec_id TEXT,
    justification     TEXT NOT NULL DEFAULT '',
    user_id           TEXT REFERENCES users(id) ON DELETE SET NULL,
    reviewed_by       TEXT,
    reviewed_at       TIMESTAMPTZ,
    review_note       TEXT,
    created_at        TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_access_requests_status_created
    ON access_requests(status, created_at);
CREATE INDEX IF NOT EXISTS idx_access_requests_username
    ON access_requests(username);
