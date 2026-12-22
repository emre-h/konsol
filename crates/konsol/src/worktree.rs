//! Git worktree helpers used by the orchestrator.

use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{Context, Result, anyhow};
use tokio::process::Command;

async fn git(args: &[&str], cwd: Option<&Path>) -> Result<Output> {
    let mut cmd = Command::new("git");
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.args(args);
    cmd.stdin(std::process::Stdio::null());
    cmd.output()
        .await
        .context("failed to run git (is git installed and on PATH?)")
}

pub fn stderr_trim(out: &Output) -> String {
    let s = String::from_utf8_lossy(&out.stderr);
    let s = s.trim();
    if s.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        s.to_string()
    }
}

/// Resolve the top-level directory of the repository containing `cwd`.
pub async fn repo_root(cwd: &Path) -> Result<PathBuf> {
    let out = git(&["rev-parse", "--show-toplevel"], Some(cwd)).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "'{}' is not inside a git repository: {}",
            cwd.display(),
            stderr_trim(&out)
        ));
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(PathBuf::from(root))
}

pub async fn branch_exists(repo: &Path, branch: &str) -> bool {
    let refname = format!("refs/heads/{branch}");
    match git(&["rev-parse", "--verify", "--quiet", &refname], Some(repo)).await {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

/// Resolve any git revision (branch, tag, SHA, HEAD) to a full commit SHA.
pub async fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    let out = git(
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        Some(repo),
    )
    .await?;
    if !out.status.success() {
        return Err(anyhow!(
            "cannot resolve git revision '{rev}': {}",
            stderr_trim(&out)
        ));
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        return Err(anyhow!("git revision '{rev}' resolved to an empty SHA"));
    }
    Ok(sha)
}

/// Build a single base commit containing the combined code of multiple
/// dependency branches. Returns `None` when no branches are supplied.
/// A temporary detached worktree performs the merges and is always removed.
pub async fn combined_base_commit(
    repo: &Path,
    branches: &[String],
    temp_path: &Path,
) -> Result<Option<String>> {
    let branches: Vec<&str> = branches
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if branches.is_empty() {
        return Ok(None);
    }
    if branches.len() == 1 {
        return Ok(Some(rev_parse(repo, branches[0]).await?));
    }
    let head = rev_parse(repo, "HEAD").await?;
    if let Some(parent) = temp_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("cannot create temp worktree parent {}", parent.display()))?;
    }
    let path_str = temp_path.to_string_lossy().to_string();
    let add = git(
        &["worktree", "add", "--detach", &path_str, &head],
        Some(repo),
    )
    .await?;
    if !add.status.success() {
        return Err(anyhow!(
            "failed to create temporary integration worktree: {}",
            stderr_trim(&add)
        ));
    }
    let mut merged_sha = head;
    let mut merge_error: Option<String> = None;
    for branch in branches {
        let out = git(
            &[
                "merge",
                "--no-ff",
                "--no-edit",
                "-m",
                &format!("konsol integration base: {branch}"),
                branch,
            ],
            Some(temp_path),
        )
        .await?;
        if !out.status.success() {
            let err = stderr_trim(&out);
            let _ = git(&["merge", "--abort"], Some(temp_path)).await;
            merge_error = Some(format!(
                "dependency branch '{branch}' failed to merge: {err}"
            ));
            break;
        }
    }
    if merge_error.is_none() {
        merged_sha = rev_parse(temp_path, "HEAD").await?;
    }
    let _ = git(&["worktree", "remove", "--force", &path_str], Some(repo)).await;
    let _ = git(&["worktree", "prune"], Some(repo)).await;
    if let Some(err) = merge_error {
        return Err(anyhow!(err));
    }
    Ok(Some(merged_sha))
}

/// Create a worktree at `path` on a new branch `branch` from `base` (HEAD).
pub async fn add_worktree(
    repo: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("cannot create worktree directory {}", parent.display()))?;
    }
    let base = base.unwrap_or("HEAD");
    let path_str = path.to_string_lossy().to_string();
    let out = git(
        &["worktree", "add", "-b", branch, &path_str, base],
        Some(repo),
    )
    .await?;
    if !out.status.success() {
        return Err(anyhow!("git worktree add failed: {}", stderr_trim(&out)));
    }
    Ok(())
}

pub async fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let path_str = path.to_string_lossy().to_string();
    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_str);
    let out = git(&args, Some(repo)).await?;
    if !out.status.success() {
        let err = stderr_trim(&out);
        if !force
            && (err.contains("dirty") || err.contains("modified") || err.contains("untracked"))
        {
            return Err(anyhow!(
                "worktree has uncommitted changes; pass force=true to remove it ({err})"
            ));
        }
        if path.exists() {
            return Err(anyhow!("git worktree remove failed: {err}"));
        }
        // Directory already gone: just prune stale metadata.
    }
    let _ = git(&["worktree", "prune"], Some(repo)).await;
    Ok(())
}

pub async fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    let out = git(&["branch", "-D", branch], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!("git branch -D failed: {}", stderr_trim(&out)));
    }
    Ok(())
}

