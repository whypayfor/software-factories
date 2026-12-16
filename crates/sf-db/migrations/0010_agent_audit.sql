ALTER TABLE audit_events
    DROP CONSTRAINT audit_events_actor_kind_check,
    ADD CONSTRAINT audit_events_actor_kind_check
        CHECK (actor_kind IN ('user', 'service_account', 'agent', 'system', 'cli')),
    ADD COLUMN actor_session_id uuid,
    ADD COLUMN on_behalf_of_kind text
        CHECK (on_behalf_of_kind IN ('user', 'service_account')),
    ADD COLUMN on_behalf_of_id uuid;

CREATE INDEX audit_events_org_actor_kind_ts ON audit_events (org_id, actor_kind, ts DESC, id DESC);
CREATE INDEX audit_events_org_session ON audit_events (org_id, session_id, ts DESC, id DESC)
    WHERE session_id IS NOT NULL;
