ALTER TABLE goal_pull_requests
    ADD COLUMN protected_files jsonb NOT NULL DEFAULT '[]',
    ADD COLUMN protected_checked_sha text;
