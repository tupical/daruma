-- Derive queryable fields from the canonical event outcome. Legacy rows yield NULL.
ALTER TABLE run_steps ADD COLUMN error_code TEXT
    GENERATED ALWAYS AS (json_extract(outcome, '$.error_code')) VIRTUAL;
ALTER TABLE run_steps ADD COLUMN stage TEXT
    GENERATED ALWAYS AS (json_extract(outcome, '$.stage')) VIRTUAL;
ALTER TABLE run_steps ADD COLUMN attempt INTEGER
    GENERATED ALWAYS AS (json_extract(outcome, '$.attempt')) VIRTUAL;
ALTER TABLE run_steps ADD COLUMN cost_metrics TEXT
    GENERATED ALWAYS AS (json_extract(outcome, '$.cost_metrics')) VIRTUAL;
