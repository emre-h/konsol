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
    // A question would be drawn over Konsol's screen.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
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

/// True when `rev` is already contained in `of`.
pub async fn is_ancestor(repo: &Path, rev: &str, of: &str) -> bool {
    git(&["merge-base", "--is-ancestor", rev, of], Some(repo))
        .await
        .is_ok_and(|out| out.status.success())
}

/// Fallback identity for Konsol's own technical commits, used only when git has
/// none configured. Merges for the user still require a real identity.
async fn fallback_identity(dir: &Path) -> &'static [&'static str] {
    match git(&["var", "GIT_COMMITTER_IDENT"], Some(dir)).await {
        Ok(out) if out.status.success() => &[],
        _ => &[
            "-c",
            "user.name=Konsol",
            "-c",
            "user.email=konsol@localhost",
        ],
    }
}

/// Unique, not yet existing path for a temporary worktree or index file.
fn temp_path(root: &Path, kind: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    root.join(".konsol-tmp")
        .join(format!("{kind}-{}-{nanos}-{seq}", std::process::id()))
}

/// Create a temporary detached worktree of `repo` at `rev`. The caller must
/// hand it to [`remove_temp_worktree`].
async fn add_temp_worktree(repo: &Path, root: &Path, kind: &str, rev: &str) -> Result<PathBuf> {
    let path = temp_path(root, kind);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let path_str = path.to_string_lossy().to_string();
    let out = git(&["worktree", "add", "--detach", &path_str, rev], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!(
            "failed to create temporary worktree: {}",
            stderr_trim(&out)
        ));
    }
    Ok(path)
}

pub async fn remove_temp_worktree(repo: &Path, path: &Path) {
    let path_str = path.to_string_lossy().to_string();
    let _ = git(&["worktree", "remove", "--force", &path_str], Some(repo)).await;
    let _ = git(&["worktree", "prune"], Some(repo)).await;
}

/// Build a single base commit containing HEAD plus every revision in `revs`.
/// The merges run in a temporary detached worktree that is always removed.
pub async fn combined_base_commit(
    repo: &Path,
    revs: &[String],
    temp_root: &Path,
) -> Result<String> {
    let head = rev_parse(repo, "HEAD").await?;
    let temp = add_temp_worktree(repo, temp_root, "base", &head).await?;
    let result = async {
        let identity = fallback_identity(&temp).await;
        for rev in revs {
            let msg = format!("konsol integration base: {rev}");
            let args = [identity, &["merge", "--no-ff", "-m", &msg, rev]].concat();
            let out = git(&args, Some(&temp)).await?;
            if !out.status.success() {
                return Err(anyhow!(
                    "dependency '{rev}' failed to merge: {}",
                    stderr_trim(&out)
                ));
            }
        }
        rev_parse(&temp, "HEAD").await
    }
    .await;
    remove_temp_worktree(repo, &temp).await;
    result
}

