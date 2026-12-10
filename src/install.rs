//! `fullstop install` starts the daemon as a service and registers the hook in
//! each agent harness that is present on this machine. Safe to run again.
//! `fullstop uninstall` removes all of that.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::{env, fs};

const RULE_START: &str = "## fullstop\n";
const RULE_END: &str = "delete the suggested paths, then try the command again.\n";

/// The rule names the full path, because the binary is possibly not on the PATH of the agent.
fn rule(exe: &str) -> String {
    format!(
        "{RULE_START}\nIf a command hangs, times out, is moved to the background, or is blocked by fullstop, \
         run `{exe} status`.\n\
         A command that fullstop froze is not lost. It continues when space is free, so do not start it again.\n\
         If status reports LOW DISK, {RULE_END}"
    )
}
const OPENCODE_PLUGIN: &str = include_str!("../contrib/opencode-fullstop.js");
const OPENCODE_DIR: &str = ".config/opencode";
const CLAUDE_CODE: &str = "Claude Code";
/// Claude Code runs this hook when a tool call returns. fullstop uses it to tell
/// the agent that a command is paused, at the moment the harness stops its wait.
// ponytail: Claude Code and Tuft only. Add the event of other harnesses when their behavior is tested.
const AFTER_EVENT: &str = "PostToolUse";
const GROK_HOOK_FILE: &str = "hooks/fullstop.json"; // fullstop owns this file

struct Harness {
    name: &'static str,
    dir: &'static str,
    /// Paths in the home directory. The harness is present when one of them is there.
    markers: Vec<&'static str>,
    /// None: the harness has no pre-tool hook file. It gets the rule only, and the daemon freeze.
    hook: Option<Hook>,
    rules: Option<&'static str>,
}

struct Hook {
    file: &'static str,
    event: &'static str,
    entry: Value,
}

fn harnesses(hook: &str) -> [Harness; 6] {
    let nested = |matcher: &str, extra: Value| {
        let mut command = json!({"type": "command", "command": hook});
        command.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        json!({"matcher": matcher, "hooks": [command]})
    };
    let harness = |name, dir, file, event, entry, rules| Harness {
        name,
        dir,
        markers: vec![dir],
        hook: Some(Hook { file, event, entry }),
        rules,
    };
    [
        harness(CLAUDE_CODE, ".claude", "settings.json", "PreToolUse", nested("*", json!({})), Some("CLAUDE.md")),
        harness("Codex CLI", ".codex", "hooks.json", "PreToolUse", nested("*", json!({})), Some("AGENTS.md")),
        harness(
            "Gemini CLI",
            ".gemini",
            "settings.json",
            "BeforeTool",
            nested("run_shell_command", json!({"name": "fullstop", "timeout": 5000})),
            Some("GEMINI.md"),
        ),
        harness("Grok Build", ".grok", GROK_HOOK_FILE, "PreToolUse", nested("Bash", json!({"timeout": 15})), None),
        harness("Cursor", ".cursor", "hooks.json", "preToolUse", json!({"command": hook, "matcher": "Shell"}), None),
        // Muse: no pre-tool hook file. Its instruction file is ~/AGENTS.md, and SOUL.md is one of its files.
        Harness { name: "~/AGENTS.md", dir: "", markers: vec!["AGENTS.md", "SOUL.md"], hook: None, rules: Some("AGENTS.md") },
    ]
}

/// The binary path as agents get it, and the hook command.
fn hook_command() -> Result<(String, String), String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find the fullstop binary: {e}"))?;
    // ponytail: forward slashes, because Claude Code on Windows runs hooks in Git Bash.
    // A path with spaces is quoted, which PowerShell hosts do not run. Add a
    // `commandWindows` variant if that occurs.
    let path = exe.to_string_lossy().replace('\\', "/");
    let hook = if path.contains(' ') { format!("\"{path}\" hook") } else { format!("{path} hook") };
    Ok((path, hook))
}

/// Tuft starts each Claude Code session with its own configuration directory
/// (`CLAUDE_CONFIG_DIR`), so the hook in `~/.claude/settings.json` does not load
/// there. Each session reads `<session>/claude-config/settings.json`, and Tuft
/// does not write that file. This adds the hook to each session that does not
/// have it. The daemon calls it on each poll, so new sessions get the hook too.
/// Returns the number of sessions that got the hook now.
pub fn sync_tuft_sessions() -> usize {
    let Ok(entries) = fs::read_dir(tuft_sessions()) else { return 0 };
    let Ok((_, hook)) = hook_command() else { return 0 };
    let entry = json!({"matcher": "*", "hooks": [{"type": "command", "command": hook}]});
    let mut added = 0;
    for session in entries.flatten() {
        let config = session.path().join("claude-config");
        let file = config.join("settings.json");
        // Two entries: before and after a tool call.
        if !config.is_dir() || fs::read_to_string(&file).is_ok_and(|text| text.matches("fullstop").count() >= 2) {
            continue;
        }
        let before = add_hook(&file, "PreToolUse", entry.clone());
        if before.and(add_hook(&file, AFTER_EVENT, entry.clone())).is_ok() {
            added += 1;
            // The other files in that directory are private to the user.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
            }
        }
    }
    added
}

