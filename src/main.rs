mod freeze;
mod install;
mod update;

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use std::{env, fs};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

const GB: u64 = 1 << 30;
const USAGE: &str = "usage: fullstop <install [--no-service] | uninstall | config | update | watch | status | resume | hook>

  install    Sets up everything: starts the daemon and registers the hook in each agent.
  uninstall  Removes the daemon, the hooks, the rules and the settings.
  config     Shows the settings. `fullstop config min-free-gb 20` changes one setting.
  update     Installs the latest release now. The daemon also does this one time each day.
  watch    Daemon. Freezes the child processes of agents when free space is low.
  status   Prints the free space and the suggested deletions.
  resume   Resumes all child processes of agents (use after a daemon crash).
  hook     Pre-tool hook for agent harnesses. Blocks commands while space is low.

settings (an environment variable such as FULLSTOP_MIN_FREE_GB has priority):
  block-gb       block new commands below this free space (default: min-free-gb + 5)
  min-free-gb    freeze running commands below this free space (default 10)
  resume-gb      resume at this free space (default: min-free-gb + 2)
  interval-secs  poll interval of the daemon (default 5)
  path           a path on the disk to guard (default: home directory)
  agents         comma-separated agent process names
  auto-update    on or off (default on)";

struct Cfg {
    /// Below this, the hook blocks new commands. Never lower than `min_free`.
    block: u64,
    /// Below this, the daemon freezes running commands.
    min_free: u64,
    resume: u64,
    interval: Duration,
    path: PathBuf,
    agents: Vec<String>,
    auto_update: bool,
}

fn home() -> PathBuf {
    env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| ".".into())
}

const SETTINGS: [&str; 7] = ["block-gb", "min-free-gb", "resume-gb", "interval-secs", "path", "agents", "auto-update"];

fn config_file() -> PathBuf {
    home().join(".config/fullstop/config")
}

/// One setting. The environment variable has priority, then the config file.
fn setting(file: &str, key: &str) -> Option<String> {
    let var = format!("FULLSTOP_{}", key.replace('-', "_").to_uppercase());
    let from_file = || file.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(|v| v.trim().to_string()));
    env::var(var).ok().or_else(from_file)
}

fn cfg() -> Cfg {
    let file = fs::read_to_string(config_file()).unwrap_or_default();
    let num = |key, default: f64| setting(&file, key).and_then(|v| v.parse().ok()).unwrap_or(default);
    let min = num("min-free-gb", 10.0);
    let agents = setting(&file, "agents").unwrap_or_else(|| DEFAULT_AGENTS.into());
    Cfg {
        block: (num("block-gb", min + 5.0).max(min) * GB as f64) as u64,
        min_free: (min * GB as f64) as u64,
        resume: (num("resume-gb", min + 2.0) * GB as f64) as u64,
        interval: Duration::from_secs_f64(num("interval-secs", 5.0).max(0.1)),
        path: setting(&file, "path").map(PathBuf::from).unwrap_or_else(home),
        agents: agents.split(',').map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()).collect(),
        auto_update: setting(&file, "auto-update").as_deref() != Some("off"),
    }
}

/// `fullstop config` shows the settings. `fullstop config <setting> <value>` saves one.
/// The daemon and the hook read the file again each time, so no restart is necessary.
fn config(args: &[String]) -> Result<(), String> {
    match args {
        [] => {
            let c = cfg();
            let gib = |bytes: u64| bytes as f64 / GB as f64;
            println!("min-free-gb    {}", gib(c.min_free));
            println!("block-gb       {}", gib(c.block));
            println!("resume-gb      {}", gib(c.resume));
            println!("interval-secs  {}", c.interval.as_secs_f64());
            println!("path           {}", c.path.display());
            println!("agents         {}", c.agents.join(","));
            println!("auto-update    {}", if c.auto_update { "on" } else { "off" });
            Ok(())
        }
        [key, value] if SETTINGS.contains(&key.as_str()) => {
            let is_number = key.ends_with("-gb") || key.ends_with("-secs");
            if is_number && !value.parse::<f64>().is_ok_and(|n| n > 0.0 && n.is_finite()) {
                return Err(format!("{key} must be a number larger than 0"));
            }
            if key == "auto-update" && value != "on" && value != "off" {
                return Err("auto-update must be on or off".into());
            }
            let file = config_file();
            let old = fs::read_to_string(&file).unwrap_or_default();
            let prefix = format!("{key}=");
            let mut lines: Vec<&str> = old.lines().filter(|l| !l.starts_with(&prefix)).collect();
            let new = format!("{key}={value}");
            lines.push(&new);
            fs::create_dir_all(file.parent().unwrap())
                .and_then(|()| fs::write(&file, lines.join("\n") + "\n"))
                .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
            println!("{key} = {value}");
            Ok(())
        }
        _ => Err(format!("usage: fullstop config [<setting> <value>]\nsettings: {}", SETTINGS.join(", "))),
    }
}

