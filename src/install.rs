//! `diskguard install`: starts the daemon as a service and registers the hook
//! in each agent harness that is present on this machine. Safe to run again.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::{env, fs};

const RULE: &str = "\n## diskguard\n\n\
If a command hangs, times out, or is blocked by diskguard, run `diskguard status`.\n\
If it reports LOW DISK, delete the suggested paths, then try the command again.\n";
const OPENCODE_PLUGIN: &str = include_str!("../contrib/opencode-diskguard.js");

pub fn install(with_service: bool) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find the diskguard binary: {e}"))?;
    let home = crate::home();
    // ponytail: forward slashes, because Claude Code on Windows runs hooks in Git Bash.
    // A path with spaces is quoted, which PowerShell hosts do not run. Add a
    // `commandWindows` variant if that occurs.
    let path = exe.to_string_lossy().replace('\\', "/");
    let hook = if path.contains(' ') { format!("\"{path}\" hook") } else { format!("{path} hook") };

    if with_service {
        report("daemon", install_service(&exe, &home).map(|()| "started, and it starts again at login".into()));
    }

    let nested = |matcher: Option<&str>, extra: Value| {
        let mut command = json!({"type": "command", "command": hook});
        command.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        let mut entry = json!({"hooks": [command]});
        if let Some(matcher) = matcher {
            entry["matcher"] = json!(matcher);
        }
        entry
    };
    // (name, harness directory, hook file, event, hook entry, instruction file)
    let harnesses = [
        ("Claude Code", ".claude", "settings.json", "PreToolUse", nested(Some("*"), json!({})), Some("CLAUDE.md")),
        ("Codex CLI", ".codex", "hooks.json", "PreToolUse", nested(Some("*"), json!({})), Some("AGENTS.md")),
        (
            "Gemini CLI",
            ".gemini",
            "settings.json",
            "BeforeTool",
            nested(Some("run_shell_command"), json!({"name": "diskguard", "timeout": 5000})),
            Some("GEMINI.md"),
        ),
        ("Grok Build", ".grok", "hooks/diskguard.json", "PreToolUse", nested(Some("Bash"), json!({"timeout": 15})), None),
        ("Cursor", ".cursor", "hooks.json", "preToolUse", json!({"command": hook, "matcher": "Shell"}), None),
    ];
    for (name, dir, file, event, entry, rules) in harnesses {
        let dir = home.join(dir);
        if !dir.is_dir() {
            println!("  {name}: not found, skipped");
            continue;
        }
        let result = add_hook(&dir.join(file), event, entry).and_then(|state| {
            if let Some(rules) = rules {
                add_rule(&dir.join(rules))?;
            }
            Ok(state.to_string())
        });
        report(name, result);
    }

    let opencode = home.join(".config/opencode");
    if opencode.is_dir() {
        let plugin = OPENCODE_PLUGIN.replace("spawnSync(\"diskguard\"", &format!("spawnSync({}", json!(path)));
        let result = write(&opencode.join("plugins/diskguard.js"), &plugin)
            .and_then(|()| add_rule(&opencode.join("AGENTS.md")))
            .map(|()| "plugin installed (not tested with a live OpenCode)".into());
        report("OpenCode", result);
    } else {
        println!("  OpenCode: not found, skipped");
    }

    if home.join(".codex").is_dir() {
        println!("\nCodex CLI: run /hooks one time in Codex and approve the diskguard hook.");
    }
    println!("Restart agents that are running, so that they load the hook.");
    Ok(())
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

/// Adds the hook entry to a JSON settings file and keeps all other settings.
fn add_hook(path: &Path, event: &str, entry: Value) -> Result<&'static str, String> {
    let bad = || format!("{} has a structure that diskguard does not know. File not changed", path.display());
    let mut root: Value = match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .map_err(|e| format!("cannot parse {}: {e}. File not changed", path.display()))?,
        _ => json!({}),
    };
    let object = root.as_object_mut().ok_or_else(bad)?;
    if event == "preToolUse" {
        object.entry("version").or_insert(json!(1)); // Cursor requires a version field
    }
    let hooks = object.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(bad)?;
    let list = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut().ok_or_else(bad)?;
    if list.iter().any(|e| e.to_string().contains("diskguard")) {
        return Ok("hook already registered");
    }
    list.push(entry);
    if path.exists() {
        let backup = format!("{}.diskguard-bak", path.display());
        fs::copy(path, &backup).map_err(|e| format!("cannot write the backup {backup}: {e}. File not changed"))?;
    }
    write(path, &(serde_json::to_string_pretty(&root).unwrap() + "\n"))?;
    Ok("hook registered")
}

fn add_rule(path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    if text.contains("diskguard status") {
        return Ok(());
    }
    write(path, &(text + RULE))
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(program).args(args).output().map_err(|e| format!("cannot run {program}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!("`{program} {}` failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
}

fn install_service(exe: &Path, home: &Path) -> Result<(), String> {
    let exe = exe.display().to_string();
    let manual = |e: String| format!("{e}. Start it by hand: `{exe} watch`");
    if cfg!(target_os = "macos") {
        let plist = home.join("Library/LaunchAgents/dev.diskguard.plist");
        let xml_exe = exe.replace('&', "&amp;").replace('<', "&lt;");
        write(
            &plist,
            &format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.diskguard</string>
  <key>ProgramArguments</key><array><string>{xml_exe}</string><string>watch</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
"#
            ),
        )?;
        let plist = plist.display().to_string();
        let _ = run("launchctl", &["unload", &plist]); // not loaded on the first install
        run("launchctl", &["load", "-w", &plist]).map_err(manual)
    } else if cfg!(windows) {
        // ponytail: schtasks stops a task after 72 hours by default. Register the
        // task from XML with ExecutionTimeLimit PT0S if machines stay up longer.
        let action = format!("\"{exe}\" watch");
        run("schtasks", &["/Create", "/F", "/TN", "diskguard", "/SC", "ONLOGON", "/TR", &action])
            .and_then(|()| run("schtasks", &["/Run", "/TN", "diskguard"]))
            .map_err(manual)
    } else {
        let unit = format!(
            "[Unit]\nDescription=diskguard\n\n[Service]\nExecStart=\"{exe}\" watch\nExecStopPost=\"{exe}\" resume\n\
             Restart=always\n\n[Install]\nWantedBy=default.target\n"
        );
        write(&home.join(".config/systemd/user/diskguard.service"), &unit)?;
        run("systemctl", &["--user", "daemon-reload"])
            .and_then(|()| run("systemctl", &["--user", "enable", "diskguard"]))
            .and_then(|()| run("systemctl", &["--user", "restart", "diskguard"]))
            .map_err(manual)?;
        // Headless machines: keep the user service alive with no login session.
        let _ = run("loginctl", &["enable-linger"]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_hook_keeps_settings_and_runs_one_time() {
        let dir = env::temp_dir().join(format!("diskguard-test-{}", std::process::id()));
        let file = dir.join("settings.json");
        write(&file, r#"{"model": "x", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": []}]}}"#).unwrap();
        let entry = json!({"matcher": "*", "hooks": [{"type": "command", "command": "/bin/diskguard hook"}]});

        assert_eq!(add_hook(&file, "PreToolUse", entry.clone()), Ok("hook registered"));
        assert_eq!(add_hook(&file, "PreToolUse", entry), Ok("hook already registered"));
        let root: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(root["model"], "x");
        assert_eq!(root["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);

        write(&file, "{ not json").unwrap();
        assert!(add_hook(&file, "PreToolUse", json!({})).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json", "a bad file must stay as it is");
        fs::remove_dir_all(dir).unwrap();
    }
}