fn tuft_sessions() -> std::path::PathBuf {
    crate::home().join(".config/tuft/sessions")
}

pub fn install(with_service: bool) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find the fullstop binary: {e}"))?;
    let home = crate::home();
    let (path, hook) = hook_command()?;

    if with_service {
        match install_service(&exe, &home) {
            Ok(()) => {
                // The service restarts the daemon now. A periodic check that an
                // earlier install set up would start a second daemon when the
                // user stops the service.
                let check = match uninstall_watchdog() {
                    Ok(true) => ". The periodic check of an earlier install is removed",
                    _ => "",
                };
                let _ = fs::remove_file(crate::detached_marker());
                report("daemon", Ok(format!("started, and it starts again at login{check}")));
            }
            Err(error) => report(
                "daemon",
                ensure_daemon(&exe, &error).map(|line| {
                    // No service restarts this daemon. The marker tells the hook
                    // to start it when it is down, and `status` to show the check.
                    let marker = crate::detached_marker();
                    let marked = marker.parent().is_some_and(|dir| fs::create_dir_all(dir).is_ok()) && fs::write(&marker, "").is_ok();
                    let hooks = if marked { " The hook of an agent also starts the daemon when it is down." } else { "" };
                    match install_watchdog(&exe) {
                        Ok(check) => format!("{line}. {check}.{hooks}"),
                        Err(check) => format!("{line}. The periodic check could not be set up ({check}).{hooks}"),
                    }
                }),
            ),
        }
    } else {
        // --no-service: the user runs the daemon with their own process manager.
        // A daemon that install starts here would be a second one.
        let _ = fs::remove_file(crate::detached_marker());
        let state = match crate::running_daemon() {
            Some(pid) => format!("not started by install (--no-service); one runs already (pid {pid})"),
            None => format!("not started (--no-service). Start it yourself: `{} watch`", exe.display()),
        };
        report("daemon", Ok(state));
    }
    for h in harnesses(&hook) {
        let dir = home.join(h.dir);
        if !h.markers.iter().any(|marker| home.join(marker).exists()) {
            println!("  {}: not found, skipped", h.name);
            continue;
        }
        let result = (|| {
            let mut state = "";
            if let Some(hook) = h.hook {
                let file = dir.join(hook.file);
                state = add_hook(&file, hook.event, hook.entry.clone())?;
                if h.name == CLAUDE_CODE && add_hook(&file, AFTER_EVENT, hook.entry)? == "hook registered" {
                    state = "hook registered";
                }
            }
            if let Some(rules) = h.rules {
                let file = dir.join(rules);
                let added = add_rule(&file, &path).map_err(|e| rule_error(&file, &path, e))?;
                if state.is_empty() {
                    state = if added { "rule added" } else { "rule already there" };
                }
            }
            Ok(state.to_string())
        })();
        report(h.name, result);
    }
    let opencode = home.join(OPENCODE_DIR);
    if opencode.is_dir() {
        let plugin = OPENCODE_PLUGIN.replace("spawnSync(\"fullstop\"", &format!("spawnSync({}", json!(path)));
        let plugin_file = opencode.join("plugins/fullstop.js");
        let rules_file = opencode.join("AGENTS.md");
        let result = write(&plugin_file, &plugin)
            .and_then(|()| add_rule(&rules_file, &path).map_err(|e| rule_error(&rules_file, &path, e)))
            .map(|_| "plugin installed (not tested with a live OpenCode)".into());
        report("OpenCode", result);
    } else {
        println!("  OpenCode: not found, skipped");
    }

    if tuft_sessions().is_dir() {
        let added = sync_tuft_sessions();
        println!("  Tuft: hook registered in {added} more sessions. The daemon adds it to new sessions.");
    }

    if home.join(".codex").is_dir() {
        println!("\nCodex CLI: run /hooks one time in Codex and approve the fullstop hook.");
    }
    println!("Agents that run load the hook in some seconds. If one does not, restart it.");
    let cfg = crate::cfg();
    let free = crate::free(&cfg);
    if free < cfg.block {
        println!(
            "\nWARNING: this disk has {} free, and the block limit is {}. Agent commands are blocked now.\n\
             Free some space, or lower the limit: `fullstop config block-gb <number>`.",
            crate::gb(free),
            crate::gb(cfg.block)
        );
    }
    println!("Change the limits: `fullstop config min-free-gb 5`.");
    Ok(())
}

