# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
A Chinese version is available in [CHANGELOG.zh-CN.md](CHANGELOG.zh-CN.md).

## [0.8.3] - 2026-12-24

cxb now speaks English as well as Chinese.

### Added

- Commands, help, errors, notifications, run logs, the installers and the skill are available in English and Chinese. cxb uses the `language` setting if there is one, then `LC_ALL`, `LC_MESSAGES` or `LANG`, then the system language: Chinese systems get Chinese, everything else gets English. Choose one with `cxb config language en` or `cxb config language zh`.
- The rules and continuation prompts cxb sends to Codex, and the `collab` template, use the same language.

### Changed

- On systems that are not set to Chinese, output that used to be Chinese is now English. Run `cxb config language zh` to keep Chinese.
- In JSON output, these values are now fixed codes instead of Chinese text: `modelSource` and `reasoningSource` of `cxb run` (such as `thread`), the log event names in `kind` of `cxb show` (such as `turnStarted`), the `status` of threads being archived or deleted in `cxb ls` (such as `archivePending`), and the `mode` of MCP servers in `cxb doctor` (such as `unset`). Scripts that compare the old values need to be updated. Logs written by earlier versions can still be read; text already in them stays Chinese.
- The skill in the Claude Code plugin is now in English. The installer registers the Chinese or English one to match the language.

### Fixed

- cxb only says a task has stopped once the stop is confirmed. The notification at the end of a run, the message for `--upstream-error-policy stop-access` and `cxb stop --abandon` used to say it had stopped, or that a stop had been sent, when that was not known. They now say it is stopping, or that the stop is not confirmed and work may still be running.

## [0.8.2] - 2026-12-24

This release can archive threads you have not touched for a long time, and fixes a reply that was reported as failed after it had been delivered.

### Added

- `cxb config auto-archive 30`: when you start a run, cxb also archives the Codex threads it created that have been idle for more than 30 days. It runs in the background, at most once a day. Threads are archived, not deleted, and can be restored in Codex; pinned threads, threads in a section and threads in use are left alone. Off by default; accepts 30–3650 days.

### Fixed

- `cxb reply` no longer reports "expired, withdrawn or not found" when the answer had reached Codex and the run ended right after it.

## [0.8.1] - 2026-12-24

This release installs with one command, no longer needs Rust, and supports Linux on ARM64.

### Added

- Every release now provides packages for Windows x64, macOS (Apple silicon and Intel) and Linux (x86_64 and ARM64). The installer downloads the package and checks its checksum by default; `-FromSource` and `--from-source` still build from source.
- Support for Linux on ARM64.
- A Claude Code plugin with the cxb skill: run `/plugin marketplace add Dugumo2/codex-bridge`, then `/plugin install cxb@codex-bridge` in Claude Code. The cxb command is still installed separately.
- `cxb update` updates to the latest release and `cxb uninstall` removes cxb. Neither changes any file while a task is running or waiting for an answer.

### Changed

- `cxb ls` now reads Codex's thread index instead of scanning every session file, which makes it much faster. It still does the full scan when the index is empty or with `--all`.
- The broker for Windows no longer needs the VC runtime, and the broker for Linux no longer depends on the system's glibc version.
- Reinstalling asks idle brokers to exit first instead of waiting for them to time out, and no longer clears `bin` in the install directory.

### Fixed

- `cxb ls` could show fewer threads than `--limit` allows when the workspace had sub-agent threads.
- On Windows, `cxb.cmd` could fail to find the program when the install path contained non-ASCII characters.
- On Windows, Chinese output from `install.ps1` could be garbled when another program ran it.

## [0.8.0] - 2026-12-23

This release lets the broker wake up Claude Code when a run ends or needs an answer, on Windows, macOS and Linux.

### Added

- `cxb config notify on` turns on notifications. The broker then posts a short message to the Claude Code session that started a run when the whole run ends, sub-agents included, and when new questions or approvals arrive. Claude can finish its turn instead of keeping `cxb wait` running. It is off by default.
- Notifications apply to `cxb run --detach`, to runs and reviews handed to the broker because Codex asked something, and to a `cxb wait` that gets cut off. While `cxb wait` is still running, it returns the result itself and no message is sent for it.
- The message contains only the status and the command to run next. The session's inbox address and token stay in the broker's memory and are not written to disk or logs.
- `cxb show` and the `notify` field in JSON output tell whether a message was registered, sent, failed or dropped. `cxb doctor` shows whether notifications are on and whether the session provides an inbox.

