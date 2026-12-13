//! Self-update from GitHub Releases (github.com/visiuun/hush).
//!
//! A release carries the programs themselves, `hush-app.exe` and `hush.exe`, next to the
//! installer and the portable zip. Both are downloaded next to the running app and checked
//! against the size and SHA-256 GitHub publishes. Each is then swapped by renaming: the running
//! exe becomes `.old` (Windows allows renaming a running image), the new one takes its name.
//! The app then starts the new copy with `--updated` and exits, handing the fans back to the
//! BIOS on the way out; the new copy waits for it before taking over. The `.old` files are
//! deleted on the next start.
//!
//! Only the elevated app updates (it can write to Program Files); the CLI asks it over the pipe.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const RELEASES_PAGE: &str = "https://github.com/visiuun/hush/releases";
const API: &str = "https://api.github.com/repos/visiuun/hush/releases/latest";
const UA: &str = concat!("User-Agent: hush/", env!("CARGO_PKG_VERSION"));
/// The app, which every release must have, then the command line.
const APP: &str = "hush-app.exe";
const CLI: &str = "hush.exe";
/// Passed to the restarted app, which then waits for this one to exit.
pub const RESTART_FLAG: &str = "--updated";
/// Inno Setup's uninstall entry (AppId in installer\hush.iss), whose version we keep current.
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{6F1E2B7C-3D4A-4E59-9B8C-2A7D1F0E5C43}_is1";

/// One program to fetch: the file it replaces, and where the new one is.
#[derive(Clone, Debug, PartialEq)]
pub struct Download {
    pub file: &'static str,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub files: Vec<Download>,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// The version this build reports, which `HUSH_VERSION` can override to rehearse an update.
pub fn current_version() -> String {
    std::env::var("HUSH_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

/// Whether this build checks by itself: not development builds, unless rehearsing.
pub fn auto_allowed() -> bool {
    !cfg!(debug_assertions) || std::env::var_os("HUSH_VERSION").is_some() || std::env::var_os("HUSH_UPDATE_API").is_some()
}

fn curl(args: &[&str]) -> Result<std::process::Output, String> {
    std::process::Command::new("curl.exe")
        .args(["-fsSL", "-H", UA])
        .args(args)
        .creation_flags(crate::winutil::CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("curl: {e}"))
}

/// Latest release if it is newer than this build; `None` when up to date.
pub fn check() -> Result<Option<Release>, String> {
    // `HUSH_UPDATE_API` (a URL, `file:///` works) rehearses an update against a local release.
    let api = std::env::var("HUSH_UPDATE_API").unwrap_or_else(|_| API.to_string());
    let out = curl(&["--max-time", "20", "-H", "Accept: application/vnd.github+json", &api])?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        // Nothing published yet.
        if err.contains("404") {
            return Ok(None);
        }
        return Err(format!("couldn't reach GitHub ({})", err.trim()));
    }
    let rel: ApiRelease = serde_json::from_slice(&out.stdout).map_err(|e| format!("unexpected answer from GitHub ({e})"))?;
    if rel.draft || rel.prerelease {
        return Ok(None);
    }
    let version = rel.tag_name.trim_start_matches(['v', 'V']).to_string();
    if !is_newer(&version, &current_version()) {
        return Ok(None);
    }
    let files = pick(&rel.assets);
    // A release still being uploaded has no app yet.
    if !files.iter().any(|f| f.file == APP) {
        return Ok(None);
    }
    Ok(Some(Release { version, files }))
}

/// The programs a release carries.
fn pick(assets: &[ApiAsset]) -> Vec<Download> {
    [APP, CLI]
        .into_iter()
        .filter_map(|file| {
            let a = assets.iter().find(|a| a.name.eq_ignore_ascii_case(file))?;
            Some(Download {
                file,
                url: a.browser_download_url.clone(),
                size: a.size,
                sha256: a.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")).map(str::to_ascii_lowercase),
            })
        })
        .collect()
}

fn new_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.new")
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.old")
}

/// Fetches one program to `<target>.new` and checks it. `got` gets the bytes so far.
fn download(d: &Download, target: &Path, got: &mut dyn FnMut(u64)) -> Result<(), String> {
    let new = new_path(target);
    let _ = std::fs::remove_file(&new);
    let mut child = std::process::Command::new("curl.exe")
        .args(["-fsSL", "-H", UA, "--max-time", "600", "-o"])
        .arg(&new)
        .arg(&d.url)
        .creation_flags(crate::winutil::CREATE_NO_WINDOW)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        got(std::fs::metadata(&new).map(|m| m.len()).unwrap_or(0));
        std::thread::sleep(Duration::from_millis(150));
    };
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        return Err(format!("download failed ({})", err.trim()));
    }
    let bytes = std::fs::read(&new).map_err(|e| format!("can't write next to Hush ({e})"))?;
    got(bytes.len() as u64);
    if d.size > 0 && bytes.len() as u64 != d.size {
        return Err(format!("the download of {} was incomplete", d.file));
    }
    let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if d.sha256.as_ref().is_some_and(|want| *want != digest) {
        return Err(format!("{} didn't match its checksum, so the update was discarded", d.file));
    }
    if !bytes.starts_with(b"MZ") {
        return Err(format!("{} isn't a Windows program, so the update was discarded", d.file));
    }
    Ok(())
}

