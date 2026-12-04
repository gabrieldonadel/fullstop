# diskguard

Stops a headless agent machine before its disk is full.

When free space goes below 10 GB, `diskguard`:

1. Freezes the child processes of the agent (builds, installs, tests).
2. Blocks new shell commands, except commands that delete files.
3. Tells the agent what to delete, largest first.
4. Resumes the frozen processes when 12 GB is free again.

It never deletes files. The agent decides.

## Install

```sh
cargo install --git https://github.com/gabrieldonadel/diskguard
diskguard install
```

`diskguard install` does the full setup. It is safe to run again.

- It starts the daemon as a service: systemd on Linux, launchd on macOS, Task Scheduler on Windows.
- It registers the hook in each agent harness that it finds: Claude Code, Codex CLI, Gemini CLI, Grok Build, Cursor, OpenCode.
- It adds the diskguard rule to the instruction file of each harness.
- It keeps your other settings and writes a `.diskguard-bak` copy of each settings file that it changes.

Use `diskguard install --no-service` on a machine with no service manager, then start `diskguard watch` yourself.

## Commands

| Command | Function |
|---|---|
| `diskguard install` | Starts the daemon and registers the hook in each agent harness. |
| `diskguard watch` | Daemon. Polls the free space and freezes or resumes processes. |
| `diskguard status` | Prints the free space and the suggested deletions. |
| `diskguard hook` | Pre-tool hook. Exit code 2 and a reason on stderr while the disk is low. |
| `diskguard resume` | Resumes all child processes of agents. Use it after a daemon crash. |

## Configuration

| Variable | Default | Function |
|---|---|---|
| `DISKGUARD_MIN_FREE_GB` | `10` | Freeze and block below this free space. |
| `DISKGUARD_RESUME_GB` | minimum + 2 | Resume at this free space. |
| `DISKGUARD_INTERVAL_SECS` | `5` | Poll interval of the daemon. |
| `DISKGUARD_PATH` | home directory | A path on the disk to guard. |
| `DISKGUARD_AGENTS` | `claude,codex,gemini,cursor-agent,grok,opencode` | Agent process names. |

## Manual setup

`diskguard install` does these three steps for you.

### 1. Start the daemon

**Linux** (`~/.config/systemd/user/diskguard.service`, then `systemctl --user enable --now diskguard`):

```ini
[Service]
ExecStart=%h/.cargo/bin/diskguard watch
ExecStopPost=%h/.cargo/bin/diskguard resume
Restart=always

[Install]
WantedBy=default.target
```

**macOS** (`~/Library/LaunchAgents/dev.diskguard.plist`, then `launchctl load` that file):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.diskguard</string>
  <key>ProgramArguments</key><array><string>/Users/YOU/.cargo/bin/diskguard</string><string>watch</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
```

**Windows**:

```bat
schtasks /Create /TN diskguard /SC ONLOGON /TR "%USERPROFILE%\.cargo\bin\diskguard.exe watch"
```

### 2. Register the hook

The hook is the same command for each harness. It reads the tool call as JSON on stdin.

**Claude Code** (`~/.claude/settings.json`) and **Codex CLI** (`~/.codex/hooks.json`, then approve it with `/hooks`):

```json
{"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"diskguard hook"}]}]}}
```

**Gemini CLI** (`~/.gemini/settings.json`):

```json
{"hooks":{"BeforeTool":[{"matcher":"run_shell_command","hooks":[{"name":"diskguard","type":"command","command":"diskguard hook","timeout":5000}]}]}}
```

**Grok Build terminal, before: Cursor CLI** (`~/.grok/hooks/diskguard.json`):

```json
{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"diskguard hook","timeout":15}]}]}}
```

**Cursor desktop** (`~/.cursor/hooks.json`):

```json
{"version":1,"hooks":{"preToolUse":[{"command":"diskguard hook","matcher":"Shell"}]}}
```

**OpenCode**: copy `contrib/opencode-diskguard.js` to `~/.config/opencode/plugins/`.

### 3. Add the rule to the instruction file

Add this to `AGENTS.md`, `CLAUDE.md`, and `GEMINI.md`. It covers a command that is frozen while the agent waits for it.

```md
If a command hangs, times out, or is blocked by diskguard, run `diskguard status`.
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
| OpenCode plugin | Not tested. It uses the V1 plugin API. |
| `install`, hooks and rules | Tested on macOS against a fake home directory. |
| `install`, service start | Not run. The launchd file passes `plutil -lint`. systemd and Task Scheduler are not tested. |

## Known limits

- An agent that waits for a frozen command sees the message only after that command times out.
- Processes that start after the freeze are not frozen. The hook blocks them.
- Writers outside the agent process tree (for example the Docker daemon) are not frozen.
- MCP servers are children of the agent, so they are frozen too.
- If the hook fails or times out, each harness permits the command.
- Windows Task Scheduler stops a task after 72 hours by default.
- There is no `uninstall` command.
