-- Bearer tokens issued by email and password sign-in.
-- The token is shown once; only its SHA-256 is stored.
CREATE TABLE login_tokens (
    id            uuid PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    org_id        uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    token_sha256  bytea NOT NULL UNIQUE,
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL,
    last_used_at  timestamptz,
    revoked_at    timestamptz
);
CREATE INDEX login_tokens_user ON login_tokens (user_id);
CREATE INDEX login_tokens_org ON login_tokens (org_id);
