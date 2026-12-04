//! Repo scope bindings (`repo_scopes` table, migration 0046): absolute
//! repo path → default project id. Server-side successor of the MCP
//! client's `workspaces.json` so hosted (per-tenant) MCP sessions get the
//! same scope resolution as local stdio ones. Plain config table — not
//! event-sourced.

use chrono::Utc;
use daruma_shared::{CoreError, Result};
use sqlx::{Row, SqlitePool};

pub struct RepoScopeRepo {
    pool: SqlitePool,
}

impl RepoScopeRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Every configured binding as `(scope_path, project_id)`, ordered by path.
    pub async fn list(&self) -> Result<Vec<(String, String)>> {
        let rows =
            sqlx::query("SELECT scope_path, project_id FROM repo_scopes ORDER BY scope_path")
                .fetch_all(&self.pool)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("scope_path")
                        .map_err(|e| CoreError::storage(e.to_string()))?,
                    row.try_get("project_id")
                        .map_err(|e| CoreError::storage(e.to_string()))?,
                ))
            })
            .collect()
    }

    pub async fn list_with_remotes(&self) -> Result<Vec<(String, String, Option<String>)>> {
        sqlx::query_as(
            "SELECT scope_path, project_id, remote_key FROM repo_scopes ORDER BY scope_path",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))
    }

    /// The project bound to an exact `scope_path`, if any. Exact match only —
    /// prefix/longest-match resolution lives in the MCP client (`ScopeView`).
    pub async fn get(&self, scope_path: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT project_id FROM repo_scopes WHERE scope_path = ?")
            .bind(scope_path)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        row.map(|row| {
            row.try_get("project_id")
                .map_err(|e| CoreError::storage(e.to_string()))
        })
        .transpose()
    }

    /// Upsert a binding.
    pub async fn set(&self, scope_path: &str, project_id: &str) -> Result<()> {
        self.set_remote(scope_path, project_id, None).await
    }

    pub async fn set_remote(
        &self,
        scope_path: &str,
        project_id: &str,
        key: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO repo_scopes (scope_path, project_id, updated_at, remote_key) VALUES (?, ?, ?, ?) \
             ON CONFLICT(scope_path) DO UPDATE SET project_id=excluded.project_id, updated_at=excluded.updated_at, \
             remote_key=COALESCE(excluded.remote_key, CASE WHEN repo_scopes.project_id=excluded.project_id THEN repo_scopes.remote_key END)",
        )
        .bind(scope_path)
        .bind(project_id)
        .bind(Utc::now().to_rfc3339())
        .bind(key)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }

    /// Remove a binding; no-op when absent.
    pub async fn remove(&self, scope_path: &str) -> Result<()> {
        sqlx::query("DELETE FROM repo_scopes WHERE scope_path = ?")
            .bind(scope_path)
            .execute(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;

    #[tokio::test]
    async fn set_list_remove_roundtrip() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = RepoScopeRepo::new(db.pool().clone());

        assert!(repo.list().await.unwrap().is_empty());

        assert_eq!(repo.get("/home/u/projects/app").await.unwrap(), None);

        repo.set("/home/u/projects/app", "prj-a").await.unwrap();
        repo.set("/home/u/projects/lib", "prj-b").await.unwrap();
        repo.set("/home/u/projects/app", "prj-c").await.unwrap(); // upsert wins

        assert_eq!(
            repo.get("/home/u/projects/app").await.unwrap(),
            Some("prj-c".to_string())
        );

        assert_eq!(
            repo.list().await.unwrap(),
            vec![
                ("/home/u/projects/app".to_string(), "prj-c".to_string()),
                ("/home/u/projects/lib".to_string(), "prj-b".to_string()),
            ]
        );

        repo.remove("/home/u/projects/app").await.unwrap();
        assert_eq!(
            repo.list().await.unwrap(),
            vec![("/home/u/projects/lib".to_string(), "prj-b".to_string())]
        );
    }
}
