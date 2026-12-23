//! New releases: Konsol asks GitHub for the latest one and offers to install
//! it over its own program with the installer of this repository, which
//! compares the checksum and tries the download first. It is used from the
//! next start on.
//!
//! Only a program that the installer (or the user) put into a folder of the
//! user is replaced. Homebrew, packages and builds from source have their own
//! way to update, so there the dialog tells how.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use crossterm::event::{KeyCode, KeyEvent};
use konsol_core::Tone;
use konsol_ui::update::UpdateView;

use crate::app::{App, Overlay};

const RELEASES: &str = "https://github.com/emre-h/konsol/releases";
const INSTALLER: &str = include_str!("../../../install.sh");
const FIRST: Duration = Duration::from_secs(5);
const AGAIN: Duration = Duration::from_secs(6 * 60 * 60);
/// The dialog waits until nobody types, and then ignores keys for a moment.
const QUIET: Duration = Duration::from_secs(3);
const DEAF: Duration = Duration::from_millis(700);
/// Part of the bar for the download; the rest is for checking and installing.
const DOWNLOAD: f32 = 0.95;

/// A release by its tag: `v0.1.2`, or `v0.1.2-build.7` for a later build of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Release {
    version: [u32; 3],
    build: Option<u32>,
}

impl Release {
    fn parse(tag: &str) -> Option<Self> {
        let number = |s: &str| {
            let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| s.parse().ok()).flatten()
        };
        let tag = tag.strip_prefix('v')?;
        let (version, build) = match tag.split_once("-build.") {
            Some((version, build)) => (version, Some(number(build)?)),
            None => (tag, None),
        };
        let mut parts = version.split('.').map(number);
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self { version, build })
    }

    /// The running program. Only builds of the release workflow have a number.
    fn own() -> Self {
        let tag = concat!("v", env!("CARGO_PKG_VERSION"));
        Self {
            build: option_env!("KONSOL_BUILD").and_then(|n| n.parse().ok()),
            ..Self::parse(tag).expect("the version of the workspace has three numbers")
        }
    }

    /// The first release of a version has no number in its tag, and a build
    /// from source has none at all: then only the version counts.
    fn newer_than(self, other: Self) -> bool {
        match (self.build, other.build) {
            (Some(new), Some(old)) if self.version == other.version => new > old,
            _ => self.version > other.version,
        }
    }
}

impl std::fmt::Display for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c] = self.version;
        write!(f, "v{a}.{b}.{c}")?;
        self.build.map_or(Ok(()), |n| write!(f, "-build.{n}"))
    }
}

/// How the running program was installed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// In this folder, where Konsol can replace it.
    Folder(PathBuf),
    Homebrew,
    Source,
    /// By a package, or where the user may not write.
    System,
}

fn origin(program: &Path) -> Origin {
    let has = |name: &str| program.components().any(|c| c.as_os_str() == name);
    let Some(dir) = program.parent() else {
        return Origin::System;
    };
    if has("Cellar") {
        Origin::Homebrew
    } else if has("target") {
        Origin::Source
    } else if program.file_name().is_none_or(|name| name != "konsol")
        || (program.starts_with("/usr") && !program.starts_with("/usr/local"))
        || !writable(dir)
    {
        Origin::System
    } else {
        Origin::Folder(dir.to_path_buf())
    }
}

#[cfg(unix)]
fn writable(dir: &Path) -> bool {
    rustix::fs::access(dir, rustix::fs::Access::WRITE_OK).is_ok()
}

#[cfg(not(unix))]
fn writable(_: &Path) -> bool {
    false
}