/// Downloads, verifies and swaps in the new programs. `progress` gets 0..1.
/// Returns the app to start again.
pub fn install(r: &Release, progress: impl Fn(f32)) -> Result<PathBuf, String> {
    let app = crate::winutil::app_exe();
    let targets: Vec<PathBuf> = r.files.iter().map(|d| app.with_file_name(d.file)).collect();
    let total: u64 = r.files.iter().map(|d| d.size).sum();
    let mut before = 0u64;

    // Fetch everything first: nothing is replaced unless every download is good.
    for (d, target) in r.files.iter().zip(&targets) {
        let fetched = download(d, target, &mut |n| {
            if total > 0 {
                progress(((before + n) as f32 / total as f32).min(1.0));
            }
        });
        if let Err(e) = fetched {
            for t in &targets {
                let _ = std::fs::remove_file(new_path(t));
            }
            return Err(e);
        }
        before += d.size;
    }

    for target in &targets {
        let (new, old) = (new_path(target), old_path(target));
        let _ = std::fs::remove_file(&old);
        if target.exists() {
            std::fs::rename(target, &old).map_err(|e| format!("can't replace {} ({e})", target.display()))?;
        }
        if let Err(e) = std::fs::rename(&new, target) {
            let _ = std::fs::rename(&old, target);
            return Err(format!("can't replace {} ({e})", target.display()));
        }
    }
    // Apps & features shows the installed version.
    if let Ok(k) = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE).open_subkey_with_flags(UNINSTALL_KEY, winreg::enums::KEY_ALL_ACCESS) {
        let _ = k.set_value("DisplayVersion", &r.version);
        let _ = k.set_value("DisplayName", &"Hush");
    }
    crate::log(format!("updated to {} (from {})", r.version, current_version()));
    Ok(app)
}

/// Starts the updated app; the caller then exits. `tray`: start without opening the window.
pub fn relaunch(exe: &Path, tray: bool) -> Result<(), String> {
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let mut args = vec![RESTART_FLAG];
    if tray {
        args.push("--tray");
    }
    // Started from the logon task, we sit in its job, which Windows kills (children included)
    // when we exit, and which doesn't allow breaking away. WMI creates the process outside it.
    let cmdline = format!("\"{}\" {}", exe.display(), args.join(" "));
    let ps = format!(
        "$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = '{}'; CurrentDirectory = '{}' }}; exit $r.ReturnValue",
        cmdline.replace('\'', "''"),
        exe.parent().map(|p| p.display().to_string()).unwrap_or_default().replace('\'', "''"),
    );
    let wmi = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .creation_flags(crate::winutil::CREATE_NO_WINDOW)
        .status();
    if wmi.as_ref().is_ok_and(|s| s.success()) {
        return Ok(());
    }
    crate::log(format!("restart through WMI failed ({wmi:?}), starting the new copy directly"));
    std::process::Command::new(exe)
        .args(&args)
        .creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .or_else(|_| std::process::Command::new(exe).args(&args).creation_flags(DETACHED_PROCESS).spawn())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Removes leftovers from a previous update.
pub fn cleanup() {
    let app = crate::winutil::app_exe();
    for name in [APP, CLI] {
        let exe = app.with_file_name(name);
        let _ = std::fs::remove_file(old_path(&exe));
        let _ = std::fs::remove_file(new_path(&exe));
    }
}

/// Numeric dotted-version comparison: 1.10.0 > 1.9.2.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> { v.split('-').next().unwrap_or("").split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    let (a, b) = (parts(candidate), parts(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------
// Shared state: the window, the tray and the pipe all see the same check / download.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
    },
    Downloading {
        version: String,
        progress: f32,
    },
    /// Swapped in; the app restarts into it.
    Ready {
        version: String,
    },
    Failed {
        error: String,
    },
}

