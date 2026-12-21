ALTER TABLE goal_schedules
    ADD COLUMN github_repository text,
    ADD COLUMN github_events text[];

ALTER TABLE goal_schedules
    ADD CONSTRAINT goal_schedules_github_check
    CHECK (
        (github_repository IS NULL AND github_events IS NULL)
        OR (
            github_repository IS NOT NULL
            AND github_events IS NOT NULL
            AND cardinality(github_events) > 0
            AND github_events <@ ARRAY[
                'issue_opened',
                'pull_request_opened',
                'ci_failed'
            ]::text[]
        )
    );

ALTER TABLE goal_schedules
    DROP CONSTRAINT goal_schedules_trigger_check;
ALTER TABLE goal_schedules
    ADD CONSTRAINT goal_schedules_trigger_check
    CHECK (
        cron IS NOT NULL
        OR webhook_token_hash IS NOT NULL
        OR github_repository IS NOT NULL
    );

ALTER TABLE goal_schedule_runs
    DROP CONSTRAINT goal_schedule_runs_trigger_check;
ALTER TABLE goal_schedule_runs
    ADD CONSTRAINT goal_schedule_runs_trigger_check
    CHECK (trigger IN ('schedule', 'manual', 'webhook', 'github'));

CREATE TABLE goal_schedule_github_cursors (
    schedule_id            uuid PRIMARY KEY REFERENCES goal_schedules(id) ON DELETE CASCADE,
    last_issue_number      bigint,
    last_pull_request_number bigint,
    last_failed_sha        text,
    polled_at              timestamptz NOT NULL
);
