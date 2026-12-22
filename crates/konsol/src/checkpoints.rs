//! Snapshots of a repository's files around agent turns, so a turn can be
//! undone. They are commits without a parent under `refs/konsol/checkpoints/`;
//! the user's index, HEAD, branches and stash are never touched.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::worktree_setup::parent_is_real;

const REFS: &str = "refs/konsol/checkpoints";
/// Larger files are not recorded, and so never changed by an undo.
const MAX_FILE: u64 = 10 * 1024 * 1024;
const MAX_TOTAL: u64 = 200 * 1024 * 1024;
const MAX_FILES: usize = 20_000;
const KEEP_PER_FOLDER: usize = 100;
const KEEP_SECS: i64 = 30 * 24 * 3600;
const AFTER: &str = "After: ";
const NOT_RECORDED: &str = "not recorded: ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    pub refname: String,
    pub at: i64,
    tree: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub path: String,
    /// What the undo does: `'A'` brings back, `'D'` removes, `'M'` rewrites.
    pub kind: char,
}

#[derive(Debug, Default)]
pub(crate) struct Restored {
    pub changed: usize,
    /// Files left alone because their current content is not recorded.
    pub kept: Vec<String>,
}

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    for setting in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "core.safecrlf=false",
        "core.logAllRefUpdates=false",
        "commit.gpgSign=false",
        "user.name=Konsol",
        "user.email=konsol@localhost",
    ] {
        cmd.args(["-c", setting]);
    }
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        cmd.env_remove(var);
    }
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "Konsol");
        cmd.env(format!("GIT_{who}_EMAIL"), "konsol@localhost");
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.kill_on_drop(true);
    cmd
}

/// Run git and return its output. `ok_codes` besides 0 are no failure.
async fn run(mut cmd: Command, args: &[&str], input: Option<&[u8]>, ok: &[i32]) -> Result<Vec<u8>> {
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().context("failed to run git")?;
    let feed = child.stdin.take().zip(input);
    let write = async {
        if let Some((mut stdin, bytes)) = feed {
            let _ = stdin.write_all(bytes).await;
        }
    };
    let (_, out) = tokio::join!(write, child.wait_with_output());
    let out = out?;
    if !out.status.success() && !out.status.code().is_some_and(|c| ok.contains(&c)) {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed: {}", args[0], err.trim());
    }
    Ok(out.stdout)
}

fn line(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim_end().to_string()
}

fn paths(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|b| *b == 0).filter(|p| !p.is_empty())
}

fn joined<'a>(list: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    list.into_iter()
        .flat_map(|path| path.iter().copied().chain([0]))
        .collect()
}

#[cfg(unix)]
fn to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes))
}

#[cfg(not(unix))]
fn to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::new(String::from_utf8_lossy(bytes).as_ref()))
}

struct Repo {
    root: PathBuf,
    refs: String,
}

/// A private index file that is removed again.
struct TempIndex(PathBuf);