fn free(cfg: &Cfg) -> u64 {
    // Fail open: if the disk cannot be read, do not freeze or block anything.
    fs4::available_space(&cfg.path).unwrap_or_else(|e| {
        eprintln!("fullstop: cannot read free space of {}: {e}", cfg.path.display());
        u64::MAX
    })
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GB as f64)
}

// ---------- process selection ----------

const DEFAULT_AGENTS: &str = "claude,codex,gemini,cursor-agent,grok,opencode";
/// Runtimes that start an agent as a script: `node /usr/local/bin/gemini`.
const RUNTIMES: [&str; 3] = ["node", "bun", "deno"];

struct Proc {
    pid: u32,
    parent: Option<u32>,
    name: String,
    cmd: Vec<String>,
}

fn stem(s: &str) -> String {
    let file = s.rsplit(['/', '\\']).next().unwrap_or(s).to_lowercase();
    for ext in [".exe", ".js", ".mjs", ".cjs", ".cmd"] {
        if let Some(base) = file.strip_suffix(ext) {
            return base.to_string();
        }
    }
    file
}

fn is_agent(p: &Proc, agents: &[String]) -> bool {
    let name = stem(&p.name);
    agents.contains(&name)
        || (RUNTIMES.contains(&name.as_str()) && p.cmd.get(1).is_some_and(|script| agents.contains(&stem(script))))
}

/// All descendants of agent processes. Agents and fullstop are not included,
/// because the agent must stay alive to do the cleanup.
fn targets(procs: &[Proc], agents: &[String]) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<&Proc>> = HashMap::new();
    for p in procs {
        if let Some(parent) = p.parent {
            children.entry(parent).or_default().push(p);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut stack: Vec<&Proc> = procs.iter().filter(|p| is_agent(p, agents)).collect();
    while let Some(p) = stack.pop() {
        if !seen.insert(p.pid) {
            continue;
        }
        if !is_agent(p, agents) && stem(&p.name) != "fullstop" {
            out.push(p.pid);
        }
        stack.extend(children.get(&p.pid).into_iter().flatten());
    }
    out
}

fn snapshot() -> Vec<Proc> {
    let Ok(mut sys) = System::new() else { return Vec::new() };
    let kind = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always).without_tasks();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    sys.processes()
        .values()
        .map(|p| Proc {
            pid: p.pid().as_u32(),
            parent: p.parent().map(|pid| pid.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            cmd: p.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect(),
        })
        .collect()
}

// ---------- watch / resume ----------

fn watch(cfg: &Cfg) -> ! {
    eprintln!(
        "fullstop: watching {} (freeze below {}, resume at {})",
        cfg.path.display(),
        gb(cfg.min_free),
        gb(cfg.resume)
    );
    // ponytail: the frozen set is the process tree at the moment of the crossing.
    // Processes that start later are not frozen: the hook gates those, and the
    // cleanup commands of the agent must run. Re-scan on each poll if writers escape.
    let mut frozen: Option<Vec<u32>> = None;
    let exe = env::current_exe().ok();
    let modified = |exe: &Path| fs::metadata(exe).and_then(|m| m.modified()).ok();
    let mut started = exe.as_deref().and_then(modified);
    let mut next_update_check = Instant::now();
    loop {
        let cfg = &crate::cfg(); // read again, so that `fullstop config` applies with no restart
        let free = free(cfg);
        match &frozen {
            None if free < cfg.min_free => {
                let pids = targets(&snapshot(), &cfg.agents);
                let ok = pids.iter().filter(|&&pid| freeze::set_frozen(pid, true)).count();
                eprintln!("fullstop: {} free, froze {ok} of {} processes", gb(free), pids.len());
                frozen = Some(pids);
            }
            Some(pids) if free >= cfg.resume => {
                for &pid in pids {
                    freeze::set_frozen(pid, false);
                }
                eprintln!("fullstop: {} free, resumed {} processes", gb(free), pids.len());
                frozen = None;
            }
            _ => {}
        }
        // Never update or restart while processes are frozen or the disk is low:
        // the frozen PIDs are only in this process, and a download uses disk space.
        if let (None, true, Some(exe)) = (&frozen, free >= cfg.min_free, &exe) {
            if cfg.auto_update && Instant::now() >= next_update_check {
                next_update_check = Instant::now() + Duration::from_secs(24 * 60 * 60);
                match update::update(exe) {
                    Ok(Some(tag)) => eprintln!("fullstop: updated to {tag}"),
                    Ok(None) => {}
                    Err(error) => eprintln!("fullstop: update failed: {error}"),
                }
            }
            // The binary changed (auto-update, `fullstop update`, or the installer).
            let now = modified(exe);
            if now.is_some() && now != started {
                eprintln!("fullstop: the binary changed, restarting");
                let error = update::restart(exe);
                eprintln!("fullstop: restart failed: {error}");
                started = now;
            }
        }
        std::thread::sleep(cfg.interval);
    }
}

fn resume(cfg: &Cfg) {
    let pids = targets(&snapshot(), &cfg.agents);
    for &pid in &pids {
        freeze::set_frozen(pid, false);
    }
    println!("fullstop: resumed {} processes", pids.len());
}

// ---------- suggestions ----------

/// Caches that tools create again when they are missing. Relative to the home directory.
const HOME_CACHES: [&str; 16] = [
    ".npm/_cacache",
    ".cache",
    ".bun/install/cache",
    ".pnpm-store",
    ".yarn/berry/cache",
    ".gradle/caches",
    ".m2/repository",
    ".cargo/registry",
    "Library/Caches",
    "Library/Developer/Xcode/DerivedData",
    "Library/Developer/CoreSimulator/Caches",
    "Library/pnpm/store",
    "AppData/Local/npm-cache",
    "AppData/Local/pip/Cache",
    "AppData/Local/pnpm/store",
    "AppData/Local/Temp",
];
/// Build output directories to find below the current directory.
const WORKSPACE_DIRS: [&str; 4] = ["node_modules", "target", ".next", "DerivedData"];
const SCAN_DEPTH: usize = 4;

fn dir_size(path: &Path) -> u64 {
    // ponytail: sums file lengths, not allocated blocks. Sparse files read too large.
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries.flatten().map(|e| dir_size(&e.path())).sum()
}

fn find_build_dirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_cargo_target = name != "target" || dir.join("Cargo.toml").exists();
        if WORKSPACE_DIRS.contains(&name.as_str()) && is_cargo_target {
            out.push(entry.path());
        } else if depth > 0 && !name.starts_with('.') {
            find_build_dirs(&entry.path(), depth - 1, out);
        }
    }
}

