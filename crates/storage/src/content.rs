//! Workspace-local references and a separately committed, immutable body store.
use crate::DocumentRepo;
use daruma_domain::{ContentLink, ContentState};
use daruma_shared::{CoreError, ProjectId, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};

pub(crate) fn storage(e: sqlx::Error) -> CoreError {
    CoreError::storage(e.to_string())
}
fn hash(body: &str) -> String {
    hex::encode(Sha256::digest(body.as_bytes()))
}
fn archive_uri(sha: &str) -> String {
    format!("archive://sha256/{sha}")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalLink {
    pub owner: String,
    pub uri: String,
    pub version: Option<String>,
    pub sha256: Option<String>,
}

fn valid_uri(uri: &str) -> bool {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
        && !scheme.eq_ignore_ascii_case("archive")
        && !rest.trim_matches('/').is_empty()
        && (scheme == "file" || !authority.is_empty())
        && !authority.contains(['@', '%'])
        && !uri.contains(['?', '#', '\\'])
        && !uri.chars().any(|c| c.is_control() || c.is_whitespace())
}
fn git_uri(uri: &str) -> bool {
    uri.starts_with("file://") && valid_uri(uri)
}

#[derive(sqlx::FromRow)]
struct Source {
    project_id: String,
    source_id: String,
    slot: String,
    kind: String,
    version: Option<String>,
    body: Option<String>,
    uri: Option<String>,
}

async fn link_on(
    conn: &mut SqliteConnection,
    project: &str,
    id: &str,
    slot: &str,
) -> Result<Option<ContentLink>> {
    let row = sqlx::query(
        "SELECT owner, uri, version, sha256, state FROM content_links
         WHERE project_id=? AND source_id=? AND slot=?",
    )
    .bind(project)
    .bind(id)
    .bind(slot)
    .fetch_optional(conn)
    .await
    .map_err(storage)?;
    Ok(row.map(|r| ContentLink {
        owner: r.get("owner"),
        uri: r.get("uri"),
        version: r.get("version"),
        sha256: r.get("sha256"),
        state: if r.get::<&str, _>("state") == "archived" {
            ContentState::Archived
        } else {
            ContentState::External
        },
    }))
}

// Attach only on demand. The single connection of Db::memory owns its own :memory: archive.
async fn attach(conn: &mut SqliteConnection, write: bool) -> Result<()> {
    let dbs = sqlx::query("PRAGMA database_list")
        .fetch_all(&mut *conn)
        .await
        .map_err(storage)?;
    let path = dbs[0].get::<&str, _>("file");
    let file = if path.is_empty() {
        ":memory:".to_owned()
    } else {
        format!("{path}.archive.sqlite")
    };
    if !write && !path.is_empty() && !std::path::Path::new(&file).is_file() {
        return Err(missing());
    }
    if !dbs.iter().any(|r| r.get::<&str, _>("name") == "archive") {
        sqlx::query("ATTACH DATABASE ? AS archive")
            .bind(file)
            .execute(&mut *conn)
            .await
            .map_err(storage)?;
    }
    if write {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS archive.objects (
            project_id TEXT NOT NULL,source_id TEXT NOT NULL,slot TEXT NOT NULL,kind TEXT NOT NULL,
            version TEXT NOT NULL,sha256 TEXT NOT NULL,body TEXT NOT NULL,created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY(project_id,source_id,slot,version,sha256))",
        ).execute(conn).await.map_err(storage)?;
    }
    Ok(())
}

fn missing() -> CoreError {
    CoreError::not_found("archive object")
}