pub fn uninstall() {
    let home = crate::home();
    report("daemon", uninstall_service(&home).map(|()| "service removed".into()));
    // Remove the periodic check before stopping the daemon, so that it cannot
    // restart a daemon that has no hooks or rules. Most machines have no
    // check: say something only when there was one.
    let _ = fs::remove_file(crate::detached_marker()); // the hook must not start it again either
    match uninstall_watchdog() {
        Ok(false) => {}
        result => report("watchdog", result.map(|_| "periodic check removed".into())),
    }
    // A daemon that does not belong to the service (started by hand, or left by an
    // older version after its restart on Windows) must stop too.
    let stopped = crate::stop_other_daemons();
    if stopped > 0 {
        println!("  daemon: stopped {stopped} daemon process(es)");
    }
    for h in harnesses("") {
        let dir = home.join(h.dir);
        let hook = match &h.hook {
            None => Ok(false),
            Some(hook) if hook.file == GROK_HOOK_FILE => remove_file(&dir.join(hook.file)),
            Some(hook) => {
                let file = dir.join(hook.file);
                let after = if h.name == CLAUDE_CODE { remove_hook(&file, AFTER_EVENT) } else { Ok(false) };
                after.and_then(|after| remove_hook(&file, hook.event).map(|before| before || after))
            }
        };
        let result = hook.and_then(|removed| {
            let rule = h.rules.map_or(Ok(false), |rules| remove_rule(&dir.join(rules)))?;
            Ok(if removed || rule { "removed" } else { "nothing to remove" }.to_string())
        });
        report(h.name, result);
    }
    let opencode = home.join(OPENCODE_DIR);
    let result = remove_file(&opencode.join("plugins/fullstop.js")).and_then(|removed| {
        let rule = remove_rule(&opencode.join("AGENTS.md"))?;
        Ok(if removed || rule { "removed" } else { "nothing to remove" }.to_string())
    });
    report("OpenCode", result);
    if let Ok(sessions) = fs::read_dir(tuft_sessions()) {
        let removed = sessions
            .flatten()
            .filter(|s| {
                let file = s.path().join("claude-config/settings.json");
                let after = remove_hook(&file, AFTER_EVENT) == Ok(true);
                remove_hook(&file, "PreToolUse") == Ok(true) || after
            })
            .count();
        println!("  Tuft: removed from {removed} sessions");
    }
    let _ = fs::remove_file(crate::config_file());
    let _ = fs::remove_file(crate::config_file().with_file_name("daemon.lock"));
    // The daemon logs: next to the binary on Windows, in the Logs folder on macOS.
    if let Ok(exe) = env::current_exe() {
        let _ = fs::remove_file(exe.with_file_name("fullstop.log"));
        let _ = fs::remove_file(exe.with_file_name("fullstop-old.exe")); // left by an update on Windows
    }
    let _ = fs::remove_file(home.join("Library/Logs/fullstop.log"));
    if let Ok(exe) = env::current_exe() {
        println!("\nThe binary stays. Delete it to finish: {}", exe.display());
    }
}

fn report(name: &str, result: Result<String, String>) {
    match result {
        Ok(state) => println!("  {name}: {state}"),
        Err(error) => println!("  {name}: FAILED. {error}"),
    }
}

fn write(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    // A settings file is possibly a symbolic link into a dotfiles repository.
    // Write the file that the link names, so that the link stays.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    // A write that fails halfway must not leave a truncated file: write a
    // temporary file in the same directory and rename it into place.
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let prefix = format!(".{name}.fullstop-tmp-");
    let temp = target.with_file_name(format!("{prefix}{}", std::process::id()));
    remove_old_temps(&target, &prefix);
    let replaced = write_temp(&temp, content, &target).and_then(|()| fs::rename(&temp, &target));
    let Err(error) = replaced else { return Ok(()) };
    let _ = fs::remove_file(&temp);
    // A full disk is the failure that the temporary file is for: stop, the file is intact.
    if matches!(error.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded) {
        return Err(failed(error));
    }
    // Other failures are about the directory, not the file: a directory that
    // is read-only, or a file that is a mount point of its own (a rename onto
    // it fails). Write the file in place, as before.
    fs::write(&target, content).map_err(failed)
}

/// Writes the temporary file with the permissions of the file that it replaces.
fn write_temp(temp: &Path, content: &str, target: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // Private from the start: the file has the full content before it gets
    // the permissions of the target.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temp)?;
    file.write_all(content.as_bytes())?;
    // A settings file that was private stays private. A new file gets the
    // usual permissions of a new file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::metadata(target).map_or_else(|_| fs::Permissions::from_mode(0o644), |meta| meta.permissions());
        file.set_permissions(permissions)?;
    }
    #[cfg(not(unix))]
    let _ = target;
    Ok(())
}

