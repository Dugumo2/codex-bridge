<p align="center">
  <img src="assets/cxb-banner.svg" alt="cxb: drive Codex from Claude Code" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Dugumo2/codex-bridge/releases"><img src="https://img.shields.io/github/v/release/Dugumo2/codex-bridge?label=version&sort=semver" alt="Version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/Dugumo2/codex-bridge" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-0078D6" alt="Platform: Windows, macOS, Linux">
  <img src="https://img.shields.io/badge/Codex%20CLI-0.173%2B-10A37F" alt="Codex CLI 0.173+">
  <img src="https://img.shields.io/badge/broker-Rust-DEA584" alt="Broker: Rust">
  <img src="https://img.shields.io/badge/CLI-Bun-F9F1E1" alt="CLI: Bun">
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">中文</a></p>

**cxb** lets [Claude Code](https://docs.anthropic.com/en/docs/claude-code) hand work to [OpenAI Codex](https://github.com/openai/codex) and get the result back in the same session. You can run tasks, review code, continue a thread, answer Codex's approvals and questions, and wait for Codex sub-agents to finish. Everything is plain commands with stable exit codes and JSON output.

> Status: 0.8.0. **Windows, macOS, and Linux x86_64 (including WSL 2).** Tested with Codex CLI 0.177.4 and Bun 1.4.5.

## Why

Calling `codex exec` from an agent works for short, one-shot jobs. It breaks down for real delegation:

- **Long tasks outlive the call.** A task can run for many minutes. If the calling process goes away, the work is lost or keeps running unsupervised.
- **Codex asks things mid-task.** Approvals, questions and MCP forms need an answer, and a one-shot call has nowhere to send them.
- **Sub-agents finish on their own schedule.** When Codex spawns sub-agents, the parent's turn can end long before they do. Reading the parent's output at that point misses most of the work.
- **Agents need structured results.** Free-form text with unclear failure modes is hard to act on.

cxb runs a small broker per workspace that holds the connection to `codex app-server`, so work can be hosted, inspected, paused for input, and resumed, while the CLI gives Claude predictable commands, exit codes and JSON.

## What it provides

- **Run and review.** `cxb run` dispatches a task; `cxb review` runs a read-only review of a branch, uncommitted changes or a commit.
- **Hosted runs.** `--detach` hands a run to the broker so it survives the caller; `cxb wait` picks it up later. Without `--detach`, disconnecting stops Codex right away, and the progress is kept for `--continue`.
- **Wakes up Claude.** With `cxb config notify on`, the broker posts a short message to the Claude Code session that started a run when the run ends or needs an answer, so Claude does not have to keep a command waiting. See [Notifications](#notifications).
- **An inbox for Codex's requests.** Questions, approvals, Guardian rejections and MCP forms are queued; `cxb inbox` lists them and `cxb reply` answers them.
- **Sub-agent aware.** When a task uses sub-agents, cxb waits for them to settle and folds their results into the same run. `cxb wait --tree` and `cxb show --log --tree` show the tree, each sub-agent's result, and a merged timeline. Result coverage reports what was truncated, unavailable, or could not be attributed.
- **Resume and continue.** `--resume` continues a thread with its previous model and reasoning effort. `--resume --continue` picks up a stopped run with a prompt built from the original request, finished steps and observed changes.
- **Run control.** A no-progress timeout (`--stall-timeout`), an optional stop on authentication, payment or permission errors (`--upstream-error-policy stop-access`), goals with token budgets, and per-thread MCP switches (`--mcp`, `--no-mcp`).
- **Diagnostics.** Upstream errors appear on stderr as they happen; `cxb show` and `cxb ls` keep them; `cxb doctor` checks the whole setup, including missing bubblewrap and WSL pitfalls on Linux.

## How it works

```mermaid
flowchart LR
  CC["Claude Code"] -->|"cxb commands"| CLI["cxb CLI<br/>(TypeScript, Bun)"]
  CLI -->|"named pipe / Unix socket"| B["cxb-broker<br/>(Rust, one per workspace)"]
  B -->|"JSON-RPC"| AS["codex app-server"]
  AS --> S["Codex threads<br/>and sub-agents"]
  B --- D[("local records<br/>~/.codex-bridge")]
```

The broker starts on demand and exits after 5 idle minutes. It can attach to the app-server of the Codex desktop app (so tasks show up there) or start a private one.

On Windows, the CLI reaches the broker through a named pipe. On macOS and Linux it uses a Unix socket in the data directory. If the socket path is too long (the shared limit is 104 bytes), both sides use `/tmp/cxb-<uid>` instead; that directory must be owned by the current user, have mode `0700`, and not be a symbolic link.

## Requirements

- Windows with PowerShell 7, macOS, or native Linux x86_64. WSL 2 on x86_64 is supported when Bun, Codex and cxb are the Linux versions and the install directory, data root and workspace stay in the Linux filesystem; WSL 1 is not supported.
- [Bun](https://bun.sh/) (developed and tested with 1.4.5)
- [Rust](https://rustup.rs/) (to build the broker)
- [Codex CLI](https://github.com/openai/codex) 0.173 or later: `npm install -g @openai/codex`, then `codex login`
- On Linux: bash, and bubblewrap for Codex's sandbox (`sudo apt install bubblewrap` or `sudo dnf install bubblewrap`). Without it, Codex tries a bundled copy, which may not work on systems that restrict unprivileged user namespaces, such as Ubuntu 23.10 and later.

## Install

### Windows

```powershell
git clone https://github.com/Dugumo2/codex-bridge.git
cd codex-bridge
pwsh -File install.ps1                       # installs to %USERPROFILE%\.cxb by default
pwsh -File install.ps1 -Prefix C:\tools\cxb  # or a directory of your choice
```

### macOS and Linux

Installs to `~/.cxb` by default:

```bash
git clone https://github.com/Dugumo2/codex-bridge.git
cd codex-bridge
./install.sh
```

Or choose another directory with `--prefix`:

```bash
./install.sh --prefix ~/tools/cxb
```

On Linux, use the same installer. In WSL 2, keep the repository, install directory, data root and workspace in the Linux filesystem (for example under `~`); the installer refuses `/mnt/` prefixes or repositories and a Windows-side `codex` found through `/mnt/`.

The installer builds the release broker, bundles the CLI, and creates:

| Location | Contents |
|---|---|
| `<Prefix>/bin/cxb` (Windows: also `cxb.cmd`) | Command wrappers |
| `<Prefix>/scripts/cxb.js`, `cxb-broker` (Windows: `cxb-broker.exe`) | The CLI and the broker |
| `<Prefix>/prompts/` | Built-in templates |
| `<Prefix>/skill/cxb/SKILL.md` | The generated Claude Code skill (for review) |

The installer **does not change PATH and does not register the skill** unless asked. When it finishes, it prints PATH commands (on macOS and Linux, an `export PATH=...` line and a `fish_add_path ...` line). Use a directory of its own for the install: on reinstall, `scripts`, `prompts`, `skill` and `bin` in it are replaced as a whole. Once PATH is updated (open a new terminal on Windows; on macOS and Linux run the `export` line or reload your profile, or use the fish command), check the setup:

```
cxb doctor
```

## Use with Claude Code

Register the skill so Claude knows when and how to call cxb. This writes `<SkillDir>/cxb/SKILL.md`.

Windows:

```powershell
pwsh -File install.ps1 -SkillDir $env:USERPROFILE\.claude\skills
```

macOS and Linux:

```bash
./install.sh --skill-dir ~/.claude/skills
```

Then ask Claude to delegate, for example "have Codex implement this and review the diff". The skill tells Claude how to write a brief, pick flags, run long tasks in the background, handle the inbox and check the result.

## Quick start

| Command | What it does |
|---|---|
| `cxb run "What does this project do?" -s read-only` | Run a task; the result goes to stdout |
| `cxb run --approval auto -f prompt.md` | Allow MCP tools and web search |
| `cxb review --mode uncommitted` | Review uncommitted changes (always read-only) |
| `cxb run --resume <thread-id> "Also check the error handling"` | Continue the same thread |
| `cxb run --detach "A long task..."`, then `cxb wait <thread-id>` | Host the task in the broker and wait for it later. With [notifications](#notifications) on, Claude is woken up instead of waiting |
| `cxb inbox`, then `cxb reply <item-id> yes` | Answer approvals, questions and forms |
| `cxb show <thread-id> --log` | Show the full local log |

Run `cxb --help` or `cxb <command> --help` for every option. The generated `SKILL.md` documents exit codes and recovery steps in detail.

### Sub-agents

When a task uses sub-agents, cxb waits for them and summarizes their results in the same run. If sub-agents assign work directly to each other (`followup_task` or `send_message` between siblings), the turns this wakes cannot be attributed and are reported as `归属未确认` (attribution unconfirmed), so the summary may miss them. For complete results, ask in the prompt that sub-agents hand such work back to the parent thread (usually the root) and let it relay.

### Notifications

By default Claude waits for a hosted run with `cxb wait`. Turn notifications on to have the broker wake Claude up instead:

```
cxb config notify on
```

- Applies to `cxb run --detach`, to runs and reviews handed to the broker because Codex asked something, and to a `cxb wait` that gets cut off. Claude can finish its turn after starting the run.
- One message is sent when the whole run ends, sub-agents included, and one when new questions or approvals arrive. It contains only the status and the command to run next, never Codex's output.
- It uses Claude Code's [session inbox](https://code.claude.com/docs/en/cross-session-messaging#the-sessions-inbox-socket), on Windows, macOS and Linux, and only works for commands Claude Code runs itself. It needs Claude Code 2.1.224 or later (2.1.234 on Windows). Claude shows the message as coming from another session.
- Whether a session accepts the message is up to its `crossSessionInbound` setting. Without that setting, a session that skips permission prompts may hold the message for your approval; the desktop app cannot show that prompt, so the message is dropped after five minutes by default.
- The CLI passes the session's inbox address and token to the broker, which keeps them in memory only and never writes them to disk or logs.
- `cxb show` tells whether the message was sent, not whether Claude received it. Failed messages are not retried, and a broker restart drops pending ones; use `cxb wait` or `cxb show` in that case.

## Configuration

| Command | What it does |
|---|---|
| `cxb config` | Show all settings and where each value comes from |
| `cxb config approval auto` | Set a default (command-line flags still win) |
| `cxb config timeout --unset` | Restore the built-in default |
| `cxb config templates` | List built-in and user templates |

| Setting | Default | Meaning |
|---|---|---|
| `model`, `reasoning` | latest model, highest supported effort up to `xhigh` | Model and reasoning effort for new threads |
| `sandbox`, `approval` | `workspace-write`, `never` | Codex sandbox and approval policy |
| `timeout` | 3600 | How long a command waits, in seconds |
| `converge-timeout` | 3600 | Overall deadline for sub-agents to settle |
| `stall-timeout` | 600 | Stop a run after this many seconds without progress (`0` turns it off) |
| `upstream-error-policy` | `observe` | `stop-access` stops on HTTP 401, 402 or 403 |
| `notify` | `off` | `on` lets the broker message the Claude Code session that started a run (see [Notifications](#notifications)) |
| `mcp-disabled`, `mcp-when-never` | none, `keep` | MCP servers to turn off for cxb threads |
| `memory` | `false` | Let Codex remember new threads |
| `server` | `auto` | `auto` uses the desktop app's shared server when it is reachable, `shared` only uses it, `private` always starts a private one |
| `broker-idle-timeout` | 300 | Seconds before an idle broker exits |

Data lives in `~/.codex-bridge` (`%USERPROFILE%\.codex-bridge` on Windows; set `CXB_HOME` to move it): `config.json`, user templates in `templates/`, and each workspace's threads, runs and logs.

## Known limitations

- On Linux, only x86_64 is supported, natively or in WSL 2. ARM Linux and WSL 1 are not supported.
- In WSL 2, `/mnt/` (drvfs) is not supported for the install directory, data root or workspace; do not share `CXB_HOME` between Windows and WSL.
- Do not use the same data root concurrently from multiple hosts over NFS or another network filesystem.
- When cxb runs inside a systemd service with `PrivateTmp=yes`, its `/tmp` is private, so clients outside the service cannot connect to fallback sockets. With systemd-logind `KillUserProcesses=yes`, logging out also stops the broker.
- On systems where AppArmor restricts unprivileged user namespaces, Codex's sandbox may be blocked and commands may fail to run.
- If the broker is killed with `kill -9` on Linux, cxb cannot stop the Codex server it started. That server cleans up and exits by itself once it notices its input has closed, which can take a while, as on macOS.
- Work that sub-agents assign directly to each other is reported as unconfirmed (see [Sub-agents](#sub-agents)).
- With `server` set to `auto`, other clients of the desktop app can use the same thread at the same time; use `private` for batch or unattended work.

## Uninstall

1. Let the broker exit on its own (5 idle minutes by default), or run `cxb stop` on running tasks first.
2. Delete the install directory (`~/.cxb` by default; `%USERPROFILE%\.cxb` on Windows), `<SkillDir>/cxb` if you registered the skill, and `<Prefix>/bin` from your PATH (the shell profile `export PATH` entry or the fish user path entry you added) if you added it.
3. `~/.codex-bridge` (`%USERPROFILE%\.codex-bridge` on Windows) holds your settings and local records. Deleting it is up to you; threads on the Codex side are not affected. On macOS and Linux, `/tmp/cxb-<uid>` may hold fallback sockets and lock files; you can delete it after the broker exits.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md). CI runs the automated tests on Windows, macOS and Linux for every pull request. The changelog is in [CHANGELOG.md](CHANGELOG.md).

## License

MIT. See [LICENSE](LICENSE).

## References

- [Kevin7Qi/codex-collab](https://github.com/Kevin7Qi/codex-collab) (MIT): an early reference for this project. Some command names and a small amount of low-level code come from it; everything else was written from scratch.
