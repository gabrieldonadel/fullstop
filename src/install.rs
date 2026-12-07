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
    hook_file: &'static str,
    event: &'static str,
    entry: Value,
    rules: Option<&'static str>,
}

fn harnesses(hook: &str) -> [Harness; 5] {
    let nested = |matcher: &str, extra: Value| {
        let mut command = json!({"type": "command", "command": hook});
        command.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        json!({"matcher": matcher, "hooks": [command]})
    };
    let harness = |name, dir, hook_file, event, entry, rules| Harness { name, dir, hook_file, event, entry, rules };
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

/// Muse has no PreToolUse hook file, so there is no hook to register.
/// The daemon freezes its shells (see DEFAULT_AGENTS in main.rs), and the
/// rule in ~/AGENTS.md tells Muse to run `fullstop status` when a command
/// hangs, times out, or is blocked. Muse is detected by its instruction
/// file, with SOUL.md as a fallback marker for a home that keeps Muse's
/// files but has no AGENTS.md yet.
fn install_muse(home: &Path, exe: &str) -> Result<String, String> {
    if !home.join("AGENTS.md").exists() && !home.join("SOUL.md").exists() {
        return Ok("not found, skipped".into());
    }
    add_rule(&home.join("AGENTS.md"), exe)?;
    Ok("rule added to ~/AGENTS.md (no pre-tool hook: Muse has no hook file; daemon freeze + rule apply)".into())
}

fn uninstall_muse(home: &Path) -> Result<String, String> {
    let removed = remove_rule(&home.join("AGENTS.md"))?;
    Ok(if removed { "removed".into() } else { "nothing to remove".into() })
}

pub fn install(with_service: bool) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find the fullstop binary: {e}"))?;
    let home = crate::home();
    let (path, hook) = hook_command()?;

    if with_service {
        report("daemon", install_service(&exe, &home).map(|()| "started, and it starts again at login".into()));
    }
    for h in harnesses(&hook) {
        let dir = home.join(h.dir);
        if !dir.is_dir() {
            println!("  {}: not found, skipped", h.name);
            continue;
        }
        let result = add_hook(&dir.join(h.hook_file), h.event, h.entry.clone()).and_then(|state| {
            let mut state = state;
            if h.name == CLAUDE_CODE && add_hook(&dir.join(h.hook_file), AFTER_EVENT, h.entry)? == "hook registered" {
                state = "hook registered";
            }
            if let Some(rules) = h.rules {
                add_rule(&dir.join(rules), &path)?;
            }
            Ok(state.to_string())
        });
        report(h.name, result);
    }
    report("Muse", install_muse(&home, &path));
    let opencode = home.join(OPENCODE_DIR);
    if opencode.is_dir() {
        let plugin = OPENCODE_PLUGIN.replace("spawnSync(\"fullstop\"", &format!("spawnSync({}", json!(path)));
        let result = write(&opencode.join("plugins/fullstop.js"), &plugin)
            .and_then(|()| add_rule(&opencode.join("AGENTS.md"), &path))
            .map(|()| "plugin installed (not tested with a live OpenCode)".into());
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
    // A daemon that does not belong to the service (started by hand, or left by an
    // older version after its restart on Windows) must stop too.
    let stopped = crate::stop_other_daemons();
    if stopped > 0 {
        println!("  daemon: stopped {stopped} daemon process(es)");
    }
    for h in harnesses("") {
        let dir = home.join(h.dir);
        let file = dir.join(h.hook_file);
        let hook = if h.hook_file == GROK_HOOK_FILE {
            remove_file(&file)
        } else {
            let after = if h.name == CLAUDE_CODE { remove_hook(&file, AFTER_EVENT) } else { Ok(false) };
            after.and_then(|after| remove_hook(&file, h.event).map(|before| before || after))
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
    report("Muse", uninstall_muse(&home));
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
    fs::write(path, content).map_err(|e| format!("cannot write {}: {e}", path.display()))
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

fn add_rule(path: &Path, exe: &str) -> Result<(), String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let rule = rule(exe);
    if text.contains(&rule) {
        return Ok(());
    }
    let text = without_rule(&text).unwrap_or(text); // replace the rule of an older version
    let blank_line = if text.is_empty() { "" } else { "\n" };
    write(path, &format!("{text}{blank_line}{rule}"))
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

const PLIST: &str = "Library/LaunchAgents/dev.fullstop.plist";
const UNIT: &str = ".config/systemd/user/fullstop.service";

fn install_service(exe: &Path, home: &Path) -> Result<(), String> {
    let exe = exe.display().to_string();
    let manual = |e: String| format!("{e}. Start it by hand: `{exe} watch`");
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
        run("launchctl", &["load", "-w", &plist]).map_err(manual)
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
            .map_err(manual)
    } else {
        let unit = format!(
            "[Unit]\nDescription=fullstop\n\n[Service]\nExecStart=\"{exe}\" watch\nExecStopPost=\"{exe}\" resume\n\
             Restart=always\n\n[Install]\nWantedBy=default.target\n"
        );
        write(&home.join(UNIT), &unit)?;
        run("systemctl", &["--user", "daemon-reload"])
            .and_then(|()| run("systemctl", &["--user", "enable", "fullstop"]))
            .and_then(|()| run("systemctl", &["--user", "restart", "fullstop"]))
            .map_err(manual)?;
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
        add_rule(&rules, "/bin/fullstop").unwrap();
        add_rule(&rules, "/bin/fullstop").unwrap();
        assert_eq!(fs::read_to_string(&rules).unwrap().matches(RULE_START).count(), 1);
        assert!(!fs::read_to_string(&rules).unwrap().contains("Old text"));
        assert_eq!(fs::read_to_string(&rules).unwrap().matches("/bin/fullstop status").count(), 1);
        assert_eq!(remove_rule(&rules), Ok(true));
        assert_eq!(fs::read_to_string(&rules).unwrap(), "# Mine\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn muse_rule_round_trip() {
        let dir = env::temp_dir().join(format!("fullstop-muse-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // No Muse marker: nothing happens and no file is created.
        assert_eq!(install_muse(&dir, "/bin/fullstop").unwrap(), "not found, skipped");
        assert!(!dir.join("AGENTS.md").exists());

        // SOUL.md marks a Muse home; install creates AGENTS.md with only the rule.
        write(&dir.join("SOUL.md"), "# Muse\n").unwrap();
        let state = install_muse(&dir, "/bin/fullstop").unwrap();
        assert!(state.contains("rule added to ~/AGENTS.md"), "{state}");
        assert!(state.contains("no pre-tool hook"), "{state}");
        let text = fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(text.contains("/bin/fullstop status"));
        // Installing again adds no second rule.
        install_muse(&dir, "/bin/fullstop").unwrap();
        assert_eq!(fs::read_to_string(dir.join("AGENTS.md")).unwrap().matches(RULE_START).count(), 1);

        // Uninstall removes the file install created.
        assert_eq!(uninstall_muse(&dir).unwrap(), "removed");
        assert!(!dir.join("AGENTS.md").exists());
        assert_eq!(uninstall_muse(&dir).unwrap(), "nothing to remove");

        // A pre-existing AGENTS.md keeps its own content after uninstall.
        write(&dir.join("AGENTS.md"), "# Mine\n").unwrap();
        install_muse(&dir, "/bin/fullstop").unwrap();
        assert_eq!(uninstall_muse(&dir).unwrap(), "removed");
        assert_eq!(fs::read_to_string(dir.join("AGENTS.md")).unwrap(), "# Mine\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
