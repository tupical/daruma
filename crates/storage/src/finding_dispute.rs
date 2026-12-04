//! Revision-bound critique findings. All checks and the corresponding write share
//! a SQLite write transaction so a background rerun cannot overwrite a decision.
use crate::AuditFindingRepo;
use daruma_domain::{ActorRef, FindingStatus, NewFinding};
use daruma_shared::{time, AgentId, AuditFindingId, CoreError, EvidenceId, PlanId, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};

fn db(e: sqlx::Error) -> CoreError {
    CoreError::storage(e.to_string())
}

pub async fn plan_revision(conn: &mut SqliteConnection, plan: PlanId) -> Result<String> {
    let snapshot: String = sqlx::query_scalar(
        "SELECT json_array(p.id,p.project_id,p.parent_plan_id,p.title,p.description,p.goal,
            p.success_criteria_json,p.status,p.owner_json,p.source_brief,p.source_ref,p.updated_at,
            (SELECT json_group_array(json_array(pt.task_id,pt.position,pt.depends_on_json,
                t.updated_event_seq,t.title,t.description,t.status,t.priority) ORDER BY pt.position,pt.task_id)
             FROM plan_tasks pt LEFT JOIN tasks t ON t.id=pt.task_id WHERE pt.plan_id=p.id))
         FROM plans p WHERE p.id=?",
    )
        .bind(plan.to_string())
        .fetch_optional(conn).await.map_err(db)?
        .ok_or_else(|| CoreError::not_found("plan"))?;
    Ok(hex::encode(Sha256::digest(snapshot.as_bytes())))
}