/// Removes the temporary files that a write left when its process was ended.
/// Only old ones: a new one is possibly the file of a write that runs now.
fn remove_old_temps(target: &Path, prefix: &str) {
    let Some(entries) = target.parent().and_then(|dir| fs::read_dir(dir).ok()) else { return };
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|time| time.elapsed().is_ok_and(|age| age.as_secs() > 60));
        if old && entry.file_name().to_string_lossy().starts_with(prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The error for a rule that install could not add, with the rule itself so
/// that the user can add it by hand instead of a bare FAILED line.
fn rule_error(file: &Path, exe: &str, error: String) -> String {
    format!("{error}\nAdd this to {} by hand:\n{}", file.display(), rule(exe))
}

/// The service did not start: finds the daemon that already runs, or starts
/// one detached. `service_error` is the reason the service did not start.
/// Returns the line for the install report.
fn ensure_daemon(exe: &Path, service_error: &str) -> Result<String, String> {
    if let Some(pid) = crate::running_daemon() {
        return Ok(format!("already running (pid {pid}). The service did not start: {service_error}"));
    }
    let by_hand = format!("Start it by hand: `{} watch`", exe.display());
    let mut child = spawn_detached(exe)
        .map_err(|spawn| format!("{service_error}. The daemon did not start detached either: {spawn}. {by_hand}"))?;
    let pid = child.id();
    // The spawn returned, but the daemon may end at once: give it a moment,
    // then ask the OS if the child is still there.
    std::thread::sleep(std::time::Duration::from_millis(500));
    match child.try_wait() {
        Ok(None) => Ok(format!(
            "started detached (pid {pid}). The service did not start: {service_error}"
        )),
        Ok(Some(status)) => Err(format!("{service_error}. The daemon started detached (pid {pid}) but ended at once ({status}). {by_hand}")),
        Err(e) => Err(format!("{service_error}. The daemon started detached (pid {pid}), but its state is not known: {e}")),
    }
}

/// Starts `fullstop watch` detached from this process, so that it keeps
/// running after the installer ends. Its log goes to fullstop.log next to the
/// binary, which `fullstop uninstall` removes.
pub fn spawn_detached(exe: &Path) -> Result<std::process::Child, String> {
    use std::process::Stdio;
    let log = exe.with_file_name("fullstop.log");
    let (out, err) = match fs::OpenOptions::new().create(true).append(true).open(&log) {
        Ok(file) => match file.try_clone() {
            Ok(clone) => (Stdio::from(file), Stdio::from(clone)),
            Err(_) => (Stdio::null(), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    let mut command = Command::new(exe);
    command.arg("watch").stdin(Stdio::null()).stdout(out).stderr(err);
    // Not the directory of the installer: the daemon would keep it in use.
    let home = crate::home();
    if home.is_dir() {
        command.current_dir(home);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new session, so the daemon survives the end of the installer and
        // has no controlling terminal.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console. `update::restart` keeps it that way when the daemon restarts.
        command.creation_flags(crate::freeze::DETACHED_PROCESS);
    }
    command.spawn().map_err(|e| format!("cannot start {} watch: {e}", exe.display()))
}

/// The comment that install writes above its cron entry, so that a reader of
/// the crontab knows where the entry comes from.
#[cfg(unix)]
const WATCHDOG_MARKER: &str = "# fullstop watchdog";

/// The cron entry that restarts the daemon when it is not running. The check
/// counts only this user's daemons, and the `[f]` keeps the pattern from
/// matching the cron line itself.
#[cfg(unix)]
fn watchdog_cron_line(exe: &Path) -> String {
    // cron reads a `%` as the end of the command, unless a backslash is before it.
    let path = |p: &Path| p.display().to_string().replace('%', "\\%");
    format!(
        "*/5 * * * * pgrep -u \"$(id -u)\" -f '[f]ullstop watch' >/dev/null 2>&1 || nohup \"{exe}\" watch >> \"{log}\" 2>&1 &",
        exe = path(exe),
        log = path(&exe.with_file_name("fullstop.log"))
    )
}

/// True for the marker and for each watchdog entry: a cron job with the
/// `pgrep` pattern of the entry. That includes an entry of an older version,
/// and one that the user added by hand from the README.
#[cfg(unix)]
fn is_watchdog_line(line: &str) -> bool {
    let line = line.trim();
    line == WATCHDOG_MARKER || (!line.starts_with('#') && line.contains("[f]ullstop watch"))
}

/// Adds the watchdog entry to a crontab text, in place of each entry that is
/// there. Returns the new text, or `None` when the crontab has this entry already.
#[cfg(unix)]
fn with_watchdog(crontab: &str, line: &str) -> Option<String> {
    let entries: Vec<&str> = crontab.lines().filter(|l| is_watchdog_line(l)).map(str::trim).collect();
    if entries == [WATCHDOG_MARKER, line] {
        return None;
    }
    let mut text = without_watchdog(crontab).unwrap_or_else(|| crontab.to_string());
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    Some(format!("{text}{WATCHDOG_MARKER}\n{line}\n"))
}

/// Removes the marker and each watchdog entry from a crontab text. All other
/// lines stay as they are. Returns the new text, or `None` when there is no entry.
#[cfg(unix)]
fn without_watchdog(crontab: &str) -> Option<String> {
    if !crontab.lines().any(is_watchdog_line) {
        return None;
    }
    Some(crontab.lines().filter(|l| !is_watchdog_line(l)).map(|l| format!("{l}\n")).collect())
}

/// Returns true when the file was there.
fn remove_file(path: &Path) -> Result<bool, String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

fn backup(path: &Path) -> String {
    format!("{}.fullstop-bak", path.display())
}

fn parse(path: &Path, text: &str) -> Result<Value, String> {
    // PowerShell 5.1 writes a byte order mark at the start of a UTF-8 file.
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("cannot parse {}: {e}. File not changed", path.display()))
}

/// Adds the hook entry to a JSON settings file and keeps all other settings.
fn add_hook(path: &Path, event: &str, entry: Value) -> Result<&'static str, String> {
    let bad = || format!("{} has a structure that fullstop does not know. File not changed", path.display());
    let mut root: Value = match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => parse(path, &text)?,
        _ => json!({}),
    };
    let object = root.as_object_mut().ok_or_else(bad)?;
    if event == "preToolUse" {
        object.entry("version").or_insert(json!(1)); // Cursor requires a version field
    }
    let hooks = object.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(bad)?;
    let list = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut().ok_or_else(bad)?;
    if list.iter().any(|e| e.to_string().contains("fullstop")) {
        return Ok("hook already registered");
    }
    list.push(entry);
    if path.exists() && !Path::new(&backup(path)).exists() {
        let backup = backup(path); // one backup: the file as it was before the first change
        fs::copy(path, &backup).map_err(|e| format!("cannot write the backup {backup}: {e}. File not changed"))?;
    }
    write(path, &(serde_json::to_string_pretty(&root).unwrap() + "\n"))?;
    Ok("hook registered")
}

/// Removes the fullstop entries from a JSON settings file. Returns true when it changed the file.
fn remove_hook(path: &Path, event: &str) -> Result<bool, String> {
    let Ok(text) = fs::read_to_string(path) else { return Ok(false) };
    let mut root = parse(path, &text)?;
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else { return Ok(false) };
    let Some(list) = hooks.get_mut(event).and_then(Value::as_array_mut) else { return Ok(false) };
    let before = list.len();
    list.retain(|e| !e.to_string().contains("fullstop"));
    if list.len() == before {
        return Ok(false);
    }
    if list.is_empty() {
        hooks.shift_remove(event);
        if hooks.is_empty() {
            root.as_object_mut().unwrap().shift_remove("hooks");
        }
    }
    let _ = fs::remove_file(backup(path));
    if root.as_object().is_some_and(|object| object.is_empty()) {
        return remove_file(path); // install created this file
    }
    write(path, &(serde_json::to_string_pretty(&root).unwrap() + "\n"))?;
    Ok(true)
}

/// Returns true when it changed the file.
fn add_rule(path: &Path, exe: &str) -> Result<bool, String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let rule = rule(exe);
    if text.contains(&rule) {
        return Ok(false);
    }
    let text = without_rule(&text).unwrap_or(text); // replace the rule of an older version
    let blank_line = if text.is_empty() { "" } else { "\n" };
    write(path, &format!("{text}{blank_line}{rule}")).map(|()| true)
}