/// Capture the uncommitted state of a worktree (including untracked files) as
/// a commit on top of its HEAD, without touching its branch, index or files.
/// Returns `None` when the worktree is clean.
pub async fn snapshot_uncommitted(dir: &Path) -> Result<Option<String>> {
    if status_porcelain(dir).await?.trim().is_empty() {
        return Ok(None);
    }
    let unique = temp_path(Path::new(""), "konsol-index");
    let index = std::env::temp_dir().join(unique.file_name().unwrap_or_default());
    let identity = fallback_identity(dir).await;
    let result = async {
        let run = async |args: &[&str]| -> Result<String> {
            let out = Command::new("git")
                .current_dir(dir)
                .env("GIT_INDEX_FILE", &index)
                .args(identity)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .context("failed to run git")?;
            if !out.status.success() {
                return Err(anyhow!("git {} failed: {}", args[0], stderr_trim(&out)));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        run(&["read-tree", "HEAD"]).await?;
        run(&["add", "-A"]).await?;
        let tree = run(&["write-tree"]).await?;
        let msg = "konsol: snapshot of uncommitted dependency work";
        run(&["commit-tree", &tree, "-p", "HEAD", "-m", msg]).await
    }
    .await;
    let _ = tokio::fs::remove_file(&index).await;
    result.map(Some)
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

/// Whether every commit of `branch` is also on another branch or tag.
pub async fn branch_is_contained(repo: &Path, branch: &str) -> bool {
    let own = format!("refs/heads/{branch}");
    let args = ["for-each-ref", "--format=%(refname)", "--contains", &own];
    let scopes = ["refs/heads", "refs/remotes", "refs/tags"];
    git(&[&args[..], &scopes[..]].concat(), Some(repo))
        .await
        .is_ok_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .any(|name| name != own)
        })
}

/// Number of commits of `branch` that are on no other branch or tag.
pub async fn own_commits(repo: &Path, branch: &str) -> Option<usize> {
    let own = format!("refs/heads/{branch}");
    let exclude = format!("--exclude={branch}");
    let args = [
        "rev-list",
        "--count",
        &own,
        "--not",
        &exclude,
        "--branches",
        "--remotes",
        "--tags",
    ];
    let out = git(&args, Some(repo)).await.ok()?;
    if !out.status.success() {
        // A branch that is gone has nothing to lose.
        return (!branch_exists(repo, branch).await).then_some(0);
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Whether merging `branch` into the merge commit `merged` would change
/// nothing, and that commit is still on a branch: true after a squash merge.
pub async fn work_is_in(repo: &Path, branch: &str, merged: &str) -> bool {
    let args = [
        "for-each-ref",
        "--count=1",
        "--contains",
        merged,
        "refs/heads",
    ];
    let kept = git(&args, Some(repo)).await;
    if !kept.is_ok_and(|out| out.status.success() && !out.stdout.is_empty()) {
        return false;
    }
    let own = format!("refs/heads/{branch}");
    let Ok(out) = git(&["merge-tree", "--write-tree", merged, &own], Some(repo)).await else {
        return false;
    };
    let tree = git(&["rev-parse", &format!("{merged}^{{tree}}")], Some(repo)).await;
    out.status.success() && tree.is_ok_and(|t| t.status.success() && t.stdout == out.stdout)
}

/// Path and branch of every worktree of `repo`.
pub async fn list_worktrees(repo: &Path) -> Vec<(PathBuf, Option<String>)> {
    let Ok(out) = git(&["worktree", "list", "--porcelain", "-z"], Some(repo)).await else {
        return Vec::new();
    };
    let mut list: Vec<(PathBuf, Option<String>)> = Vec::new();
    for field in String::from_utf8_lossy(&out.stdout).split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            list.push((path.into(), None));
        } else if let (Some(branch), Some(last)) =
            (field.strip_prefix("branch refs/heads/"), list.last_mut())
        {
            last.1 = Some(branch.to_string());
        }
    }
    list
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

/// A merge commit built in a temporary worktree. The target branch has not
/// moved yet: call [`advance_branch`] to publish it, then always
/// [`remove_temp_worktree`] on `dir`.
#[derive(Debug, Clone)]
pub struct PreparedMerge {
    pub dir: PathBuf,
    pub sha: String,
    pub summary: String,
}

/// Merge `source_branch` onto commit `onto` in a temporary worktree, leaving
/// the user's checkout and every branch untouched.
pub async fn prepare_merge(
    repo: &Path,
    temp_root: &Path,
    source_branch: &str,
    onto: &str,
    squash: bool,
    message: &str,
) -> Result<PreparedMerge> {
    let dir = add_temp_worktree(repo, temp_root, "merge", onto).await?;
    let result = async {
        let args: Vec<&str> = if squash {
            vec!["merge", "--squash", source_branch]
        } else {
            vec!["merge", "--no-ff", "-m", message, source_branch]
        };
        let mut out = git(&args, Some(&dir)).await?;
        if !out.status.success() {
            return Err(anyhow!(
                "git merge failed (target branch unchanged): {}",
                stderr_trim(&out)
            ));
        }
        if squash {
            if status_porcelain(&dir).await?.trim().is_empty() {
                return Ok((
                    onto.to_string(),
                    "Already up to date (no changes to squash)".to_string(),
                ));
            }
            out = git(&["commit", "-m", message], Some(&dir)).await?;
            if !out.status.success() {
                return Err(anyhow!(
                    "squash commit failed (target branch unchanged): {}",
                    stderr_trim(&out)
                ));
            }
        }
        let summary = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((rev_parse(&dir, "HEAD").await?, summary))
    }
    .await;
    match result {
        Ok((sha, summary)) => Ok(PreparedMerge { dir, sha, summary }),
        Err(err) => {
            remove_temp_worktree(repo, &dir).await;
            Err(err)
        }
    }
}

/// Directory of the worktree that currently has `branch` checked out.
pub async fn checkout_of_branch(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    if branch == "HEAD" {
        return Ok(Some(repo.to_path_buf()));
    }
    let out = git(&["worktree", "list", "--porcelain"], Some(repo)).await?;
    if !out.status.success() {
        return Err(anyhow!("git worktree list failed: {}", stderr_trim(&out)));
    }
    let wanted = format!("branch refs/heads/{branch}");
    let mut current: Option<PathBuf> = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if line == wanted {
            return Ok(current);
        }
    }
    Ok(None)
}

/// Resolve the tip of a local target branch (`HEAD` = detached checkout).
pub async fn branch_tip(repo: &Path, branch: &str) -> Result<String> {
    if branch == "HEAD" {
        rev_parse(repo, "HEAD").await
    } else {
        rev_parse(repo, &format!("refs/heads/{branch}")).await
    }
}

/// Fast-forward `branch` from `old` to `new`. Refuses when the branch moved in
/// the meantime, and never discards local edits: a checked-out branch is
/// advanced with `merge --ff-only`, which aborts if it would overwrite them.
pub async fn advance_branch(repo: &Path, branch: &str, old: &str, new: &str) -> Result<()> {
    let tip = branch_tip(repo, branch).await?;
    if tip != old {
        return Err(anyhow!(
            "target branch '{branch}' moved while merging; run worktree_merge again"
        ));
    }
    if old == new {
        return Ok(());
    }
    let out = match checkout_of_branch(repo, branch).await? {
        Some(dir) => git(&["merge", "--ff-only", new], Some(&dir)).await?,
        None => {
            let refname = format!("refs/heads/{branch}");
            git(&["update-ref", &refname, new, old], Some(repo)).await?
        }
    };
    if !out.status.success() {
        return Err(anyhow!(
            "could not advance '{branch}' (nothing was changed): {}",
            stderr_trim(&out)
        ));
    }
    Ok(())
}

/// True when both revisions have identical file contents.
pub async fn same_tree(repo: &Path, a: &str, b: &str) -> bool {
    git(&["diff", "--quiet", a, b], Some(repo))
        .await
        .is_ok_and(|out| out.status.success())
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

        let old = branch_tip(&repo, "main").await.unwrap();
        let merge = prepare_merge(&repo, tmp.path(), "konsol/feat", &old, true, "feat: add")
            .await
            .unwrap();
        assert_eq!(branch_tip(&repo, "main").await.unwrap(), old);
        assert!(!repo.join("feature.txt").exists());
        advance_branch(&repo, "main", &old, &merge.sha)
            .await
            .unwrap();
        remove_temp_worktree(&repo, &merge.dir).await;
        assert!(!merge.dir.exists());
        // A moved target is refused instead of being overwritten.
        assert!(
            advance_branch(&repo, "main", &old, &merge.sha)
                .await
                .is_err()
        );
        assert_eq!(
            tokio::fs::read_to_string(repo.join("feature.txt"))
                .await
                .unwrap(),
            "new feature\n"
        );
    }
}
