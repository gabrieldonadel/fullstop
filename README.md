<p align="center">
  <a href="https://fullstop.donadel.dev"><img src="assets/logo.svg" width="120" height="120" alt="fullstop logo: a stop sign with a drive"></a>
</p>

<h1 align="center">fullstop</h1>

<p align="center">Never get your agents stuck because of a full hard drive.</p>

`fullstop` is a disk space guard for AI coding agents such as Claude Code, Codex CLI, Gemini CLI, Cursor, Grok Build, OpenCode and Muse. It stops a headless agent machine before its disk is full, on Linux, macOS and Windows.

`fullstop` has two limits:

1. **Below 10 GiB free**, it blocks new shell commands, except commands that delete or list files. It tells the agent what to delete, largest first.
2. **Below 3 GiB free**, it also freezes the child processes of the agent (builds, installs, tests). It resumes them at 5 GiB free.

The agent usually gets the message at the first limit and cleans up, so the freeze is the last step.

## Quick install

Paste this into your coding agent:

```text
Install fullstop by following https://github.com/gabrieldonadel/fullstop/blob/main/skills/install-fullstop/SKILL.md
```

Or run the installer yourself. It needs no sudo and no Rust.

```sh
# Linux and macOS
curl -fsSL https://raw.githubusercontent.com/gabrieldonadel/fullstop/main/install.sh | sh
```

```powershell
# Windows
irm https://raw.githubusercontent.com/gabrieldonadel/fullstop/main/install.ps1 | iex
```

## What a frozen agent sees

- Only shell commands of the agent are frozen. Its MCP servers continue to run, so the agent can report and do the cleanup.
- An agent that runs Claude Code in tmux, GNU screen, Zellij (0.44 or later), WezTerm or kitty does not wait. `fullstop` sends the Ctrl+B key to the pane of the agent, and Claude Code moves the frozen command to the background immediately. kitty needs remote control with a socket (`allow_remote_control` and `listen_on`). The `background-key-agents` setting controls this (`none` turns it off).
- Other agents wait for a frozen command until the tool time limit of the harness. Claude Code 2.1.331 then moves the command to the background (default: after 120 seconds), and the agent continues. The command is not lost.
- At that moment, a second hook tells the agent that its command is paused and not lost, and that it must run `fullstop status`. This hook is registered for Claude Code.
- The next command of the agent is blocked with the low-disk message, and the rule in the instruction file tells it to run `fullstop status`.
- When space is free again, the frozen command continues by itself.

It never deletes files. The agent decides.

## Suggested deletions

`fullstop status --list` shows the list at any time. It has two groups:

- **Safe to delete**, each with the command to run: caches, build output, the trash, and git worktrees that have no uncommitted changes and no git activity for 14 days.
- **Check first**: items that are possibly in use or that possibly contain work that is not saved.
  - git worktrees with uncommitted changes or recent activity (path only, no command)
  - Android system images, NDK versions and emulator devices
  - iOS simulator devices and Tart virtual machines
  - large files and directories in `/tmp`

The list also shows processes that hold 1 GiB or more of deleted files open. The space of such a file returns only when the process stops. Agent processes are not in that list.

The scan looks for worktrees up to 5 directory levels below the home directory. Limits of the scan:

- It does not enter `Music`, `Pictures`, `Movies`, `Desktop`, `Documents` and `Downloads`. On macOS, a read of these folders waits for a privacy prompt.
- It stops after 90 seconds and prints the results that it has.
- A `git status` call that does not end in 10 seconds puts that worktree in the "check first" group.
- The Windows Recycle Bin is not included.

## Install

