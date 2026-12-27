//! Opt-in durable label bootstrap for the existing stdio/CLI HTTP-hop adapter.
//! No credentials or runtime ownership are persisted here.
use crate::ApiClient;
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::Duration,
};
use uuid::Uuid;

pub const HEADER: &str = "x-daruma-logical-agent-id";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u8,
    scope: String,
    binding_id: Uuid,
    logical_agent_id: Option<Uuid>,
}

struct Lock(std::path::PathBuf);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn atomic_save(path: &Path, binding: &Binding) -> anyhow::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec(binding)?)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    #[cfg(unix)]
    fs::File::open(path.parent().context("binding has no parent")?)?.sync_all()?;
    Ok(())
}

// The existing cloud session supplies the resolved workspace UUID, even for
// OAuth clients without a workspace header. Only the authenticated gateway
// supplies the account email. Never key by a display label or a rotating token.
async fn scope_key(client: &ApiClient, name: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(client.base_url())?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    anyhow::ensure!(
        url.has_host()
            && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid binding deployment"
    );
    let session = client.get_json("/v1/cloud/session").await?;
    let workspace: Uuid = session["workspace_id"]
        .as_str()
        .context("missing workspace")?
        .parse()?;
    if let Some(header) = client.workspace_header() {
        anyhow::ensure!(header.parse::<Uuid>()? == workspace, "workspace mismatch");
    }
    let info = client.hosted_workspace_info().await?;
    let slug = session["workspace_slug"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("missing workspace slug")?;
    anyhow::ensure!(info["workspace"]["slug"] == slug, "workspace mismatch");
    let account = info["account"]["email"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("missing authenticated account")?;
    let key = serde_json::to_vec(&(url.as_str().trim_end_matches('/'), account, workspace, name))?;
    Ok(format!("{:x}", Sha256::digest(key)))
}

/// Finish before dispatching any task/plan read, including initialize preload.
/// A crashed owner's lock is deliberately NOT guessed stale: fail incomplete
/// rather than race another writer or regenerate the server dedup key.
pub async fn bind(
    client: ApiClient,
    root: &Path,
    binding_name: &str,
    display_name: &str,
    reuse: Option<Uuid>,
) -> anyhow::Result<ApiClient> {
    if binding_name.is_empty()
        || binding_name.len() > 64
        || !binding_name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        bail!(
            "incomplete logical setup: binding name must be 1-64 ASCII letters, digits, '-' or '_'"
        );
    }
    fs::create_dir_all(root)
        .context("incomplete logical setup: cannot create identity directory")?;
    // A v1 file has no account provenance. Don't claim it or mint a second
    // registration over an unresolved retry. Leave it intact for inspection.
    if root.join(format!("{binding_name}.json")).try_exists()?
        || root.join(format!("{binding_name}.lock")).try_exists()?
    {
        bail!("incomplete logical setup: invalid identity state (unscoped legacy binding); choose a new binding name");
    }
    let bootstrap = client.binding_client()?;
    let scope = tokio::time::timeout(Duration::from_secs(30), scope_key(&bootstrap, binding_name))
        .await
        .context("incomplete logical setup: context lookup timed out")?
        .map_err(|_| anyhow::anyhow!("incomplete logical setup: cannot verify binding context"))?;
    let path = root.join(format!("v2-{scope}.json"));
    let lock_path = path.with_extension("lock");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    let _lock = loop {
        match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut file) => {
                writeln!(file, "{}", std::process::id())?;
                break Lock(lock_path.clone());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tokio::time::Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(25)).await,
            Err(e) => return Err(e).context("incomplete logical setup: binding locked; inspect owner before removing a crash lock"),
        }
    };
    let mut binding = match fs::read(&path) {
        Ok(raw) => serde_json::from_slice::<Binding>(&raw).context(
            "incomplete logical setup: invalid identity state; do not regenerate its retry key",
        )?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Binding {
            version: 2,
            scope: scope.clone(),
            binding_id: Uuid::new_v4(),
            logical_agent_id: None,
        },
        Err(e) => return Err(e).context("incomplete logical setup: cannot read identity state"),
    };
    if binding.version != 2 || binding.scope != scope {
        bail!(
            "incomplete logical setup: binding version/scope mismatch; choose a separate binding"
        );
    }
    if let Some(id) = reuse {
        binding.logical_agent_id = Some(id);
    }
    // Persist retry key (and explicit selection intent) BEFORE any HTTP request.
    atomic_save(&path, &binding)
        .context("incomplete logical setup: cannot persist bootstrap key")?;
    let response = tokio::time::timeout(Duration::from_secs(30), async {
        match binding.logical_agent_id {
            Some(id) => bootstrap.get_json(&format!("/v1/cloud/agents/{id}")).await,
            None => {
                bootstrap
                    .post_json(
                        "/v1/cloud/agents",
                        json!({"binding_id": binding.binding_id, "name": display_name}),
                    )
                    .await
            }
        }
    })
    .await
    .context("incomplete logical setup: bootstrap timed out; retry with the saved key")?
    .context("incomplete logical setup: identity not verified; no task reads permitted")?;
    let id = response
        .get("id")
        .and_then(|v| v.as_str())
        .context("incomplete logical setup: server returned no ID")?
        .parse::<Uuid>()?;
    if binding
        .logical_agent_id
        .is_some_and(|selected| selected != id)
    {
        bail!("incomplete logical setup: server returned a different selected ID");
    }
    binding.logical_agent_id = Some(id);
    atomic_save(&path, &binding)
        .context("incomplete logical setup: cannot persist ID; retry with saved binding")?;
    Ok(client.with_logical_agent_id(id))
}
