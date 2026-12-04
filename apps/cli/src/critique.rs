use anyhow::{ensure, Context, Result};
use daruma_mcp::ApiClient;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
};

// Use a repository explicitly selected by the operator. Never resolve a tracker URI.
fn observe(root: &Path) -> Result<Value> {
    let root = root.canonicalize()?;
    let git = |args: &[&str]| -> Result<String> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "local code observation unavailable"
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    ensure!(
        Path::new(git(&["rev-parse", "--show-toplevel"])?.trim_end()).canonicalize()? == root,
        "--code-root must be the checkout root"
    );
    let commit = git(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    let commit = commit.trim_end();
    let locks = [
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lock",
        "bun.lockb",
    ];
    let mut args = vec!["ls-tree", commit, "--", ".env", "package.json", "src"];
    args.extend(locks);
    let names = git(&args)?;
    let entries: Vec<_> = names.lines().filter_map(|s| s.split_once('\t')).collect();
    let has = |name: &str| {
        entries
            .iter()
            .any(|(meta, path)| *path == name && meta.starts_with("100"))
    };
    let mut duplicates = false;
    if entries
        .iter()
        .any(|(meta, path)| *path == "src" && meta.starts_with("040000 tree "))
    {
        let source_tree = format!("{commit}:src");
        let listing = git(&["ls-tree", &source_tree])?;
        let mut blobs = HashSet::new();
        duplicates = listing
            .lines()
            .filter_map(|s| s.split_once('\t'))
            .any(|(meta, name)| {
                meta.starts_with("100")
                    && matches!(
                        name.rsplit_once('.').map(|(_, ext)| ext),
                        Some("rs" | "py" | "js" | "ts" | "go" | "java" | "cpp")
                    )
                    && !blobs.insert(meta.split_whitespace().last())
            });
    }
    Ok(
        json!({"mode":"observed","commit":commit,"tracked_dotenv":has(".env"),
        "npm_without_lock":has("package.json") && !locks.into_iter().any(has),
        "repeated_source_blob":duplicates}),
    )
}

pub(super) async fn run(
    client: &ApiClient,
    plan: daruma_shared::PlanId,
    root: Option<PathBuf>,
    no_code: bool,
) -> Result<()> {
    let path = format!("/v1/plans/{plan}/critique");
    let plan = client.post_json(&path, json!({"preflight":true})).await?;
    let revision = plan["plan_revision"]
        .as_str()
        .context("missing plan revision")?;
    let code = match root {
        Some(root) if plan["code_allowed"] == true => match observe(&root) {
            Ok(code) => code,
            Err(_) => {
                eprintln!("Code observation unavailable. Running tracker lenses.");
                json!({"mode":"unknown"})
            }
        },
        Some(_) => {
            eprintln!("Project does not accept code observations. Running tracker lenses.");
            json!({"mode":"unknown"})
        }
        None if no_code => json!({"mode":"not_applicable"}),
        None => json!({"mode":"unknown"}),
    };
    let report = client
        .post_json(&path, json!({"plan_revision":revision, "code":code}))
        .await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn critique_accepts_prefixed_and_bare_plan_ids() {
        use clap::Parser;
        let id = daruma_shared::PlanId::new();
        for input in [id.to_string(), id.as_uuid().to_string()] {
            let cli =
                crate::Cli::try_parse_from(["daruma", "critique", &input, "--code-root", "."])
                    .unwrap();
            assert!(matches!(cli.cmd, Some(crate::Cmd::Critique { plan, .. }) if plan == id));
        }
    }

    #[test]
    fn observe_reads_committed_files_from_the_checkout_root() -> Result<()> {
        let dir = std::env::temp_dir().join(daruma_shared::PlanId::new().to_string());
        let root = dir.join("checkout");
        fs::create_dir_all(root.join("src"))?;
        let git = |args: &[&str]| -> Result<()> {
            ensure!(Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()?
                .success());
            Ok(())
        };
        git(&["init", "--quiet"])?;
        fs::write(root.join("package.json"), "{}")?;
        for name in ["a.rs", "b.rs"] {
            fs::write(root.join("src").join(name), "fn example() {}")?;
        }
        git(&["add", "src", "package.json"])?;
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=unused-hooks",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ])?;
        fs::write(root.join(".env"), "")?;
        fs::write(root.join("package-lock.json"), "{}")?;

        let report = observe(&root)?;
        assert_eq!(report["tracked_dotenv"], false);
        assert_eq!(report["npm_without_lock"], true);
        assert_eq!(report["repeated_source_blob"], true);
        assert!(observe(&root.join("src")).is_err());
        #[cfg(unix)]
        {
            let alias = dir.join("alias");
            std::os::unix::fs::symlink(&root, &alias)?;
            assert_eq!(observe(&alias)?, report);
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