/// Bytes of the download that are there, and all of them once that is known.
#[derive(Debug, Default)]
struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    fn part(&self) -> f32 {
        let (done, total) = (self.done.load(Relaxed), self.total.load(Relaxed));
        match total {
            0 => 0.0,
            _ => DOWNLOAD * (done as f32 / total as f32).min(1.0),
        }
    }

    fn text(&self) -> String {
        let (done, total) = (self.done.load(Relaxed), self.total.load(Relaxed));
        let mb = |bytes: u64| bytes as f32 / 1e6;
        match total {
            0 => "Downloading…".to_string(),
            _ if done >= total => "Checking and installing…".to_string(),
            _ => format!("Downloading · {:.1} of {:.1} MB", mb(done), mb(total)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Updates {
    origin: Origin,
    next: Instant,
    looking: bool,
    /// A newer release that is not installed.
    found: Option<Release>,
    /// Installed over this program while it runs.
    installed: Option<Release>,
    work: Option<Arc<Progress>>,
    error: Option<String>,
    /// The dialog still has to be shown.
    ask: bool,
    typed: Instant,
}

impl Default for Updates {
    fn default() -> Self {
        // Asked now, as the path is not known any more once it was replaced.
        let program = std::env::current_exe().and_then(|path| path.canonicalize());
        Self {
            origin: program.map_or(Origin::System, |path| origin(&path)),
            next: Instant::now() + FIRST,
            looking: false,
            found: None,
            installed: None,
            work: None,
            error: None,
            ask: false,
            typed: Instant::now(),
        }
    }
}

impl Updates {
    pub(crate) fn typed(&mut self) {
        self.typed = Instant::now();
    }
}

/// Ask where "latest" leads to, which needs no account and has no small limit.
async fn latest() -> anyhow::Result<Release> {
    let mut ask = konsol_term::background_command("curl");
    ask.args(["-fsSL", "--max-time", "20", "-o", "/dev/null"])
        .args(["-w", "%{url_effective}"])
        .arg(format!("{RELEASES}/latest"))
        .stdin(Stdio::null());
    let out = tokio::process::Command::from(ask)
        .kill_on_drop(true)
        .output()
        .await
        .context("curl is needed to look for updates")?;
    if !out.status.success() {
        bail!("GitHub cannot be reached");
    }
    let url = String::from_utf8_lossy(&out.stdout);
    let tag = url.trim().rsplit('/').next().unwrap_or_default();
    Release::parse(tag).with_context(|| format!("unexpected release {tag:?}"))
}

/// Size of the file at `url`.
async fn size_of(url: String) -> Option<u64> {
    let mut ask = konsol_term::background_command("curl");
    ask.args(["-fsSLI", "--max-time", "20", &url])
        .stdin(Stdio::null());
    let out = tokio::process::Command::from(ask)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
    // The last answer counts; those before lead to it.
    text.lines()
        .filter_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
        .next_back()
}

/// The archive that the installer loads into a folder inside of `dir`.
fn archive(dir: &Path) -> Option<(String, u64)> {
    let inside = std::fs::read_dir(dir).ok()?.flatten().next()?.path();
    std::fs::read_dir(inside).ok()?.flatten().find_map(|file| {
        let name = file.file_name().into_string().ok()?;
        let size = file.metadata().ok()?.len();
        name.ends_with(".tar.gz").then_some((name, size))
    })
}

/// Tell `progress` what arrives in `dir`; never ends.
async fn watch(dir: &Path, from: &str, progress: &Progress) {
    let mut asked = false;
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let Some((name, size)) = archive(dir) else {
            continue;
        };
        progress.done.store(size, Relaxed);
        if !std::mem::replace(&mut asked, true)
            && let Some(total) = size_of(format!("{from}/{name}")).await
        {
            progress.total.store(total, Relaxed);
        }
    }
}

/// Closing the file is not enough: a process that is just being started holds
/// it, too, for a moment.
#[cfg(unix)]
struct Lock(std::fs::File);

#[cfg(unix)]
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

/// Replace the program in `dir` with the one whose files are at `from`.
async fn install(dir: &Path, from: &str, progress: &Progress) -> anyhow::Result<()> {
    // Two Konsols must not write the same file.
    #[cfg(unix)]
    let _lock = {
        let lock = std::fs::File::open(dir)?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .context("another Konsol is updating")?;
        Lock(lock)
    };
    let tmp = std::env::temp_dir().join(format!("konsol-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let mut make = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(&tmp)?;
    let mut run = konsol_term::background_command("sh");
    run.args(["-c", INSTALLER])
        .env("KONSOL_BIN", dir)
        .env("KONSOL_DOWNLOAD", from)
        .env("TMPDIR", &tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Not killed when Konsol quits: it ends by itself and leaves nothing half done.
    let work = tokio::process::Command::from(run).output();
    let out = tokio::select! {
        out = work => out,
        () = watch(&tmp, from, progress) => unreachable!("it never ends"),
    };
    let _ = std::fs::remove_dir_all(&tmp);
    let out = out?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        let last = text.lines().last().unwrap_or("the installer failed");
        bail!("{}", last.trim_start_matches("konsol: "));
    }
    Ok(())
}

/// What a button of the dialog does.
#[derive(Clone, Copy)]
enum Choice {
    Install,
    Close,
    Page,
    CopyBrew,
}

const BREW: &str = "brew upgrade konsol";

impl App {
    pub(crate) fn tick_updates(&mut self) {
        if self.updates.work.is_some() {
            // The bar moves.
            self.needs_draw = true;
        }
        if self.updates.ask && self.overlay.is_none() && self.updates.typed.elapsed() >= QUIET {
            self.show_update();
        }
        if cfg!(test) || !self.cfg.features.updates || Instant::now() < self.updates.next {
            return;
        }
        self.look_for_update(false);
    }

    /// `asked` by the user, who also wants to hear that there is nothing new.
    fn look_for_update(&mut self, asked: bool) {
        if self.updates.looking || self.updates.work.is_some() {
            return;
        }
        self.updates.looking = true;
        self.updates.next = Instant::now() + AGAIN;
        self.in_background(latest(), move |app, found| {
            app.updates.looking = false;
            match found {
                Ok(release) => app.update_found(release, asked),
                Err(err) => {
                    tracing::warn!("no answer about updates: {err:#}");
                    if asked {
                        app.toast(format!("No update check: {err}"), Tone::Danger);
                    }
                }
            }
            app.needs_draw = true;
        });
    }

    fn update_found(&mut self, release: Release, asked: bool) {
        let have = self.updates.installed.unwrap_or_else(Release::own);
        if !release.newer_than(have) {
            self.updates.found = None;
            if asked {
                self.toast(format!("Konsol {have} is the latest"), Tone::Success);
            }
            return;
        }
        let news = self.updates.found != Some(release);
        self.updates.found = Some(release);
        self.updates.error = None;
        if asked {
            self.show_update();
        } else if news {
            // Who builds Konsol only gets the button in the top bar.
            self.updates.ask = self.updates.origin != Origin::Source;
        }
    }

    fn install_update(&mut self) {
        let (Some(release), Origin::Folder(dir), None) = (
            self.updates.found,
            self.updates.origin.clone(),
            &self.updates.work,
        ) else {
            return;
        };
        let progress = Arc::new(Progress::default());
        self.updates.work = Some(progress.clone());
        self.updates.error = None;
        let work = async move {
            let from = format!("{RELEASES}/download/{release}");
            install(&dir, &from, &progress).await
        };
        self.in_background(work, move |app, done| app.update_installed(release, done));
    }

    fn update_installed(&mut self, release: Release, done: anyhow::Result<()>) {
        self.updates.work = None;
        self.needs_draw = true;
        let shown = match &mut self.overlay {
            Some(Overlay::Update { selected, .. }) => {
                *selected = 0;
                true
            }
            _ => false,
        };
        let (text, tone) = match done {
            Ok(()) => {
                self.updates.found = None;
                self.updates.installed = Some(release);
                let text = format!("Konsol {release} is installed; the next start uses it");
                (text, Tone::Success)
            }
            Err(err) => {
                tracing::warn!("update to {release} failed: {err:#}");
                self.updates.error = Some(err.to_string());
                (format!("Update to {release} failed: {err}"), Tone::Danger)
            }
        };
        if !shown {
            self.toast(text, tone);
        }
    }

    /// Text of the button in the top bar.
    pub(crate) fn update_mark(&self) -> Option<String> {
        if let Some(work) = &self.updates.work {
            return Some(format!(" ↑ {:.0} % ", (work.part() * 100.0).floor()));
        }
        let release = self.updates.found.or(self.updates.installed)?;
        Some(format!(" ↑ {release} "))
    }

    /// Show what is known about a new release, or look for one.
    pub(crate) fn open_updates(&mut self) {
        if self.updates.found.or(self.updates.installed).is_some() {
            self.show_update();
        } else {
            self.toast("Looking for a new release…", Tone::Info);
            self.look_for_update(true);
        }
    }

    fn show_update(&mut self) {
        self.updates.ask = false;
        self.overlay = Some(Overlay::Update {
            selected: 0,
            opened: Instant::now(),
        });
        self.overlay_scroll = 0;
        self.needs_draw = true;
    }

    fn update_choices(&self) -> Vec<(&'static str, Choice)> {
        let up = &self.updates;
        if up.work.is_some() {
            return vec![("Hide", Choice::Close)];
        }
        if up.found.is_none() {
            return vec![("OK", Choice::Close), ("What is new", Choice::Page)];
        }
        let later = ("Later", Choice::Close);
        match up.origin {
            Origin::Folder(_) if up.error.is_some() => {
                vec![("Try again", Choice::Install), later]
            }
            Origin::Folder(_) => vec![
                ("Install", Choice::Install),
                later,
                ("What is new", Choice::Page),
            ],
            Origin::Homebrew => vec![("Copy the command", Choice::CopyBrew), later],
            Origin::Source | Origin::System => vec![("Release page", Choice::Page), later],
        }
    }

    pub(crate) fn update_view(&self, selected: usize) -> UpdateView {
        let up = &self.updates;
        let release = up.found.or(up.installed).unwrap_or_else(Release::own);
        let place = match &up.origin {
            Origin::Folder(dir) => konsol_core::ids::display_path(&dir.join("konsol")),
            _ => String::new(),
        };
        let (heading, text, progress) = if let Some(work) = &up.work {
            let text = format!("{}\nto {place}", work.text());
            (
                format!("Installing Konsol {release}"),
                text,
                Some(work.part()),
            )
        } else if up.found.is_none() {
            let text = "Quit Konsol and start it again to use it.".to_string();
            (format!("Konsol {release} is installed"), text, Some(1.0))
        } else if let Some(err) = &up.error {
            let text = format!("{err}\nThe program that you have was not changed.");
            (format!("Konsol {release} was not installed"), text, None)
        } else {
            let text = match up.origin {
                Origin::Folder(_) => format!(
                    "You have {}. Do you want to install the new one?\n\
                     It replaces {place}. What runs now goes on; the next start uses it.",
                    Release::own()
                ),
                Origin::Homebrew => {
                    format!("Homebrew installed this Konsol. Update it with:\n{BREW}")
                }
                Origin::Source => "This Konsol was built from source, so it is not replaced. \
                                   Build the new version, or download it."
                    .to_string(),
                Origin::System => "Konsol may not replace this program, for example as a package \
                                   installed it. The new one is on the release page."
                    .to_string(),
            };
            (format!("Konsol {release} is out"), text, None)
        };
        UpdateView {
            heading,
            text,
            failed: up.error.is_some() && up.work.is_none(),
            progress,
            buttons: self.update_choices().into_iter().map(|(l, _)| l).collect(),
            selected,
        }
    }

    /// Handles keys of the dialog; false if another one is open.
    pub(crate) fn update_key(&mut self, key: KeyEvent) -> bool {
        let count = self.update_choices().len();
        let Some(Overlay::Update { selected, opened }) = &mut self.overlay else {
            return false;
        };
        if opened.elapsed() < DEAF {
            return true;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'n') => self.overlay = None,
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => *selected = (*selected + 1) % count,
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => {
                *selected = (*selected + count - 1) % count;
            }
            KeyCode::Enter => {
                let i = *selected;
                self.choose_update(i);
            }
            _ => {}
        }
        true
    }

    pub(crate) fn update_click(&mut self, token: &str) -> bool {
        let Some(i) = token.strip_prefix("@update:") else {
            return false;
        };
        if let Ok(i) = i.parse() {
            self.choose_update(i);
        }
        true
    }

    fn choose_update(&mut self, i: usize) {
        let Some((_, choice)) = self.update_choices().get(i).copied() else {
            return;
        };
        match choice {
            Choice::Install => {
                self.install_update();
                self.show_update();
            }
            Choice::Close => self.overlay = None,
            Choice::Page => {
                self.overlay = None;
                if let Some(release) = self.updates.found.or(self.updates.installed) {
                    self.open_url(format!("{RELEASES}/tag/{release}"));
                }
            }
            Choice::CopyBrew => {
                self.overlay = None;
                self.copy_text_to_clipboard(BREW);
            }
        }
    }
}

#[cfg(test)]
impl App {
    /// As if `tag` was found by a program in `dir`, or by one from Homebrew.
    pub(crate) fn pretend_update(&mut self, tag: &str, dir: Option<&Path>) {
        self.updates.origin = match dir {
            Some(dir) => Origin::Folder(dir.to_path_buf()),
            None => Origin::Homebrew,
        };
        self.update_found(Release::parse(tag).unwrap(), false);
    }

    /// As if nobody typed and the dialog was open for a while.
    pub(crate) fn update_time_passes(&mut self) {
        self.updates.typed -= QUIET;
        self.tick_updates();
        if let Some(Overlay::Update { opened, .. }) = &mut self.overlay {
            *opened -= DEAF;
        }
    }

    pub(crate) fn pretend_progress(&mut self, done: u64, total: u64) {
        let progress = Progress {
            done: done.into(),
            total: total.into(),
        };
        self.updates.work = Some(Arc::new(progress));
    }

    pub(crate) fn pretend_installed(&mut self, tag: &str, error: Option<&str>) {
        let done = error.map_or(Ok(()), |err| Err(anyhow::anyhow!(err.to_string())));
        self.update_installed(Release::parse(tag).unwrap(), done);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> Release {
        Release::parse(tag).unwrap()
    }

    #[test]
    fn only_a_later_release_is_newer() {
        for (new, old, newer) in [
            ("v0.1.3", "v0.1.2", true),
            ("v0.1.10", "v0.1.9", true),
            ("v0.1.2", "v0.1.2-build.8", false),
            ("v0.1.2", "v0.1.3", false),
            ("v0.1.2-build.9", "v0.1.2-build.8", true),
            ("v0.1.2-build.8", "v0.1.2-build.8", false),
            ("v0.1.2-build.9", "v0.1.2", false),
            ("v0.1.3-build.9", "v0.1.2-build.12", true),
        ] {
            assert_eq!(release(new).newer_than(release(old)), newer, "{new} {old}");
        }
        assert_eq!(release("v1.2.3-build.4").to_string(), "v1.2.3-build.4");
        for tag in [
            "",
            "latest",
            "v1.2",
            "v1.2.3.4",
            "v1.2.+3",
            "v1.2.3-rc",
            "v1.2.3;x",
        ] {
            assert_eq!(Release::parse(tag), None, "{tag}");
        }
    }

    #[test]
    fn only_a_program_of_the_user_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let own = Origin::Folder(tmp.clone());
        assert_eq!(origin(&tmp.join("konsol")), own);
        assert_eq!(origin(&tmp.join("konsol-old")), Origin::System);
        assert_eq!(origin(Path::new("/usr/bin/konsol")), Origin::System);
        let brew = "/opt/homebrew/Cellar/konsol/0.1.3/bin/konsol";
        assert_eq!(origin(Path::new(brew)), Origin::Homebrew);
        let built = tmp.join("target/release/konsol");
        assert_eq!(origin(&built), Origin::Source);
    }

    /// The real installer with files from a folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_program_is_replaced_only_by_a_download_that_is_right() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (files, bin) = (tmp.path().join("files"), tmp.path().join("bin dir"));
        std::fs::create_dir_all(&files).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("konsol"), "old").unwrap();
        let program = files.join("konsol");
        std::fs::write(&program, "#!/bin/sh\necho konsol 9.9.9\n").unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        let pack = "for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu \
                    x86_64-apple-darwin aarch64-apple-darwin; do \
                    tar -czf konsol-$t.tar.gz konsol; done; \
                    (sha256sum *.tar.gz || shasum -a 256 *.tar.gz) > SHA256SUMS 2>/dev/null";
        let packed = std::process::Command::new("sh")
            .args(["-c", pack])
            .current_dir(&files)
            .status();
        assert!(packed.unwrap().success());
        let from = format!("file://{}", files.display());
        let sums = std::fs::read_to_string(files.join("SHA256SUMS")).unwrap();
        let now = || std::fs::read_to_string(bin.join("konsol")).unwrap();

        std::fs::write(files.join("SHA256SUMS"), sums.replace(['1', '2', '3'], "0")).unwrap();
        let err = install(&bin, &from, &Progress::default()).await;
        assert!(err.unwrap_err().to_string().contains("checksum"));
        assert_eq!(now(), "old");

        std::fs::write(files.join("SHA256SUMS"), sums).unwrap();
        let done = install(&bin, &from, &Progress::default()).await;
        assert!(done.is_ok(), "{done:?}");
        assert!(now().contains("9.9.9"));
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 1, "nothing left");

        // Free again at once, also while another process still has the file.
        let lock = || rustix::fs::FlockOperation::NonBlockingLockExclusive;
        let held = Lock(std::fs::File::open(&bin).unwrap());
        rustix::fs::flock(&held.0, lock()).unwrap();
        let _copy = held.0.try_clone().unwrap();
        drop(held);
        rustix::fs::flock(std::fs::File::open(&bin).unwrap(), lock()).unwrap();

        // What arrives is measured in the folder that the installer makes.
        let inside = tmp.path().join("tmp/konsol.x");
        std::fs::create_dir_all(&inside).unwrap();
        let name = "konsol-x86_64-apple-darwin.tar.gz";
        std::fs::write(inside.join(name), "half").unwrap();
        assert_eq!(archive(&tmp.path().join("tmp")), Some((name.into(), 4)));
        let size = std::fs::metadata(files.join(name)).unwrap().len();
        assert_eq!(size_of(format!("{from}/{name}")).await, Some(size));
    }
}