### Known limitations

- Notifications need Claude Code 2.1.224 or later, or 2.1.234 or later on Windows.
- A session that refuses messages from other sessions does not receive them. A session that skips permission prompts may hold them for approval, and the desktop app cannot show that prompt.
- Claude Code does not confirm delivery, so "sent" does not mean that Claude has received the message. Failed messages are not retried, and a broker restart drops pending ones.

## [0.7.0] - 2026-12-23

This release adds support for Linux on x86_64, including WSL 2.

### Added

- cxb runs on Linux x86_64, natively or in WSL 2. In WSL 2, use the Linux versions of Bun, Codex and cxb, and keep the repository, the install directory, the data directory and the workspace in the Linux filesystem.
- `install.sh` installs on Linux. In WSL it refuses to install to or from a directory under `/mnt/`, and refuses to use the Windows version of Codex.
- On Linux, `cxb doctor` warns if bubblewrap, which Codex's sandbox uses, is not installed, or if the data directory is on a network filesystem. In WSL it reports a failure if Codex is the Windows version or the data directory is under `/mnt/`.

### Changed

- `install.sh` now also prints the command that adds cxb to PATH in the fish shell.

### Fixed

- On macOS, if the broker was killed while archiving or deleting a thread and a new broker started before the old Codex server had finished exiting, the operation could stay unfinished and block later changes to that thread. The new broker now keeps checking until the old server exits.

### Known limitations

- ARM Linux and WSL 1 are not supported.
- Several hosts must not use the same data directory at the same time over a network filesystem.
- On systems where AppArmor restricts unprivileged user namespaces, such as Ubuntu 23.10 and later, Codex's sandbox may be blocked and commands may fail to run.

### Development

- CI also runs the automated tests on Linux. It no longer caches Rust build output, because restoring and saving the cache took more time than it saved.

## [0.6.3] - 2026-12-23

This release fixes how the broker handles failed resumes of sub-agent threads: they no longer cause turns to be rejected that could have started, and the broker no longer starts a turn while it cannot receive a sub-agent thread's events.

### Fixed

- Before a turn starts on a parent thread, the broker resubscribes to the sub-agent threads it unsubscribed from earlier. If another client's resume of the same sub-agent thread fails at that point, the parent's turn is no longer rejected; the broker checks the thread and, if it is still running, resubscribes itself.
- When a resume of a sub-agent thread fails partway, the thread may already be running in Codex even though a query still reports it as not loaded. The broker now also checks Codex's list of running threads: it resubscribes if the thread is running and continues only if it is really unloaded. If the check itself fails, the turn is rejected with an error and can be retried. Previously the parent's turn could start while the broker received no events for that sub-agent thread.
- When a turn has to wait for several sub-agent threads to be resubscribed and another client unsubscribes one that was already done, the broker resubscribes to it before starting the turn.
- When a turn is started directly on a sub-agent thread and the resume before it fails because of a configuration key Codex does not recognize, the broker removes the key and tries once more, as it does for other threads.
- A resume that first times out and then returns an error counts as one failure, so the broker no longer starts rejecting turns for a few seconds earlier than it should.
- If the thread ID and the file path in a resume request refer to different threads, the broker no longer treats the requested sub-agent thread as resumed. If the sub-agent thread that was actually resumed was waiting to be retried after earlier failures, it no longer has to wait.

### Known limitations

- If all 4 attempts to release a thread fail or time out, the broker stops trying. The thread may then stay loaded until it is used and released again, or until the broker exits.
- The broker does not unsubscribe from a thread created with `thread/fork` if no turn is started on it.
- When a client resumes a thread by file path without a thread ID, the broker learns which thread it is only from the result, and may still unsubscribe from it before then.
- The broker keeps at most 200 threads waiting to be unsubscribed and 200 threads in use by clients, and drops the oldest beyond that. A dropped thread may never be unsubscribed; a dropped sub-agent thread may also be unsubscribed while a client is still using it.
- Once the broker has seen more than 1024 threads while running, checking whether two older sub-agent threads have been unloaded at the same time may invalidate each other's check, so the broker keeps querying Codex.

## [0.6.2] - 2026-12-22

This release improves how the broker releases threads: it unsubscribes from a thread only once nobody is using it, and retries if that fails.

