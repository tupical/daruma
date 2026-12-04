-- Legacy findings have no known plan revision or lens. Preserve their IDs and decisions.
ALTER TABLE audit_findings ADD COLUMN plan_revision TEXT;
ALTER TABLE audit_findings ADD COLUMN lens_key TEXT;
DROP INDEX idx_audit_findings_dedup;
CREATE UNIQUE INDEX idx_audit_findings_dedup ON audit_findings(
    COALESCE(project_id,''), check_key, COALESCE(plan_id,''), COALESCE(task_id,''),
    COALESCE(document_id,''), COALESCE(artifact_id,''), COALESCE(plan_revision,''), COALESCE(lens_key,'')
);

-- Only a trusted verifier may populate a stronger level. Existing and agent-submitted
-- evidence has no verified producer, including records with an authenticated submitter.
ALTER TABLE evidence ADD COLUMN trust_level TEXT NOT NULL DEFAULT 'self_reported'
    CHECK(trust_level IN ('self_reported','locally_attested','server_verified'));

CREATE TABLE finding_dispute_history (
    seq INTEGER PRIMARY KEY,
    finding_id TEXT NOT NULL REFERENCES audit_findings(id),
    phase TEXT NOT NULL CHECK(phase IN ('raised','response','decision')),
    actor TEXT NOT NULL,
    principal TEXT NOT NULL,
    reason TEXT NOT NULL,
    status TEXT NOT NULL,
    evidence_json TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    UNIQUE(finding_id,phase)
);
CREATE TRIGGER finding_history_no_update BEFORE UPDATE ON finding_dispute_history
BEGIN SELECT RAISE(ABORT,'immutable dispute history'); END;
CREATE TRIGGER finding_history_no_delete BEFORE DELETE ON finding_dispute_history
BEGIN SELECT RAISE(ABORT,'immutable dispute history'); END;
