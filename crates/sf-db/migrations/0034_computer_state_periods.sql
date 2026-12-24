CREATE TABLE computer_state_periods (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    computer_id uuid NOT NULL REFERENCES computers ON DELETE CASCADE,
    state       text NOT NULL CHECK (state IN ('running', 'suspended')),
    started_at  timestamptz NOT NULL,
    ended_at    timestamptz,
    CHECK (ended_at IS NULL OR ended_at >= started_at)
);
CREATE INDEX computer_state_periods_computer_started
    ON computer_state_periods (computer_id, started_at);
CREATE UNIQUE INDEX computer_state_periods_one_open
    ON computer_state_periods (computer_id)
    WHERE ended_at IS NULL;

CREATE FUNCTION record_computer_state_period() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    at timestamptz := clock_timestamp();
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.state IS NOT DISTINCT FROM OLD.state THEN
        RETURN NEW;
    END IF;
    UPDATE computer_state_periods
       SET ended_at = at
     WHERE computer_id = NEW.id AND ended_at IS NULL;
    IF NEW.state IN ('running', 'suspended') THEN
        INSERT INTO computer_state_periods (computer_id, state, started_at)
        VALUES (NEW.id, NEW.state, at);
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER computers_state_period
    AFTER INSERT OR UPDATE OF state ON computers
    FOR EACH ROW EXECUTE FUNCTION record_computer_state_period();

INSERT INTO computer_state_periods (computer_id, state, started_at)
SELECT id, state, clock_timestamp()
FROM computers
WHERE state IN ('running', 'suspended');

ALTER TABLE goal_runs
    ADD COLUMN compute_recorded boolean NOT NULL DEFAULT true;
UPDATE goal_runs SET compute_recorded = false;
