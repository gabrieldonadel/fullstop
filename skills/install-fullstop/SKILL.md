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

- starts the daemon as a user service (systemd, launchd, or Task Scheduler),
- registers a pre-tool hook in each agent harness that it finds,
- adds a short rule to the instruction file of each harness,
- writes a `.fullstop-bak` copy of each settings file that it changes.

Muse has no pre-tool hook file, so `fullstop install` registers no hook for it. It still starts the daemon, which freezes Muse's shells, and adds the rule to `~/AGENTS.md`.

## 2. Check the result

Read the installer output. Each line shows one part: `daemon`, then one line for each harness.

- If a line shows `FAILED`, show that line to the user and stop.
- If the `daemon` line shows `FAILED`, the machine has no service manager. Tell the user to start `fullstop watch` with their own process manager.

Then run the binary that the installer printed, with `status`:

```sh
~/.local/bin/fullstop status
```

The output must start with `fullstop: OK` or `fullstop: LOW DISK`.

## 3. Tell the user

- Agents that are running must be restarted to load the hook. This includes the agent that runs this skill. Muse reads `~/AGENTS.md` and needs no restart for the rule, and it has no hook to load.
- Codex CLI users must run `/hooks` one time and approve the fullstop hook. There is no equivalent step for Muse.
- By default, new commands are blocked below 10 GB free, and running commands are frozen below 3 GB free. `fullstop config min-free-gb 5` moves the two limits. Do not change them unless the user asks.
- `fullstop uninstall` removes everything.

## Rules

- Do not use sudo.
- Do not edit the agent settings files by hand. `fullstop install` does that.
- Do not delete files as part of the installation.
