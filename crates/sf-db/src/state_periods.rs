//! Shared SQL expressions for computer state periods.

/// Computed `active_compute_ms` and `suspended_ms` columns for a `computers` row.
pub(crate) const COMPUTER_DURATION_COLUMNS: &str = "
    CASE
        WHEN computers.started_at IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM computer_state_periods periods
            WHERE periods.computer_id = computers.id
        ) THEN NULL
        ELSE COALESCE((
            SELECT sum(GREATEST(0, EXTRACT(EPOCH FROM (
                LEAST(COALESCE(periods.ended_at, now()), COALESCE(computers.destroyed_at, now()))
                - GREATEST(periods.started_at, computers.created_at)
            )) * 1000))
            FROM computer_state_periods periods
            WHERE periods.computer_id = computers.id AND periods.state = 'running'
        ), 0)::bigint
    END AS active_compute_ms,
    CASE
        WHEN computers.started_at IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM computer_state_periods periods
            WHERE periods.computer_id = computers.id
        ) THEN NULL
        ELSE COALESCE((
            SELECT sum(GREATEST(0, EXTRACT(EPOCH FROM (
                LEAST(COALESCE(periods.ended_at, now()), COALESCE(computers.destroyed_at, now()))
                - GREATEST(periods.started_at, computers.created_at)
            )) * 1000))
            FROM computer_state_periods periods
            WHERE periods.computer_id = computers.id AND periods.state = 'suspended'
        ), 0)::bigint
    END AS suspended_ms";

/// Computed `active_compute_ms` for a goal run aliased `r`.
pub(crate) const GOAL_RUN_ACTIVE_COMPUTE_MS: &str = "
    CASE
        WHEN EXISTS (
            SELECT 1 FROM computers c
            WHERE c.goal_id = r.goal_id
              AND c.started_at IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM computer_state_periods p WHERE p.computer_id = c.id
              )
        ) THEN NULL
        ELSE COALESCE((
            SELECT sum(GREATEST(0, EXTRACT(EPOCH FROM (
                LEAST(COALESCE(p.ended_at, now()), COALESCE(r.ended_at, now()))
                - GREATEST(p.started_at, r.started_at)
            )) * 1000))
            FROM computers c
            JOIN computer_state_periods p
              ON p.computer_id = c.id AND p.state = 'running'
            WHERE c.goal_id = r.goal_id
        ), 0)::bigint
    END";

/// Computed `active_compute_ms` for the goal whose id is `$1`.
pub(crate) const GOAL_ACTIVE_COMPUTE_MS: &str = "
    CASE
        WHEN EXISTS (
            SELECT 1 FROM computers c
            WHERE c.goal_id = $1
              AND c.started_at IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM computer_state_periods p WHERE p.computer_id = c.id
              )
        ) THEN NULL
        ELSE COALESCE((
            SELECT sum(GREATEST(0, EXTRACT(EPOCH FROM (
                LEAST(COALESCE(p.ended_at, now()), COALESCE(c.destroyed_at, now()))
                - GREATEST(p.started_at, c.created_at)
            )) * 1000))
            FROM computers c
            JOIN computer_state_periods p
              ON p.computer_id = c.id AND p.state = 'running'
            WHERE c.goal_id = $1
        ), 0)::bigint
    END";