/// The text with the fullstop rule removed. None when the text has no rule.
fn without_rule(text: &str) -> Option<String> {
    let start = text.find(RULE_START)?;
    let end = text[start..].find(RULE_END)?;
    let before = &text[..start];
    let before = before.strip_suffix('\n').unwrap_or(before); // the blank line that install added
    Some(format!("{before}{}", &text[start + end + RULE_END.len()..]))
}

fn remove_rule(path: &Path) -> Result<bool, String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let Some(rest) = without_rule(&text) else { return Ok(false) };
    if rest.trim().is_empty() {
        return remove_file(path); // install created this file
    }
    write(path, &rest).map(|()| true)
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(program).args(args).output().map_err(|e| format!("cannot run {program}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!("`{program} {}` failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
}

/// What `crontab -l` found. `Missing` and `Empty` differ: with no `crontab`
/// program there is no check to set up, while an empty crontab takes one.
#[cfg(unix)]
enum Crontab {
    Missing,
    Empty,
    Present(String),
}

/// The user's crontab. Other failures are errors: overwriting a crontab that
/// could not be read would delete the user's jobs.
#[cfg(unix)]
fn read_crontab() -> Result<Crontab, String> {
    // LC_ALL=C: the "no crontab" message must be the English one.
    let out = match Command::new("crontab").arg("-l").env("LC_ALL", "C").output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Crontab::Missing),
        Err(e) => return Err(format!("cannot run crontab: {e}")),
    };
    if out.status.success() {
        // Not a lossy conversion: the text goes back into the crontab, and a
        // replaced byte would change a job of the user.
        return String::from_utf8(out.stdout)
            .map(Crontab::Present)
            .map_err(|_| "the crontab is not valid UTF-8, so it was not changed".into());
    }
    let error = String::from_utf8_lossy(&out.stderr);
    if error.contains("no crontab") {
        return Ok(Crontab::Empty);
    }
    Err(format!("`crontab -l` failed: {}", error.trim()))
}

/// The fix when there is no `crontab` program: install cron, then run
/// `fullstop install` again so that it sets the check up.
#[cfg(unix)]
fn no_crontab_program() -> String {
    if cfg!(target_os = "macos") {
        "there is no `crontab` program on this machine; cron comes with macOS, so check that it has not been removed, then run `fullstop install` again".to_string()
    } else {
        "there is no `crontab` program on this machine; install the `cron` package with your system package manager (for example `apt-get install cron` on Debian/Ubuntu) and run `fullstop install` again".to_string()
    }
}

