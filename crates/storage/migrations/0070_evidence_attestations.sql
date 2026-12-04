CREATE TABLE evidence_attestations (
    challenge_id TEXT PRIMARY KEY NOT NULL,
    binding TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    receipt_digest TEXT,
    evidence_id TEXT,
    CHECK ((receipt_digest IS NULL) = (evidence_id IS NULL))
);
CREATE INDEX evidence_attestations_expiry ON evidence_attestations(expires_at);
