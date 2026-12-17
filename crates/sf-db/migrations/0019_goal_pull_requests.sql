ALTER TABLE goal_wakeups
    DROP CONSTRAINT goal_wakeups_kind_check;
ALTER TABLE goal_wakeups
    ADD CONSTRAINT goal_wakeups_kind_check CHECK (kind IN
        ('agent_idle', 'agent_ended', 'task_report', 'question',
         'task_changed', 'goal_changed', 'message', 'pull_request_changed'));

CREATE TABLE goal_pull_requests (
    id                  uuid PRIMARY KEY,
    goal_id             uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    task_id             uuid REFERENCES goal_tasks(id) ON DELETE SET NULL,
    session_id          uuid REFERENCES sessions(id) ON DELETE SET NULL,
    installation_id     bigint NOT NULL,
    repo_id             bigint NOT NULL,
    repo_full_name      text NOT NULL,
    number              integer,
    node_id             text,
    head_ref            text NOT NULL,
    base_ref            text NOT NULL,
    head_sha            text NOT NULL DEFAULT '',
    url                 text NOT NULL DEFAULT '',
    title               text NOT NULL,
    state               text NOT NULL CHECK (state IN
                        ('opening', 'unknown', 'open', 'closed', 'merged', 'failed')),
    draft               boolean NOT NULL DEFAULT false,
    review              text NOT NULL DEFAULT 'none' CHECK (review IN
                        ('none', 'review_required', 'approved', 'changes_requested')),
    checks              text NOT NULL DEFAULT 'none' CHECK (checks IN
                        ('none', 'pending', 'success', 'failure')),
    opened_by_principal uuid NOT NULL,
    opened_by_kind      text NOT NULL CHECK (opened_by_kind IN ('user', 'service_account')),
    request_id          text NOT NULL,
    request             jsonb NOT NULL,
    failure_reason      text,
    reconcile_attempts  integer NOT NULL DEFAULT 0,
    reconcile_checked_at timestamptz,
    created_at          timestamptz NOT NULL,
    synced_at           timestamptz NOT NULL,
    UNIQUE (repo_id, number)
);
CREATE INDEX goal_pull_requests_goal ON goal_pull_requests (goal_id, created_at ASC, id ASC);
CREATE INDEX goal_pull_requests_task ON goal_pull_requests (task_id);
CREATE INDEX goal_pull_requests_poll ON goal_pull_requests (installation_id, state);
CREATE UNIQUE INDEX goal_pull_requests_active_head
    ON goal_pull_requests (goal_id, repo_full_name, head_ref)
    WHERE state <> 'failed';
