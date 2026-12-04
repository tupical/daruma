CREATE TABLE critique_receipts (
    project_id TEXT NOT NULL,
    client_command_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    report TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, client_command_id)
);
CREATE INDEX critique_receipts_expiry ON critique_receipts(expires_at);