#[cfg(unix)]
fn write_crontab(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                no_crontab_program()
            } else {
                format!("cannot run crontab: {e}")
            }
        })?;
    // The input closes when `stdin` is dropped here, so crontab can end.
    let written = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(text.as_bytes()));
    let out = child.wait_with_output().map_err(|e| format!("cannot run crontab: {e}"))?;
    if out.status.success() {
        return written.map_err(|e| format!("cannot write the crontab: {e}"));
    }
    Err(format!("`crontab -` failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

/// True when a cron daemon runs. Without one, a cron entry has no effect.
/// macOS starts cron by itself when a crontab is there, so only Linux can tell.
#[cfg(unix)]
fn cron_runs(procs: &[crate::Proc]) -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    let is_cron = |text: &String| ["cron", "crond", "fcron"].contains(&crate::stem(text).as_str());
    // BusyBox runs it as `busybox crond`: look at the arguments too.
    procs.iter().any(|p| is_cron(&p.name) || p.cmd.iter().take(2).any(is_cron))
}

const PLIST: &str = "Library/LaunchAgents/dev.fullstop.plist";
const UNIT: &str = ".config/systemd/user/fullstop.service";

fn install_service(exe: &Path, home: &Path) -> Result<(), String> {
    let exe = exe.display().to_string();
    if cfg!(target_os = "macos") {
        let plist = home.join(PLIST);
        let xml = |s: String| s.replace('&', "&amp;").replace('<', "&lt;");
        let xml_exe = xml(exe.clone());
        let xml_log = xml(home.join("Library/Logs/fullstop.log").display().to_string());
        write(
            &plist,
            &format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.fullstop</string>
  <key>ProgramArguments</key><array><string>{xml_exe}</string><string>watch</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{xml_log}</string>
</dict></plist>
"#
            ),
        )?;
        let plist = plist.display().to_string();
        let _ = run("launchctl", &["unload", &plist]); // not loaded on the first install
        run("launchctl", &["load", "-w", &plist])
    } else if cfg!(windows) {
        // The task comes from XML, because the plain `schtasks /Create` options give
        // a task that stops after 72 hours and that does not run on battery power.
        let xml = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;");
        let user = format!("{}\\{}", env::var("USERDOMAIN").unwrap_or_default(), env::var("USERNAME").unwrap_or_default());
        let task = format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>fullstop disk guard</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>StopExisting</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author"><Exec><Command>{command}</Command><Arguments>watch --service</Arguments></Exec></Actions>
</Task>
"#,
            user = xml(&user),
            command = xml(&exe)
        );
        // schtasks reads the file as UTF-16 with a byte order mark.
        let file = env::temp_dir().join("fullstop-task.xml");
        let bytes: Vec<u8> = std::iter::once(0xfeff).chain(task.encode_utf16()).flat_map(u16::to_le_bytes).collect();
        fs::write(&file, bytes).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        let created = run("schtasks", &["/Create", "/F", "/TN", "fullstop", "/XML", &file.display().to_string()]);
        let _ = fs::remove_file(&file);
        // If this Windows version refuses the XML, a plain task is better than no task.
        let action = format!("\"{exe}\" watch --service");
        created
            .or_else(|_| run("schtasks", &["/Create", "/F", "/TN", "fullstop", "/SC", "ONLOGON", "/TR", &action]))
            .and_then(|()| run("schtasks", &["/Run", "/TN", "fullstop"]))
    } else {
        let unit = format!(
            "[Unit]\nDescription=fullstop\n\n[Service]\nExecStart=\"{exe}\" watch\nExecStopPost=\"{exe}\" resume\n\
             Restart=always\n\n[Install]\nWantedBy=default.target\n"
        );
        write(&home.join(UNIT), &unit)?;
        run("systemctl", &["--user", "daemon-reload"])
            .and_then(|()| run("systemctl", &["--user", "enable", "fullstop"]))
            .and_then(|()| run("systemctl", &["--user", "restart", "fullstop"]))
            ?;
        // Headless machines: keep the user service alive with no login session.
        let _ = run("loginctl", &["enable-linger"]);
        Ok(())
    }
}

/// Stop errors are ignored: the service is possibly not installed.
fn uninstall_service(home: &Path) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let plist = home.join(PLIST);
        let _ = run("launchctl", &["unload", &plist.display().to_string()]);
        remove_file(&plist).map(|_| ())
    } else if cfg!(windows) {
        let _ = run("schtasks", &["/End", "/TN", "fullstop"]);
        let _ = run("schtasks", &["/Delete", "/F", "/TN", "fullstop"]);
        Ok(())
    } else {
        let _ = run("systemctl", &["--user", "disable", "--now", "fullstop"]);
        let removed = remove_file(&home.join(UNIT));
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        removed.map(|_| ())
    }
}

/// Sets up the check that restarts the daemon every 5 minutes when it is
/// down. On Linux and macOS that is a cron entry; on Windows there is no
/// cron, so the check is not set up automatically there. Returns the
/// sentence for the install report.
fn install_watchdog(exe: &Path) -> Result<String, String> {
    #[cfg(unix)]
    {
        let line = watchdog_cron_line(exe);
        let crontab = match read_crontab()? {
            Crontab::Missing => return Err(no_crontab_program()),
            Crontab::Empty => String::new(),
            Crontab::Present(text) => text,
        };
        if let Some(next) = with_watchdog(&crontab, &line) {
            write_crontab(&next)?;
        }
        Ok(if cron_runs(&crate::snapshot()) {
            "A cron entry checks every 5 minutes and restarts the daemon when it is down".into()
        } else {
            "A cron entry restarts the daemon when it is down, but no cron daemon runs on this machine now: \
             the entry has no effect until cron runs, and the daemon does not start again at login"
                .into()
        })
    }
    #[cfg(not(unix))]
    {
        let _ = exe;
        Err("the periodic check is not set up automatically on Windows yet".into())
    }
}

