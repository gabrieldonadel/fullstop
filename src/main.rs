mod freeze;
mod install;
mod update;

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

const GB: u64 = 1 << 30;
const USAGE: &str = "usage: fullstop <install [--no-service] | uninstall | config | update | watch | status | resume | hook>

  install    Sets up everything: starts the daemon and registers the hook in each agent.
  uninstall  Removes the daemon, the hooks, the rules and the settings.
  config     Shows the settings. `fullstop config min-free-gb 20` changes one setting.
  update     Installs the latest release now. The daemon also does this one time each day.
  watch    Daemon. Freezes the child processes of agents when free space is low.
  status   Prints the free space. When space is low, or with --list, also the suggested deletions.
  resume   Resumes all child processes of agents (use after a daemon crash).
  hook     Pre-tool hook for agent harnesses. Blocks commands while space is low.

settings (an environment variable such as FULLSTOP_MIN_FREE_GB has priority):
  block-gb       block new commands below this free space (default 10, or 15% of a small disk)
  min-free-gb    freeze running commands below this free space (default 3, or 5% of a small disk)
  resume-gb      resume at this free space (default: min-free-gb + 2)
  interval-secs  poll interval of the daemon (default 5)
  path           a path on the disk to guard (default: home directory)
  agents         comma-separated agent process names
  also-freeze    comma-separated texts. A process with an argument that ends with one
                 of them is frozen too (default: GradleDaemon,KotlinCompileDaemon)
  auto-update    on or off (default on)
  background-key-agents  agents that get the Ctrl+B key when their command is frozen, so
                 that they do not wait. For agents in tmux, screen, Zellij, WezTerm or
                 kitty (default: claude; `none` turns it off)";

struct Cfg {
    /// Below this, the hook blocks new commands. Never lower than `min_free`.
    block: u64,
    /// Below this, the daemon freezes running commands.
    min_free: u64,
    resume: u64,
    interval: Duration,
    path: PathBuf,
    agents: Vec<String>,
    /// Lowercase texts that mark build daemons, which run outside the process tree of the agent.
    also_freeze: Vec<String>,
    auto_update: bool,
    /// Agents that get the "move to background" key through tmux when their command is frozen.
    background_key_agents: Vec<String>,
}

fn home() -> PathBuf {
    env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| ".".into())
}

const SETTINGS: [&str; 9] =
    ["block-gb", "min-free-gb", "resume-gb", "interval-secs", "path", "agents", "also-freeze", "auto-update", "background-key-agents"];

fn config_file() -> PathBuf {
    home().join(".config/fullstop/config")
}

/// Install writes this file when it starts the daemon detached, because no
/// service manager restarts the daemon then. While the file is there, the hook
/// starts a daemon that is down.
fn detached_marker() -> PathBuf {
    config_file().with_file_name("detached")
}

/// Each daemon holds a shared lock on this file for all of its life. A lock
/// that is free tells the hook that no daemon runs, with no look at the
/// process list.
fn daemon_lock() -> Option<fs::File> {
    let path = config_file().with_file_name("daemon.lock");
    fs::create_dir_all(path.parent()?).ok()?;
    fs::OpenOptions::new().create(true).append(true).open(path).ok()
}

/// Starts the daemon when install started it detached and it is down now.
/// The hook calls this on each tool call, so the usual case must cost almost
/// nothing: one look for a file on a machine with a service, one lock attempt
/// while the daemon runs.
fn revive_daemon() {
    if !detached_marker().exists() {
        return;
    }
    let Some(lock) = daemon_lock() else { return };
    // The exclusive lock fails while a daemon holds its shared lock. This
    // process holds it until it ends, so a second hook starts no second daemon.
    if lock.try_lock().is_err() {
        return;
    }
    // The daemon of an older version holds no lock, and a daemon that
    // restarts is without it for a moment: ask the process list too.
    if running_daemon().is_some() {
        return;
    }
    if let Ok(exe) = env::current_exe() {
        let _ = install::spawn_detached(&exe);
    }
}

/// One setting. The environment variable has priority, then the config file.
fn setting(file: &str, key: &str) -> Option<String> {
    let var = format!("FULLSTOP_{}", key.replace('-', "_").to_uppercase());
    let from_file = || file.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(|v| v.trim().to_string()));
    env::var(var).ok().or_else(from_file)
}

/// A comma-separated setting as lowercase items.
fn list(value: &str) -> Vec<String> {
    value.split(',').map(|item| item.trim().to_lowercase()).filter(|item| !item.is_empty()).collect()
}

fn cfg() -> Cfg {
    let file = fs::read_to_string(config_file()).unwrap_or_default();
    let num = |key, default: f64| setting(&file, key).and_then(|v| v.parse().ok()).unwrap_or(default);
    let path = setting(&file, "path").map(PathBuf::from).unwrap_or_else(home);
    // The defaults are 3 and 10 GiB. On a small disk they are 5% and 15% of the
    // disk size, so that a 40 GiB disk with 9 GiB free is not blocked at install.
    let total = fs4::total_space(&path).map_or(f64::MAX, |bytes| bytes as f64 / GB as f64);
    let min = num("min-free-gb", (total * 0.05).min(3.0));
    let block_default = (min + 7.0).min((total * 0.15).max(min));
    let agents = setting(&file, "agents").unwrap_or_else(|| DEFAULT_AGENTS.into());
    Cfg {
        block: (num("block-gb", block_default).max(min) * GB as f64) as u64,
        min_free: (min * GB as f64) as u64,
        resume: (num("resume-gb", min + 2.0) * GB as f64) as u64,
        interval: Duration::from_secs_f64(num("interval-secs", 5.0).max(0.1)),
        path,
        agents: list(&agents),
        also_freeze: list(&setting(&file, "also-freeze").unwrap_or_else(|| DEFAULT_ALSO_FREEZE.into())),
        auto_update: setting(&file, "auto-update").as_deref() != Some("off"),
        background_key_agents: list(&setting(&file, "background-key-agents").unwrap_or_else(|| "claude".into())),
    }
}