### Changed

- The broker now unsubscribes from a thread after it has been idle for about 2 seconds, instead of as soon as a run ends. A turn started on the same thread right afterwards no longer triggers an unsubscribe and a resume.
- When a client resumes a thread through the broker, it counts as using the thread from the moment the request is sent until it starts a turn on the thread, unsubscribes, or disconnects, even if the resume fails or times out. A client that stays connected after a failed resume therefore keeps the broker from unsubscribing until it disconnects. `cxb` commands disconnect when they finish, so they are not affected.

### Fixed

- An unsubscribe that fails or times out is retried after 5, 10, and 20 seconds, for at most 4 attempts in total. Previously it was not retried, and the thread could stay loaded. Sub-agent threads that are released together with their parent already had their own retries, which are unchanged.
- A thread that cannot be unsubscribed yet, for example because a goal is active or the thread is still being watched after a stop, is now unsubscribed once that no longer applies.
- If a client creates or resumes a thread and disconnects without starting a turn, the broker now unsubscribes from that thread.
- When a client's own `thread/resume` or `thread/unsubscribe` overlaps with the broker's unsubscribe or turn start on the same thread, the broker now uses the order in which the requests were sent to decide whether the subscription is still valid. Previously some orderings could remove a subscription a client was using, unsubscribe twice, or start a turn on a subscription that was being released.
- If another client unsubscribes a thread that the broker has just resumed for a turn, the broker resumes it once more before starting the turn. If that happens again, the request fails instead of starting a turn on a thread the broker receives no events for.
- When old history is removed, threads waiting to be unsubscribed and threads a client is using are no longer pushed out by ordinary history.

### Known limitations

- If all 4 attempts to release a thread fail or time out, the broker stops trying. The thread may then stay loaded until it is used and released again, or until the broker exits.
- The broker does not unsubscribe from a thread created with `thread/fork` if no turn is started on it.
- When a client resumes a thread by file path without a thread ID, the broker learns which thread it is only from the result, and may still unsubscribe from it before then.
- The broker keeps at most 200 threads waiting to be unsubscribed and 200 threads in use by clients, and drops the oldest beyond that. A dropped thread may never be unsubscribed; a dropped sub-agent thread may also be unsubscribed while a client is still using it.
- In a few cases, a failed resume of a sub-agent thread causes a turn to be rejected that could have started: the thread already has a valid subscription but another client's resume of it fails; one resume first times out and then returns an error, and is counted as two failures, so the broker starts rejecting turns for a few seconds earlier than it should; or the resume fails because of a configuration key Codex does not recognize, and the broker does not get to retry without it. For the first two, trying again later is usually enough; for the third, remove the configuration key first.
- If the thread ID and the file path in a resume request refer to different threads, the broker may treat the requested sub-agent thread as resumed when it is not.

## [0.6.1] - 2026-12-17

This release fixes cases where the broker lost track of whether it was still subscribed to a thread, so it either kept a thread loaded that nobody was using or released a thread a client had just picked up.

### Fixed

- After Codex unloads a thread (the broker sees `thread/closed`, or a `thread/read` reports it as not loaded), the broker no longer treats its earlier subscription as still valid. The next turn started on that thread, including a direct `turn/start` and `cxb run --resume --continue`, subscribes again first instead of starting on a thread the broker no longer receives events for.
- If the broker cancels its own resume of a thread (the one sent before a turn, or by `--continue`) and that resume succeeds only after the thread was unloaded, the broker now unsubscribes instead of leaving the thread subscribed. For the resume sent before a turn, if a client resumes the same thread itself in the meantime, the broker leaves that client's subscription alone and unsubscribes only if the client's resume fails or times out.
- `cxb run --resume --continue` checks again, right before it starts the turn, that the thread is still subscribed. If the subscription was lost during the checks, it subscribes again; it resumes the thread at most twice in total and otherwise fails instead of starting the turn without a subscription.
- When a resume the broker sends itself (before a turn, for `--continue`, or when overriding a Guardian rejection) returns a result too large to read in full but clearly for the right thread, the request is still handled as before (for example `--continue` still reports the check as failed), but the broker now records the subscription it created and releases it later. Previously such a thread could stay loaded, together with its MCP servers, until the broker restarted. Such results, including a client's own resume, also clear earlier evidence that the thread had been closed, so `cxb stop` does not rely on stale evidence.
- A sub-agent thread that cxb had already released and that a client then resumes through the broker (for example with `cxb run --resume`) is no longer unsubscribed while that resume is in flight or after it succeeds. The broker unsubscribes it only if the client's resume fails or times out.
- After a released sub-agent thread loses its link to the parent thread (for example because the thread was deleted), unsubscribing it no longer sends `thread/unsubscribe` twice.

