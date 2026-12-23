-- A row refers to one body, never to another project's copy of identical bytes.
CREATE TABLE content_links (
    project_id TEXT NOT NULL,
    source_id TEXT NOT NULL,
    slot TEXT NOT NULL,
    owner TEXT NOT NULL CHECK(owner IN ('git','shirabe','bunko','meisei','kioku','producer','archive')),
    uri TEXT NOT NULL,
    version TEXT,
    sha256 TEXT,
    state TEXT NOT NULL CHECK(state IN ('external','archived')),
    PRIMARY KEY(project_id, source_id, slot)
);
CREATE INDEX content_links_hash ON content_links(project_id, sha256);

-- Separate the two sides of a revision, including legacy non-contiguous histories.
CREATE VIEW content_sources(project_id,source_id,slot,kind,version,body,uri) AS
    SELECT project_id,id,'current','document',
        (SELECT CAST(max(version_number) AS TEXT) FROM entity_versions WHERE entity_type='document' AND entity_id=d.id),
        content,NULL FROM documents d
    UNION ALL
    SELECT project_id,id,'current','artifact',coalesce(version,CAST(role_generation AS TEXT)),
        CASE WHEN role IS NULL THEN description ELSE role_payload_json END,uri FROM artifacts
    UNION ALL
    SELECT project_id,id,'description','artifact',CAST(role_generation AS TEXT),description,uri
        FROM artifacts WHERE role IS NOT NULL
    UNION ALL
    SELECT d.project_id,d.id,side || ':' || v.version_number,'document_version',CAST(v.version_number AS TEXT),
        json_extract(CASE side WHEN 'before' THEN before_json ELSE after_json END,'$.content'),NULL
        FROM documents d JOIN entity_versions v ON v.entity_type='document' AND v.entity_id=d.id
        CROSS JOIN (SELECT 'before' AS side UNION ALL SELECT 'after')
        WHERE (side='before' AND before_json IS NOT NULL) OR (side='after' AND after_json IS NOT NULL);

CREATE TRIGGER changed_artifact_body AFTER UPDATE OF description, role_payload_json ON artifacts
BEGIN
    DELETE FROM content_links WHERE project_id=NEW.project_id AND source_id=NEW.id AND
        ((NEW.description IS NOT OLD.description AND NEW.description!='' AND
            slot=CASE WHEN NEW.role IS NULL THEN 'current' ELSE 'description' END)
         OR (NEW.role_payload_json IS NOT OLD.role_payload_json AND NEW.role_payload_json!='' AND slot='current'));
END;