async fn archived(
    conn: &mut SqliteConnection,
    project: &str,
    id: &str,
    slot: &str,
    link: &ContentLink,
) -> Result<String> {
    let sha = link.sha256.as_deref().ok_or_else(missing)?;
    if link.state != ContentState::Archived
        || link.owner != "archive"
        || link.uri != archive_uri(sha)
    {
        return Err(missing());
    }
    attach(conn, false).await?;
    let body: String = sqlx::query_scalar(
        "SELECT body FROM archive.objects WHERE project_id=? AND source_id=? AND slot=?
         AND sha256=? AND version=coalesce(?,'')",
    )
    .bind(project)
    .bind(id)
    .bind(slot)
    .bind(sha)
    .bind(&link.version)
    .fetch_optional(conn)
    .await
    .map_err(storage)?
    .ok_or_else(missing)?;
    if body.is_empty() || hash(&body) != sha {
        return Err(missing());
    }
    Ok(body)
}

pub(crate) async fn resolve(
    conn: &mut SqliteConnection,
    project: &str,
    id: &str,
    slot: &str,
    body: &mut String,
    uri: Option<&str>,
    metadata: bool,
) -> Result<(ContentState, Option<ContentLink>)> {
    let mut link = link_on(conn, project, id, slot).await?;
    if link.is_none() {
        if let Some(uri) = uri.filter(|s| git_uri(s)) {
            link = Some(ContentLink {
                owner: "git".into(),
                uri: uri.into(),
                version: None,
                sha256: None,
                state: ContentState::External,
            });
        }
    }
    let state = if !body.is_empty() {
        ContentState::Local
    } else if let Some(l) = &link {
        if metadata {
            l.state
        } else if let Ok(found) = archived(conn, project, id, slot, l).await {
            *body = found;
            ContentState::Archived
        } else {
            ContentState::Unavailable
        }
    } else {
        ContentState::Unavailable
    };
    if metadata {
        body.clear()
    }
    Ok((state, link))
}

#[derive(Default, Serialize)]
pub struct ArchiveReport {
    pub scanned: usize,
    pub candidates: usize,
    pub copied: usize,
    pub verified: usize,
    pub skipped: usize,
    pub failures: Vec<serde_json::Value>,
    pub next_cursor: Option<String>,
}

