CREATE TABLE memories (
    id                 uuid PRIMARY KEY,
    org_id             uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    scope              text NOT NULL CHECK (scope IN ('user', 'org')),
    owner_user_id      uuid REFERENCES users(id) ON DELETE CASCADE,
    text               text NOT NULL,
    created_by_user_id uuid REFERENCES users(id) ON DELETE SET NULL,
    source_session_id  uuid REFERENCES sessions(id) ON DELETE SET NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    search             tsvector GENERATED ALWAYS AS (to_tsvector('simple', text)) STORED,
    CHECK ((scope = 'user') = (owner_user_id IS NOT NULL))
);

CREATE INDEX memories_scope_owner_created
    ON memories (org_id, scope, owner_user_id, created_at DESC);

CREATE INDEX memories_search ON memories USING GIN (search);

ALTER TABLE orgs ADD COLUMN memories_enabled boolean NOT NULL DEFAULT true;

ALTER TABLE instance_settings ADD COLUMN memories_enabled boolean NOT NULL DEFAULT true;
