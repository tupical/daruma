CREATE TABLE materialize_receipts (
    scope TEXT NOT NULL,
    client_command_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    result_json TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (scope, client_command_id)
);
CREATE INDEX materialize_receipts_expiry ON materialize_receipts(expires_at);