fn suggestions() -> Vec<(u64, PathBuf)> {
    let home = home();
    let mut paths: Vec<PathBuf> = HOME_CACHES.iter().map(|c| home.join(c)).collect();
    if let Ok(cwd) = env::current_dir() {
        find_build_dirs(&cwd, SCAN_DEPTH, &mut paths);
    }
    let mut sized: Vec<(u64, PathBuf)> =
        paths.into_iter().map(|p| (dir_size(&p), p)).filter(|(size, _)| *size >= GB / 10).collect();
    sized.sort_by(|a, b| b.0.cmp(&a.0));
    sized.truncate(10);
    sized
}

/// First line of each low-disk message: what is blocked or frozen at this free space.
fn low_disk_line(cfg: &Cfg, free: u64) -> String {
    let state = if free < cfg.min_free {
        "Running commands are frozen and new commands are blocked.".to_string()
    } else {
        format!("New commands are blocked. Below {}, running commands are frozen too.", gb(cfg.min_free))
    };
    format!("fullstop: LOW DISK. {} free on {} (limit {}).\n{state}", gb(free), cfg.path.display(), gb(cfg.block))
}

fn status_text(cfg: &Cfg, free: u64) -> String {
    if free >= cfg.block {
        return format!("fullstop: OK. {} free on {} (limit {}).", gb(free), cfg.path.display(), gb(cfg.block));
    }
    let mut text = format!(
        "{}\nOnly commands that delete or list files are permitted.\n\
         Delete files until {} is free. Work then continues automatically.\n\
         Suggested deletions (caches and build output, largest first):\n",
        low_disk_line(cfg, free),
        gb(cfg.block)
    );
    for (size, path) in suggestions() {
        text += &format!("  {:>9}  {}\n", gb(size), path.display());
    }
    text + "Also consider: docker system prune, old git worktrees, old log files."
}

// ---------- hook ----------

/// Commands that stay permitted while the disk is low.
const CLEANUP: &[&str] = &[
    "rm", "rmdir", "del", "rd", "remove-item", "fullstop",
    "docker system prune", "docker image prune", "docker builder prune", "docker volume prune",
    "git clean", "git worktree remove", "git worktree prune", "cargo clean",
    "npm cache clean", "pnpm store prune", "yarn cache clean", "go clean",
    // Commands that only read, so that the agent can look for large files.
    "ls", "dir", "du", "df", "echo", "cat", "sort", "head", "tail", "grep", "wc",
];