/// Removes the check that install set up. Returns true when there was one.
fn uninstall_watchdog() -> Result<bool, String> {
    #[cfg(unix)]
    {
        // A crontab that cannot be read has no entry of install: install reads it first.
        let Ok(Crontab::Present(crontab)) = read_crontab() else { return Ok(false) };
        match without_watchdog(&crontab) {
            None => Ok(false),
            Some(next) => write_crontab(&next).map(|()| true),
        }
    }
    #[cfg(not(unix))]
    {
        Ok(false)
    }
}

/// The `watchdog:` line that `fullstop status` prints for a daemon that
/// install started detached. On a machine where a service restarts the daemon
/// there is no entry on purpose, and `status` prints no line.
#[cfg(unix)]
fn watchdog_line(crontab: &Crontab, cron_runs: bool) -> String {
    let text = match crontab {
        Crontab::Missing => return "watchdog: no `crontab` program on this machine, so no periodic check is set up".to_string(),
        Crontab::Empty => return NO_CRON_ENTRY.to_string(),
        Crontab::Present(text) => text,
    };
    // The marker alone is no entry: it is the comment above one. Any other
    // watchdog line is the entry: install replaces it on re-install, so
    // status counts it the same way, whatever binary it names.
    let has_entry = text.lines().any(|l| is_watchdog_line(l) && !l.trim_start().starts_with('#'));
    if !has_entry {
        return NO_CRON_ENTRY.to_string();
    }
    if cron_runs {
        "watchdog: a cron entry checks every 5 minutes and restarts the daemon when it is down".to_string()
    } else {
        "watchdog: a cron entry exists, but no cron daemon runs, so it has no effect until cron runs".to_string()
    }
}

#[cfg(unix)]
const NO_CRON_ENTRY: &str = "watchdog: no cron entry. Run `fullstop install` to add it";