### Known limitations

- An automatic unsubscribe that fails, or that is held back (for example while a goal is active, or when a thread is removed from a stop watch early), is not retried, so the thread can stay loaded until the broker restarts.
- If a client resumes a thread directly and disconnects without starting a turn, nothing releases that subscription.
- When a client's own `thread/resume` or `thread/unsubscribe` overlaps with the broker's unsubscribe or turn start on the same thread, some orderings can still remove the client's subscription, unsubscribe twice, or reuse a subscription that is being released.
- On a long-running broker with a large history, removing old entries can also drop a pending unsubscribe for that thread.

## [0.6.0] - 2026-12-16

This release adds macOS support.

### Added

- macOS support. Install with `./install.sh`, which works with the bash 3.2 that ships with macOS. It installs to `~/.cxb` by default (`--prefix` to change it), registers the skill only when given `--skill-dir`, and does not change your shell profile; it prints the `export PATH=...` line to add.
- On macOS the CLI reaches the broker over a Unix socket in the data directory (`~/.codex-bridge`, or `CXB_HOME`). If that path is too long for a socket, both sides use `/tmp/cxb-<uid>` instead, and before listening or connecting they check that it is a real directory (not a symbolic link) owned by the current user with mode `0700`.
- On macOS, the private app-server, the proxy, and the diagnostic commands run by `cxb doctor` each run in their own process group, and cxb ends the whole group when it shuts that process down. This cleanup does not run if the broker itself is killed with `kill -9`.
- On macOS, if the broker is killed (for example with `kill -9`), the next broker start finds the socket left behind, confirms that nothing is listening on it, and replaces it.

### Changed

- The installers write a `.cxb-install` marker into the install directory. They install only into a new or empty directory, a directory with that marker, or an existing cxb install from an earlier version whose directories contain nothing but cxb's own files. Any other non-empty directory is left untouched and the install stops with an explanation, so pointing `--prefix` (or `-Prefix`) at a shared directory no longer deletes other files. On reinstall, `scripts`, `prompts`, `skill` and `bin` in the install directory are still replaced as a whole, so do not keep your own files there.

### Known limitations

- Linux is not supported yet. `install.sh` prints a warning there.

### Development

- CI runs the automated tests on macOS as well as Windows for every pull request.

## [0.5.2] - 2026-12-15

This release closes a gap in `cxb stop`: after a stop was confirmed, a sub-agent in the stopped tree could still start a new turn on its own and keep running.

### Added

- `cxb show <thread>` lists turns stopped this way, for example `确认停止后线程 … 又自动开了一轮 …，已补停` (a turn started automatically after the stop was confirmed; stopped). JSON output carries `stopDiagnostics.lateTurns`.

### Fixed

- After `cxb stop` confirms that a run with sub-agents has stopped, the broker keeps watching the stopped tree for 10 minutes. If a thread in the tree starts a new turn that belongs to the stopped run (for example, a sub-agent woken by a message that was already queued), the broker interrupts it. Turns from other runs or other clients are left alone. The watch ends early when the root thread starts a new run, when the thread is removed with `cxb rm`, or when the broker restarts.

### Known limitations

- During the 10-minute watch the broker stays subscribed to the watched threads, so Codex keeps them loaded together with their MCP servers until the watch ends.

## [0.5.1] - 2026-12-12

This release makes `cxb stop` reliable for runs where sub-agents assign work to each other, accepts reasoning efforts that new models add, and shows which MCP servers a running thread is actually connected to.

### Added

- `cxb show <thread>` reports the MCP servers the thread is actually connected to, for example `MCP 实际连接：已连接 context7；已关闭 backlog、serena` (connected / disabled). JSON output carries `mcpStatus`. The status is read from the thread's existing connections and starts no new servers. Threads that have already finished and are no longer loaded show nothing extra, so their output is unchanged.

### Changed

