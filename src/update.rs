//! Self-update from the latest GitHub release.
//!
//! ponytail: downloads with `curl` (present on macOS, Linux and Windows 10+), so
//! there is no HTTP or TLS dependency. Trust is HTTPS to github.com only; add
//! signed releases if that is not sufficient.

use std::path::Path;
use std::process::Command;
use std::{env, fs};

const REPO: &str = "gabrieldonadel/fullstop";

fn asset() -> String {
    let os = if cfg!(target_os = "macos") { "macos" } else { env::consts::OS };
    format!("fullstop-{os}-{}{}", env::consts::ARCH, env::consts::EXE_SUFFIX)
}

/// Runs a command. Returns its stdout when the command succeeds.
fn out(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    // No inherited input: the daemon on Windows has no valid standard handles.
    command.args(args).stdin(std::process::Stdio::null());
    // The daemon has no console on Windows. Without this flag, each child opens a console window.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = command.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn latest_tag() -> Option<String> {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let url = format!("https://github.com/{REPO}/releases/latest");
    // The page redirects to .../releases/tag/<tag>.
    out("curl", &["-fsSL", "-o", null, "-w", "%{url_effective}", &url])
        .and_then(|url| url.rsplit_once("/tag/").map(|(_, tag)| tag.to_string()))
        // A private repository needs an authenticated request.
        .or_else(|| out("gh", &["release", "view", "--repo", REPO, "--json", "tagName", "--jq", ".tagName"]))
        .filter(|tag| !tag.is_empty())
}

/// Replaces the binary at `exe` with the latest release.
/// Returns the new tag, or None when the binary is already the latest release.
pub fn update(exe: &Path) -> Result<Option<String>, String> {
    let tag = latest_tag().ok_or("cannot read the latest release from GitHub")?;
    let version = tag.trim_start_matches('v');
    // ponytail: "different" counts as "newer". A local build with a higher
    // version is replaced by the latest release. Compare versions if that occurs.
    if version == env!("CARGO_PKG_VERSION") {
        return Ok(None);
    }
    let asset = asset();
    let new = exe.with_file_name(format!("fullstop-new{}", env::consts::EXE_SUFFIX));
    let new_str = new.to_string_lossy().into_owned();
    let url = format!("https://github.com/{REPO}/releases/download/{tag}/{asset}");
    out("curl", &["-fsSL", "-o", &new_str, &url])
        .or_else(|| {
            out("gh", &["release", "download", &tag, "--repo", REPO, "--pattern", &asset, "--output", &new_str, "--clobber"])
        })
        .ok_or_else(|| format!("cannot download {asset} of {tag}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&new, fs::Permissions::from_mode(0o755));
    }
    // Run the download before the swap. This rejects a damaged file, and it
    // stops an update loop when a release has the wrong version inside.
    if out(&new, &["--version"]).as_deref() != Some(&format!("fullstop {version}")) {
        let _ = fs::remove_file(&new);
        return Err(format!("the download of {tag} does not run or has a different version"));
    }
    if cfg!(windows) {
        // Windows cannot replace a binary that runs, but it can rename it.
        let old = exe.with_file_name("fullstop-old.exe");
        let _ = fs::remove_file(&old);
        fs::rename(exe, &old).map_err(|e| format!("cannot move {}: {e}", exe.display()))?;
    }
    fs::rename(&new, exe).map_err(|e| format!("cannot replace {}: {e}", exe.display()))?;
    Ok(Some(tag))
}

/// Replaces the daemon process with the binary that is now at `exe`.
/// Returns only when that fails.
pub fn restart(exe: &Path, service: bool) -> std::io::Error {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = service;
        Command::new(exe).arg("watch").exec() // same PID, so launchd and systemd see no exit
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // A daemon that Task Scheduler started must start again through Task
        // Scheduler. A direct child is not part of the task: `schtasks /End` and
        // `fullstop uninstall` do not reach it. The task has the instance policy
        // "stop the existing instance", so a run request ends this process and
        // starts the new binary.
        if service {
            // The daemon has no console, so its standard handles are not valid.
            // A child that inherits them does not start ("The handle is invalid").
            use std::process::Stdio;
            let run = Command::new("schtasks")
                .args(["/Run", "/TN", "fullstop"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            if let Err(e) = run {
                return e;
            }
            // Task Scheduler ends this process in this time. If it does not, the
            // daemon continues with the old binary: that is better than no daemon.
            std::thread::sleep(std::time::Duration::from_secs(20));
            return std::io::Error::other("Task Scheduler did not replace the daemon");
        }
        // A daemon that install started detached has no console. A console
        // program that such a process starts gets a new console window, so
        // the new daemon must be detached too. A daemon in a terminal stays there.
        let mut command = Command::new(exe);
        command.arg("watch");
        if !crate::freeze::has_console() {
            command.creation_flags(crate::freeze::DETACHED_PROCESS);
        }
        match command.spawn() {
            Ok(_) => std::process::exit(0),
            Err(e) => e,
        }
    }
}
