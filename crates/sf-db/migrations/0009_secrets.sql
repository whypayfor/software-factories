CREATE TABLE secrets (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    owner_kind text NOT NULL CHECK (owner_kind IN ('user', 'org', 'service_account')),
    owner_id uuid NOT NULL,
    name text NOT NULL CHECK (name ~ '^[A-Z_][A-Z0-9_]{0,127}$'),
    hosts text[] NOT NULL,
    injection jsonb NOT NULL,
    value_encrypted bytea NOT NULL,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz,
    UNIQUE (org_id, owner_kind, owner_id, name)
);
