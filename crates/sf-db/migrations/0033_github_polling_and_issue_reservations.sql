CREATE TABLE goal_schedule_github_poll_leases (
    schedule_id uuid PRIMARY KEY REFERENCES goal_schedules(id) ON DELETE CASCADE,
    lease_until timestamptz NOT NULL
);

CREATE TABLE goal_github_issue_reservations (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    goal_id    uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    kind       text NOT NULL CHECK (kind IN ('issue', 'comment')),
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL
);

CREATE INDEX goal_github_issue_reservations_goal_kind
    ON goal_github_issue_reservations (goal_id, kind, expires_at);