fn is_cleanup(command: &str) -> bool {
    // No chaining: `rm x && npm install` must not pass. A pipe is permitted
    // when each part of it is permitted: `du -sh * | sort -h`.
    if ["&&", "||", ";", ">", "`", "$(", "\n"].iter().any(|op| command.contains(op)) {
        return false;
    }
    command.split('|').all(|part| {
        let words: Vec<String> = part.split_whitespace().map(str::to_lowercase).collect();
        CLEANUP.iter().any(|allowed| {
            let allowed: Vec<&str> = allowed.split(' ').collect();
            words.len() >= allowed.len() && words.iter().zip(&allowed).all(|(w, a)| stem(w) == *a)
        })
    })
}

/// Finds the shell command in the hook input of any harness.
fn find_command(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::Object(map) => map
            .get("command")
            .and_then(|c| c.as_str())
            .or_else(|| map.values().find_map(find_command)),
        _ => None,
    }
}

fn hook(cfg: &Cfg) -> ExitCode {
    let free = free(cfg);
    if free >= cfg.block {
        return ExitCode::SUCCESS;
    }
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let json: serde_json::Value = serde_json::from_str(&input).unwrap_or_default();
    // ponytail: only shell commands are blocked. File edits are small and pass.
    match find_command(&json) {
        Some(command) if !is_cleanup(command) => {
            // Exit code 2 with the reason on stderr is the block signal in
            // Claude Code, Codex, Gemini CLI, Cursor and Grok Build.
            // The message has no suggestion list: the scan of the caches takes many
            // seconds, and some harnesses stop a hook after 5 seconds.
            let exe = env::current_exe().map_or("fullstop".into(), |exe| exe.display().to_string());
            eprintln!(
                "{}\nThis command is blocked. Only commands that delete or list files are permitted.\n\
                 Run `{exe} status` to get the suggested deletions.\n\
                 Delete files until {} is free, then try the command again.",
                low_disk_line(cfg, free),
                gb(cfg.block)
            );
            ExitCode::from(2)
        }
        _ => ExitCode::SUCCESS,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let cfg = cfg();
    match args.first().map(String::as_str) {
        Some("watch") => watch(&cfg),
        Some("status") => println!("{}", status_text(&cfg, free(&cfg))),
        Some("resume") => resume(&cfg),
        Some("hook") => return hook(&cfg),
        Some("install") | Some("config") => {
            let result = match args[0].as_str() {
                "install" => install::install(!args.contains(&"--no-service".to_string())),
                _ => config(&args[1..]),
            };
            if let Err(error) = result {
                eprintln!("fullstop: {error}");
                return ExitCode::FAILURE;
            }
        }
        Some("update") => match env::current_exe().map_err(|e| e.to_string()).and_then(|exe| update::update(&exe)) {
            Ok(Some(tag)) => println!("fullstop: updated to {tag}. The daemon restarts in some seconds."),
            Ok(None) => println!("fullstop: {} is the latest release.", env!("CARGO_PKG_VERSION")),
            Err(error) => {
                eprintln!("fullstop: update failed: {error}");
                return ExitCode::FAILURE;
            }
        },
        Some("--version") => println!("fullstop {}", env!("CARGO_PKG_VERSION")),
        Some("uninstall") => {
            install::uninstall();
            resume(&cfg);
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(64);
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, parent: u32, name: &str, cmd: &[&str]) -> Proc {
        Proc { pid, parent: Some(parent), name: name.into(), cmd: cmd.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn selects_descendants_but_not_agents() {
        let agents = vec!["claude".to_string(), "gemini".to_string()];
        let procs = [
            proc(10, 1, "claude", &[]),
            proc(11, 10, "zsh", &[]),
            proc(12, 11, "cargo", &[]),
            proc(13, 10, "fullstop", &["fullstop", "hook"]),
            proc(14, 11, "claude", &[]), // nested agent: skipped, children frozen
            proc(15, 14, "npm", &[]),
            proc(20, 1, "node", &["node", "/opt/homebrew/bin/gemini"]),
            proc(21, 20, "tsc", &[]),
            proc(30, 1, "node", &["node", "server.js"]), // not an agent
            proc(31, 30, "esbuild", &[]),
        ];
        let mut pids = targets(&procs, &agents);
        pids.sort();
        assert_eq!(pids, [11, 12, 15, 21]);
    }

    #[test]
    fn permits_only_plain_cleanup_commands() {
        for ok in ["rm -rf node_modules", "/bin/rm -rf x", "cargo clean", "docker system prune -af", "fullstop status", "du -sh . | sort -h | tail -5", "echo hi"] {
            assert!(is_cleanup(ok), "{ok}");
        }
        for bad in ["npm install", "rm -rf x && npm install", "cargo build", "docker run x", "echo $(rm x)", "du -sh . | xargs rm", "echo x > big", "rm x || npm i"] {
            assert!(!is_cleanup(bad), "{bad}");
        }
    }

    #[test]
    fn finds_nested_command() {
        let json = serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        assert_eq!(find_command(&json), Some("ls"));
    }
}