async fn has_head(repo: &Path) -> bool {
    match git(&["rev-parse", "--verify", "--quiet", "HEAD"], Some(repo)).await {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

pub async fn status_porcelain(dir: &Path) -> Result<String> {
    let out = git(&["status", "--porcelain"], Some(dir)).await?;
    if !out.status.success() {
        return Err(anyhow!("git status failed: {}", stderr_trim(&out)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Returns (diff --stat, unified diff) relative to `base` (a recorded worktree
/// base SHA) or `HEAD` when no base is supplied. Comparing against the base
/// commit keeps committed branch changes visible after `git commit`, while
/// also including staged/unstaged edits in the working tree.
pub async fn diff(dir: &Path, base: Option<&str>) -> Result<(String, String)> {
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    let rev = match base {
        Some(rev) => Some(rev.to_string()),
        None if has_head(dir).await => Some("HEAD".to_string()),
        None => None,
    };
    let stat_args: Vec<&str> = match rev.as_deref() {
        Some(rev) => vec!["diff", rev, "--no-color", "--stat"],
        None => vec!["diff", "--no-color", "--stat"],
    };
    let diff_args: Vec<&str> = match rev.as_deref() {
        Some(rev) => vec!["diff", rev, "--no-color"],
        None => vec!["diff", "--no-color"],
    };
    let stat_out = git(&stat_args, Some(dir)).await?;
    if !stat_out.status.success() {
        return Err(anyhow!("git diff failed: {}", stderr_trim(&stat_out)));
    }
    let diff_out = git(&diff_args, Some(dir)).await?;
    if !diff_out.status.success() {
        return Err(anyhow!("git diff failed: {}", stderr_trim(&diff_out)));
    }
    Ok((
        String::from_utf8_lossy(&stat_out.stdout)
            .trim_end()
            .to_string(),
        String::from_utf8_lossy(&diff_out.stdout).to_string(),
    ))
}

#[derive(Debug, Clone)]
pub struct MergeOutcome {
    pub target_branch: String,
    pub source_branch: String,
    pub squash: bool,
    pub commit_sha: String,
    pub summary: String,
}

/// Return the currently checked-out branch name in `repo`.
pub async fn current_branch(repo: &Path) -> Result<String> {
    let out = git(&["rev-parse", "--abbrev-ref", "HEAD"], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "cannot determine current branch: {}",
            stderr_trim(&out)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn reset_hard(repo: &Path, rev: &str) -> Result<()> {
    let out = git(&["reset", "--hard", rev], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "git reset --hard '{rev}' failed: {}",
            stderr_trim(&out)
        ));
    }
    Ok(())
}

pub async fn checkout(repo: &Path, branch: &str) -> Result<()> {
    let out = git(&["checkout", branch], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "git checkout '{branch}' failed: {}",
            stderr_trim(&out)
        ));
    }
    Ok(())
}

/// Merge `source_branch` into `target_branch` (defaults to the repo's current
/// branch). Supports regular merge and `--squash` merge. Aborts cleanly on
/// conflict so the repository is never left in a half-merged state.
pub async fn merge_branch(
    repo: &Path,
    source_branch: &str,
    target_branch: Option<&str>,
    squash: bool,
    message: Option<&str>,
) -> Result<MergeOutcome> {
    let dirty = status_porcelain(repo).await?;
    if !dirty.trim().is_empty() {
        return Err(anyhow!(
            "target repository '{}' has uncommitted changes; commit or stash them before merging",
            repo.display()
        ));
    }
    let current = current_branch(repo).await?;
    let target = target_branch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| current.clone());
    if target == source_branch {
        return Err(anyhow!(
            "source branch '{source_branch}' is the same as target branch '{target}'"
        ));
    }
    if target != current {
        let co = git(&["checkout", &target], Some(repo)).await?;
        if !co.status.success() {
            return Err(anyhow!(
                "git checkout '{target}' failed: {}",
                stderr_trim(&co)
            ));
        }
    }

    let commit_msg = message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Merge branch '{source_branch}' into {target}"));

    if squash {
        let out = git(&["merge", "--squash", source_branch], Some(repo)).await?;
        if !out.status.success() {
            let err = stderr_trim(&out);
            let _ = git(&["reset", "--hard", "HEAD"], Some(repo)).await;
            return Err(anyhow!("squash merge failed (aborted cleanly): {err}"));
        }
        let staged = status_porcelain(repo).await?;
        if staged.trim().is_empty() {
            let sha = head_sha(repo).await.unwrap_or_default();
            return Ok(MergeOutcome {
                target_branch: target,
                source_branch: source_branch.to_string(),
                squash: true,
                commit_sha: sha,
                summary: "Already up to date (no changes to squash)".to_string(),
            });
        }
        let commit_out = git(&["commit", "-m", &commit_msg], Some(repo)).await?;
        if !commit_out.status.success() {
            let err = stderr_trim(&commit_out);
            let _ = git(&["reset", "--hard", "HEAD"], Some(repo)).await;
            return Err(anyhow!("squash commit failed: {err}"));
        }
        let sha = head_sha(repo).await.unwrap_or_default();
        return Ok(MergeOutcome {
            target_branch: target,
            source_branch: source_branch.to_string(),
            squash: true,
            commit_sha: sha,
            summary: String::from_utf8_lossy(&commit_out.stdout)
                .trim()
                .to_string(),
        });
    }

    let out = git(
        &["merge", "--no-ff", "-m", &commit_msg, source_branch],
        Some(repo),
    )
    .await?;
    if !out.status.success() {
        let err = stderr_trim(&out);
        let _ = git(&["merge", "--abort"], Some(repo)).await;
        return Err(anyhow!("git merge failed (aborted cleanly): {err}"));
    }
    let sha = head_sha(repo).await.unwrap_or_default();
    Ok(MergeOutcome {
        target_branch: target,
        source_branch: source_branch.to_string(),
        squash: false,
        commit_sha: sha,
        summary: String::from_utf8_lossy(&out.stdout).trim().to_string(),
    })
}

async fn head_sha(repo: &Path) -> Result<String> {
    let out = git(&["rev-parse", "--short", "HEAD"], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!("rev-parse HEAD failed: {}", stderr_trim(&out)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(cwd: &Path, program: &str, args: &[&str]) {
        let out = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .output()
            .await
            .unwrap_or_else(|e| panic!("failed to run {program}: {e}"));
        assert!(
            out.status.success(),
            "{program} {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn worktree_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        run(&repo, "git", &["init", "-q", "-b", "main"]).await;
        run(&repo, "git", &["config", "user.email", "test@example.com"]).await;
        run(&repo, "git", &["config", "user.name", "Test"]).await;
        tokio::fs::write(repo.join("README.md"), "hello\n")
            .await
            .unwrap();
        run(&repo, "git", &["add", "."]).await;
        run(&repo, "git", &["commit", "-q", "-m", "init"]).await;

        assert_eq!(
            repo_root(&repo).await.unwrap(),
            repo.canonicalize().unwrap()
        );
        assert!(!branch_exists(&repo, "konsol/demo").await);

        let wt_path = tmp.path().join("worktrees").join("demo");
        add_worktree(&repo, &wt_path, "konsol/demo", None)
            .await
            .unwrap();
        assert!(wt_path.join("README.md").exists());
        assert!(branch_exists(&repo, "konsol/demo").await);
        assert_eq!(
            repo_root(&wt_path).await.unwrap(),
            wt_path.canonicalize().unwrap()
        );

        tokio::fs::write(wt_path.join("README.md"), "changed\n")
            .await
            .unwrap();
        let status = status_porcelain(&wt_path).await.unwrap();
        assert!(status.contains("README.md"));
        let (stat, diff) = diff(&wt_path, None).await.unwrap();
        assert!(stat.contains("README.md"));
        assert!(diff.contains("+changed"));
        // The main checkout is untouched.
        assert_eq!(
            tokio::fs::read_to_string(repo.join("README.md"))
                .await
                .unwrap(),
            "hello\n"
        );

        // Dirty worktrees require force.
        let err = remove_worktree(&repo, &wt_path, false).await.unwrap_err();
        assert!(err.to_string().contains("force") || err.to_string().contains("uncommitted"));
        remove_worktree(&repo, &wt_path, true).await.unwrap();
        assert!(!wt_path.exists());
        delete_branch(&repo, "konsol/demo").await.unwrap();
        assert!(!branch_exists(&repo, "konsol/demo").await);
    }

    #[tokio::test]
    async fn non_git_directory_fails_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let err = repo_root(tmp.path()).await.unwrap_err();
        assert!(err.to_string().contains("not inside a git repository"));
    }

    #[tokio::test]
    async fn worktree_merge_and_squash_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        run(&repo, "git", &["init", "-q", "-b", "main"]).await;
        run(&repo, "git", &["config", "user.email", "test@example.com"]).await;
        run(&repo, "git", &["config", "user.name", "Test"]).await;
        tokio::fs::write(repo.join("README.md"), "hello\n")
            .await
            .unwrap();
        run(&repo, "git", &["add", "."]).await;
        run(&repo, "git", &["commit", "-q", "-m", "init"]).await;

        let wt = tmp.path().join("worktrees").join("feat");
        add_worktree(&repo, &wt, "konsol/feat", None).await.unwrap();
        tokio::fs::write(wt.join("feature.txt"), "new feature\n")
            .await
            .unwrap();
        run(&wt, "git", &["add", "."]).await;
        run(&wt, "git", &["commit", "-q", "-m", "add feature"]).await;

        let outcome = merge_branch(&repo, "konsol/feat", None, true, Some("feat: add feature"))
            .await
            .unwrap();
        assert_eq!(outcome.target_branch, "main");
        assert!(outcome.squash);
        assert!(!outcome.commit_sha.is_empty());
        assert_eq!(
            tokio::fs::read_to_string(repo.join("feature.txt"))
                .await
                .unwrap(),
            "new feature\n"
        );
    }
}