/// The `watchdog:` line for `fullstop status`, or `None` on Windows, where
/// the check is not set up automatically. `procs` is the process list.
pub fn watchdog_state(procs: &[crate::Proc]) -> Option<String> {
    #[cfg(unix)]
    {
        let line = match read_crontab() {
            Ok(crontab) => watchdog_line(&crontab, cron_runs(procs)),
            Err(error) => format!("watchdog: the crontab could not be read ({error})"),
        };
        Some(line)
    }
    #[cfg(not(unix))]
    {
        let _ = procs;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_and_rule_round_trip() {
        let dir = env::temp_dir().join(format!("fullstop-test-{}", std::process::id()));
        let file = dir.join("settings.json");
        let original = r#"{"model": "x", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": []}]}}"#;
        write(&file, original).unwrap();
        let entry = json!({"matcher": "*", "hooks": [{"type": "command", "command": "/bin/fullstop hook"}]});

        assert_eq!(add_hook(&file, "PreToolUse", entry.clone()), Ok("hook registered"));
        assert_eq!(add_hook(&file, "PreToolUse", entry.clone()), Ok("hook already registered"));
        let root = parse(&file, &fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(root["model"], "x");
        assert_eq!(root["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);

        // Uninstall gives back the settings of the user.
        assert_eq!(remove_hook(&file, "PreToolUse"), Ok(true));
        assert_eq!(remove_hook(&file, "PreToolUse"), Ok(false));
        let restored = parse(&file, &fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(restored, parse(&file, original).unwrap());

        // A file that install created has no content left after uninstall.
        let own = dir.join("hooks.json");
        add_hook(&own, "PreToolUse", entry).unwrap();
        remove_hook(&own, "PreToolUse").unwrap();
        assert!(!own.exists());

        write(&file, "{ not json").unwrap();
        assert!(add_hook(&file, "PreToolUse", json!({})).is_err());
        assert!(remove_hook(&file, "PreToolUse").is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json", "a bad file must stay as it is");

        let rules = dir.join("AGENTS.md");
        write(&rules, "# Mine\n").unwrap();
        // A rule of an older version is replaced, not added a second time.
        write(&rules, &format!("# Mine\n\n{RULE_START}\nOld text, {RULE_END}")).unwrap();
        assert_eq!(add_rule(&rules, "/bin/fullstop"), Ok(true));
        assert_eq!(add_rule(&rules, "/bin/fullstop"), Ok(false));
        assert_eq!(fs::read_to_string(&rules).unwrap().matches(RULE_START).count(), 1);
        assert!(!fs::read_to_string(&rules).unwrap().contains("Old text"));
        assert_eq!(fs::read_to_string(&rules).unwrap().matches("/bin/fullstop status").count(), 1);
        assert_eq!(remove_rule(&rules), Ok(true));
        assert_eq!(fs::read_to_string(&rules).unwrap(), "# Mine\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_replaces_atomically_and_keeps_permissions() {
        let dir = env::temp_dir().join(format!("fullstop-write-{}", std::process::id()));
        let file = dir.join("notes.md");
        write(&file, "old\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        write(&file, "new\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // No temporary file is left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_keeps_a_symbolic_link_and_falls_back_to_a_write_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = env::temp_dir().join(format!("fullstop-link-{}", std::process::id()));
        let real = dir.join("dotfiles/settings.json");
        let link = dir.join("home/settings.json");
        write(&real, "old\n").unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write(&link, "new\n").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link must stay a link");
        assert_eq!(fs::read_to_string(&real).unwrap(), "new\n");

        // A directory that is read-only has no room for the temporary file:
        // the file itself is still writable, so the write goes in place.
        let locked = real.parent().unwrap();
        fs::set_permissions(locked, fs::Permissions::from_mode(0o555)).unwrap();
        let result = write(&real, "in place\n");
        fs::set_permissions(locked, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(fs::read_to_string(&real).unwrap(), "in place\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rule_error_prints_the_rule() {
        let error = rule_error(
            Path::new("/home/x/AGENTS.md"),
            "/bin/fullstop",
            "cannot write /home/x/AGENTS.md: Operation not permitted (os error 1)".into(),
        );
        assert!(error.contains("Add this to /home/x/AGENTS.md by hand:"));
        assert!(error.contains("/bin/fullstop status"));
        assert!(error.contains("## fullstop\n"));
    }

    #[cfg(unix)]
    #[test]
    fn watchdog_cron_entry_round_trip() {
        let exe = Path::new("/home/x/.local/bin/fullstop");
        let line = watchdog_cron_line(exe);
        assert!(line.starts_with("*/5 * * * * pgrep -u \"$(id -u)\" -f '[f]ullstop watch'"));
        assert!(line.contains("\"/home/x/.local/bin/fullstop\" watch"));
        assert!(line.contains(">> \"/home/x/.local/bin/fullstop.log\" 2>&1 &"));
        // cron ends the command at a `%` that has no backslash.
        assert!(watchdog_cron_line(Path::new("/opt/100%/fullstop")).contains("\"/opt/100\\%/fullstop\" watch"));

        // No entry yet: it is appended with its marker.
        let next = with_watchdog("", &line).unwrap();
        assert_eq!(next, format!("{WATCHDOG_MARKER}\n{line}\n"));
        // Already there: nothing changes.
        assert_eq!(with_watchdog(&next, &line), None);
        // The binary moved: the entry is updated, not duplicated.
        let moved = watchdog_cron_line(Path::new("/opt/fullstop"));
        let updated = with_watchdog(&next, &moved).unwrap();
        assert_eq!(updated, format!("{WATCHDOG_MARKER}\n{moved}\n"));
        // A job of the user is kept, also when the crontab has no last newline.
        let kept = "0 0 * * * /usr/bin/backup";
        let appended = with_watchdog(kept, &line).unwrap();
        assert_eq!(appended, format!("{kept}\n{WATCHDOG_MARKER}\n{line}\n"));
        // A line that the user put between the marker and the entry is kept,
        // and no old entry stays.
        let edited = format!("{WATCHDOG_MARKER}\n{kept}\n{moved}\n");
        assert_eq!(with_watchdog(&edited, &line).unwrap(), format!("{kept}\n{WATCHDOG_MARKER}\n{line}\n"));
        assert_eq!(without_watchdog(&edited).unwrap(), format!("{kept}\n"));
        // An entry that the user added by hand, with no marker, is an entry too.
        let by_hand = format!("{kept}\n{line}\n");
        assert_eq!(with_watchdog(&by_hand, &line).unwrap(), format!("{kept}\n{WATCHDOG_MARKER}\n{line}\n"));
        assert_eq!(without_watchdog(&by_hand).unwrap(), format!("{kept}\n"));
        // A comment of the user that names the pattern is not an entry.
        assert_eq!(without_watchdog("# see '[f]ullstop watch' in the README\n"), None);
        // Uninstall removes the marker and the entry, and nothing else.
        let removed = without_watchdog(&format!("{kept}\n{next}")).unwrap();
        assert_eq!(removed, format!("{kept}\n"));
        assert_eq!(without_watchdog(&removed), None);
        // The entry alone: the crontab is empty after uninstall.
        assert_eq!(without_watchdog(&next).unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn watchdog_state_line() {
        // No crontab program at all, and a crontab with no entry.
        assert_eq!(
            watchdog_line(&Crontab::Missing, true),
            "watchdog: no `crontab` program on this machine, so no periodic check is set up"
        );
        assert_eq!(watchdog_line(&Crontab::Empty, true), NO_CRON_ENTRY);
        assert_eq!(
            watchdog_line(&Crontab::Present("0 5 * * * backup\n".into()), true),
            NO_CRON_ENTRY
        );
        // The marker alone is no entry.
        assert_eq!(
            watchdog_line(&Crontab::Present(format!("{WATCHDOG_MARKER}\n")), true),
            NO_CRON_ENTRY
        );
        // The entry, with cron running and without.
        let exe = Path::new("/home/user/.local/bin/fullstop");
        let present = Crontab::Present(format!("{WATCHDOG_MARKER}\n{}\n", watchdog_cron_line(exe)));
        assert_eq!(
            watchdog_line(&present, true),
            "watchdog: a cron entry checks every 5 minutes and restarts the daemon when it is down"
        );
        assert_eq!(
            watchdog_line(&present, false),
            "watchdog: a cron entry exists, but no cron daemon runs, so it has no effect until cron runs"
        );
    }
}
