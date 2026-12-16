ALTER TABLE audit_events
    ADD COLUMN actor_kind text NOT NULL DEFAULT 'system'
        CHECK (actor_kind IN ('user', 'service_account', 'system', 'cli')),
    ADD COLUMN actor_display text NOT NULL DEFAULT '',
    ADD COLUMN credential_kind text
        CHECK (credential_kind IN ('api_key', 'login_token', 'cli')),
    ADD COLUMN credential_id uuid,
    ADD COLUMN client_ip text,
    ADD COLUMN user_agent text,
    ADD COLUMN session_id uuid,
    ADD COLUMN computer_id uuid;

CREATE INDEX audit_events_org_ts_id ON audit_events (org_id, ts DESC, id DESC);
CREATE INDEX audit_events_session ON audit_events (session_id) WHERE session_id IS NOT NULL;
CREATE INDEX audit_events_computer ON audit_events (computer_id) WHERE computer_id IS NOT NULL;
