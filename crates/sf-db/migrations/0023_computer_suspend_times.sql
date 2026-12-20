ALTER TABLE computers
    ADD COLUMN suspended_at timestamptz,
    ADD COLUMN last_activity_at timestamptz;