struct Shared {
    state: State,
    release: Option<Release>,
    ready: Option<PathBuf>,
    checked: Option<Instant>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { state: State::Idle, release: None, ready: None, checked: None });

pub fn state() -> State {
    SHARED.lock().state.clone()
}

fn busy(s: &State) -> bool {
    matches!(s, State::Checking | State::Downloading { .. } | State::Ready { .. })
}

/// Checks now and records the result. `manual`: a failure is shown instead of ignored.
pub fn check_now(manual: bool) -> State {
    {
        let mut g = SHARED.lock();
        if busy(&g.state) {
            return g.state.clone();
        }
        g.state = State::Checking;
        g.checked = Some(Instant::now());
    }
    cleanup();
    let r = check();
    let mut g = SHARED.lock();
    g.state = match r {
        Ok(Some(rel)) => {
            let s = State::Available { version: rel.version.clone() };
            g.release = Some(rel);
            s
        }
        Ok(None) => State::UpToDate,
        Err(e) if manual => State::Failed { error: e },
        // A failed background check (offline) isn't worth a message.
        Err(_) => State::Idle,
    };
    g.state.clone()
}

/// Checks in the background; `on_done` runs afterwards (to repaint).
pub fn check_async(manual: bool, on_done: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        check_now(manual);
        on_done();
    });
}

/// Whether a background check is due (`every` since the last one).
pub fn due(every: Duration) -> bool {
    let g = SHARED.lock();
    !busy(&g.state) && g.checked.is_none_or(|t| t.elapsed() >= every)
}

/// Downloads and swaps in the release that was found. `on_change` runs on progress and when done.
pub fn install_async(on_change: impl Fn() + Send + Sync + 'static) -> Result<String, String> {
    let rel = {
        let mut g = SHARED.lock();
        let Some(rel) = g.release.clone().filter(|_| matches!(g.state, State::Available { .. } | State::Failed { .. })) else {
            return Err(match &g.state {
                State::Downloading { version, .. } => format!("already downloading Hush {version}"),
                State::Ready { version } => format!("Hush {version} is installed and starting"),
                _ => "no update is available".into(),
            });
        };
        g.state = State::Downloading { version: rel.version.clone(), progress: 0.0 };
        rel
    };
    let version = rel.version.clone();
    std::thread::spawn(move || {
        let r = install(&rel, |p| {
            if let State::Downloading { progress, .. } = &mut SHARED.lock().state {
                *progress = p;
            }
            on_change();
        });
        let mut g = SHARED.lock();
        match r {
            Ok(exe) => {
                g.state = State::Ready { version: rel.version.clone() };
                g.ready = Some(exe);
            }
            Err(e) => {
                crate::log(format!("update to {} failed: {e}", rel.version));
                g.state = State::Failed { error: e };
            }
        }
        drop(g);
        on_change();
    });
    Ok(version)
}

/// The updated app to restart into, once (the app polls this).
pub fn take_ready() -> Option<PathBuf> {
    SHARED.lock().ready.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("1.4.0", "1.3.0"));
        assert!(is_newer("1.10.0", "1.9.0"));
        assert!(is_newer("2", "1.9.9"));
        assert!(!is_newer("1.3.0", "1.3.0"));
        assert!(!is_newer("1.3", "1.3.0"));
        assert!(!is_newer("1.2.0", "1.3.0"));
    }

    #[test]
    fn picks_the_programs() {
        let asset = |name: &str| ApiAsset {
            name: name.into(),
            browser_download_url: format!("https://example.invalid/{name}"),
            size: 1,
            digest: Some("sha256:ABCD".into()),
        };
        let assets = [asset("Hush-Setup-1.4.0.exe"), asset("Hush-1.4.0-portable.zip"), asset("hush-app.exe"), asset("hush.exe")];
        let files = pick(&assets);
        assert_eq!(files.iter().map(|f| f.file).collect::<Vec<_>>(), [APP, CLI]);
        assert_eq!(files[0].sha256.as_deref(), Some("abcd"));
        // Releases before 1.4.0 only had the installer and the zip: nothing to update from.
        assert!(pick(&assets[..2]).is_empty());
    }
}
