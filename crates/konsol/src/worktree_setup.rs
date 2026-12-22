//! Make a new worktree runnable: local environment files and one setup
//! command per project. Git checks out tracked files only.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;

const MAX_ENV_FILE: u64 = 1024 * 1024;
const MAX_ENV_FILES: usize = 200;

/// Lock file → command that installs exactly what it pins.
const INSTALLERS: &[(&str, &str)] = &[
    ("pnpm-lock.yaml", "pnpm install --frozen-lockfile"),
    ("bun.lock", "bun install --frozen-lockfile"),
    ("bun.lockb", "bun install --frozen-lockfile"),
    ("yarn.lock", "yarn install --frozen-lockfile"),
    ("package-lock.json", "npm ci"),
    ("uv.lock", "uv sync --frozen"),
    ("poetry.lock", "poetry install"),
    ("Gemfile.lock", "bundle install"),
    ("composer.lock", "composer install"),
];

/// The setup command suggested for a project: only when exactly one lock file
/// says how to install. Nothing runs without the user saving it.
pub(crate) fn propose_setup(repo: &Path) -> Option<String> {
    let mut found: Vec<&str> = INSTALLERS
        .iter()
        .filter(|(lock, _)| repo.join(lock).is_file())
        .map(|(_, cmd)| *cmd)
        .collect();
    found.dedup();
    match found[..] {
        [only] => Some(only.to_string()),
        _ => None,
    }
}

fn is_env_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name == ".env" || name.starts_with(".env.") || name == ".dev.vars"
}

/// Files Git ignores in `repo`. Ignored folders are not entered: Git lists
/// them as one entry ending in `/`.
async fn ignored_files(repo: &Path) -> Result<Vec<PathBuf>> {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("failed to run git")?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.is_empty() && !p.ends_with('/'))
        .map(PathBuf::from)
        .collect())
}

/// Copy ignored environment files from the main checkout into a new worktree.
/// Existing files, links and tracked files stay as they are. Returns the
/// copied relative paths.
pub(crate) async fn copy_env_files(repo: &Path, worktree: &Path) -> Result<Vec<PathBuf>> {
    let mut copied = Vec::new();
    for rel in ignored_files(repo).await? {
        if copied.len() >= MAX_ENV_FILES {
            break;
        }
        let safe = rel.components().all(|c| matches!(c, Component::Normal(_)));
        if !safe || !is_env_file(&rel) {
            continue;
        }
        let (from, to) = (repo.join(&rel), worktree.join(&rel));
        let Ok(meta) = tokio::fs::symlink_metadata(&from).await else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_ENV_FILE || to.symlink_metadata().is_ok() {
            continue;
        }
        // The branch may track what the main checkout ignores.
        let ignored = Command::new("git")
            .current_dir(worktree)
            .args(["check-ignore", "-q", "--"])
            .arg(&rel)
            .stdin(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success());
        if !ignored || !parent_is_real(worktree, &rel) {
            continue;
        }
        if let Some(parent) = to.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // `copy` keeps the permissions, so a private file stays private.
        tokio::fs::copy(&from, &to).await?;
        copied.push(rel);
    }
    Ok(copied)
}

/// No folder on the way may be a link that leads out of the worktree.
pub(crate) fn parent_is_real(root: &Path, rel: &Path) -> bool {
    let mut dir = root.to_path_buf();
    for part in rel.parent().into_iter().flat_map(Path::components) {
        dir.push(part);
        match dir.symlink_metadata() {
            Ok(meta) if !meta.is_dir() => return false,
            Err(_) => return true,
            _ => {}
        }
    }
    true
}

/// Shell script that runs `$KONSOL_SETUP` and then becomes the agent, given as
/// arguments. Output goes to stderr because an ACP agent's stdout is protocol.
const RUNNER: &str = r#"printf '\033[1mKonsol setup:\033[0m %s\n' "$KONSOL_SETUP" >&2
if "$KONSOL_SETUP_SHELL" -c "$KONSOL_SETUP" </dev/null >&2; then :; else
  printf '\033[33mSetup failed (exit %s). Starting the agent anyway.\033[0m\n' "$?" >&2