impl DocumentRepo {
    pub async fn set_owner(
        &self,
        project: ProjectId,
        id: &str,
        input: ExternalLink,
    ) -> Result<ContentLink> {
        if !matches!(
            input.owner.as_str(),
            "git" | "shirabe" | "bunko" | "meisei" | "kioku" | "producer"
        ) || !valid_uri(&input.uri)
            || input.version.as_ref().is_some_and(|v| v.trim().is_empty())
            || input
                .sha256
                .as_ref()
                .is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(CoreError::validation(
                "invalid owner, URI, version or SHA-256",
            ));
        }
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let project = project.to_string();
        let source = sqlx::query_as::<_, Source>(
            "SELECT * FROM content_sources WHERE project_id=? AND source_id=? AND slot='current'",
        )
        .bind(&project)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        .ok_or_else(|| CoreError::not_found("source"))?;
        let previous = link_on(&mut tx, &project, id, "current").await?;
        let expected = source
            .body
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(hash)
            .or_else(|| previous.and_then(|l| l.sha256));
        let sha = input.sha256.map(|s| s.to_ascii_lowercase());
        if expected.is_some() && expected != sha {
            return Err(CoreError::validation(
                "SHA-256 required and must match current body",
            ));
        }
        sqlx::query(
            "INSERT INTO content_links(project_id,source_id,slot,owner,uri,version,sha256,state)
            VALUES (?,?,'current',?,?,?,?,'external')
            ON CONFLICT(project_id,source_id,slot) DO UPDATE SET
                owner=excluded.owner, uri=excluded.uri, version=excluded.version,
                sha256=excluded.sha256, state=excluded.state",
        )
        .bind(&project)
        .bind(id)
        .bind(&input.owner)
        .bind(&input.uri)
        .bind(&input.version)
        .bind(&sha)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(ContentLink {
            owner: input.owner,
            uri: input.uri,
            version: input.version,
            sha256: sha,
            state: ContentState::External,
        })
    }

    pub async fn archive_body(&self, project: ProjectId, sha: &str, kind: &str) -> Result<String> {
        let project = project.to_string();
        let mut conn = self.pool.acquire().await.map_err(storage)?;
        let (id, slot): (String, String) = sqlx::query_as(
            "SELECT source_id, slot FROM content_links WHERE project_id=? AND sha256=?
             AND owner='archive' AND substr(source_id,1,4)=? LIMIT 1",
        )
        .bind(&project)
        .bind(sha)
        .bind(kind)
        .fetch_optional(&mut *conn)
        .await
        .map_err(storage)?
        .ok_or_else(missing)?;
        let link = link_on(&mut conn, &project, &id, &slot)
            .await?
            .ok_or_else(missing)?;
        if link.sha256.as_deref() != Some(sha) {
            return Err(missing());
        }
        archived(&mut conn, &project, &id, &slot, &link)
            .await
            .map_err(|_| missing())
    }

    pub async fn archive_page(
        &self,
        project: ProjectId,
        cursor: &str,
        limit: u32,
        dry_run: bool,
        verify: bool,
    ) -> Result<ArchiveReport> {
        if !(1..=200).contains(&limit) {
            return Err(CoreError::validation("limit must be 1..200"));
        }
        let mut conn = self.pool.acquire().await.map_err(storage)?;
        let project = project.to_string();
        let keys: Vec<(String, String)> = sqlx::query_as(
            "SELECT source_id, slot FROM content_sources WHERE project_id=?
             AND source_id||'/'||slot>? ORDER BY source_id, slot LIMIT ?",
        )
        .bind(&project)
        .bind(cursor)
        .bind(limit + 1)
        .fetch_all(&mut *conn)
        .await
        .map_err(storage)?;
        let mut report = ArchiveReport::default();
        if keys.len() > limit as usize {
            let (id, slot) = &keys[limit as usize - 1];
            report.next_cursor = Some(format!("{id}/{slot}"));
        }
        for (id, slot) in keys.into_iter().take(limit as usize) {
            report.scanned += 1;
            let result = async {
                let src = sqlx::query_as::<_, Source>(
                    "SELECT * FROM content_sources WHERE project_id=? AND source_id=? AND slot=?",
                )
                .bind(&project)
                .bind(&id)
                .bind(&slot)
                .fetch_one(&mut *conn)
                .await
                .map_err(storage)?;
                let link = link_on(&mut conn, &project, &id, &slot).await?;
                if let Some(link) = link {
                    if link.owner == "archive" {
                        let body = archived(&mut conn, &project, &id, &slot, &link).await?;
                        if src
                            .body
                            .as_deref()
                            .is_some_and(|s| !s.is_empty() && s != body)
                        {
                            return Err(CoreError::conflict("source differs from archive"));
                        }
                        report.verified += 1;
                    } else {
                        report.skipped += 1;
                    }
                } else if src.uri.as_deref().is_some_and(git_uri)
                    || src.body.as_deref().unwrap_or_default().is_empty()
                {
                    report.skipped += 1;
                } else {
                    report.candidates += 1;
                    if verify {
                        return Err(CoreError::conflict("missing archive link"));
                    }
                    if !dry_run {
                        src.copy(&mut conn).await?;
                        report.copied += 1;
                    }
                }
                Ok(())
            }
            .await;
            if let Err(e) = result {
                report
                    .failures
                    .push(serde_json::json!({"id":id,"slot":slot,"error":e.to_string()}))
            }
        }
        Ok(report)
    }
}

