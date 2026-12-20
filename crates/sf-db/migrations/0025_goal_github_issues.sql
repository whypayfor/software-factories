CREATE TABLE goal_github_issues (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    org_id      uuid NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    goal_id     uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    session_id  uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    task_id     uuid REFERENCES goal_tasks(id) ON DELETE SET NULL,
    kind        text NOT NULL CHECK (kind IN ('issue', 'comment')),
    repository  text NOT NULL,
    number      integer NOT NULL,
    url         text NOT NULL,
    title       text,
    created_at  timestamptz NOT NULL
);
CREATE INDEX goal_github_issues_goal_kind_created
    ON goal_github_issues (goal_id, kind, created_at);