The fastest procedure is in [Quick install](#quick-install).

To build it from source, run `cargo install --git https://github.com/gabrieldonadel/fullstop && fullstop install`.

The installer downloads one binary to `~/.local/bin` (Windows: `%LOCALAPPDATA%\fullstop`) and runs `fullstop install`.

`fullstop install` does the full setup. It is safe to run again.

- It starts the daemon as a service: systemd on Linux, launchd on macOS, Task Scheduler on Windows. When the service does not start, for example with no service manager, it starts `fullstop watch` detached instead and checks that it stays running. A detached daemon does not start again at login; its log is `fullstop.log` next to the binary.
- It registers the hook in each agent harness that it finds: Claude Code, Codex CLI, Gemini CLI, Grok Build, Cursor, OpenCode.
- It adds the fullstop rule to the instruction file of each harness.
- It keeps your other settings and writes a `.fullstop-bak` copy of each settings file that it changes. A write on a full disk cannot leave a truncated file, and a settings file that is a symbolic link stays a link.

Use `fullstop install --no-service` when you run the daemon with your own process manager. It registers the hooks and the rules and starts no daemon: start `fullstop watch` yourself.

### Machines without a service manager

A detached daemon does not survive a reboot. When install starts the daemon detached, it also sets up a check every 5 minutes that restarts the daemon when it is down (Linux and macOS). The entry it adds to the crontab is:

```sh
*/5 * * * * pgrep -u "$(id -u)" -f '[f]ullstop watch' >/dev/null 2>&1 || nohup "$HOME/.local/bin/fullstop" watch >> "$HOME/.local/bin/fullstop.log" 2>&1 &
```

Install writes the entry with the path of the installed binary. The `-u` counts only this user's daemons, and the `[f]` keeps the pattern from matching the cron line itself. A check every 5 minutes costs one `pgrep` per check and does nothing while the daemon runs. The entry needs a cron daemon that runs: when there is none, install says so. `fullstop uninstall` removes the entry, and so does a later `fullstop install` that can start the service.

The hook is a second check, and it needs no cron. When install started the daemon detached, the hook of each agent looks for the daemon on each tool call and starts it when it is down. This needs only files in the home directory (`~/.config/fullstop/detached` and the binary), so it also works after a reboot and on Windows.

The cron entry is in the crontab of the user, which is not in the home directory. On a machine that replaces its system image and keeps only the home directory, the new image has no crontab and possibly no `cron` package, and the daemon is gone too. There, the hook starts the daemon again at the next tool call. An agent with no hook (Muse) gets no daemon until `fullstop install` runs again: run it when the machine starts.

When a daemon was started detached, `fullstop status` shows a `watchdog:` line with the state of the cron entry, so a missing entry is visible. With a service, there is no entry and no line.

On Windows, install does not set up the check yet. If you set up a check of your own in another way, remove it before uninstalling. Otherwise it restarts a daemon with no hooks or rules, which still freezes commands on a low disk.

## Commands

| Command | Function |
|---|---|
| `fullstop install` | Starts the daemon and registers the hook in each agent harness. |
| `fullstop uninstall` | Removes the daemon, the hooks, the rules and the settings. |
| `fullstop config` | Shows the settings, or changes one setting. |
| `fullstop update` | Installs the latest release now. |
| `fullstop watch` | Daemon. Polls the free space and freezes or resumes processes. |
| `fullstop status` | Prints the free space and whether the daemon runs. When space is low, or with `--list`, also the suggested deletions. |
| `fullstop hook` | Pre-tool hook. Exit code 2 and a reason on stderr while the disk is low. |
| `fullstop resume` | Resumes all child processes of agents. Use it after a daemon crash. |

## Configuration

```sh
fullstop config                  # show the settings
fullstop config min-free-gb 5    # freeze below 5 GiB free, block below 12 GiB free
fullstop config block-gb 20      # block below 20 GiB free
```

A change applies immediately. No restart is necessary.

| Setting | Default | Function |
|---|---|---|
| `block-gb` | `10`, or 15% of a small disk | Block new commands below this free space. |
| `min-free-gb` | `3`, or 5% of a small disk | Freeze running commands below this free space. |
| `resume-gb` | `min-free-gb` + 2 | Resume at this free space. |
| `interval-secs` | `5` | Poll interval of the daemon. |
| `path` | home directory | A path on the disk to guard. |
| `agents` | `claude,codex,gemini,cursor-agent,grok,opencode,hatch-execd` | Agent process names. |
| `also-freeze` | `GradleDaemon,KotlinCompileDaemon` | Texts that mark build daemons. A process with an argument that ends with one of them is frozen too. |
| `background-key-agents` | `claude` | Agents that get the Ctrl+B key through their terminal when their command is frozen. |
| `auto-update` | `on` | The daemon installs new releases. |

The settings are in `~/.config/fullstop/config`. An environment variable such as `FULLSTOP_MIN_FREE_GB` has priority over the file.

## Updates

The daemon looks for a new release when it starts, and then one time each day. It downloads the new binary, runs it to check it, replaces the old binary, and restarts itself.

- On macOS, the daemon log is `~/Library/Logs/fullstop.log`. On Linux, use `journalctl --user -u fullstop`. A daemon started detached logs to `fullstop.log` next to the binary.
- It does not update while processes are frozen or while the disk is low.
- `fullstop update` does the update immediately.
- `fullstop config auto-update off` stops the automatic updates.
- The download uses `curl` and HTTPS to github.com. There is no signature check.

## Uninstall

```sh
fullstop uninstall
rm ~/.local/bin/fullstop
```

`fullstop uninstall` stops the daemon, resumes frozen processes, and removes the hooks, the rules and the settings. It keeps your other agent settings.

## Manual setup

`fullstop install` does these three steps for you.

### 1. Start the daemon

**Linux** (`~/.config/systemd/user/fullstop.service`, then `systemctl --user enable --now fullstop`):

```ini
[Service]
ExecStart=%h/.cargo/bin/fullstop watch
ExecStopPost=%h/.cargo/bin/fullstop resume
Restart=always

[Install]
WantedBy=default.target
```

**macOS** (`~/Library/LaunchAgents/dev.fullstop.plist`, then `launchctl load` that file):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.fullstop</string>
  <key>ProgramArguments</key><array><string>/Users/YOU/.cargo/bin/fullstop</string><string>watch</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
```

**Windows**:

```bat
schtasks /Create /TN fullstop /SC ONLOGON /TR "%USERPROFILE%\.cargo\bin\fullstop.exe watch"
```

### 2. Register the hook

The hook is the same command for each harness. It reads the tool call as JSON on stdin.

**Claude Code** (`~/.claude/settings.json`) and **Codex CLI** (`~/.codex/hooks.json`, then approve it with `/hooks`):

```json
{"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"fullstop hook"}]}]}}
```

**Gemini CLI** (`~/.gemini/settings.json`):

```json
{"hooks":{"BeforeTool":[{"matcher":"run_shell_command","hooks":[{"name":"fullstop","type":"command","command":"fullstop hook","timeout":5000}]}]}}
```

**Grok Build terminal, before: Cursor CLI** (`~/.grok/hooks/fullstop.json`):

```json
{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"fullstop hook","timeout":15}]}]}}
```

**Cursor desktop** (`~/.cursor/hooks.json`):

```json
{"version":1,"hooks":{"preToolUse":[{"command":"fullstop hook","matcher":"Shell"}]}}
```

**OpenCode**: copy `contrib/opencode-fullstop.js` to `~/.config/opencode/plugins/`.

**Muse**: no hook. Muse has no pre-tool hook file, so new commands are not blocked. The daemon freeze and the rule in `~/AGENTS.md` apply.

### 3. Add the rule to the instruction file

Add this to `AGENTS.md`, `CLAUDE.md`, and `GEMINI.md`. It covers a command that is frozen while the agent waits for it.

```md
If a command hangs, times out, or is blocked by fullstop, run `fullstop status`.
If it reports LOW DISK, delete the suggested paths, then try the command again.
```

## Test status

| Part | Status |
|---|---|
| Freeze and resume, macOS | Tested: unit test and a manual end-to-end run. |
| Freeze and resume, Linux | Tested in CI: the test reads the stopped state. |
| Freeze and resume, Windows | Tested in CI: the test checks only that Windows accepts the calls. |
| Hook with Claude Code input | Tested by hand with sample JSON. |
| Hook in Codex, Gemini, Grok Build, Cursor | From the documentation only. Not run in a live harness. |
| Muse | Process tree and rule: unit tests only. Not run with a live Muse. |
| Background key | Tested by hand with the real daemon: tmux and GNU screen on macOS; Zellij 0.46, WezTerm (GUI and mux server) and kitty 0.51 on Linux. |
| OpenCode plugin | Not tested. It uses the V1 plugin API. |
| `install`, `uninstall` and `config` | Tested on macOS against a fake home directory. |
| Install script and service steps | Tested in the release workflow on Linux, macOS and Windows: download, daemon start, hook registration, uninstall. |

## Known limits

- An agent that waits for a frozen command sees the message only after the tool time limit of its harness (120 seconds by default in Claude Code). This applies to each agent that does not run in one of the supported terminal programs: `claude -p`, SDK hosts such as T3 Code, and plain terminal windows. The command is paused during that time and is not lost. This is tested with Claude Code only. A harness that starts commands with no shell is not frozen.
- Processes that start after the freeze are not frozen. The hook blocks them.
- Gradle and Kotlin daemons are frozen, although they run outside the agent process tree. Other writers outside that tree (for example the Docker daemon, or a launchd job) are not frozen. Add them with `fullstop config also-freeze`.
- If the hook fails or times out, each harness permits the command.
- On Windows, a user folder name with a space puts a space in the hook path. The hook then works in Git Bash, but not in a PowerShell hook host.

## License

Apache License 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE). You can use, change and distribute `fullstop` at no cost. A copy or a changed version must keep the license, the copyright notice and the `NOTICE` file, and must say which files it changed.
