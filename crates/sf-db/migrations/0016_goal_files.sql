ALTER TABLE goals
    ADD COLUMN quota_bytes bigint NOT NULL DEFAULT 10737418240
        CHECK (quota_bytes >= 0),
    ADD COLUMN quota_entries bigint NOT NULL DEFAULT 50000
        CHECK (quota_entries >= 0),
    ADD COLUMN file_version bigint NOT NULL DEFAULT 0;

CREATE TABLE goal_files (
    goal_id                 uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    path                    text COLLATE "C" NOT NULL,
    parent                  text COLLATE "C" NOT NULL,
    kind                    text NOT NULL CHECK (kind IN ('file', 'dir')),
    object_id               uuid,
    size                    bigint NOT NULL DEFAULT 0 CHECK (size >= 0),
    sha256                  bytea,
    mode                    integer NOT NULL DEFAULT 420,
    version                 bigint NOT NULL,
    base_version            bigint,
    modified_at             timestamptz NOT NULL,
    modified_by_session     uuid REFERENCES sessions(id) ON DELETE SET NULL,
    modified_by_user        uuid REFERENCES users(id) ON DELETE SET NULL,
    modified_by_computer    uuid REFERENCES computers(id) ON DELETE SET NULL,
    PRIMARY KEY (goal_id, path)
);
CREATE INDEX goal_files_parent ON goal_files (goal_id, parent);

CREATE TABLE goal_file_objects (
    id           uuid PRIMARY KEY,
    goal_id      uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    size         bigint NOT NULL DEFAULT 0 CHECK (size >= 0),
    created_at   timestamptz NOT NULL DEFAULT now(),
    committed_at timestamptz,
    released_at  timestamptz
);
CREATE INDEX goal_file_objects_released ON goal_file_objects (released_at)
    WHERE released_at IS NOT NULL;
CREATE INDEX goal_file_objects_uncommitted ON goal_file_objects (created_at)
    WHERE committed_at IS NULL;

CREATE TABLE goal_file_uploads (
    id                uuid PRIMARY KEY,
    goal_id           uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    object_id         uuid NOT NULL REFERENCES goal_file_objects(id) ON DELETE CASCADE,
    path              text COLLATE "C" NOT NULL,
    declared_size     bigint NOT NULL CHECK (declared_size >= 0),
    declared_sha256   bytea,
    size              bigint,
    server_sha256     bytea,
    mode              integer,
    base_version      bigint,
    direct            boolean NOT NULL,
    session_id        uuid,
    created_at        timestamptz NOT NULL DEFAULT now(),
    committed_at      timestamptz,
    committed_version bigint
);
CREATE INDEX goal_file_uploads_uncommitted ON goal_file_uploads (created_at)
    WHERE committed_at IS NULL;
