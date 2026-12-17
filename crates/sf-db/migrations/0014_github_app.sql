CREATE TABLE github_app (
    id smallint PRIMARY KEY CHECK (id = 1),
    app_id bigint NOT NULL,
    slug text NOT NULL,
    client_id text NOT NULL,
    bot_user_id bigint NOT NULL,
    web_url text NOT NULL,
    api_url text NOT NULL,
    private_key_enc bytea NOT NULL,
    client_secret_enc bytea NOT NULL,
    webhook_secret_enc bytea NOT NULL,
    webhooks_enabled boolean NOT NULL,
    created_by uuid NOT NULL,
    created_at timestamptz NOT NULL
);

CREATE TABLE github_installations (
    installation_id bigint PRIMARY KEY,
    org_id uuid NOT NULL UNIQUE REFERENCES orgs(id),
    account_id bigint NOT NULL,
    account_login text NOT NULL,
    account_kind text NOT NULL CHECK (account_kind IN ('organization', 'user')),
    suspended_at timestamptz,
    linked_by uuid NOT NULL,
    linked_at timestamptz NOT NULL
);

CREATE TABLE github_link_states (
    state_hash bytea PRIMARY KEY,
    purpose text NOT NULL CHECK (purpose IN ('create_app', 'install', 'link')),
    org_id uuid,
    user_id uuid NOT NULL,
    web_url text,
    api_url text,
    expires_at timestamptz NOT NULL,
    used_at timestamptz
);