impl TempIndex {
    fn new() -> Self {
        let name = format!("konsol-index-{}", crate::store::random_token());
        Self(std::env::temp_dir().join(name))
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Repo {
    async fn open(dir: &Path) -> Result<Self> {
        let top = run(command(dir), &["rev-parse", "--show-toplevel"], None, &[]).await?;
        let root = PathBuf::from(line(top));
        if root.parent().is_none() || dirs::home_dir().is_some_and(|home| home == root) {
            bail!("the repository covers the whole home folder or disk");
        }
        // FNV-1a: stable across versions, which std's hasher is not.
        let key = root
            .to_string_lossy()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
        Ok(Self {
            root,
            refs: format!("{REFS}/{key:016x}"),
        })
    }

    async fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        run(command(&self.root), args, input, &[]).await
    }

    async fn git_index(
        &self,
        index: &TempIndex,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let mut cmd = command(&self.root);
        cmd.env("GIT_INDEX_FILE", &index.0);
        run(cmd, args, input, &[]).await
    }

    async fn list(&self) -> Result<Vec<Checkpoint>> {
        let format = "--format=%(refname)%09%(committerdate:unix)%09%(tree)%09%(contents:subject)";
        let out = self
            .git(
                &["for-each-ref", "--sort=-refname", format, &self.refs],
                None,
            )
            .await?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|l| {
                let mut parts = l.splitn(4, '\t');
                Some(Checkpoint {
                    refname: parts.next()?.to_string(),
                    at: parts.next()?.parse().ok()?,
                    tree: parts.next()?.to_string(),
                    label: parts.next()?.to_string(),
                })
            })
            .collect())
    }

    /// Returns the checkpoint and the files that it could not record.
    async fn take(&self, label: &str) -> Result<(Checkpoint, BTreeSet<Vec<u8>>)> {
        let index = TempIndex::new();
        let own = line(
            self.git(&["rev-parse", "--git-path", "index"], None)
                .await?,
        );
        // A copy keeps the file times, so only changed files are read again.
        let _ = tokio::fs::copy(self.root.join(own), &index.0).await;
        let listed = self
            .git_index(
                &index,
                &["ls-files", "-z", "-m", "-d", "-o", "--exclude-standard"],
                None,
            )
            .await?;
        let mut changed = BTreeSet::new();
        let mut gone = BTreeSet::new();
        let mut skipped = BTreeSet::new();
        let mut total = 0;
        for path in paths(&listed) {
            // Other repositories inside this one are listed as folders.
            if path.ends_with(b"/") {
                continue;
            }
            let rel = to_path(path);
            let meta = tokio::fs::symlink_metadata(self.root.join(&rel)).await;
            match meta {
                // Behind a link is another file with the same name.
                _ if !parent_is_real(&self.root, &rel) => {
                    gone.insert(path);
                    continue;
                }
                Err(_) => {
                    gone.insert(path);
                    continue;
                }
                Ok(meta) if meta.is_dir() => continue,
                Ok(meta) if meta.len() > MAX_FILE => {
                    skipped.insert(path.to_vec());
                    continue;
                }
                Ok(meta) => total += meta.len(),
            }
            changed.insert(path);
            if changed.len() > MAX_FILES || total > MAX_TOTAL {
                bail!("too many changed files to record");
            }
        }
        // Removals first, or a file could not take the place of a folder.
        for (how, list) in [
            (&["--force-remove"][..], gone),
            (&["--add", "--remove", "--replace"][..], changed),
        ] {
            if !list.is_empty() {
                let args = [&["update-index"], how, &["-z", "--stdin"]].concat();
                let input = joined(list);
                self.git_index(&index, &args, Some(&input)).await?;
            }
        }
        let tree = line(self.git_index(&index, &["write-tree"], None).await?);

        let newest = self.list().await?.into_iter().next();
        if let Some(old) = newest.filter(|old| old.tree == tree) {
            // Nothing changed since: one entry is enough, and the message of
            // the next turn says more than the end of the last one.
            if label.starts_with(AFTER) {
                return Ok((old, skipped));
            }
            self.git(&["update-ref", "-d", &old.refname], None).await?;
        }
        let label = crate::desktop_notify::plain(label, 120);
        let mut message = format!("{label}\n\n");
        for path in &skipped {
            message.push_str(NOT_RECORDED);
            message.push_str(&String::from_utf8_lossy(path).replace('\n', "?"));
            message.push('\n');
        }
        let commit = self
            .git(&["commit-tree", &tree, "-F", "-"], Some(message.as_bytes()))
            .await?;
        let now = chrono::Utc::now();
        let refname = format!("{}/{:014}", self.refs, now.timestamp_micros() / 100);
        self.git(&["update-ref", &refname, &line(commit)], None)
            .await?;
        self.prune(now.timestamp()).await;
        let taken = Checkpoint {
            refname,
            at: now.timestamp(),
            tree,
            label,
        };
        Ok((taken, skipped))
    }

    async fn prune(&self, now: i64) {
        let format = "--format=%(refname) %(committerdate:unix)";
        let Ok(out) = self
            .git(&["for-each-ref", "--sort=-refname", format, REFS], None)
            .await
        else {
            return;
        };
        let mut own = 0;
        let mut input = String::new();
        for entry in String::from_utf8_lossy(&out).lines() {
            let Some((name, at)) = entry.split_once(' ') else {
                continue;
            };
            own += usize::from(name.starts_with(&self.refs));
            let old = at.parse::<i64>().is_ok_and(|at| now - at > KEEP_SECS);
            if old || (name.starts_with(&self.refs) && own > KEEP_PER_FOLDER) {
                input.push_str(&format!("delete {name}\n"));
            }
        }
        if !input.is_empty() {
            let _ = self
                .git(&["update-ref", "--stdin"], Some(input.as_bytes()))
                .await;
        }
    }

    /// Changes that turn `from` into `to`, without submodules.
    async fn changes(&self, from: &str, to: &str) -> Result<Vec<(char, Vec<u8>)>> {
        let args = ["diff-tree", "-r", "-z", "--raw", "--no-renames", from, to];
        let out = self.git(&args, None).await?;
        let mut fields = paths(&out);
        let mut list = Vec::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = String::from_utf8_lossy(meta);
            let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old, new, _, _, status] = meta[..] else {
                bail!("unexpected answer from git diff-tree");
            };
            if old == "160000" || new == "160000" {
                continue;
            }
            list.push((status.chars().next().unwrap_or('M'), path.to_vec()));
        }
        Ok(list)
    }

    /// Names in `target`'s message that were too large to record.
    async fn not_recorded(&self, target: &str) -> Result<BTreeSet<Vec<u8>>> {
        let args = ["for-each-ref", "--format=%(contents:body)", target];
        let body = self.git(&args, None).await?;
        Ok(String::from_utf8_lossy(&body)
            .lines()
            .filter_map(|l| Some(l.strip_prefix(NOT_RECORDED)?.as_bytes().to_vec()))
            .collect())
    }

    /// `in_use` are folders to keep even when they become empty.
    fn remove(&self, path: &[u8], in_use: &[PathBuf]) -> bool {
        let rel = to_path(path);
        let full = self.root.join(&rel);
        let is_file = full.symlink_metadata().is_ok_and(|m| !m.is_dir());
        if !parent_is_real(&self.root, &rel) || !is_file || std::fs::remove_file(&full).is_err() {
            return false;
        }
        // Only empty folders can be removed this way.
        let mut dir = full.parent();
        while let Some(d) = dir.filter(|d| *d != self.root) {
            if in_use.iter().any(|u| u == d) || std::fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        true
    }

    /// Write `list` from `index`; returns the paths that were left alone.
    async fn write(&self, index: &TempIndex, list: &[&(char, Vec<u8>)]) -> Result<Vec<Vec<u8>>> {
        let mut input = Vec::new();
        let mut kept = Vec::new();
        for (status, path) in list {
            let rel = to_path(path);
            let there = self.root.join(&rel).symlink_metadata();
            // Git would clear a folder in the way, or a file that is ignored.
            let blocked = match there {
                Ok(meta) => meta.is_dir() || *status == 'A',
                Err(_) => false,
            };
            if blocked || !parent_is_real(&self.root, &rel) {
                kept.push(path.clone());
                continue;
            }
            input.extend_from_slice(path);
            input.push(0);
        }
        if !input.is_empty() {
            let args = ["checkout-index", "-f", "-z", "--stdin"];
            self.git_index(index, &args, Some(&input)).await?;
        }
        Ok(kept)
    }

    async fn restore(&self, target: &str, in_use: &[PathBuf]) -> Result<Restored> {
        let to = self
            .list()
            .await?
            .into_iter()
            .find(|c| c.refname == target)
            .ok_or_else(|| anyhow!("this checkpoint no longer exists"))?;
        let mut protected = self.not_recorded(target).await?;
        let (now, skipped) = self.take("Before undo").await?;
        protected.extend(skipped);
        let index = TempIndex::new();
        self.git_index(&index, &["read-tree", &to.tree], None)
            .await?;

        let (kept, list): (Vec<_>, Vec<_>) = self
            .changes(&now.tree, &to.tree)
            .await?
            .into_iter()
            .partition(|(_, path)| protected.contains(path));
        let mut kept: Vec<Vec<u8>> = kept.into_iter().map(|(_, path)| path).collect();
        let is_rules = |path: &[u8]| path == b".gitignore" || path.ends_with(b"/.gitignore");

        // The ignore rules go back first: files that they ignore were not
        // recorded in the checkpoint and must not be taken for new ones.
        let (rules, files): (Vec<_>, Vec<_>) = list.iter().partition(|(_, p)| is_rules(p));
        let mut changed = 0;
        for part in [rules, files] {
            let (gone, back): (Vec<_>, Vec<_>) = part.into_iter().partition(|(s, _)| *s == 'D');
            let ignored = self.ignored(gone.iter().map(|(_, p)| p)).await?;
            for (_, path) in gone {
                if ignored.contains(path) || !self.remove(path, in_use) {
                    kept.push(path.clone());
                } else {
                    changed += 1;
                }
            }
            let left = self.write(&index, &back).await?;
            changed += back.len() - left.len();
            kept.extend(left);
        }
        Ok(Restored {
            changed,
            kept: kept
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect(),
        })
    }

    async fn ignored<'a>(
        &self,
        list: impl Iterator<Item = &'a Vec<u8>>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        let input = joined(list.map(Vec::as_slice));
        if input.is_empty() {
            return Ok(BTreeSet::new());
        }
        let args = ["check-ignore", "--no-index", "-z", "--stdin"];
        // Exit code 1 means that nothing is ignored.
        let out = run(command(&self.root), &args, Some(&input), &[1]).await?;
        Ok(paths(&out).map(<[u8]>::to_vec).collect())
    }
}

