CREATE TABLE session_manifests (
    session_id   uuid PRIMARY KEY REFERENCES sessions ON DELETE CASCADE,
    requested    jsonb NOT NULL,
    requested_at timestamptz NOT NULL DEFAULT now(),
    resolved     jsonb,
    resolved_at  timestamptz,
    sha256       bytea
);

CREATE FUNCTION session_manifests_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM sessions WHERE id = OLD.session_id) THEN
            RAISE EXCEPTION 'session_manifests is immutable; rows cannot be deleted';
        END IF;
        RETURN OLD;
    END IF;
    IF OLD.resolved IS NOT NULL OR OLD.resolved_at IS NOT NULL OR OLD.sha256 IS NOT NULL THEN
        RAISE EXCEPTION 'session manifest is already resolved and cannot be changed';
    END IF;
    IF NEW.session_id IS DISTINCT FROM OLD.session_id
        OR NEW.requested IS DISTINCT FROM OLD.requested
        OR NEW.requested_at IS DISTINCT FROM OLD.requested_at
        OR NEW.resolved IS NULL
        OR NEW.resolved_at IS NULL
        OR NEW.sha256 IS NULL THEN
        RAISE EXCEPTION 'session manifest requested half is immutable and resolved can only be set once';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER session_manifests_immutable
    BEFORE UPDATE OR DELETE ON session_manifests
    FOR EACH ROW EXECUTE FUNCTION session_manifests_immutable();

ALTER TABLE audit_events
    ADD COLUMN chain_seq bigint,
    ADD COLUMN prev_hash bytea,
    ADD COLUMN hash bytea;

ALTER TABLE audit_events
    ADD CONSTRAINT audit_events_chain_complete
        CHECK ((chain_seq IS NULL) = (prev_hash IS NULL)
           AND (chain_seq IS NULL) = (hash IS NULL)),
    ADD CONSTRAINT audit_events_chain_seq_positive
        CHECK (chain_seq IS NULL OR chain_seq > 0);

CREATE UNIQUE INDEX audit_events_org_chain_seq
    ON audit_events (org_id, chain_seq)
    WHERE org_id IS NOT NULL AND chain_seq IS NOT NULL;

CREATE UNIQUE INDEX audit_events_global_chain_seq
    ON audit_events (chain_seq)
    WHERE org_id IS NULL AND chain_seq IS NOT NULL;

CREATE INDEX audit_events_unsealed
    ON audit_events (id)
    WHERE chain_seq IS NULL;

CREATE FUNCTION audit_events_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'audit_events is append-only; rows cannot be deleted';
    END IF;
    IF OLD.chain_seq IS NOT NULL OR OLD.prev_hash IS NOT NULL OR OLD.hash IS NOT NULL THEN
        RAISE EXCEPTION 'audit_events is append-only; sealed rows cannot be changed';
    END IF;
    IF NEW.chain_seq IS NULL OR NEW.prev_hash IS NULL OR NEW.hash IS NULL THEN
        RAISE EXCEPTION 'audit_events rows may only be updated to set the chain columns from null';
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.org_id IS DISTINCT FROM OLD.org_id
        OR NEW.ts IS DISTINCT FROM OLD.ts
        OR NEW.actor_kind IS DISTINCT FROM OLD.actor_kind
        OR NEW.actor_user_id IS DISTINCT FROM OLD.actor_user_id
        OR NEW.actor_service_account_id IS DISTINCT FROM OLD.actor_service_account_id
        OR NEW.actor_session_id IS DISTINCT FROM OLD.actor_session_id
        OR NEW.actor_display IS DISTINCT FROM OLD.actor_display
        OR NEW.on_behalf_of_kind IS DISTINCT FROM OLD.on_behalf_of_kind
        OR NEW.on_behalf_of_id IS DISTINCT FROM OLD.on_behalf_of_id
        OR NEW.credential_kind IS DISTINCT FROM OLD.credential_kind
        OR NEW.credential_id IS DISTINCT FROM OLD.credential_id
        OR NEW.action IS DISTINCT FROM OLD.action
        OR NEW.target IS DISTINCT FROM OLD.target
        OR NEW.detail IS DISTINCT FROM OLD.detail
        OR NEW.client_ip IS DISTINCT FROM OLD.client_ip
        OR NEW.user_agent IS DISTINCT FROM OLD.user_agent
        OR NEW.session_id IS DISTINCT FROM OLD.session_id
        OR NEW.computer_id IS DISTINCT FROM OLD.computer_id THEN
        RAISE EXCEPTION 'audit_events is append-only; only the chain columns may be set';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER audit_events_append_only
    BEFORE UPDATE OR DELETE ON audit_events
    FOR EACH ROW EXECUTE FUNCTION audit_events_append_only();
