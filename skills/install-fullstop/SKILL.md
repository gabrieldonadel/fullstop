---
name: install-fullstop
description: Install fullstop, the guard that freezes agent processes before the disk is full. Use when the user asks to install or set up fullstop.
---

# Install fullstop

fullstop needs no sudo, no admin rights and no Rust. Do each step in sequence.

## 1. Run the installer

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/gabrieldonadel/fullstop/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/gabrieldonadel/fullstop/main/install.ps1 | iex
```

The installer downloads one binary and runs `fullstop install`. That command:

- starts the daemon as a user service (systemd, launchd, or Task Scheduler). When the service does not start, it starts `fullstop watch` detached instead and checks that it stays running; a detached daemon does not start again at login,
- registers a pre-tool hook in each agent harness that it finds,
- adds a short rule to the instruction file of each harness,
- keeps a `.fullstop-bak` copy of each settings file that it changes. A write on a full disk cannot leave a truncated file.

## 2. Check the result

Read the installer output. Each line shows one part: `daemon`, then one line for each harness.

- If a line shows `FAILED`, show that line to the user and stop.
- If the `daemon` line says the daemon started detached, it does not start again at login, but install also set up a check every 5 minutes that restarts it when it is down (Linux and macOS). The line also gives the reason that the service did not start: show it to the user. If the line says the check could not be set up, or that no cron daemon runs, show that to the user too: the daemon then does not start again after a reboot.
- If a rule line shows `FAILED`, the output includes the rule itself. Show it to the user so they can add it by hand.

Then run the binary that the installer printed, with `status`:

```sh
~/.local/bin/fullstop status
```

The output must start with `fullstop: OK` or `fullstop: LOW DISK`, and it must have a line `daemon: running (pid N)`. If that line says `daemon: not running`, the disk is not guarded: run `fullstop install` again and show the `daemon` line to the user. When install started the daemon detached, a `watchdog:` line under it says whether the periodic check is set up now. If it says there is no cron entry, no `crontab` program or no cron daemon, show that to the user too: only the hook of an agent then starts the daemon again when it stops. With a service there is no `watchdog:` line, and that is correct.

## 3. Tell the user

- Agents that are running must be restarted to load the hook. This includes the agent that runs this skill.
- Codex CLI users must run `/hooks` one time and approve the fullstop hook.
- A daemon started detached by the installer does not survive a reboot, but install sets up a check every 5 minutes that restarts it when it is down (Linux and macOS). It logs to `fullstop.log` next to the binary.
- By default, new commands are blocked below 10 GB free, and running commands are frozen below 3 GB free. `fullstop config min-free-gb 5` moves the two limits. Do not change them unless the user asks.
- `fullstop uninstall` removes everything.

## Rules

- Do not use sudo.
- Do not edit the agent settings files by hand. `fullstop install` does that.
- Do not delete files as part of the installation.