fi
(: >"$KONSOL_SETUP_DONE") 2>/dev/null
unset KONSOL_SETUP KONSOL_SETUP_SHELL KONSOL_SETUP_DONE
exec "$@""#;

/// Also true when the end can no longer be marked.
pub(crate) fn setup_ended(done: &Path) -> bool {
    done.exists() || !done.parent().is_some_and(Path::exists)
}

pub(crate) struct WrappedLaunch {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Run `setup` in the agent's own terminal before the agent starts. `done` is
/// created when the setup ended.
pub(crate) fn wrap_launch(
    setup: &str,
    shell: &str,
    done: &Path,
    program: &str,
    args: &[String],
) -> WrappedLaunch {
    let mut wrapped = vec![
        "-c".to_string(),
        RUNNER.to_string(),
        "konsol-setup".to_string(),
        program.to_string(),
    ];
    wrapped.extend(args.iter().cloned());
    WrappedLaunch {
        program: "/bin/sh".to_string(),
        args: wrapped,
        env: vec![
            ("KONSOL_SETUP".into(), setup.into()),
            ("KONSOL_SETUP_SHELL".into(), shell.into()),
            (
                "KONSOL_SETUP_DONE".into(),
                done.to_string_lossy().into_owned(),
            ),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@e.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(ok.status.success(), "{ok:?}");
    }

    #[tokio::test]
    async fn only_ignored_env_files_are_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::create_dir_all(repo.join("node_modules/x")).unwrap();
        let write = |rel: &str, text: &str| std::fs::write(repo.join(rel), text).unwrap();
        write(".gitignore", ".env*\n!.env.example\nnode_modules/\n*.log\n");
        write(".env.example", "tracked");
        write(".env", "secret");
        write("app/.env.local", "nested");
        write("node_modules/x/.env", "package");
        write("debug.log", "log");
        std::os::unix::fs::symlink("/etc/passwd", repo.join(".env.link")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "w", wt.to_str().unwrap()],
        );
        let mut copied = copy_env_files(&repo, &wt).await.unwrap();
        copied.sort();
        assert_eq!(
            copied,
            [PathBuf::from(".env"), PathBuf::from("app/.env.local")]
        );
        assert_eq!(std::fs::read_to_string(wt.join(".env")).unwrap(), "secret");
        assert!(!wt.join("node_modules").exists() && !wt.join("debug.log").exists());
        // A second run replaces nothing.
        std::fs::write(wt.join(".env"), "mine").unwrap();
        assert!(copy_env_files(&repo, &wt).await.unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(wt.join(".env")).unwrap(), "mine");
    }

    #[test]
    fn setup_is_proposed_only_when_unambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(propose_setup(tmp.path()), None);
        std::fs::write(tmp.path().join("package-lock.json"), "{}").unwrap();
        assert_eq!(propose_setup(tmp.path()).as_deref(), Some("npm ci"));
        std::fs::write(tmp.path().join("yarn.lock"), "").unwrap();
        assert_eq!(propose_setup(tmp.path()), None);
    }

    #[test]
    fn setup_runs_before_the_agent_and_its_failure_does_not_stop_it() {
        let tmp = tempfile::tempdir().unwrap();
        for (setup, note) in [("echo ready", "ready"), ("exit 3", "exit 3")] {
            let done = tmp.path().join("done");
            let _ = std::fs::remove_file(&done);
            let args = ["-c", "echo \"$1|$KONSOL_SETUP\"", "x", "a  b"].map(String::from);
            let run = wrap_launch(setup, "/bin/sh", &done, "/bin/sh", &args);
            let out = std::process::Command::new(run.program)
                .args(run.args)
                .envs(run.env)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "a  b|\n");
            assert!(String::from_utf8_lossy(&out.stderr).contains(note));
            assert!(done.exists());
        }
        // The agent starts even if the end cannot be marked.
        let gone = tmp.path().join("gone/done");
        let args = ["-c", "echo up"].map(String::from);
        let run = wrap_launch("true", "/bin/sh", &gone, "/bin/sh", &args);
        let out = std::process::Command::new(run.program)
            .args(run.args)
            .envs(run.env)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "up\n");
        assert!(setup_ended(&gone));
    }
}
