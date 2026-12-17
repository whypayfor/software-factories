CREATE TABLE goals (
    id                 uuid PRIMARY KEY,
    org_id             uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    project_id         uuid NOT NULL REFERENCES projects ON DELETE CASCADE,
    name               text NOT NULL,
    visibility         text NOT NULL CHECK (visibility IN ('private', 'shared')),
    minion_id          uuid REFERENCES minions ON DELETE RESTRICT,
    status             text NOT NULL DEFAULT 'active'
                       CHECK (status IN ('active', 'paused', 'done', 'archived')),
    image              text,
    default_placement  text NOT NULL DEFAULT 'fresh'
                       CHECK (default_placement IN ('fresh', 'shared')),
    max_agents         integer NOT NULL DEFAULT 5
                       CHECK (max_agents BETWEEN 1 AND 50),
    max_cost_micros    bigint,
    shared_computer_id uuid REFERENCES computers ON DELETE SET NULL,
    next_task_number   integer NOT NULL DEFAULT 1,
    created_by         uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    closed_at          timestamptz,
    CHECK ((visibility = 'shared') = (minion_id IS NOT NULL))
);
CREATE INDEX goals_project_created ON goals (project_id, created_at DESC, id DESC);

CREATE TABLE goal_members (
    goal_id  uuid NOT NULL REFERENCES goals ON DELETE CASCADE,
    user_id  uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    added_by uuid REFERENCES users ON DELETE SET NULL,
    added_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (goal_id, user_id)
);

CREATE TABLE goal_tasks (
    id                    uuid PRIMARY KEY,
    goal_id               uuid NOT NULL REFERENCES goals ON DELETE CASCADE,
    number                integer NOT NULL,
    title                 text NOT NULL,
    description           text NOT NULL DEFAULT '',
    status                text NOT NULL DEFAULT 'todo'
                          CHECK (status IN
                                 ('todo', 'in_progress', 'blocked', 'in_review',
                                  'done', 'cancelled')),
    position              double precision NOT NULL DEFAULT 0,
    result                text NOT NULL DEFAULT '',
    session_id            uuid REFERENCES sessions ON DELETE SET NULL,
    created_by_user_id    uuid REFERENCES users ON DELETE SET NULL,
    created_by_session_id uuid REFERENCES sessions ON DELETE SET NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    UNIQUE (goal_id, number)
);
CREATE INDEX goal_tasks_goal_position ON goal_tasks (goal_id, position, id);

CREATE TABLE goal_task_deps (
    task_id            uuid NOT NULL REFERENCES goal_tasks ON DELETE CASCADE,
    depends_on_task_id uuid NOT NULL REFERENCES goal_tasks ON DELETE CASCADE,
    PRIMARY KEY (task_id, depends_on_task_id),
    CHECK (task_id <> depends_on_task_id)
);

ALTER TABLE sessions
    ADD COLUMN goal_id uuid REFERENCES goals ON DELETE SET NULL,
    ADD COLUMN goal_role text CHECK (goal_role IN ('orchestrator', 'agent')),
    ADD COLUMN goal_task_id uuid REFERENCES goal_tasks ON DELETE SET NULL,
    ADD CONSTRAINT sessions_goal_role_presence_check
        CHECK ((goal_role IS NULL) = (goal_id IS NULL));
CREATE INDEX sessions_goal ON sessions (goal_id, created_at ASC, id ASC)
    WHERE goal_id IS NOT NULL;

ALTER TABLE computers
    ADD COLUMN goal_id uuid REFERENCES goals ON DELETE SET NULL;