impl Source {
    async fn copy(&self, conn: &mut SqliteConnection) -> Result<()> {
        let body = self.body.as_deref().ok_or_else(missing)?;
        let sha = hash(body);
        attach(conn, true).await?;
        // Autocommit the archive first. A retry checks the exact bytes before publishing a link.
        sqlx::query(
            "INSERT INTO archive.objects(project_id,source_id,slot,kind,version,sha256,body)
            VALUES(?,?,?,?,coalesce(?,''),?,?) ON CONFLICT DO NOTHING",
        )
        .bind(&self.project_id)
        .bind(&self.source_id)
        .bind(&self.slot)
        .bind(&self.kind)
        .bind(&self.version)
        .bind(&sha)
        .bind(body)
        .execute(&mut *conn)
        .await
        .map_err(storage)?;
        let link = ContentLink {
            owner: "archive".into(),
            uri: archive_uri(&sha),
            version: self.version.clone(),
            sha256: Some(sha.clone()),
            state: ContentState::Archived,
        };
        archived(conn, &self.project_id, &self.source_id, &self.slot, &link).await?;
        let result = sqlx::query(
            "INSERT INTO content_links(project_id,source_id,slot,owner,uri,version,sha256,state)
            SELECT project_id,source_id,slot,'archive',?,version,?,'archived' FROM content_sources
            WHERE project_id=? AND source_id=? AND slot=? AND body=? AND version IS ? ON CONFLICT DO NOTHING",
        )
        .bind(&link.uri)
        .bind(sha)
        .bind(&self.project_id)
        .bind(&self.source_id)
        .bind(&self.slot)
        .bind(body)
        .bind(&self.version)
        .execute(conn)
        .await
        .map_err(storage)?;
        if result.rows_affected() != 1 {
            return Err(CoreError::conflict("source or link changed; retry"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArtifactRepo, Db};
    use daruma_shared::{ArtifactId, DocumentId};

    #[tokio::test]
    async fn file_archive_reopens_beside_workspace() {
        let project = ProjectId::new();
        let id = DocumentId::new();
        let path = format!(".{project}.sqlite");
        let archive = format!("{path}.archive.sqlite");
        let db = Db::open(&path).await.unwrap();
        db.migrate().await.unwrap();
        let repo = DocumentRepo::new(db.pool().clone());
        sqlx::query(
            "INSERT INTO documents(id,project_id,kind,title,content,created_at,updated_at) VALUES (?,?,'interview','Log','notes',?3,?3)",
        )
            .bind(id.to_string()).bind(project.to_string()).bind(chrono::Utc::now().to_rfc3339()).execute(db.pool()).await.unwrap();
        repo.archive_page(project, "", 1, true, false)
            .await
            .unwrap();
        assert!(!std::path::Path::new(&archive).exists());
        let copied = repo
            .archive_page(project, "", 1, false, false)
            .await
            .unwrap();
        assert_eq!(copied.copied, 1, "{:?}", copied.failures);
        sqlx::query("UPDATE documents SET content=''")
            .execute(db.pool())
            .await
            .unwrap();
        db.pool().close().await;
        let reopened = Db::open(&path).await.unwrap();
        let repo = DocumentRepo::new(reopened.pool().clone());
        let mut tx = reopened.pool().begin().await.unwrap();
        assert_eq!(
            DocumentRepo::get_on(&mut tx, id)
                .await
                .unwrap()
                .unwrap()
                .content,
            "notes"
        );
        tx.commit().await.unwrap();
        std::fs::remove_file(archive).unwrap();
        assert_eq!(
            repo.get(id).await.unwrap().unwrap().content_state,
            ContentState::Unavailable
        );
        reopened.pool().close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn resume_after_archive_commit_and_detect_corruption() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let pool = db.pool();
        let repo = DocumentRepo::new(pool.clone());
        let project = ProjectId::new();
        let id = DocumentId::new();
        sqlx::query(
            "INSERT INTO documents(id,project_id,kind,title,content,created_at,updated_at) VALUES (?,?,'human_log','Log','notes',?3,?3)",
        )
            .bind(id.to_string()).bind(project.to_string()).bind(chrono::Utc::now().to_rfc3339()).execute(pool).await.unwrap();
        let page = repo
            .archive_page(project, "", 10, true, false)
            .await
            .unwrap();
        assert_eq!(page.candidates, 1);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pragma_database_list WHERE name='archive'"
            )
            .fetch_one(pool)
            .await
            .unwrap(),
            0
        );
        sqlx::query(
            "CREATE TRIGGER stop_publish BEFORE INSERT ON content_links BEGIN SELECT RAISE(ABORT,'interrupted'); END",
        ).execute(pool).await.unwrap();
        let page = repo
            .archive_page(project, "", 10, false, false)
            .await
            .unwrap();
        assert_eq!(page.failures.len(), 1);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM archive.objects")
                .fetch_one(pool)
                .await
                .unwrap(),
            1
        );
        assert!(repo
            .archive_body(project, &hash("notes"), "doc_")
            .await
            .is_err());
        sqlx::query("DROP TRIGGER stop_publish")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            repo.archive_page(project, "", 10, false, false)
                .await
                .unwrap()
                .copied,
            1
        );
        assert_eq!(
            repo.archive_page(project, "", 10, false, false)
                .await
                .unwrap()
                .verified,
            1
        );
        let local = repo.get(id).await.unwrap().unwrap();
        assert_eq!(local.content, "notes");
        let mut legacy = serde_json::to_value(&local).unwrap();
        legacy.as_object_mut().unwrap().remove("content_state");
        legacy.as_object_mut().unwrap().remove("owner_link");
        assert_eq!(
            serde_json::from_value::<daruma_domain::Document>(legacy)
                .unwrap()
                .content,
            "notes"
        );
        sqlx::query("UPDATE archive.objects SET body='tampered'")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            repo.archive_page(project, "", 10, true, true)
                .await
                .unwrap()
                .failures
                .len(),
            1
        );
        sqlx::query("UPDATE documents SET content=''")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            repo.get(id).await.unwrap().unwrap().content_state,
            ContentState::Unavailable
        );
        assert!(!repo
            .mark_read(id, "user", chrono::Utc::now(), std::time::Duration::ZERO)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn git_is_inferred_only_for_files_and_role_bodies_roundtrip() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let docs = DocumentRepo::new(db.pool().clone());
        let artifacts = ArtifactRepo::new(db.pool().clone());
        let project = ProjectId::new();
        let mut ids = Vec::new();
        for uri in ["file://README.md", "env://local", "artifact://review"] {
            let id = ArtifactId::new();
            sqlx::query(
            "INSERT INTO artifacts(id,project_id,uri,description,created_at,updated_at) VALUES (?,?,?,'description',?4,?4)",
        )
                .bind(id.to_string()).bind(project.to_string()).bind(uri).bind(chrono::Utc::now().to_rfc3339()).execute(db.pool()).await.unwrap();
            ids.push(id);
        }
        assert_eq!(
            artifacts
                .get(ids[0])
                .await
                .unwrap()
                .unwrap()
                .owner_link
                .unwrap()
                .owner,
            "git"
        );
        assert!(artifacts
            .get(ids[1])
            .await
            .unwrap()
            .unwrap()
            .owner_link
            .is_none());
        sqlx::query(r#"UPDATE artifacts SET role='reviewer',role_kind='review',role_status='proposed',role_generation=1,role_payload_json='{"ok":true}' WHERE id=?"#).bind(ids[2].to_string()).execute(db.pool()).await.unwrap();
        let first = docs
            .archive_page(project, "", 2, false, false)
            .await
            .unwrap();
        let second = docs
            .archive_page(
                project,
                first.next_cursor.as_deref().unwrap(),
                2,
                false,
                false,
            )
            .await
            .unwrap();
        assert!(second.next_cursor.is_none());
        assert_eq!(first.copied + second.copied, 3);
        sqlx::query("UPDATE artifacts SET role_payload_json=NULL,description=''")
            .execute(db.pool())
            .await
            .unwrap();
        let item = artifacts.get(ids[2]).await.unwrap().unwrap();
        assert_eq!(item.content_state, ContentState::Archived);
        assert_eq!(item.role_artifact.unwrap().payload["ok"], true);
        assert_eq!(item.description, "description");
    }
}
