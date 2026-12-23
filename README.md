<p align="center">
  <img src="assets/cxb-banner.svg" alt="cxb: drive Codex from Claude Code" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Dugumo2/codex-bridge/releases"><img src="https://img.shields.io/github/v/release/Dugumo2/codex-bridge?label=version&sort=semver" alt="Version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/Dugumo2/codex-bridge" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS-0078D6" alt="Platform: Windows, macOS">
  <img src="https://img.shields.io/badge/Codex%20CLI-0.173%2B-10A37F" alt="Codex CLI 0.173+">
  <img src="https://img.shields.io/badge/broker-Rust-DEA584" alt="Broker: Rust">
  <img src="https://img.shields.io/badge/CLI-Bun-F9F1E1" alt="CLI: Bun">
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">中文</a></p>

**cxb** lets [Claude Code](https://docs.anthropic.com/en/docs/claude-code) hand work to [OpenAI Codex](https://github.com/openai/codex) and get the result back in the same session. You can run tasks, review code, continue a thread, answer Codex's approvals and questions, and wait for Codex sub-agents to finish. Everything is plain commands with stable exit codes and JSON output.

> Status: 0.6.3. **Windows and macOS.** Tested with Codex CLI 0.177.4 and Bun 1.4.5.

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
- **An inbox for Codex's requests.** Questions, approvals, Guardian rejections and MCP forms are queued; `cxb inbox` lists them and `cxb reply` answers them.
- **Sub-agent aware.** When a task uses sub-agents, cxb waits for them to settle and folds their results into the same run. `cxb wait --tree` and `cxb show --log --tree` show the tree, each sub-agent's result, and a merged timeline. Result coverage reports what was truncated, unavailable, or could not be attributed.
- **Resume and continue.** `--resume` continues a thread with its previous model and reasoning effort. `--resume --continue` picks up a stopped run with a prompt built from the original request, finished steps and observed changes.
- **Run control.** A no-progress timeout (`--stall-timeout`), an optional stop on authentication, payment or permission errors (`--upstream-error-policy stop-access`), goals with token budgets, and per-thread MCP switches (`--mcp`, `--no-mcp`).
- **Diagnostics.** Upstream errors appear on stderr as they happen; `cxb show` and `cxb ls` keep them; `cxb doctor` checks the whole setup.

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

## Requirements

- Windows with PowerShell 7, or macOS
- [Bun](https://bun.sh/) (developed and tested with 1.4.5)
- [Rust](https://rustup.rs/) (to build the broker)
- [Codex CLI](https://github.com/openai/codex) 0.173 or later: `npm install -g @openai/codex`, then `codex login`

## Install

### Windows

```powershell
git clone https://github.com/Dugumo2/codex-bridge.git
cd codex-bridge
pwsh -File install.ps1                       # installs to %USERPROFILE%\.cxb by default
pwsh -File install.ps1 -Prefix C:\tools\cxb  # or a directory of your choice
```

### macOS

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

The installer builds the release broker, bundles the CLI, and creates:

| Location | Contents |
|---|---|
| `<Prefix>/bin/cxb` (Windows: also `cxb.cmd`) | Command wrappers |
| `<Prefix>/scripts/cxb.js`, `cxb-broker` (Windows: `cxb-broker.exe`) | The CLI and the broker |
| `<Prefix>/prompts/` | Built-in templates |
| `<Prefix>/skill/cxb/SKILL.md` | The generated Claude Code skill (for review) |

The installer **does not change PATH and does not register the skill** unless asked. When it finishes, it prints a PATH command (on macOS, an `export PATH=...` line you can run in the current shell or add to your shell profile). Use a directory of its own for the install: on reinstall, `scripts`, `prompts`, `skill` and `bin` in it are replaced as a whole. Once PATH is updated (open a new terminal on Windows; on macOS run the `export` line or reload your profile), check the setup:

```
cxb doctor
```

## Use with Claude Code

Register the skill so Claude knows when and how to call cxb. This writes `<SkillDir>/cxb/SKILL.md`.

Windows:

```powershell
pwsh -File install.ps1 -SkillDir $env:USERPROFILE\.claude\skills
```

macOS:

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
| `cxb run --detach "A long task..."`, then `cxb wait <thread-id>` | Host the task in the broker and wait for it later |
| `cxb inbox`, then `cxb reply <item-id> yes` | Answer approvals, questions and forms |
| `cxb show <thread-id> --log` | Show the full local log |

Run `cxb --help` or `cxb <command> --help` for every option. The generated `SKILL.md` documents exit codes and recovery steps in detail.

### Sub-agents

When a task uses sub-agents, cxb waits for them and summarizes their results in the same run. If sub-agents assign work directly to each other (`followup_task` or `send_message` between siblings), the turns this wakes cannot be attributed and are reported as `归属未确认` (attribution unconfirmed), so the summary may miss them. For complete results, ask in the prompt that sub-agents hand such work back to the parent thread (usually the root) and let it relay.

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
| `mcp-disabled`, `mcp-when-never` | none, `keep` | MCP servers to turn off for cxb threads |
| `memory` | `false` | Let Codex remember new threads |
| `server` | `auto` | `auto` uses the desktop app's shared server when it is reachable, `shared` only uses it, `private` always starts a private one |
| `broker-idle-timeout` | 300 | Seconds before an idle broker exits |

Data lives in `~/.codex-bridge` (`%USERPROFILE%\.codex-bridge` on Windows; set `CXB_HOME` to move it): `config.json`, user templates in `templates/`, and each workspace's threads, runs and logs.

## Known limitations

- Windows and macOS only; Linux is not supported yet.
- Work that sub-agents assign directly to each other is reported as unconfirmed (see [Sub-agents](#sub-agents)).
- With `server` set to `auto`, other clients of the desktop app can use the same thread at the same time; use `private` for batch or unattended work.

## Uninstall

1. Let the broker exit on its own (5 idle minutes by default), or run `cxb stop` on running tasks first.
2. Delete the install directory (`~/.cxb` by default; `%USERPROFILE%\.cxb` on Windows), `<SkillDir>/cxb` if you registered the skill, and `<Prefix>/bin` from your PATH (on macOS, the `export PATH` line in your shell profile) if you added it.
3. `~/.codex-bridge` (`%USERPROFILE%\.codex-bridge` on Windows) holds your settings and local records. Deleting it is up to you; threads on the Codex side are not affected.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md). CI runs the automated tests on Windows and macOS for every pull request. The changelog is in [CHANGELOG.md](CHANGELOG.md).

## License

MIT. See [LICENSE](LICENSE).

## References

- [Kevin7Qi/codex-collab](https://github.com/Kevin7Qi/codex-collab) (MIT): an early reference for this project. Some command names and a small amount of low-level code come from it; everything else was written from scratch.