/// `fullstop config` shows the settings. `fullstop config <setting> <value>` saves one.
/// The daemon and the hook read the file again each time, so no restart is necessary.
fn config(args: &[String]) -> Result<(), String> {
    match args {
        [] => {
            let c = cfg();
            let gib = |bytes: u64| (bytes as f64 / GB as f64 * 10.0).round() / 10.0;
            println!("min-free-gb    {}", gib(c.min_free));
            println!("block-gb       {}", gib(c.block));
            println!("resume-gb      {}", gib(c.resume));
            println!("interval-secs  {}", c.interval.as_secs_f64());
            println!("path           {}", c.path.display());
            println!("agents         {}", c.agents.join(","));
            println!("also-freeze    {}", c.also_freeze.join(","));
            println!("auto-update    {}", if c.auto_update { "on" } else { "off" });
            println!("background-key-agents  {}", c.background_key_agents.join(","));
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
    format!("{:.1} GiB", bytes as f64 / GB as f64)
}

// ---------- process selection ----------

/// Build daemons detach from the command that starts them, so they are not
/// descendants of the agent. They do the disk writes of a build.
// ponytail: a fixed text match. Add texts with `fullstop config also-freeze`; a job
// that launchd starts for an agent has no common name, so it needs its own text.
const DEFAULT_ALSO_FREEZE: &str = "GradleDaemon,KotlinCompileDaemon";
const SHELLS: [&str; 9] = ["sh", "bash", "zsh", "dash", "fish", "ksh", "pwsh", "powershell", "cmd"];
// hatch-execd: starts the shells of Muse.
const DEFAULT_AGENTS: &str = "claude,codex,gemini,cursor-agent,grok,opencode,hatch-execd";
/// Runtimes that start an agent as a script: `node /usr/local/bin/gemini`.
const RUNTIMES: [&str; 3] = ["node", "bun", "deno"];

#[derive(Default)]
struct Proc {
    pid: u32,
    parent: Option<u32>,
    name: String,
    cmd: Vec<String>,
    exe: Option<PathBuf>,
    /// The user that owns the process, when the OS tells it.
    user: Option<String>,
    /// Start time, in seconds since the Unix epoch.
    started: u64,
    /// The terminal pane that the process runs in, if fullstop can send a key to it.
    terminal: Option<Terminal>,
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

/// The processes to freeze: the shell commands of agent processes with all their
/// descendants, plus build daemons and their descendants. Agents and fullstop are not included, because
/// the agent must stay alive to do the cleanup.
fn targets(procs: &[Proc], agents: &[String], also_freeze: &[String]) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<&Proc>> = HashMap::new();
    for p in procs {
        if let Some(parent) = p.parent {
            children.entry(parent).or_default().push(p);
        }
    }
    // An argument must end with the text. A match anywhere in the command line
    // also selects each shell that has the text in its script.
    let is_daemon = |p: &Proc| {
        p.cmd.iter().any(|arg| also_freeze.iter().any(|text| arg.to_lowercase().ends_with(text.as_str())))
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut stack: Vec<&Proc> = procs.iter().filter(|p| is_agent(p, agents) || is_daemon(p)).collect();
    while let Some(p) = stack.pop() {
        if !seen.insert(p.pid) {
            continue;
        }
        let next = children.get(&p.pid).into_iter().flatten().copied();
        if is_agent(p, agents) {
            // A tool call of an agent is a shell. The other direct children are
            // MCP servers and helpers: the agent needs them to do the cleanup and
            // to report, and a call to a frozen MCP server hangs.
            // ponytail: a harness that starts commands with no shell is not frozen. Add its command names here.
            stack.extend(next.filter(|child| SHELLS.contains(&stem(&child.name).as_str()) || is_agent(child, agents)));
        } else {
            if stem(&p.name) != "fullstop" {
                out.push(p.pid);
            }
            stack.extend(next);
        }
    }
    out
}

fn snapshot() -> Vec<Proc> {
    let Ok(mut sys) = System::new() else { return Vec::new() };
    let kind = ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_exe(UpdateKind::Always)
        .with_user(UpdateKind::Always)
        .with_environ(UpdateKind::Always)
        .without_tasks();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    sys.processes()
        .values()
        .map(|p| Proc {
            pid: p.pid().as_u32(),
            parent: p.parent().map(|pid| pid.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            cmd: p.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect(),
            exe: p.exe().map(Path::to_path_buf),
            user: p.user_id().map(|id| id.to_string()),
            started: p.start_time(),
            terminal: terminal_of(p.environ()),
        })
        .collect()
}

/// A terminal program that can send input to one of its panes on request of
/// another process. Each variant holds what the environment of the agent gives.
#[derive(Clone, Debug, PartialEq)]
enum Terminal {
    /// `TMUX=<socket>,<server pid>,<session>` and `TMUX_PANE=%<n>`
    Tmux { socket: String, pane: String, server: u32 },
    /// `STY=<pid>.<name>` and `WINDOW=<n>`, optionally `SCREENDIR`
    Screen { session: String, window: String, dir: Option<String> },
    /// `ZELLIJ_SESSION_NAME` and `ZELLIJ_PANE_ID`. Pane targets need Zellij 0.44 or later.
    Zellij { session: String, pane: String },
    /// `WEZTERM_UNIX_SOCKET` and `WEZTERM_PANE`
    WezTerm { socket: String, pane: String },
    /// `KITTY_LISTEN_ON` and `KITTY_WINDOW_ID`. kitty sets the first one only when
    /// the user has enabled remote control with a socket.
    Kitty { listen_on: String, window: String, pid: Option<u32> },
}

/// Finds the terminal of a process from its environment. A multiplexer runs
/// inside a terminal program, so the multiplexers come first: the innermost one
/// has the pane of the agent.
fn terminal_of(environ: &[std::ffi::OsString]) -> Option<Terminal> {
    let var = |name: &str| {
        environ.iter().find_map(|v| v.to_str()?.strip_prefix(name)?.strip_prefix('=').map(str::to_string)).filter(|v| !v.is_empty())
    };
    if let (Some(tmux), Some(pane)) = (var("TMUX"), var("TMUX_PANE")) {
        let mut parts = tmux.split(',');
        if let (Some(socket), Some(Ok(server))) = (parts.next(), parts.next().map(str::parse)) {
            return Some(Terminal::Tmux { socket: socket.to_string(), pane, server });
        }
    }
    if let (Some(session), Some(window)) = (var("STY"), var("WINDOW")) {
        return Some(Terminal::Screen { session, window, dir: var("SCREENDIR") });
    }
    if let (Some(session), Some(pane)) = (var("ZELLIJ_SESSION_NAME"), var("ZELLIJ_PANE_ID")) {
        return Some(Terminal::Zellij { session, pane });
    }
    if let (Some(socket), Some(pane)) = (var("WEZTERM_UNIX_SOCKET"), var("WEZTERM_PANE")) {
        return Some(Terminal::WezTerm { socket, pane });
    }
    if let (Some(listen_on), Some(window)) = (var("KITTY_LISTEN_ON"), var("KITTY_WINDOW_ID")) {
        return Some(Terminal::Kitty { listen_on, window, pid: var("KITTY_PID").and_then(|pid| pid.parse().ok()) });
    }
    None
}

/// A command that sends the Ctrl+B key (the byte 0x02) to one pane.
#[derive(Debug, PartialEq)]
struct KeyCommand {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    stdin: Option<&'static [u8]>,
}

impl Terminal {
    /// The daemon of a service has a short PATH, so the program comes from a
    /// process of that terminal that runs now, or from the usual install directories.
    fn key_command(&self, procs: &[Proc]) -> KeyCommand {
        let exe_of_pid = |pid: u32| procs.iter().find(|p| p.pid == pid).and_then(|p| p.exe.clone());
        // Linux cuts a process name to 15 characters (`wezterm-mux-ser`), so the
        // file name of the program is compared too.
        let exe_of_name = |names: &[&str]| {
            let named = |p: &&Proc| {
                let file = p.exe.as_ref().and_then(|exe| exe.file_stem()).and_then(|name| name.to_str());
                names.contains(&stem(&p.name).as_str()) || file.is_some_and(|file| names.contains(&file))
            };
            procs.iter().find(named).and_then(|p| p.exe.clone())
        };
        let installed = |name: &str| {
            let dirs = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from);
            let home_dirs = [".cargo/bin", ".local/bin"].map(|dir| home().join(dir));
            dirs.into_iter().chain(home_dirs).map(|dir| dir.join(name)).find(|path| path.exists()).unwrap_or_else(|| name.into())
        };
        let strings = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect();
        let command = |program, args, env, stdin| KeyCommand { program, args, env, stdin };
        match self {
            Terminal::Tmux { socket, pane, server } => {
                let program = exe_of_pid(*server).unwrap_or_else(|| installed("tmux"));
                command(program, strings(&["-S", socket, "send-keys", "-t", pane, "C-b"]), vec![], None)
            }
            Terminal::Screen { session, window, dir } => {
                // The session name starts with the PID of the screen server.
                let server = session.split('.').next().and_then(|pid| pid.parse().ok());
                let program = server.and_then(exe_of_pid).unwrap_or_else(|| installed("screen"));
                let env = dir.iter().map(|dir| ("SCREENDIR".to_string(), dir.clone())).collect();
                // The argument is the byte 0x02 itself. screen 4.00.03 (on macOS) does not
                // read an octal escape here: it types the text `\\002` into the window.
                command(program, strings(&["-S", session, "-p", window, "-X", "stuff", "\u{2}"]), env, None)
            }
            Terminal::Zellij { session, pane } => {
                let program = exe_of_name(&["zellij"]).unwrap_or_else(|| installed("zellij"));
                command(program, strings(&["--session", session, "action", "write", "--pane-id", pane, "2"]), vec![], None)
            }
            Terminal::WezTerm { socket, pane } => {
                // `wezterm` is next to the GUI or the mux server program.
                let near = exe_of_name(&["wezterm-gui", "wezterm-mux-server"]).map(|exe| exe.with_file_name("wezterm"));
                let program = near.filter(|path| path.exists()).unwrap_or_else(|| installed("wezterm"));
                let env = vec![("WEZTERM_UNIX_SOCKET".to_string(), socket.clone())];
                command(program, strings(&["cli", "send-text", "--pane-id", pane, "--no-paste"]), env, Some(b"\x02"))
            }
            Terminal::Kitty { listen_on, window, pid } => {
                let near = pid.and_then(exe_of_pid).map(|exe| exe.with_file_name("kitten"));
                let program = near.filter(|path| path.exists()).unwrap_or_else(|| installed("kitten"));
                let target = format!("id:{window}");
                command(program, strings(&["@", "--to", listen_on, "send-text", "--match", &target, "--stdin"]), vec![], Some(b"\x02"))
            }
        }
    }

    fn label(&self) -> String {
        match self {
            Terminal::Tmux { pane, .. } => format!("tmux pane {pane}"),
            Terminal::Screen { session, window, .. } => format!("screen window {window} of {session}"),
            Terminal::Zellij { session, pane } => format!("zellij pane {pane} of {session}"),
            Terminal::WezTerm { pane, .. } => format!("WezTerm pane {pane}"),
            Terminal::Kitty { window, .. } => format!("kitty window {window}"),
        }
    }
}

/// A request to send the "move to background" key to an agent in a terminal pane.
struct KeyRequest {
    due: Instant,
    command: KeyCommand,
    label: String,
}

/// Claude Code shows its "run in background" key only after a command runs for some seconds.
const BACKGROUND_KEY_MIN_AGE: u64 = 15;

/// An agent waits for a frozen command until the tool time limit of its harness.
/// The Claude Code terminal UI has a key, Ctrl+B, that moves the command that runs
/// to the background. The tool call then returns immediately, the agent gets the
/// fullstop message, and the command stays paused and is not lost. tmux, screen,
/// Zellij, WezTerm and kitty can send that key to a pane on request. Returns one
/// request for each agent that runs in such a pane and has a frozen command.
fn background_requests(procs: &[Proc], frozen: &[u32], key_agents: &[String], now: u64) -> Vec<KeyRequest> {
    let mut requests = Vec::new();
    for agent in procs.iter().filter(|p| key_agents.contains(&stem(&p.name))) {
        let Some(terminal) = &agent.terminal else { continue };
        // The newest frozen shell of the agent is the tool call that it waits for.
        let newest = procs.iter().filter(|p| p.parent == Some(agent.pid) && frozen.contains(&p.pid)).map(|p| p.started).max();
        let Some(started) = newest else { continue };
        let wait = (started + BACKGROUND_KEY_MIN_AGE).saturating_sub(now);
        requests.push(KeyRequest {
            due: Instant::now() + Duration::from_secs(wait),
            command: terminal.key_command(procs),
            label: terminal.label(),
        });
    }
    requests
}

/// Runs the key command with a time limit. True when the terminal accepted it.
fn send_key(command: &KeyCommand) -> bool {
    use std::io::Write;
    use std::process::Stdio;
    let mut process = std::process::Command::new(&command.program);
    process.args(&command.args).envs(command.env.iter().cloned()).stdout(Stdio::null()).stderr(Stdio::null());
    process.stdin(if command.stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let Ok(mut child) = process.spawn() else { return false };
    if let (Some(bytes), Some(mut pipe)) = (command.stdin, child.stdin.take()) {
        let _ = pipe.write_all(bytes); // the pipe closes here, so the program sees the end of its input
    }
    for _ in 0..100 {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

// ---------- watch / resume ----------

/// Ends the other `fullstop watch` processes of this user. Returns how many it ended.
fn stop_other_daemons() -> usize {
    daemon_pids().into_iter().filter(|&pid| freeze::terminate(pid)).count()
}

/// The `fullstop watch` processes of this user, other than this one.
/// The match is on the process name and the `watch` argument, so a `fullstop
/// hook` or `fullstop config` of the same user does not count. The daemon of
/// another user does not count either: it guards another home directory and
/// cannot freeze the processes of this user.
fn daemon_pids_in(procs: &[Proc], me: u32) -> Vec<u32> {
    let user = procs.iter().find(|p| p.pid == me).and_then(|p| p.user.as_ref());
    procs
        .iter()
        .filter(|p| p.pid != me && stem(&p.name) == "fullstop" && p.cmd.iter().any(|a| a == "watch"))
        // When the OS does not tell the user of this process, all daemons count.
        .filter(|p| user.is_none() || p.user.as_ref() == user)
        .map(|p| p.pid)
        .collect()
}

fn daemon_pids() -> Vec<u32> {
    daemon_pids_in(&snapshot(), std::process::id())
}

/// The daemon that runs now, if any. The lowest pid, so that the answer is
/// stable when more than one runs.
fn running_daemon() -> Option<u32> {
    daemon_pids().into_iter().min()
}

/// The UTC time now, as `2026-12-05 13:50:34Z`, for the daemon log.
fn timestamp() -> String {
    let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = civil(secs / 86400);
    format!("{y}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", secs / 3600 % 24, secs / 60 % 60, secs % 60)
}

/// Days since 1970-01-01 to (year, month, day). The algorithm is from Howard Hinnant.
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    (yoe + era * 400 + u64::from(m <= 2), m, d)
}

/// A daemon log line with the time in front.
macro_rules! log {
    ($($arg:tt)*) => { eprintln!("{} {}", timestamp(), format!($($arg)*)) };
}

fn watch(cfg: &Cfg, service: bool) -> ! {
    if service {
        // The log file is next to the binary: %LOCALAPPDATA%\fullstop\fullstop.log.
        let log = env::current_exe().map_or_else(|_| "fullstop.log".into(), |exe| exe.with_file_name("fullstop.log"));
        freeze::detach_console(&log);
    }
    // Held until the process ends. See `daemon_lock`. A hook that starts this
    // daemon holds the lock for a moment: wait for it.
    let lock = daemon_lock();
    if let Some(lock) = &lock {
        let _ = lock.lock_shared();
    }
    // A daemon that was ended left its frozen processes stopped: the list of them
    // was only in its memory. If the disk is not low now, resume all of them.
    if free(cfg) >= cfg.resume {
        let pids = targets(&snapshot(), &cfg.agents, &cfg.also_freeze);
        for &pid in &pids {
            freeze::set_frozen(pid, false);
        }
        if !pids.is_empty() {
            log!("fullstop: the disk is not low, sent the resume signal to {} processes at start", pids.len());
        }
    }
    log!(
        "fullstop: watching {} (freeze below {}, resume at {})",
        cfg.path.display(),
        gb(cfg.min_free),
        gb(cfg.resume)
    );
    // ponytail: the frozen set is the process tree at the moment of the crossing.
    // Processes that start later are not frozen: the hook gates those, and the
    // cleanup commands of the agent must run. Re-scan on each poll if writers escape.
    let mut frozen: Option<Vec<u32>> = None;
    let mut key_requests: Vec<KeyRequest> = Vec::new();
    let exe = env::current_exe().ok();
    let modified = |exe: &Path| fs::metadata(exe).and_then(|m| m.modified()).ok();
    let mut started = exe.as_deref().and_then(modified);
    let mut next_update_check = Instant::now();
    loop {
        let cfg = &crate::cfg(); // read again, so that `fullstop config` applies with no restart
        let added = install::sync_tuft_sessions();
        if added > 0 {
            log!("fullstop: registered the hook in {added} Tuft sessions");
        }
        let free = free(cfg);
        match &frozen {
            None if free < cfg.min_free => {
                let procs = snapshot();
                let pids = targets(&procs, &cfg.agents, &cfg.also_freeze);
                let ok = pids.iter().filter(|&&pid| freeze::set_frozen(pid, true)).count();
                log!("fullstop: {} free, froze {ok} of {} processes", gb(free), pids.len());
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                key_requests = background_requests(&procs, &pids, &cfg.background_key_agents, now);
                frozen = Some(pids);
            }
            Some(pids) if free >= cfg.resume => {
                for &pid in pids {
                    freeze::set_frozen(pid, false);
                }
                log!("fullstop: {} free, resumed {} processes", gb(free), pids.len());
                frozen = None;
                key_requests.clear();
            }
            _ => {}
        }
        // One key for each agent in each freeze. A second key can reach the agent at a wrong moment.
        let (due, later): (Vec<KeyRequest>, Vec<KeyRequest>) = key_requests.into_iter().partition(|r| r.due <= Instant::now());
        key_requests = later;
        for request in due {
            let result = if send_key(&request.command) { "sent" } else { "could not send" };
            log!("fullstop: {result} the background key to the agent in {}", request.label);
        }
        // Never update or restart while processes are frozen or the disk is low:
        // the frozen PIDs are only in this process, and a download uses disk space.
        if let (None, true, Some(exe)) = (&frozen, free >= cfg.min_free, &exe) {
            if cfg.auto_update && Instant::now() >= next_update_check {
                next_update_check = Instant::now() + Duration::from_secs(24 * 60 * 60);
                match update::update(exe) {
                    Ok(Some(tag)) => log!("fullstop: updated to {tag}"),
                    Ok(None) => {}
                    Err(error) => log!("fullstop: update failed: {error}"),
                }
            }
            // The binary changed (auto-update, `fullstop update`, or the installer).
            let now = modified(exe);
            if now.is_some() && now != started {
                log!("fullstop: the binary changed, restarting");
                let error = update::restart(exe, service);
                log!("fullstop: restart failed: {error}");
                started = now;
            }
        }
        std::thread::sleep(cfg.interval);
    }
}

fn resume(cfg: &Cfg) {
    let pids = targets(&snapshot(), &cfg.agents, &cfg.also_freeze);
    for &pid in &pids {
        freeze::set_frozen(pid, false);
    }
    println!("fullstop: sent the resume signal to {} processes", pids.len());
}

// ---------- suggestions ----------

/// Caches that tools create again when they are missing. Relative to the home directory.
const HOME_CACHES: [&str; 14] = [
    ".npm/_cacache",
    ".cache",
    ".bun/install/cache",
    ".yarn/berry/cache",
    ".gradle/caches",
    ".m2/repository",
    ".cargo/registry",
    "Library/Caches",
    "Library/Developer/Xcode/DerivedData",
    "Library/Developer/CoreSimulator/Caches",
    "Library/Developer/Xcode/iOS DeviceSupport",
    "AppData/Local/npm-cache",
    "AppData/Local/pip/Cache",
    "AppData/Local/Temp",
];
/// pnpm stores, relative to the home directory. Active packages share disk blocks
/// with `node_modules` (hard links, or Copy-on-Write clones on APFS), so `rm -rf`
/// frees only unused packages and breaks sharing for new installs and worktrees.
const PNPM_STORES: [&str; 4] = [
    ".pnpm-store",
    ".local/share/pnpm/store",
    "Library/pnpm/store",
    "AppData/Local/pnpm/store",
];
/// Trash directories, relative to the home directory. The command deletes the content.
// ponytail: no Windows Recycle Bin. It needs `Clear-RecycleBin`; add it if Windows machines use the bin.
/// (parent directory, note, delete command). Relative paths are below the home
/// directory. With no command, the suggestion is `rm -rf <path>`; with a command,
/// it is `<command> <name of the child>`.
const CHECK_FIRST_PARENTS: [(&str, &str, Option<&str>); 13] = [
    ("Library/Android/sdk/system-images", "Android system image, get it again with sdkmanager", None),
    ("Library/Android/sdk/ndk", "Android NDK version, get it again with sdkmanager", None),
    ("Android/Sdk/system-images", "Android system image, get it again with sdkmanager", None),
    ("Android/Sdk/ndk", "Android NDK version, get it again with sdkmanager", None),
    ("AppData/Local/Android/Sdk/system-images", "Android system image, get it again with sdkmanager", None),
    ("AppData/Local/Android/Sdk/ndk", "Android NDK version, get it again with sdkmanager", None),
    ("/opt/homebrew/share/android-commandlinetools/system-images", "Android system image of a second SDK", None),
    ("/opt/homebrew/share/android-commandlinetools/ndk", "Android NDK version of a second SDK", None),
    (".android/avd", "Android emulator device", None),
    ("Library/Developer/CoreSimulator/Devices", "iOS simulator device, see `xcrun simctl list devices`", Some("xcrun simctl delete")),
    (".tart/vms", "Tart virtual machine", Some("tart delete")),
    ("/tmp", "temporary file, possibly in use", None),
    ("/var/tmp", "temporary file, possibly in use", None),
];
const TRASH: [&str; 2] = [".Trash", ".local/share/Trash"];
/// Build output directories to find below the current directory.
const WORKSPACE_DIRS: [&str; 4] = ["node_modules", "target", ".next", "DerivedData"];
const SCAN_DEPTH: usize = 4;
/// Directories below the home directory that the worktree search does not enter.
const NO_WORKTREES: [&str; 14] = [
    "Library", "AppData", "node_modules", "target", "Pods", ".git", ".Trash", ".cache", ".npm", ".cargo", ".rustup",
    ".gradle", ".m2", ".local",
];
const WORKTREE_SCAN_DEPTH: usize = 5;
/// macOS shows a privacy prompt on the first read of these folders, and the read
/// waits for the answer. The scans do not enter them.
// ponytail: a repository in ~/Documents is not found. Make this a setting if users keep code there.
const PRIVATE_DIRS: [&str; 6] = ["Music", "Pictures", "Movies", "Desktop", "Documents", "Downloads"];
const SCAN_LIMIT: Duration = Duration::from_secs(90);
/// A worktree with no uncommitted changes and no git activity for this time is safe to remove.
const OLD_WORKTREE_DAYS: u64 = 14;

struct Suggestion {
    size: u64,
    /// The command to run, or only the path when the agent must check first.
    action: String,
    note: String,
    safe: bool,
}

fn quote(path: &Path) -> String {
    let path = path.display().to_string();
    if path.contains(' ') { format!("\"{path}\"") } else { path }
}

/// The command that deletes a path, or only its content, in the shell of this system.
fn delete_command(path: &Path, content_only: bool) -> String {
    let star = if content_only { "*" } else { "" };
    if !cfg!(windows) {
        let slash = if content_only { "/" } else { "" };
        return format!("rm -rf {}{slash}{star}", quote(path));
    }
    let path = path.display().to_string();
    if env::var_os("MSYSTEM").is_some() {
        // Git Bash: `rm` exists, and a backslash is an escape character there.
        // The `*` is outside the quotes: bash does not expand it inside them.
        let slash = if content_only { "/" } else { "" };
        return format!("rm -rf \"{}{slash}\"{star}", path.replace('\\', "/"));
    }
    let slash = if content_only { "\\" } else { "" };
    format!("Remove-Item -Recurse -Force \"{}{slash}{star}\"", path.replace('/', "\\"))
}

/// The command that prunes unreferenced packages from one pnpm store.
fn pnpm_prune_command(path: &Path) -> String {
    if cfg!(windows) && env::var_os("MSYSTEM").is_some() {
        return format!("pnpm store prune --store-dir \"{}\"", path.display().to_string().replace('\\', "/"));
    }
    format!("pnpm store prune --store-dir {}", quote(path))
}

/// Fixed cache and package-store candidates below `home`: (path, command, note).
fn home_cache_actions(home: &Path) -> Vec<(PathBuf, String, &'static str)> {
    let caches = HOME_CACHES.into_iter().map(|c| {
        let cache = home.join(c);
        // The temporary folder itself must stay. Only its content goes.
        let content_only = cache.ends_with("Temp");
        let action = delete_command(&cache, content_only);
        (cache, action, "cache")
    });
    let stores = PNPM_STORES.into_iter().map(|s| {
        let store = home.join(s);
        let action = pnpm_prune_command(&store);
        (store, action, "pnpm store, shared with node_modules; do not rm -rf")
    });
    caches.chain(stores).collect()
}

fn dir_size(path: &Path) -> u64 {
    // ponytail: sums file lengths, not allocated blocks. Sparse files read too large.
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries.flatten().map(|e| dir_size(&e.path())).sum()
}

/// Directories that the scans do not enter: large system trees and the folders
/// that macOS protects with a privacy prompt.
fn skip_in_scan(name: &str) -> bool {
    NO_WORKTREES.contains(&name) || PRIVATE_DIRS.contains(&name)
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
        } else if depth > 0 && !name.starts_with('.') && !skip_in_scan(&name) {
            find_build_dirs(&entry.path(), depth - 1, out);
        }
    }
}

/// The main repository of a linked git worktree. A linked worktree has a `.git`
/// file (not a directory) that points into `<main>/.git/worktrees/<name>`.
fn worktree_main(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let text = fs::read_to_string(dir.join(".git")).ok()?;
    let git_dir = text.trim().strip_prefix("gitdir:")?.trim().replace('\\', "/");
    let (main, _) = git_dir.split_once("/.git/worktrees/")?;
    Some((PathBuf::from(main), PathBuf::from(&git_dir)))
}

fn find_worktrees(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if skip_in_scan(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if worktree_main(&entry.path()).is_some() {
            out.push(entry.path());
        } else if depth > 0 {
            find_worktrees(&entry.path(), depth - 1, out);
        }
    }
}

struct Worktree {
    main: PathBuf,
    dirty: bool,
    idle_days: u64,
}

fn inspect_worktree(dir: &Path) -> Option<Worktree> {
    let (main, git_dir) = worktree_main(dir)?;
    // Read the times before `git status`, and tell git not to write the index.
    // ponytail: "last use" is the last commit, checkout or `git add`. An edit that
    // is not staged does not count, but it makes the worktree dirty.
    let last_use = ["logs/HEAD", "HEAD", "index"]
        .iter()
        .filter_map(|file| fs::metadata(git_dir.join(file)).and_then(|m| m.modified()).ok())
        .max()?;
    let idle_days = last_use.elapsed().map_or(0, |idle| idle.as_secs() / 86_400);
    Some(Worktree { main, dirty: !git_reports_clean(dir), idle_days })
}

/// Runs a command and returns its stdout. None when it fails or does not end in time.
/// A thread reads the output, so much output or a child that keeps the pipe open cannot block.
fn output_with_limit(command: &mut std::process::Command, limit: Duration) -> Option<String> {
    use std::process::Stdio;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut pipe = child.stdout.take()?;
    let (sender, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = pipe.read_to_string(&mut out);
        let _ = sender.send(out);
    });
    match output.recv_timeout(limit) {
        Ok(out) => child.wait().is_ok_and(|status| status.success()).then_some(out),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// True only when `git status` reports no change in time. If git fails or
/// hangs, the worktree counts as dirty, which is the safe result.
fn git_reports_clean(dir: &Path) -> bool {
    let mut git = std::process::Command::new("git");
    // No file monitor daemon: a daemon that git starts can keep the output pipe open.
    git.arg("-C").arg(dir).args(["--no-optional-locks", "-c", "core.fsmonitor=false", "status", "--porcelain"]);
    output_with_limit(&mut git, Duration::from_secs(10)).is_some_and(|out| out.is_empty())
}

/// The device of a file and the disk space that it uses.
#[cfg(unix)]
fn device_and_size(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.blocks() * 512))
}
#[cfg(not(unix))]
fn device_and_size(_: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Deleted files that a process still holds open: (size, pid, process name).
/// The disk space of such a file returns only when the process stops. A frozen
/// writer is the usual case: the agent deletes its output file, but the space stays in use.
fn deleted_open_files(cfg: &Cfg) -> Vec<(u64, u32, String)> {
    let agents = &cfg.agents;
    // Only files on the guarded disk count. Memory files (memfd, /dev/shm) use no disk space.
    let disk = fs::metadata(&cfg.path).ok().and_then(|meta| device_and_size(&meta)).map(|(device, _)| device);
    let mut by_pid: HashMap<u32, (u64, String)> = HashMap::new();
    if cfg!(target_os = "linux") {
        for process in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = process.file_name().to_string_lossy().parse::<u32>() else { continue };
            for fd in fs::read_dir(process.path().join("fd")).into_iter().flatten().flatten() {
                let deleted = fs::read_link(fd.path()).is_ok_and(|target| target.to_string_lossy().ends_with(" (deleted)"));
                let Some((device, size)) = fs::metadata(fd.path()).ok().and_then(|meta| device_and_size(&meta)) else { continue };
                if deleted && Some(device) == disk {
                    let name = fs::read_to_string(process.path().join("comm")).unwrap_or_default();
                    by_pid.entry(pid).or_insert((0, name.trim().to_string())).0 += size;
                }
            }
        }
    } else if cfg!(target_os = "macos") {
        // `+L1` selects open files with no directory entry.
        // Columns: COMMAND PID USER FD TYPE DEVICE SIZE/OFF NLINK NODE NAME
        let mut lsof = std::process::Command::new("lsof");
        lsof.args(["-nP", "+L1"]);
        for line in output_with_limit(&mut lsof, Duration::from_secs(10)).unwrap_or_default().lines() {
            let columns: Vec<&str> = line.split_whitespace().collect();
            // DEVICE is "major,minor". On macOS a device number is (major << 24) | minor.
            let device = columns.get(5).and_then(|c| c.split_once(',')).and_then(|(major, minor)| {
                Some((major.parse::<u64>().ok()? << 24) | minor.parse::<u64>().ok()?)
            });
            let pid = columns.get(1).and_then(|c| c.parse().ok());
            let size = columns.get(6).and_then(|c| c.parse::<u64>().ok());
            if let (Some(pid), Some(size), true) = (pid, size, device == disk || device.is_none()) {
                by_pid.entry(pid).or_insert((0, columns[0].to_string())).0 += size;
            }
        }
    }
    // Many programs hold small deleted temporary files open, so only 1 GB or more
    // counts. Agents are not listed: an agent must not get the idea to stop itself.
    // ponytail: the same file open two times in one process counts two times.
    let mut all: Vec<(u64, u32, String)> = by_pid
        .into_iter()
        .filter(|(_, (size, name))| *size >= GB && !agents.contains(&stem(name)))
        .map(|(pid, (size, name))| (size, pid, name))
        .collect();
    all.sort_by(|a, b| b.0.cmp(&a.0));
    all
}

/// Finds the candidates and sends each one with its size. The three sources
/// (fixed caches, build output, worktrees) and each size scan run in their own
/// threads, so one read that blocks does not hold back the other results.
fn scan(results: std::sync::mpsc::Sender<Suggestion>) {
    type Results = std::sync::mpsc::Sender<Suggestion>;
    fn measure(results: &Results, path: PathBuf, action: String, note: String, safe: bool) {
        let results = results.clone();
        std::thread::spawn(move || {
            let _ = results.send(Suggestion { size: dir_size(&path), action, note, safe });
        });
    }
    let home = home();
    for (cache, action, note) in home_cache_actions(&home) {
        measure(&results, cache, action, note.into(), true);
    }
    for trash in TRASH.map(|t| home.join(t)) {
        measure(&results, trash.clone(), delete_command(&trash, true), "trash".into(), true);
    }
    // Items that the user can get again, but that are possibly in use. Each
    // child directory is one candidate, so that the agent can keep the one it needs.
    for (dir, note, command) in CHECK_FIRST_PARENTS {
        let parent = if Path::new(dir).is_absolute() { PathBuf::from(dir) } else { home.join(dir) };
        for child in fs::read_dir(&parent).into_iter().flatten().flatten().map(|entry| entry.path()) {
            let name = child.file_name().unwrap_or_default().to_string_lossy();
            let action = match command {
                Some(command) => format!("{command} {name}"),
                None => delete_command(&child, false),
            };
            measure(&results, child.clone(), action, note.to_string(), false);
        }
    }
    let build_results = results.clone();
    std::thread::spawn(move || {
        let mut dirs = Vec::new();
        if let Ok(cwd) = env::current_dir() {
            find_build_dirs(&cwd, SCAN_DEPTH, &mut dirs);
        }
        for dir in dirs {
            measure(&build_results, dir.clone(), delete_command(&dir, false), "build output".into(), true);
        }
    });
    std::thread::spawn(move || {
        let mut worktrees = Vec::new();
        find_worktrees(&home, WORKTREE_SCAN_DEPTH, &mut worktrees);
        for dir in worktrees {
            let Some(tree) = inspect_worktree(&dir) else { continue };
            let safe = !tree.dirty && tree.idle_days >= OLD_WORKTREE_DAYS;
            let action = if safe {
                format!("git -C {} worktree remove {}", quote(&tree.main), quote(&dir))
            } else {
                quote(&dir)
            };
            let changes = if tree.dirty { "uncommitted changes, " } else { "" };
            let note = format!("worktree, {changes}last use {} days ago", tree.idle_days);
            measure(&results, dir, action, note, safe);
        }
    });
}

/// The suggestions, largest first, and false when the scan did not finish in time.
/// The scan runs in threads that the process drops at the limit. A file system
/// call can block with no end: on macOS, the first read of a protected folder
/// waits for a privacy prompt, and nobody answers it on a headless machine.
fn suggestions() -> (Vec<Suggestion>, bool) {
    let (sender, results) = std::sync::mpsc::channel();
    std::thread::spawn(move || scan(sender));
    let deadline = Instant::now() + SCAN_LIMIT;
    let mut all = Vec::new();
    let complete = loop {
        match results.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(suggestion) => all.push(suggestion),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break true,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break false,
        }
    };
    all.retain(|s: &Suggestion| s.size >= GB / 10);
    all.sort_by(|a, b| b.size.cmp(&a.size));
    (all, complete)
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

fn suggestion_text(cfg: &Cfg) -> String {
    let (all, complete) = suggestions();
    let list = |safe: bool, max: usize| -> String {
        let lines = all.iter().filter(|s| s.safe == safe).take(max);
        lines.map(|s| format!("  {:>9}  {}   ({})\n", gb(s.size), s.action, s.note)).collect()
    };
    let (safe, check) = (list(true, 10), list(false, 10));
    let mut text = String::new();
    if !safe.is_empty() {
        text += &format!("Safe to delete, largest first. Run the command:\n{safe}");
    }
    if !check.is_empty() {
        text += &format!("Check first. Delete only what is not in use and has no work that is not saved:\n{check}");
    }
    if !complete {
        text += &format!("The scan stopped after {} seconds, so this list is not complete.\n", SCAN_LIMIT.as_secs());
    }
    // Item 4: space that a delete does not give back.
    let held = deleted_open_files(cfg);
    if !held.is_empty() {
        text += "Deleted files that a process still holds open. The space returns only when the process stops.\n\
                 Stop a process in this list only if its work is not necessary:\n";
        for (size, pid, name) in held.iter().take(5) {
            text += &format!("  {:>9}  process {pid}   ({name})\n", gb(*size));
        }
    }
    text + "Also consider: docker system prune, old log files.\n\
            If a delete does not increase the free space, a process still holds the file open. Stop that process."
}

/// `daemon` is the pid of the daemon that runs, if any. `suggestions` gives the
/// list of deletions: it scans the disk, so it runs only when the list is shown.
fn status_text(cfg: &Cfg, free: u64, list_always: bool, daemon: Option<u32>, suggestions: impl Fn() -> String) -> String {
    // The disk can be fine while the daemon is down: say so, or a failed
    // install looks healthy. The hint is `install`, not `watch`: an agent reads
    // this, and `watch` does not return.
    let daemon = match daemon {
        Some(pid) => format!("daemon: running (pid {pid})"),
        None => "daemon: not running, start it with `fullstop install`".to_string(),
    };
    if free >= cfg.block {
        let ok = format!("fullstop: OK. {} free on {} (limit {}).", gb(free), cfg.path.display(), gb(cfg.block));
        return if list_always { format!("{ok}\n{daemon}\n{}", suggestions()) } else { format!("{ok}\n{daemon}") };
    }
    format!(
        "{}\nOnly commands that delete or list files are permitted.\n\
         Delete files until {} is free. Work then continues automatically.\n{daemon}\n{}",
        low_disk_line(cfg, free),
        gb(cfg.block),
        suggestions()
    )
}

/// Memory of the macOS file event daemon. A known macOS bug makes it grow to
/// gigabytes, and then file watchers of dev servers and builds stop.
/// A user cannot read the memory of this root process, but `top` is setuid
/// root, and its MEM column is the physical footprint.
/// ponytail: detection only, a restart needs root. A root LaunchDaemon that
/// restarts it: https://gist.github.com/kitten/3332da024a4db88643bd024789001dd7
#[cfg(target_os = "macos")]
fn fseventsd_memory() -> Option<u64> {
    let mut top = std::process::Command::new("/usr/bin/top");
    top.args(["-l", "1", "-stats", "command,mem"]);
    let out = output_with_limit(&mut top, Duration::from_secs(10))?;
    out.lines().find_map(|line| match line.split_whitespace().collect::<Vec<_>>()[..] {
        ["fseventsd", mem] => top_size(mem),
        _ => None,
    })
}

#[cfg(not(target_os = "macos"))]
fn fseventsd_memory() -> Option<u64> {
    None
}

/// A size of `top`, such as `46M`, `81G` or `512K+`.
fn top_size(text: &str) -> Option<u64> {
    let text = text.trim_end_matches(['+', '-']);
    let shift = match text.chars().last()? {
        'B' => 0,
        'K' => 10,
        'M' => 20,
        'G' => 30,
        'T' => 40,
        _ => return None,
    };
    let number: u64 = text[..text.len() - 1].parse().ok()?;
    Some(number << shift)
}

/// A warning above 2 GiB, the limit of the gist above.
fn fseventsd_warning(memory: Option<u64>) -> Option<String> {
    let memory = memory.filter(|&b| b > 2 * GB)?;
    Some(format!(
        "fseventsd: uses {} of memory. File watchers can stop. Restart it (file events stop for a moment):\n  \
         sudo launchctl kickstart -k system/com.apple.fseventsd",
        gb(memory)
    ))
}

// ---------- hook ----------

/// Commands that stay permitted while the disk is low.
const CLEANUP: &[&str] = &[
    "rm", "rmdir", "del", "rd", "remove-item", "fullstop",
    "docker system prune", "docker image prune", "docker builder prune", "docker volume prune",
    "git clean", "git worktree remove", "git worktree prune", "cargo clean",
    "npm cache clean", "pnpm store prune", "yarn cache clean", "go clean",
    // Commands that only read, so that the agent can look for large files.
    "ls", "dir", "du", "df", "echo", "cat", "sort", "head", "tail", "grep", "wc", "ps", "lsof",
    "xcrun simctl list", "tart list",
    "get-childitem", "gci", "get-item", "get-content", "type", "findstr", "measure-object", "sort-object",
    "select-object", "where-object", "get-psdrive", "get-volume", "get-process",
    // Commands that stop a process or remove a device or virtual machine.
    "kill", "pkill", "taskkill", "stop-process", "clear-recyclebin", "xcrun simctl delete", "tart delete",
];

fn is_cleanup(command: &str) -> bool {
    // A command passes only when each part of it is permitted. So `rm x && npm install`
    // does not pass, but `rm -rf a; rm -rf b` and `du -sh * | sort -h` do.
    // Command substitution can hide a command, so it never passes.
    if ["`", "$("].iter().any(|op| command.contains(op)) {
        return false;
    }
    // Output to /dev/null or to another stream writes no file. Other redirects do.
    let command = ["2>/dev/null", "2> /dev/null", ">/dev/null", "> /dev/null", "2>&1", "1>&2", "< /dev/null", "</dev/null"]
        .iter()
        .fold(command.to_string(), |text, redirect| text.replace(redirect, " "));
    if command.contains('>') {
        return false;
    }
    let parts = command.split(['|', ';', '\n', '&']).map(str::trim); // also `&&`, `||` and a background `&`
    parts.filter(|part| !part.is_empty()).all(|part| {
        let mut words: Vec<&str> = part.split_whitespace().collect();
        if words.len() > 2 && stem(words[0]) == "git" && words[1] == "-C" {
            words.drain(1..3); // `git -C <repo> worktree remove <path>`
        }
        let words: Vec<String> = words.into_iter().map(str::to_lowercase).collect();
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
    revive_daemon();
    let free = free(cfg);
    if free >= cfg.block {
        return ExitCode::SUCCESS;
    }
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let json: serde_json::Value = serde_json::from_str(&input).unwrap_or_default();
    let exe = env::current_exe().map_or("fullstop".into(), |exe| exe.display().to_string());
    if json.get("hook_event_name").and_then(|event| event.as_str()) == Some("PostToolUse") {
        // The hook runs after a tool call returns. A command that is not a cleanup
        // command cannot start while the disk is low, so it started before. If the
        // daemon froze it, the harness gave up the wait (Claude Code moves the
        // command to the background), and its message does not say why.
        return match find_command(&json) {
            Some(command) if free < cfg.min_free && !is_cleanup(command) => {
                eprintln!(
                    "fullstop: LOW DISK. {} free on {}.\n\
                     fullstop paused the commands that were running, because the disk is almost full.\n\
                     If this command did not finish, it is paused. It did not fail and it is not lost.\n\
                     It continues by itself when space is free, so do not start it again.\n\
                     Run `{exe} status` and delete files until {} is free.",
                    gb(free),
                    cfg.path.display(),
                    gb(cfg.block.max(cfg.resume))
                );
                ExitCode::from(2)
            }
            _ => ExitCode::SUCCESS,
        };
    }
    // ponytail: only shell commands are blocked. File edits are small and pass.
    match find_command(&json) {
        Some(command) if !is_cleanup(command) => {
            // Exit code 2 with the reason on stderr is the block signal in
            // Claude Code, Codex, Gemini CLI, Cursor and Grok Build.
            // The message has no suggestion list: the scan of the caches takes many
            // seconds, and some harnesses stop a hook after 5 seconds.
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

/// The first argument after the command that is not one of the known flags.
/// An unknown argument is an error, not something to ignore: `fullstop
/// install --help` used to run the install.
fn unknown<'a>(args: &'a [String], flags: &[&str]) -> Option<&'a str> {
    args.iter().map(String::as_str).find(|a| !flags.contains(a))
}

/// The flags that each command accepts. None: the command checks its own
/// arguments (`config`), ignores them (`hook`), or is not a command.
fn flags_of(command: &str) -> Option<&'static [&'static str]> {
    match command {
        "watch" => Some(&["--service"]),
        "status" => Some(&["--list"]),
        "install" => Some(&["--no-service"]),
        "resume" | "update" | "uninstall" | "--version" => Some(&[]),
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let cfg = cfg();
    let rest: &[String] = args.get(1..).unwrap_or(&[]);
    let command = args.first().map(String::as_str);
    // The hook must not fail on an argument: a harness possibly adds one, and
    // an error on each tool call is worse than an argument that is ignored.
    if command != Some("hook") {
        let help = |a: &String| a == "--help" || a == "-h";
        if command == Some("help") || args.iter().any(help) {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        if let Some(bad) = command.and_then(flags_of).and_then(|flags| unknown(rest, flags)) {
            eprintln!("fullstop: unknown argument `{bad}` for `{}`\n\n{USAGE}", args[0]);
            return ExitCode::from(64);
        }
    }
    match command {
        Some("watch") => watch(&cfg, args.contains(&"--service".to_string())),
        Some("status") => {
            let list = args.contains(&"--list".to_string());
            println!("{}", status_text(&cfg, free(&cfg), list, running_daemon(), || suggestion_text(&cfg)));
            if let Some(line) = fseventsd_warning(fseventsd_memory()) {
                println!("{line}");
            }
        }
        Some("resume") => resume(&cfg),
        Some("hook") => return hook(&cfg),
        Some("install") => {
            if let Err(error) = install::install(!args.contains(&"--no-service".to_string())) {
                eprintln!("fullstop: {error}");
                return ExitCode::FAILURE;
            }
        }
        Some("config") => {
            if let Err(error) = config(rest) {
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
        Proc { pid, parent: Some(parent), name: name.into(), cmd: cmd.iter().map(|s| s.to_string()).collect(), ..Proc::default() }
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
            proc(15, 14, "sh", &["sh", "-c", "npm install"]),
            proc(16, 10, "node", &["node", "mcp-server.js"]), // MCP server: not frozen
            proc(17, 16, "node", &["node", "worker.js"]),
            proc(20, 1, "node", &["node", "/opt/homebrew/bin/gemini"]),
            proc(22, 20, "bash", &["bash", "-c", "tsc"]),
            proc(21, 22, "tsc", &[]),
            proc(30, 1, "node", &["node", "server.js"]), // not an agent
            proc(31, 30, "esbuild", &[]),
            // A Gradle daemon is a child of launchd, not of the agent.
            proc(40, 1, "java", &["java", "-cp", "x.jar", "org.gradle.launcher.daemon.bootstrap.GradleDaemon", "8.5"]),
            proc(41, 40, "java", &["java", "worker"]),
            proc(42, 1, "fullstop", &["fullstop", "config", "also-freeze", "GradleDaemon"]),
            proc(43, 1, "zsh", &["zsh", "-c", "pkill -f GradleDaemon; sleep 1"]), // text inside a script: no match
        ];
        let mut pids = targets(&procs, &agents, &["gradledaemon".to_string()]);
        pids.sort();
        assert_eq!(pids, [11, 12, 15, 21, 22, 40, 41]);
        assert_eq!(targets(&procs, &agents, &[]).len(), 5);
    }

    #[test]
    fn default_agents_reach_the_shells_of_each_agent() {
        let agents = list(DEFAULT_AGENTS);
        let procs = [
            // Muse: the daemon is not an agent name. The process that starts the shells is.
            proc(10, 1, "hatch", &[]),
            proc(11, 10, "hatch-execd", &[]),
            proc(12, 11, "sh", &["sh", "-c", "npm install"]),
            proc(13, 12, "npm", &[]),
            // A build tool with the name of that daemon, below a different agent: frozen with its children.
            proc(20, 1, "claude", &[]),
            proc(21, 20, "zsh", &[]),
            proc(22, 21, "hatch", &["hatch", "run", "pytest"]),
            proc(23, 22, "python", &[]),
        ];
        let mut pids = targets(&procs, &agents, &[]);
        pids.sort();
        assert_eq!(pids, [12, 13, 21, 22, 23]);
    }

    #[test]
    fn permits_only_plain_cleanup_commands() {
        for ok in ["rm -rf node_modules", "/bin/rm -rf x", "cargo clean", "docker system prune -af", "fullstop status", "du -sh . | sort -h | tail -5", "echo hi", "kill 1234", "xcrun simctl delete ABCD", "tart delete vm1",
            "/bin/fullstop status 2>&1", "wc -l ticks 2>/dev/null", "fullstop status; wc -l ticks", "rm -rf a && rm -rf b",
            "ls a || ls b", "rm -rf x >/dev/null 2>&1", "Get-ChildItem C:\\", "Remove-Item -Recurse -Force C:\\x | Out-Null".split(" |").next().unwrap(), "git -C /repo worktree remove /repo-wt"] {
            assert!(is_cleanup(ok), "{ok}");
        }
        for bad in ["npm install", "rm -rf x && npm install", "cargo build", "docker run x", "echo $(rm x)", "xcrun simctl boot ABCD", "tart run vm1", "du -sh . | xargs rm", "echo x > big", "rm x || npm i", "fullstop status; npm i", "rm x 2>&1 > big", "ls & npm i", "git -C /repo push", "git -c alias.x=!y worktree remove z"] {
            assert!(!is_cleanup(bad), "{bad}");
        }
    }

    #[test]
    fn inspects_a_git_worktree() {
        let dir = env::temp_dir().join(format!("fullstop-wt-{}", std::process::id()));
        let (main, tree) = (dir.join("main"), dir.join("tree"));
        fs::create_dir_all(&main).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            use std::process::Stdio;
            // No pipes and no background work: a git child that stays alive must not block the test.
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "core.fsmonitor=false", "-c", "gc.auto=0", "-c", "commit.gpgsign=false"])
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&main, &["init", "-q"]);
        git(&main, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"]);
        git(&main, &["worktree", "add", "-q", tree.to_str().unwrap()]);

        let mut found = Vec::new();
        find_worktrees(&dir, 2, &mut found);
        assert_eq!(found, [tree.clone()], "only the linked worktree, not the main repository");
        let state = inspect_worktree(&tree).unwrap();
        assert!(!state.dirty);
        assert_eq!(state.idle_days, 0);
        assert_eq!(fs::canonicalize(&state.main).unwrap(), fs::canonicalize(&main).unwrap());

        fs::write(tree.join("new-file"), "x").unwrap();
        assert!(inspect_worktree(&tree).unwrap().dirty);
        fs::remove_dir_all(dir).unwrap();
    }

    fn environ(vars: &[&str]) -> Vec<std::ffi::OsString> {
        vars.iter().map(Into::into).collect()
    }

    #[test]
    fn requests_the_background_key_for_agents_in_a_terminal() {
        let pane = |n: &str| Some(Terminal::Tmux { socket: "/tmp/sock".into(), pane: n.into(), server: 5 });
        let procs = [
            Proc { pid: 5, name: "tmux".into(), exe: Some("/opt/bin/tmux".into()), ..Proc::default() },
            Proc { terminal: pane("%0"), ..proc(10, 9, "claude", &[]) },
            Proc { started: 100, ..proc(11, 10, "zsh", &[]) }, // an older background task
            Proc { started: 190, ..proc(12, 10, "zsh", &[]) }, // the tool call that the agent waits for
            Proc { terminal: pane("%1"), ..proc(20, 9, "claude", &[]) }, // no frozen command
            proc(30, 9, "claude", &[]),                                  // not in a terminal that takes keys
            Proc { started: 150, ..proc(31, 30, "zsh", &[]) },
            Proc { terminal: pane("%2"), ..proc(40, 9, "codex", &[]) }, // other harness: the key is not known
            Proc { started: 150, ..proc(41, 40, "zsh", &[]) },
        ];
        let requests = background_requests(&procs, &[11, 12, 31, 41], &["claude".to_string()], 200);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].label, "tmux pane %0");
        assert_eq!(requests[0].command.program, PathBuf::from("/opt/bin/tmux"));
        assert_eq!(requests[0].command.args, ["-S", "/tmp/sock", "send-keys", "-t", "%0", "C-b"]);
        // The command started 10 seconds before, so the key waits 5 more seconds.
        let wait = requests[0].due.duration_since(Instant::now()).as_secs_f64();
        assert!((4.0..=5.0).contains(&wait), "{wait}");
    }

    #[test]
    fn converts_days_to_a_date() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(11_016), (2000, 2, 29));
        assert_eq!(civil(20_792), (2026, 12, 5));
    }

    #[test]
    fn finds_the_terminal_and_builds_the_key_command() {
        let none: [Proc; 0] = [];
        let tmux = terminal_of(&environ(&["A=1", "TMUX=/s/sock,675,0", "TMUX_PANE=%3", "KITTY_LISTEN_ON=unix:/k", "KITTY_WINDOW_ID=1"]));
        assert_eq!(tmux, Some(Terminal::Tmux { socket: "/s/sock".into(), pane: "%3".into(), server: 675 }), "the multiplexer wins");
        assert_eq!(terminal_of(&environ(&["TMUX=/s/sock,675,0"])), None);
        assert_eq!(terminal_of(&environ(&["TERM_PROGRAM=Apple_Terminal"])), None);

        let screen = terminal_of(&environ(&["STY=812.pts-0.host", "WINDOW=2", "SCREENDIR=/run/s"])).unwrap();
        let command = screen.key_command(&[Proc { pid: 812, exe: Some("/usr/bin/screen".into()), ..Proc::default() }]);
        assert_eq!(command.program, PathBuf::from("/usr/bin/screen"));
        assert_eq!(command.args, ["-S", "812.pts-0.host", "-p", "2", "-X", "stuff", "\u{2}"]);
        assert_eq!(command.env, [("SCREENDIR".to_string(), "/run/s".to_string())]);

        let zellij = terminal_of(&environ(&["ZELLIJ=0", "ZELLIJ_SESSION_NAME=work", "ZELLIJ_PANE_ID=4"])).unwrap();
        assert_eq!(zellij.key_command(&none).args, ["--session", "work", "action", "write", "--pane-id", "4", "2"]);

        let wezterm = terminal_of(&environ(&["WEZTERM_UNIX_SOCKET=/run/w/gui-sock-9", "WEZTERM_PANE=7"])).unwrap();
        let command = wezterm.key_command(&none);
        assert_eq!(command.args, ["cli", "send-text", "--pane-id", "7", "--no-paste"]);
        assert_eq!(command.env, [("WEZTERM_UNIX_SOCKET".to_string(), "/run/w/gui-sock-9".to_string())]);
        assert_eq!(command.stdin, Some(&b"\x02"[..]));
        // Only the mux server runs, and Linux cut its name to 15 characters.
        let dir = std::env::temp_dir().join(format!("fullstop-wezterm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("wezterm"), "").unwrap();
        let server = Proc {
            pid: 5,
            parent: None,
            name: "wezterm-mux-ser".into(),
            cmd: vec![],
            exe: Some(dir.join("wezterm-mux-server")),
            user: None,
            started: 0,
            terminal: None,
        };
        assert_eq!(wezterm.key_command(&[server]).program, dir.join("wezterm"));
        std::fs::remove_dir_all(&dir).unwrap();

        let kitty = terminal_of(&environ(&["KITTY_LISTEN_ON=unix:/tmp/kitty-1", "KITTY_WINDOW_ID=3", "KITTY_PID=77"])).unwrap();
        let command = kitty.key_command(&none);
        assert_eq!(command.args, ["@", "--to", "unix:/tmp/kitty-1", "send-text", "--match", "id:3", "--stdin"]);
        assert_eq!(command.stdin, Some(&b"\x02"[..]));
        // kitty with no remote control socket: fullstop cannot send a key.
        assert_eq!(terminal_of(&environ(&["KITTY_WINDOW_ID=3", "KITTY_PID=77"])), None);
    }

    #[test]
    fn finds_nested_command() {
        let json = serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        assert_eq!(find_command(&json), Some("ls"));
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert_eq!(unknown(&[], &["--service"]), None);
        assert_eq!(unknown(&["--service".to_string()], &["--service"]), None);
        assert_eq!(unknown(&["--lst".to_string()], &["--list"]), Some("--lst"));
        assert_eq!(unknown(&["--service".to_string(), "extra".to_string()], &["--service"]), Some("extra"));
        // Each command with flags is strict. `config` and `hook` are not in the table.
        assert_eq!(flags_of("install"), Some(&["--no-service"][..]));
        assert_eq!(flags_of("resume"), Some(&[][..]));
        assert_eq!(flags_of("hook"), None);
        assert_eq!(flags_of("config"), None);
    }

    #[test]
    fn status_shows_the_daemon() {
        let cfg = Cfg { block: 10 * GB, min_free: 3 * GB, resume: 5 * GB, ..cfg() };
        let list = || "the list".to_string();
        // Disk fine: the daemon line is the second line.
        let ok = status_text(&cfg, 20 * GB, false, Some(7), list);
        assert_eq!(ok.lines().nth(1), Some("daemon: running (pid 7)"));
        let down = status_text(&cfg, 20 * GB, false, None, list);
        assert_eq!(down.lines().nth(1), Some("daemon: not running, start it with `fullstop install`"));
        // Low disk: the first line stays, and the daemon line does not split the instructions.
        let low = status_text(&cfg, GB, false, Some(7), list);
        assert!(low.starts_with("fullstop: LOW DISK"));
        assert!(low.contains("Work then continues automatically.\ndaemon: running (pid 7)\nthe list"));
    }

    #[test]
    fn warns_about_a_large_fseventsd() {
        assert_eq!(fseventsd_warning(None), None);
        assert_eq!(fseventsd_warning(Some(2 * GB)), None);
        assert!(fseventsd_warning(Some(3 * GB)).unwrap().contains("kickstart -k system/com.apple.fseventsd"));
        assert_eq!(top_size("46M"), Some(46 << 20));
        assert_eq!(top_size("81G+"), Some(81 * GB));
        assert_eq!(top_size("512K-"), Some(512 << 10));
        assert_eq!(top_size("N/A"), None);
    }

    #[test]
    fn finds_a_running_daemon() {
        let me = 99;
        let procs = [
            proc(10, 1, "fullstop", &["fullstop", "watch"]),
            proc(11, 1, "fullstop", &["fullstop", "hook"]),
            proc(12, 1, "fullstop", &["fullstop", "watch"]),
            proc(99, 1, "fullstop", &["fullstop", "watch"]), // this process: not counted
            proc(13, 1, "watch", &["watch"]),                 // another program named watch
        ];
        assert_eq!(daemon_pids_in(&procs, me), [10, 12]);

        // The daemon of another user is not the daemon of this user.
        let owned = |pid, user: &str| Proc { user: Some(user.into()), ..proc(pid, 1, "fullstop", &["fullstop", "watch"]) };
        let procs = [owned(10, "501"), owned(12, "502"), owned(99, "502")];
        assert_eq!(daemon_pids_in(&procs, me), [12]);
        assert_eq!(daemon_pids_in(&[], me), Vec::<u32>::new());
    }

    #[test]
    fn suggests_pruning_pnpm_stores_instead_of_deleting_them() {
        let home = Path::new("/Users/Jane Doe");
        let actions = home_cache_actions(home);
        for rel in [".pnpm-store", ".local/share/pnpm/store", "Library/pnpm/store", "AppData/Local/pnpm/store"] {
            let expected_path = home.join(rel);
            let (_, action, note) = actions.iter().find(|(p, _, _)| p == &expected_path).expect(rel);
            assert!(action.starts_with("pnpm store prune --store-dir "), "{rel}: {action}");
            assert!(!action.contains("rm -rf") && !action.contains("Remove-Item"), "{rel}: {action}");
            assert!(is_cleanup(action), "{action}");
            assert!(note.contains("pnpm store"), "{note}");
        }
    }
}