impl AuditFindingRepo {
    pub async fn raise_critique(
        &self,
        f: &NewFinding,
        expected: &str,
        lens: &str,
        actor: &ActorRef,
        principal: AgentId,
    ) -> Result<AuditFindingId> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let (id, _) = Self::raise_critique_on(&mut tx, f, expected, lens, actor, principal).await?;
        tx.commit().await.map_err(db)?;
        Ok(id)
    }

    pub async fn raise_critique_on(
        tx: &mut SqliteConnection,
        f: &NewFinding,
        expected: &str,
        lens: &str,
        actor: &ActorRef,
        principal: AgentId,
    ) -> Result<(AuditFindingId, bool)> {
        if principal.as_uuid().is_nil() || expected.trim().is_empty() {
            return Err(CoreError::validation(
                "principal and plan_revision required",
            ));
        }
        let plan = f
            .entity
            .plan_id
            .ok_or_else(|| CoreError::validation("plan_id required"))?;
        let project = f
            .project_id
            .ok_or_else(|| CoreError::validation("project_id required"))?;
        if lens.trim().is_empty() || f.check_key.trim().is_empty() || f.title.trim().is_empty() {
            return Err(CoreError::validation(
                "lens_key, check_key and title required",
            ));
        }

        let task = f.entity.task_id.map(|v| v.to_string());
        let artifact = f.entity.artifact_id.map(|v| v.to_string());
        let document = f.entity.document_id.map(|v| v.to_string());
        let valid: bool = sqlx::query_scalar(
            "WITH members AS (SELECT pt.task_id FROM plan_tasks pt JOIN tasks t ON t.id=pt.task_id
                 WHERE pt.plan_id=?1 AND t.project_id=?2)
             SELECT EXISTS(SELECT 1 FROM plans WHERE id=?1 AND project_id=?2)
             AND (?3 IS NULL OR ?3 IN members)
             AND (?4 IS NULL OR EXISTS(SELECT 1 FROM artifacts WHERE id=?4 AND project_id=?2
                 AND (task_id IS NULL OR task_id=?3 OR (?3 IS NULL AND task_id IN members))))
             AND (?5 IS NULL OR EXISTS(SELECT 1 FROM documents WHERE id=?5 AND project_id=?2
                 AND (task_id IS NULL OR task_id=?3 OR (?3 IS NULL AND task_id IN members))))",
        )
        .bind(plan.to_string())
        .bind(project.to_string())
        .bind(&task)
        .bind(&artifact)
        .bind(&document)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !valid {
            return Err(CoreError::validation("invalid critique entity scope"));
        }
        if plan_revision(&mut *tx, plan).await? != expected {
            return Err(CoreError::conflict("stale plan revision"));
        }
        let id = AuditFindingId::new();
        let now = time::now().to_rfc3339();
        let stored: String = sqlx::query_scalar(
            "INSERT INTO audit_findings(id,project_id,plan_id,task_id,document_id,artifact_id,
             check_key,category,severity,title,detail,remediation,source,first_seen_at,last_seen_at,plan_revision,lens_key)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT DO UPDATE SET last_seen_at=excluded.last_seen_at RETURNING id"
        )
            .bind(id.to_string())
            .bind(project.to_string())
            .bind(plan.to_string())
            .bind(task)
            .bind(document)
            .bind(artifact)
            .bind(&f.check_key)
            .bind(&f.category)
            .bind(f.severity.as_str())
            .bind(&f.title)
            .bind(&f.detail)
            .bind(&f.remediation)
            .bind(f.source.as_str())
            .bind(&now)
            .bind(&now)
            .bind(expected)
            .bind(lens)
            .fetch_one(&mut *tx).await.map_err(db)?;
        if stored == id.to_string() {
            sqlx::query("INSERT INTO finding_dispute_history(finding_id,phase,actor,principal,reason,status,evidence_json,recorded_at)
                VALUES(?,'raised',?,?,?,'open','[]',?)")
                .bind(&stored)
                .bind(json!(actor).to_string())
                .bind(principal.to_string())
                .bind(&f.detail)
                .bind(now)
                .execute(&mut *tx).await.map_err(db)?;
        }
        let created = stored == id.to_string();
        stored
            .parse()
            .map(|id| (id, created))
            .map_err(|_| CoreError::storage("invalid stored finding ID"))
    }

    pub async fn dispute(
        &self,
        id: AuditFindingId,
        expected: &str,
        status: FindingStatus,
        reason: &str,
        evidence: &[EvidenceId],
        actor: &ActorRef,
        principal: AgentId,
    ) -> Result<()> {
        if principal.as_uuid().is_nil() {
            return Err(CoreError::validation("principal required"));
        }
        let phase = match status {
            FindingStatus::Acknowledged => "response",
            FindingStatus::Resolved | FindingStatus::Muted => "decision",
            _ => return Err(CoreError::validation("invalid dispute status")),
        };
        if reason.trim().is_empty() || evidence.is_empty() || evidence.len() > 64 {
            return Err(CoreError::validation(
                "reason and 1 to 64 evidence IDs required",
            ));
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let finding = sqlx::query(
            "SELECT plan_id,project_id,task_id,plan_revision FROM audit_findings
            WHERE id=? AND plan_revision IS NOT NULL",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or_else(|| CoreError::not_found("critique finding"))?;
        let plan: String = finding.get("plan_id");
        let project: String = finding.get("project_id");
        let task: Option<String> = finding.get("task_id");
        let plan_id = plan
            .parse()
            .map_err(|_| CoreError::storage("invalid stored plan"))?;
        let current = plan_revision(&mut tx, plan_id).await?;
        if expected != finding.get::<String, _>("plan_revision") || expected != current {
            return Err(CoreError::conflict("stale plan revision"));
        }
        let mut refs = Vec::new();
        for eid in evidence {
            let level: String = sqlx::query_scalar("WITH members AS (SELECT pt.task_id FROM plan_tasks pt JOIN tasks t ON t.id=pt.task_id
                    WHERE pt.plan_id=?2 AND t.project_id=?4)
                SELECT trust_level FROM evidence e
                WHERE id=?1 AND superseded_by IS NULL AND ((scope_kind='plan' AND scope_id=?2)
                    OR (scope_kind='task' AND (scope_id=?3 OR (?3 IS NULL AND scope_id IN members))))
                AND (plan_id IS NULL OR plan_id=?2) AND (project_id IS NULL OR project_id=?4)
                AND (task_id IS NULL OR task_id=?3 OR (?3 IS NULL AND task_id IN members))
                AND (artifact_id IS NULL OR EXISTS(SELECT 1 FROM artifacts a WHERE a.id=e.artifact_id
                    AND a.project_id=?4 AND (a.task_id IS NULL OR a.task_id=?3 OR (?3 IS NULL AND a.task_id IN members))))")
                .bind(eid.to_string())
                .bind(&plan)
                .bind(&task)
                .bind(&project)
                .fetch_optional(&mut *tx).await
                .map_err(db)?
                .ok_or_else(|| CoreError::validation("invalid evidence reference"))?;
            refs.push(json!({"evidence_id":eid,"trust_level":level}));
        }
        let entries = self.history_on(&mut tx, id).await?;
        let actor_json = json!(actor);
        if let Some(old) = entries.iter().find(|e| e["phase"] == phase) {
            if old["actor"] == actor_json
                && old["principal"] == principal.to_string()
                && old["status"] == status.as_str()
                && old["reason"] == reason
                && old["evidence"] == json!(refs)
            {
                return Ok(());
            }
            return Err(CoreError::conflict("dispute phase already recorded"));
        }
        if phase == "decision" {
            if !entries.iter().any(|e| e["phase"] == "response") {
                return Err(CoreError::conflict("response required"));
            }
            if entries.iter().any(|e| {
                e["principal"] == principal.to_string()
                    || (actor.id.is_some() && e["actor"]["id"] == actor_json["id"])
            }) {
                return Err(CoreError::forbidden("independent decision required"));
            }
        }
        let now = time::now().to_rfc3339();
        sqlx::query("INSERT INTO finding_dispute_history(finding_id,phase,actor,principal,reason,status,evidence_json,recorded_at)
            VALUES(?,?,?,?,?,?,?,?)")
            .bind(id.to_string())
            .bind(phase)
            .bind(actor_json.to_string())
            .bind(principal.to_string())
            .bind(reason)
            .bind(status.as_str())
            .bind(json!(refs).to_string())
            .bind(&now)
            .execute(&mut *tx).await.map_err(db)?;
        sqlx::query("UPDATE audit_findings SET status=?,resolved_by=?,resolved_at=? WHERE id=?")
            .bind(status.as_str())
            .bind((status == FindingStatus::Resolved).then_some(&actor.kind))
            .bind((status == FindingStatus::Resolved).then_some(now))
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn history_on(
        &self,
        conn: &mut SqliteConnection,
        id: AuditFindingId,
    ) -> Result<Vec<Value>> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT json_object('phase',phase,'actor',json(actor),'principal',principal,
            'reason',reason,'status',status,'evidence',json(evidence_json),'recorded_at',recorded_at)
            FROM finding_dispute_history WHERE finding_id=? ORDER BY seq")
            .bind(id.to_string())
            .fetch_all(conn).await.map_err(db)?;
        rows.iter()
            .map(|s| serde_json::from_str(s).map_err(|e| CoreError::serde(e.to_string())))
            .collect()
    }

    pub async fn dispute_history(&self, id: AuditFindingId) -> Result<Vec<Value>> {
        self.history_on(&mut *self.pool.acquire().await.map_err(db)?, id)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use daruma_domain::{Actor, FindingEntity, FindingSeverity, FindingSource};
    use daruma_shared::ProjectId;

    #[tokio::test]
    async fn upgrade_preserves_legacy_rows_and_concurrent_sightings_share_one_history() {
        let file = std::env::temp_dir().join(format!("dispute-{}.sqlite", uuid::Uuid::new_v4()));
        let db = Db::open(file.to_str().unwrap()).await.unwrap();
        let mut old = sqlx::migrate!("./migrations");
        old.migrations.to_mut().retain(|m| m.version < 69);
        old.run(db.pool()).await.unwrap();
        let legacy = AuditFindingId::new();
        let project = ProjectId::new();
        let plan = PlanId::new();
        let now = time::now().to_rfc3339();
        sqlx::query("INSERT INTO audit_findings(id,project_id,plan_id,check_key,category,severity,title,status,first_seen_at,last_seen_at)
            VALUES(?,?,?,'key','critique','warn','old','muted',?,?)")
            .bind(legacy.to_string()).bind(project.to_string()).bind(plan.to_string()).bind(&now).bind(&now)
            .execute(db.pool()).await.unwrap();
        let id = EvidenceId::new();
        sqlx::query("INSERT INTO evidence(id,kind,scope_kind,scope_id,actor_kind,payload,recorded_at)
            VALUES(?,'artifact_created','plan',?,'agent','{\"trust_level\":\"locally_attested\"}',?)")
            .bind(id.to_string()).bind(plan.to_string()).bind(&now).execute(db.pool()).await.unwrap();
        db.migrate().await.unwrap();
        let repo = AuditFindingRepo::new(db.pool().clone());
        let migrated = repo.get(legacy).await.unwrap().unwrap();
        assert_eq!(migrated.status, FindingStatus::Muted);
        assert!(migrated.plan_revision.is_none());
        assert!(repo.dispute_history(legacy).await.unwrap().is_empty());
        let trust: String = sqlx::query_scalar("SELECT trust_level FROM evidence WHERE id=?")
            .bind(id.to_string())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(trust, "self_reported");
        sqlx::query(
            "INSERT INTO plans(id,project_id,title,status,owner_json,created_at,updated_at)
            VALUES(?,?,'P','active','{}',?,?)",
        )
        .bind(plan.to_string())
        .bind(project.to_string())
        .bind(&now)
        .bind(&now)
        .execute(db.pool())
        .await
        .unwrap();
        let revision = plan_revision(&mut *db.pool().acquire().await.unwrap(), plan)
            .await
            .unwrap();
        let f = NewFinding {
            project_id: Some(project),
            entity: FindingEntity {
                plan_id: Some(plan),
                ..Default::default()
            },
            check_key: "key".into(),
            category: "critique".into(),
            title: "new".into(),
            detail: "reason".into(),
            remediation: String::new(),
            severity: FindingSeverity::Warn,
            source: FindingSource::Ai,
        };
        let principal = AgentId::new();
        let mut actor = ActorRef::from_actor(&Actor::user_with_id(principal));
        actor.id = None;
        let nil = AgentId::from_uuid(uuid::Uuid::nil());
        assert!(matches!(
            repo.raise_critique(&f, &revision, "delivery", &actor, nil)
                .await,
            Err(CoreError::Validation(_))
        ));
        let second = Db::open(file.to_str().unwrap()).await.unwrap();
        let other = AuditFindingRepo::new(second.pool().clone());
        let (a, b) = tokio::join!(
            repo.raise_critique(&f, &revision, "delivery", &actor, principal),
            other.raise_critique(&f, &revision, "delivery", &actor, principal)
        );
        let finding = a.unwrap();
        assert_eq!(finding, b.unwrap());
        assert_ne!(finding, legacy);
        assert_eq!(repo.dispute_history(finding).await.unwrap().len(), 1);
        assert_ne!(
            repo.raise_critique(&f, &revision, "security", &actor, principal)
                .await
                .unwrap(),
            finding
        );
        assert!(matches!(
            repo.dispute(
                finding,
                &revision,
                FindingStatus::Acknowledged,
                "response",
                &[id],
                &actor,
                nil
            )
            .await,
            Err(CoreError::Validation(_))
        ));
        repo.dispute(
            finding,
            &revision,
            FindingStatus::Acknowledged,
            "response",
            &[id],
            &actor,
            principal,
        )
        .await
        .unwrap();
        repo.dispute(
            finding,
            &revision,
            FindingStatus::Resolved,
            "decision",
            &[id],
            &actor,
            AgentId::new(),
        )
        .await
        .unwrap();
        db.pool().close().await;
        second.pool().close().await;
        std::fs::remove_file(file).unwrap();
    }
}