- `-r` and `cxb config reasoning` accept any well-formed effort name, such as the new `persistent`, instead of a fixed list. The model catalog decides: an effort the catalog does not list is still sent as given, with a notice, and the server makes the final call. Automatic selection still picks only from known efforts, up to `xhigh`.
- `doctor` points to `cxb show <thread>` for the actual MCP connection state of a running thread.

### Fixed

- `cxb stop` now also interrupts sub-agent turns that were started by another sub-agent (for example a sibling's `followup_task`), and turns that a sub-agent starts on its own right after being interrupted. Previously these turns kept running and the stop was reported as unconfirmed after 40 seconds. A turn is interrupted only when it can be traced back to the run being stopped; turns from other runs or other clients are left alone. This applies to both private and shared app-servers.
- When stopping a single run (`--run`), background commands whose owner can be proven are terminated even if the same list contains commands of unknown owner; the unknown ones are still reported as a conflict.

### Known limitations

- Turns that sub-agents start for each other are still reported as `归属未确认` (attribution unconfirmed) and are not included in the final summary, although `cxb stop` can now stop them. For complete results, route such work through the parent thread.

## [0.5.0] - 2026-12-12

This release focuses on the reliability of runs that use sub-agents. It improves how results are attributed to sub-agents, how the CLI waits for them to finish, how long sub-agent discovery may take, and how oversized messages are handled. Output whose owner cannot be confirmed is now listed in the result coverage instead of being silently dropped.

### Added

- Result coverage now reports sub-agent output that could not be attributed to the current run: `归属未确认 N（列出 M）` (attribution unconfirmed N, listed M) in text output, and `unconfirmed`, `unconfirmedListed` and `unconfirmedIncomplete` in JSON.
- Before printing the final result, the CLI fetches the latest coverage counts from the broker. If they cannot be fetched, the output says `统计未能确认` (counts unconfirmed) and JSON carries `coverageUnknown: true`.
- `show --log --tree` summarizes unconfirmed sub-agent output by run, thread and turn; `--full` shows the text.
- Two subscription-sharing errors from the upstream service (unsupported capability, usage limit exceeded) are recognized and explained, with a suggested fix. The usage-limit error can trigger `--upstream-error-policy stop-access`.

### Changed

- Sub-agent discovery now times out only when no progress is made, with a hard upper bound. Convergence and `cxb stop` no longer time out repeatedly on large or slow sub-agent trees.
- Follow-ups to sub-agents are matched to the turns they start using the upstream submission ID. Turns that cannot be matched are reported as unconfirmed instead of being guessed.
- The CLI and the broker now share the same version number, starting at 0.5.0.
- The skill guide and the README explain that, for complete results, sub-agents should hand work back to their parent instead of assigning it to each other directly.

### Fixed

- A single upstream message larger than 10 MiB no longer makes the broker exit. Only the request that received it fails, and result reads retry with smaller pages.
- Turn status for sub-agents with very long histories is read in pages.
- The tree log no longer reports false "record gaps" when sibling sub-agents wake each other in quick succession. Unconfirmed summaries are saved, and a confirmed copy is written once ownership is known.
- Convergence no longer waits for the overall deadline after a sub-agent finishes a turn it started on its own.
- A parent thread snapshot no longer marks a running sub-agent turn as finished.
- Record changes made while the state is being written to disk are no longer lost.
- Operations the upstream has confirmed as complete can no longer be overwritten by late retries or errors.
- When an internal registry is full, stale entries are evicted first. Waits on a shared connection whose local timeout has fired now end at their deadline.
- `doctor` no longer misjudges its overall deadline when timers fire late.
- Several edge cases in matching session-file records to follow-ups.

### Known limitations

- When sub-agents assign work to each other directly, the turns they wake are still reported as unconfirmed. For complete results, route that work through the parent thread.

### Development

- Tests verify a process's identity before reclaiming it by process ID.
- Bun 1.4.5 is recommended.

## [0.4.0] - 2026-11-07

First public release.

### Sub-agents and resuming

- `cxb wait --tree` and `cxb show --log --tree` show the sub-agent tree of a run, each sub-agent's result, and an aggregated log. Result reads have an overall window and a per-read deadline; results that are unavailable or truncated are marked as such.
- `run --resume` can continue a thread that has sub-agents. A hand-off note is generated automatically, and only sub-agents that belong to the current run are counted, including after a broker restart.
- The parent thread can follow up with a sub-agent (`followup_task`) or leave it a message (`send_message`) without getting stuck waiting for it. New threads are paired using upstream raw events. After a restart, where raw events are not available, the broker reads only the session file of the thread in question, as returned by the protocol, and does not store its contents. If a Codex update changes the file format, pairing falls back to a looser mode.
- Diagnostics `pairingMode`, `pairingSource`, `fallbackReason`, `awaitingPairingSince` and `receiverStates` are available through `cxb show <thread> --json`.

### Architecture and commands

- The package is named `codex-bridge` and the command is `cxb`. It drives the Codex app-server from Claude Code.
- The per-workspace broker (`cxb-broker`) is written in Rust. It connects to the app-server over JSON-RPC, either to the shared server of the desktop app or to a private server it starts itself, and manages detached runs and pending requests.
- 11 commands:
  - `run` dispatches a task;
  - `review` runs a read-only review;
  - `show` shows results and logs;
  - `ls` lists threads;
  - `inbox` lists pending requests;
  - `reply` answers questions, approvals and MCP forms;
  - `wait` waits for a run or a request;
  - `stop` stops a run;
  - `rm` archives or deletes a thread;
  - `config` manages settings and templates;
  - `doctor` checks the environment.
- Exit codes, stdout and stderr have well-defined roles, and `--json` returns structured results. `show --follow` tracks progress live, and logs are separated by run ID.
- `run --resume --continue` builds a continuation prompt from the original request, completed steps, observed changes and unconfirmed operations. A plain resume reuses the model and reasoning effort of the thread's most recent eligible run by default.

### Collaboration and sub-agent convergence

- Questions, approvals, Guardian rejections and MCP forms go to an inbox, and waiting can resume after a reply. Two templates are included: `collab` and the read-only `plan-review`.
- When a run spawns or follows up with sub-agents, the CLI waits for the managed descendants to settle, then hands the available results back to the parent thread for a summary. The parent turn ending does not mean the run is complete; output produced in the meantime is labeled as intermediate.
- Convergence has its own overall deadline, a cap on summary turns and a budget. Truncated, unavailable or omitted results are reported explicitly. Convergence does not imply that every sub-task succeeded. Stopping verifies the managed subtree and background commands that are confirmed to belong to the run.
- Goals can run over several autonomous turns, bounded by a token budget, a limit on consecutive turns with no action, and a limit on automatic parent turns.

### Diagnostics and run control

- Upstream errors are shown on stderr as they happen and are included in `ls`, `show` and JSON output. Errors from sub-agents are reported per thread and attached to the parent run. Sensitive content is redacted.
- `--stall-timeout` (600 seconds by default, `0` to disable) stops a run that makes no progress. Repeated upstream errors do not count as progress, and the timer pauses while waiting for an approval or an answer. Detached runs are covered too.
- `--upstream-error-policy stop-access` stops a run on structured authentication, payment or permission errors (HTTP 401, 402, 403). The default only observes. Stop diagnostics distinguish a requested stop from a confirmed one.
- MCP servers can be turned off per thread with `mcp-disabled`, `mcp-when-never`, `--mcp` and `--no-mcp`. This applies to cxb threads and their sub-agents and does not modify the Codex configuration file. When resuming a thread that is still in use, the upstream may apply the override later.
- Child threads are unsubscribed together with their root thread and can be subscribed again when needed. Active child threads are protected and stay registered until the unsubscribe is confirmed.
- `cxb wait` keeps a single wait per thread. A new wait replaces the old one, which exits with code `10`.

### Development

- `bun run test:shards` runs the CLI test suite in 3 parallel shards.
- Test temporary directories follow `TEMP` and `TMP`. The install script builds inside the repository by default.

[0.8.3]: https://github.com/Dugumo2/codex-bridge/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/Dugumo2/codex-bridge/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/Dugumo2/codex-bridge/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/Dugumo2/codex-bridge/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/Dugumo2/codex-bridge/compare/v0.6.3...v0.7.0
[0.6.3]: https://github.com/Dugumo2/codex-bridge/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/Dugumo2/codex-bridge/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/Dugumo2/codex-bridge/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/Dugumo2/codex-bridge/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/Dugumo2/codex-bridge/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/Dugumo2/codex-bridge/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/Dugumo2/codex-bridge/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/Dugumo2/codex-bridge/releases/tag/v0.4.0
