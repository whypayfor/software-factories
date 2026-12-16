CREATE TABLE minions (
    id                 uuid PRIMARY KEY,
    org_id             uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    service_account_id uuid NOT NULL UNIQUE REFERENCES service_accounts ON DELETE CASCADE,
    name               text NOT NULL,
    description        text NOT NULL DEFAULT '',
    default_model      text,
    instructions       text NOT NULL DEFAULT '',
    computer           jsonb NOT NULL DEFAULT '{}'::jsonb,
    locked             boolean NOT NULL DEFAULT false,
    is_default         boolean NOT NULL DEFAULT false,
    created_by         uuid REFERENCES users ON DELETE SET NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX minions_org_name_key ON minions (org_id, lower(name));
CREATE UNIQUE INDEX minions_org_default_key ON minions (org_id) WHERE is_default;

CREATE TABLE minion_access (
    minion_id    uuid NOT NULL REFERENCES minions ON DELETE CASCADE,
    subject_kind text NOT NULL CHECK (subject_kind IN ('user', 'team')),
    subject_id   uuid NOT NULL,
    PRIMARY KEY (minion_id, subject_kind, subject_id)
);

CREATE TABLE minion_editors (
    minion_id uuid NOT NULL REFERENCES minions ON DELETE CASCADE,
    user_id   uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    PRIMARY KEY (minion_id, user_id)
);

ALTER TABLE sessions
    DROP CONSTRAINT sessions_created_by_service_account_id_fkey;
ALTER TABLE computers
    DROP CONSTRAINT computers_created_by_service_account_id_fkey;

ALTER TABLE sessions
    ADD COLUMN requested_by_user_id uuid REFERENCES users ON DELETE SET NULL;
ALTER TABLE sessions
    ADD COLUMN instructions text NOT NULL DEFAULT '';

ALTER TABLE computers
    ADD COLUMN requested_by_user_id uuid REFERENCES users ON DELETE SET NULL;

INSERT INTO service_accounts (id, org_id, name)
SELECT gen_random_uuid(), o.id, 'Default'
FROM orgs o
ON CONFLICT (org_id, name) DO NOTHING;

INSERT INTO minions (id, org_id, service_account_id, name, description, is_default)
SELECT gen_random_uuid(), o.id, sa.id, 'Default', '', true
FROM orgs o
JOIN service_accounts sa ON sa.org_id = o.id AND sa.name = 'Default'
WHERE NOT EXISTS (SELECT 1 FROM minions m WHERE m.org_id = o.id);