/// Snapshots and undos of one folder never overlap.
async fn lock(root: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;
    static LOCKS: std::sync::LazyLock<Locks> = std::sync::LazyLock::new(Default::default);
    let lock = LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(root.to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

pub(crate) fn before_label(prompt: &str) -> String {
    format!("Before: {prompt}")
}

pub(crate) fn after_label(title: &str) -> String {
    format!("{AFTER}turn of {title}")
}

pub(crate) async fn take(dir: &Path, label: &str) -> Result<Checkpoint> {
    let repo = Repo::open(dir).await?;
    let _guard = lock(&repo.root).await;
    Ok(repo.take(label).await?.0)
}

/// Newest first.
pub(crate) async fn list(dir: &Path) -> Result<(PathBuf, Vec<Checkpoint>)> {
    let repo = Repo::open(dir).await?;
    let list = repo.list().await?;
    Ok((repo.root, list))
}

/// What an undo to `target` would change right now.
pub(crate) async fn preview(dir: &Path, target: &str) -> Result<Vec<Change>> {
    let repo = Repo::open(dir).await?;
    let _guard = lock(&repo.root).await;
    let (now, _) = repo.take(&format!("{AFTER}manual changes")).await?;
    let list = repo
        .changes(&now.tree, &format!("{target}^{{tree}}"))
        .await?;
    Ok(list
        .into_iter()
        .map(|(kind, path)| Change {
            path: String::from_utf8_lossy(&path).into_owned(),
            kind,
        })
        .collect())
}

/// `in_use` are working directories of open tabs. A program whose folder is
/// deleted cannot go on, so these stay even when they become empty.
pub(crate) async fn restore(dir: &Path, target: &str, in_use: &[PathBuf]) -> Result<Restored> {
    let repo = Repo::open(dir).await?;
    let _guard = lock(&repo.root).await;
    let in_use: Vec<PathBuf> = in_use
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .collect();
    repo.restore(target, &in_use).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@e.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn repo(tmp: &Path) -> PathBuf {
        let dir = tmp.join("repo");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".gitignore"), "*.secret\n").unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("src/b.txt"), "b\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        dir
    }

    fn read(dir: &Path, name: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(name)).ok()
    }

    #[tokio::test]
    async fn a_turn_is_undone_and_the_undo_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(tmp.path());
        // The user's own uncommitted and staged work is part of the state.
        std::fs::write(dir.join("a.txt"), "mine\n").unwrap();
        std::fs::write(dir.join("ünï \"x\".txt"), "untracked\n").unwrap();
        std::fs::write(dir.join("staged.txt"), "staged\n").unwrap();
        git(&dir, &["add", "staged.txt"]);
        let status = git(&dir, &["status", "--porcelain"]);
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let before = take(&dir, &before_label("break\nthings")).await.unwrap();
        assert_eq!(before.label, "Before: break things");
        assert_eq!(git(&dir, &["status", "--porcelain"]), status);

        // The agent changes, deletes, creates and even commits.
        std::fs::write(dir.join("a.txt"), "agent\n").unwrap();
        std::fs::remove_file(dir.join("ünï \"x\".txt")).unwrap();
        std::fs::remove_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("new/deep")).unwrap();
        std::fs::write(dir.join("new/deep/c.txt"), "c\n").unwrap();
        take(&dir, &after_label("t")).await.unwrap();
        let changes = preview(&dir, &before.refname).await.unwrap();
        assert_eq!(changes.len(), 4, "{changes:?}");
        let done = restore(&dir, &before.refname, &[]).await.unwrap();
        assert_eq!((done.changed, done.kept.len()), (4, 0));
        assert_eq!(read(&dir, "a.txt").as_deref(), Some("mine\n"));
        assert_eq!(read(&dir, "src/b.txt").as_deref(), Some("b\n"));
        assert_eq!(read(&dir, "ünï \"x\".txt").as_deref(), Some("untracked\n"));
        assert!(!dir.join("new").exists());
        assert_eq!(git(&dir, &["status", "--porcelain"]), status);
        assert_eq!(git(&dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&dir, &["stash", "list"]), "");

        // The newest entry is the state before the undo.
        let (_, all) = list(&dir).await.unwrap();
        let undo = all.iter().find(|c| c.label == "Before undo").unwrap();
        restore(&dir, &undo.refname, &[]).await.unwrap();
        assert_eq!(read(&dir, "a.txt").as_deref(), Some("agent\n"));
        assert_eq!(read(&dir, "new/deep/c.txt").as_deref(), Some("c\n"));
        assert!(!dir.join("src").exists());
    }

    #[tokio::test]
    async fn files_that_are_not_recorded_are_never_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(tmp.path());
        std::fs::write(dir.join("key.secret"), "key").unwrap();
        std::fs::write(dir.join("big.bin"), vec![1u8; MAX_FILE as usize + 1]).unwrap();
        let before = take(&dir, "Before: x").await.unwrap();
        // The agent un-ignores the secret, shrinks the large file and puts an
        // ignored file where a recorded one was.
        std::fs::write(dir.join(".gitignore"), "a.txt\n").unwrap();
        std::fs::write(dir.join("big.bin"), "small").unwrap();
        git(&dir, &["rm", "-q", "--cached", "a.txt"]);
        std::fs::write(dir.join("a.txt"), "ignored now").unwrap();
        let done = restore(&dir, &before.refname, &[]).await.unwrap();
        assert_eq!(read(&dir, ".gitignore").as_deref(), Some("*.secret\n"));
        assert_eq!(read(&dir, "key.secret").as_deref(), Some("key"));
        assert_eq!(read(&dir, "big.bin").as_deref(), Some("small"));
        assert_eq!(read(&dir, "a.txt").as_deref(), Some("ignored now"));
        assert_eq!(done.kept.len(), 3, "{:?}", done.kept);
    }

    #[tokio::test]
    async fn links_do_not_lead_an_undo_out_of_the_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("b.txt"), "outside").unwrap();
        let before = take(&dir, "Before: x").await.unwrap();
        std::fs::write(dir.join(".gitignore"), "src\n").unwrap();
        std::fs::remove_dir_all(dir.join("src")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("src")).unwrap();
        restore(&dir, &before.refname, &[]).await.unwrap();
        assert_eq!(read(&outside, "b.txt").as_deref(), Some("outside"));
    }

    #[tokio::test]
    async fn unchanged_states_share_one_entry_and_old_ones_go() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(tmp.path());
        for label in ["After: 1", "Before: 2", "After: 2", "Before: 3"] {
            take(&dir, label).await.unwrap();
        }
        let (_, all) = list(&dir).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].label, "Before: 3");
        let commit = git(&dir, &["rev-parse", &all[0].refname]);
        let prefix = all[0].refname.rsplit_once('/').unwrap().0;
        let many: String = (0..KEEP_PER_FOLDER + 20)
            .map(|i| format!("create {prefix}/{i:014} {commit}"))
            .collect();
        let input = tmp.path().join("refs");
        std::fs::write(&input, many).unwrap();
        let ok = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["update-ref", "--stdin"])
            .stdin(std::fs::File::open(&input).unwrap())
            .status()
            .unwrap();
        assert!(ok.success());
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        take(&dir, "Before: 4").await.unwrap();
        let (_, all) = list(&dir).await.unwrap();
        assert_eq!(all.len(), KEEP_PER_FOLDER);
        assert_eq!(all[0].label, "Before: 4");
    }

    #[tokio::test]
    async fn an_undo_keeps_emptied_folders_that_a_tab_works_in() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(tmp.path());
        let before = take(&dir, "Before").await.unwrap();
        for sub in ["used/deep", "unused/deep"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
            std::fs::write(dir.join(sub).join("x"), "x").unwrap();
        }
        let in_use = [dir.join("used/deep")];
        let done = restore(&dir, &before.refname, &in_use).await.unwrap();
        assert_eq!(done.changed, 2);
        assert!(!dir.join("used/deep/x").exists());
        assert!(dir.join("used/deep").is_dir());
        assert!(!dir.join("unused").exists());
    }
}
