<p align="center">
  <img src="assets/cxb-banner.svg" alt="cxb：在 Claude Code 里驱动 Codex" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Dugumo2/codex-bridge/releases"><img src="https://img.shields.io/github/v/release/Dugumo2/codex-bridge?label=version&sort=semver" alt="版本"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/Dugumo2/codex-bridge" alt="许可证：MIT"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-0078D6" alt="平台：Windows、macOS、Linux">
  <img src="https://img.shields.io/badge/Codex%20CLI-0.173%2B-10A37F" alt="Codex CLI 0.173+">
  <img src="https://img.shields.io/badge/broker-Rust-DEA584" alt="broker：Rust">
  <img src="https://img.shields.io/badge/CLI-Bun-F9F1E1" alt="CLI：Bun">
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">中文</a></p>

**cxb** 让 [Claude Code](https://docs.anthropic.com/en/docs/claude-code) 把活交给 [OpenAI Codex](https://github.com/openai/codex)，结果直接回到同一个会话。可以派任务、审查代码、续聊、回答 Codex 中途的审批和提问，并等 Codex 的子代理全部做完。全部是普通命令，退出码稳定，支持 JSON 输出。

> 当前版本：0.8.3。支持 **Windows、macOS 和 Linux（x86_64 与 ARM64，含 WSL 2）**。

## 为什么需要它

在智能体里直接调 `codex exec`，做一次性的短活没问题，真要委派工作就不够用了：

- **长任务比调用活得久。** 一个任务可能跑十几分钟，调用方一断，活要么丢了，要么没人看着继续跑。
- **Codex 会中途发问。** 审批、提问、MCP 表单都要有人回答，一次性调用没地方接。
- **子代理各干各的。** Codex 派出子代理后，父线程的轮可能早早结束，这时读父线程的输出会漏掉大部分工作。
- **智能体要结构化结果。** 自由文本、失败方式不清楚，很难据此决定下一步。

cxb 在每个工作区跑一个小 broker，由它保持和 `codex app-server` 的连接，工作可以托管、查看、停下等回答、再接着做；命令行则给 Claude 一套可预期的命令、退出码和 JSON。

## 提供什么

- **派任务与审查。** `cxb run` 派发任务；`cxb review` 只读审查分支、未提交改动或某个提交。
- **托管运行。** 加 `--detach` 把运行交给 broker，调用方退出也不受影响，之后用 `cxb wait` 接上。不加 `--detach` 时一断开 Codex 就停下，进度保留，可用 `--continue` 接着做。
- **主动叫醒 Claude。** 执行 `cxb config notify on` 后，运行结束或需要回答时，broker 会给发起这次运行的 Claude Code 会话发一条短消息，Claude 不必一直挂着命令等。见[主动推送](#主动推送)。
- **收件箱。** 提问、审批、Guardian 拒绝和 MCP 表单进收件箱，`cxb inbox` 查看，`cxb reply` 回答。
- **认得子代理。** 任务用了子代理时，cxb 等它们收敛，再把结果汇总到同一次运行。`cxb wait --tree` 和 `cxb show --log --tree` 显示子代理树、各自结果和合并后的时间线；结果覆盖会列出被截断、读不到或无法确认归属的部分。
- **续聊与续跑。** `--resume` 沿用线程原来的模型和推理强度继续；`--resume --continue` 用原始要求、已完成步骤和观察到的改动生成提示，接着做被停下的运行。
- **运行控制。** 无进展期限（`--stall-timeout`）、遇到认证、付费、权限错误即停（`--upstream-error-policy stop-access`）、带 token 预算的 goal、按线程开关 MCP（`--mcp`、`--no-mcp`）。
- **诊断。** 上游报错即时显示在标准错误里，`cxb show`、`cxb ls` 会保留；`cxb doctor` 检查整套环境，在 Linux 上还会提示缺少 bubblewrap 和 WSL 里容易踩的坑。

## 工作方式

```mermaid
flowchart LR
  CC["Claude Code"] -->|"cxb 命令"| CLI["cxb 命令行<br/>（TypeScript，Bun）"]
  CLI -->|"命名管道 / Unix 套接字"| B["cxb-broker<br/>（Rust，每个工作区一个）"]
  B -->|"JSON-RPC"| AS["codex app-server"]
  AS --> S["Codex 线程<br/>与子代理"]
  B --- D[("本地记录<br/>~/.codex-bridge")]
```

broker 按需启动，空闲 5 分钟自动退出。它可以接入 Codex 桌面应用的 app-server（任务会显示在桌面应用里），也可以自己起一个私有的。

Windows 上 CLI 通过命名管道连接 broker；macOS 和 Linux 上使用数据目录里的 Unix 套接字。套接字路径太长（统一按 104 字节上限判断）时，两端都改用 `/tmp/cxb-<uid>`；该目录必须归当前用户所有、权限为 `0700`，且不能是符号链接。

## 前置条件

- Windows 加 PowerShell 7、macOS，或 Linux（x86_64 或 ARM64）。WSL 2 在 Bun、Codex、cxb 都用 Linux 版，且安装目录、数据根、工作区都在 Linux 文件系统里时受支持；WSL 1 不支持。
- [Bun](https://bun.sh/)（建议用 1.4.5）
- [Codex CLI](https://github.com/openai/codex) 0.173 及以上：`npm install -g @openai/codex`，再 `codex login`
- Linux 还需要 bash，以及 Codex 沙箱用的 bubblewrap（`sudo apt install bubblewrap` 或 `sudo dnf install bubblewrap`）。没装时 Codex 会尝试自带的一份，但在限制非特权用户命名空间的系统（如 Ubuntu 23.10 及以后）上可能用不了。

## 安装

Windows（PowerShell 7）：

```powershell
pwsh -NoProfile -c "irm https://github.com/Dugumo2/codex-bridge/releases/latest/download/install.ps1 | iex"
```

macOS 和 Linux：

```bash
curl -fsSL https://github.com/Dugumo2/codex-bridge/releases/latest/download/install.sh | bash
```

安装脚本会下载适合当前系统的安装包，核对校验和，装到 `~/.cxb`（Windows 为 `%USERPROFILE%\.cxb`）：

| 位置 | 内容 |
|---|---|
| `bin/cxb`（Windows 另有 `cxb.cmd`） | 命令包装 |
| `scripts/cxb.js`、`cxb-broker`（Windows 为 `cxb-broker.exe`） | CLI 与 broker |
| `prompts/` | 内置模板 |
| `skill/cxb/` | Claude Code 技能文件，中英文各一份 |

安装脚本**不改 PATH**，结束时会打印加入 PATH 的命令（macOS 和 Linux 上是 `export PATH=...` 与 `fish_add_path ...` 两行）。PATH 生效后（Windows 需新开终端；macOS 和 Linux 执行那行 `export` 或重新加载配置文件，或使用 fish 命令），检查一遍：

```
cxb doctor
```

WSL 2 里请把安装目录、数据根和工作区都放在 Linux 文件系统（例如 `~` 下）；安装脚本会拒绝 `/mnt/` 下的安装目录，以及经 `/mnt/` 找到的 Windows 侧 `codex`。

### 换目录或从源码安装

安装脚本下载成文件后可以带参数运行，完整说明用 `-Help` 或 `--help` 查看。请给 cxb 单独一个安装目录：重装时其中的 `scripts`、`prompts`、`skill` 会整体替换。

| Windows | macOS、Linux | 作用 |
|---|---|---|
| `-Prefix <目录>` | `--prefix <目录>` | 安装目录 |
| `-SkillDir <目录>` | `--skill-dir <目录>` | 同时把技能装到 `<目录>/cxb` |
| `-FromSource` | `--from-source` | 在克隆下来的仓库里编译安装，需要 [Rust](https://rustup.rs/) |

```bash
curl -fsSLO https://github.com/Dugumo2/codex-bridge/releases/latest/download/install.sh
bash install.sh --prefix ~/tools/cxb
```

```powershell
irm https://github.com/Dugumo2/codex-bridge/releases/latest/download/install.ps1 -OutFile install.ps1
pwsh -File install.ps1 -Prefix C:\tools\cxb
```

### 更新

```
cxb update
```

有新版时下载并装到原来的目录，用安装脚本注册过的技能一起更新。有任务在运行或等你回答时不会更新，等它们结束再试。cxb 不会自动检查更新。0.8.0 及更早的版本没有这个命令，重新运行一次安装命令即可，装在其他目录的要带上原来的目录参数。

## 在 Claude Code 中使用

安装技能，让 Claude 知道什么时候、怎么调用 cxb。推荐用插件，在 Claude Code 里依次运行：

```
/plugin marketplace add Dugumo2/codex-bridge
/plugin install cxb@codex-bridge
```

插件只带技能，cxb 命令仍要按上面的方法安装；没装时 Claude 会告诉你怎么装。插件的更新在 `/plugin` 里进行。

不想用插件，就在安装 cxb 时加技能目录参数，例如 `bash install.sh --skill-dir ~/.claude/skills`，Windows 为 `pwsh -File install.ps1 -SkillDir $env:USERPROFILE\.claude\skills`。两种方式选一种，都装会出现两份相同的技能；以前注册过技能的，改用插件前先删掉 `~/.claude/skills/cxb`。

插件里的技能是英文版；安装脚本按 cxb 的语言注册中文版或英文版。

之后直接让 Claude 委派即可，比如「让 Codex 实现这个功能，再审一遍改动」。技能里写明了怎么写任务说明、选参数、把长任务放后台、处理收件箱和核对结果。

## 快速开始

| 命令 | 作用 |
|---|---|
| `cxb run "这个项目是做什么的？" -s read-only` | 派任务，结果在标准输出 |
| `cxb run --approval auto -f prompt.md` | 允许使用 MCP 工具和联网搜索 |
| `cxb review --mode uncommitted` | 审查未提交改动（永远只读） |
| `cxb run --resume <线程ID> "再检查一下错误处理"` | 同一线程续聊 |
| `cxb run --detach "长任务……"`，之后 `cxb wait <线程ID>` | 交给 broker 托管，之后等结果；打开[主动推送](#主动推送)后不用等，会叫醒 Claude |
| `cxb inbox`，再 `cxb reply <事项ID> yes` | 回答审批、提问和表单 |
| `cxb show <线程ID> --log` | 查看完整本地日志 |
| `cxb update` | 更新到最新版 |

全部参数见 `cxb --help`、`cxb <命令> --help`；技能文件 [`SKILL.zh-CN.md`](plugin/SKILL.zh-CN.md) 详细写了退出码和出错后的处理办法。

### 子代理

任务用了子代理时，cxb 会等它们结束，并把结果汇总到同一次运行。子代理之间直接互相派活（兄弟间的 `followup_task`、`send_message`）时，被唤醒的那几轮无法确认归属，标为「归属未确认」，汇总可能缺这部分内容。需要完整结果时，在提示词里要求子代理之间不直接派活，交回父线程（通常是根）转派。

### 主动推送

默认情况下，Claude 用 `cxb wait` 等托管的运行。打开推送后，改由 broker 来叫醒 Claude：

```
cxb config notify on
```

- 适用于 `cxb run --detach`、因 Codex 提问而交给 broker 的运行和审查，以及中途断开的 `cxb wait`。Claude 派完活就可以结束本轮。
- 整次运行（包括子代理）结束时发一条，出现新的提问或审批时发一条。内容只有状态和下一步命令，不含 Codex 的输出。
- 它使用 Claude Code 的[会话信箱](https://code.claude.com/docs/en/cross-session-messaging#the-sessions-inbox-socket)，Windows、macOS、Linux 都可以用，只对 Claude Code 自己执行的命令有效，需要 Claude Code 2.1.224 或更高版本（Windows 上为 2.1.234）。Claude 会把它显示为另一个会话发来的消息。
- 会话收不收由它的 `crossSessionInbound` 设置决定。没有设置时，跳过权限提示的会话可能要等你批准才能收到；桌面版弹不出批准框，默认五分钟后丢弃。
- CLI 把会话的信箱地址和令牌交给 broker，broker 只放在内存里，不写进磁盘或日志。
- `cxb show` 会显示消息有没有发出，不代表 Claude 已经收到。发送失败不会重试，broker 重启后未发的消息会丢弃，这时用 `cxb wait` 或 `cxb show`。

## 配置

| 命令 | 作用 |
|---|---|
| `cxb config` | 查看全部配置及每个值的来源 |
| `cxb config approval auto` | 设置默认值（命令行参数仍然优先） |
| `cxb config timeout --unset` | 恢复内置默认 |
| `cxb config templates` | 列出内置与用户模板 |

| 配置项 | 默认值 | 含义 |
|---|---|---|
| `model`、`reasoning` | 最新模型，支持的最高强度（不超过 `xhigh`） | 新线程的模型与推理强度 |
| `sandbox`、`approval` | `workspace-write`、`never` | Codex 沙箱与审批策略 |
| `timeout` | 3600 | 命令等待的期限（秒） |
| `converge-timeout` | 3600 | 等子代理收敛的总期限（秒） |
| `stall-timeout` | 600 | 多少秒没有进展就停止运行（`0` 关闭） |
| `upstream-error-policy` | `observe` | 设为 `stop-access` 时，遇到 HTTP 401、402、403 即停 |
| `notify` | `off` | 设为 `on` 时，broker 会给发起运行的 Claude Code 会话发消息（见[主动推送](#主动推送)） |
| `auto-archive` | `off` | 设为天数（30–3650）时，自动归档 cxb 开的、超过这些天没动的 Codex 对话；置顶和正在使用的不动 |
| `mcp-disabled`、`mcp-when-never` | 无、`keep` | 为 cxb 线程关闭哪些 MCP 服务 |
| `memory` | `false` | 是否允许 Codex 记忆新线程 |
| `language` | 跟随环境 | `zh` 或 `en`。没设时依次看 `LC_ALL`、`LC_MESSAGES`、`LANG` 和系统语言，是中文就用中文，其余用英文 |
| `server` | `auto` | `auto` 在桌面应用的共享服务器可达时接入，`shared` 只用共享服务器，`private` 总是自起私有服务器 |
| `broker-idle-timeout` | 300 | broker 空闲多少秒后退出 |

数据目录是 `~/.codex-bridge`（Windows 为 `%USERPROFILE%\.codex-bridge`，可用 `CXB_HOME` 改到别处），包含 `config.json`、用户模板 `templates/`，以及各工作区的线程、运行记录和日志。

## 已知限制

- 不支持 WSL 1。
- WSL 2 里，安装目录、数据根或工作区不支持放在 `/mnt/`（drvfs）；Windows 与 WSL 不要共用 `CXB_HOME`。
- 不支持多台主机经 NFS 或其他网络文件系统同时使用同一数据根。
- cxb 在带 `PrivateTmp=yes` 的 systemd 服务里运行时，它的 `/tmp` 是私有的，服务外的客户端连不上回退套接字。systemd-logind 设 `KillUserProcesses=yes` 时，注销时 broker 也会被结束。
- 在 AppArmor 限制非特权用户命名空间的系统上，Codex 的沙箱可能被拦截，命令可能无法执行。
- 在 Linux 上用 `kill -9` 强杀 broker 时，cxb 来不及停掉自己启动的 Codex 服务器。该服务器发现输入关闭后会先清理再自行退出，可能要过一会儿，与 macOS 相同。
- 子代理之间直接派的活会标为「归属未确认」（见[子代理](#子代理)）。
- `server` 为 `auto` 时，桌面应用的其他客户端可能同时使用同一线程；批量或无人值守的任务请用 `private`。

## 卸载

```
cxb uninstall
```

删除安装目录里 cxb 的文件和安装脚本注册的技能；有任务在运行或等你回答时不会卸载。PATH 里的 `bin` 目录要自己去掉，插件在 `/plugin` 里卸载。

设置和本地记录默认保留在 `~/.codex-bridge`（Windows 为 `%USERPROFILE%\.codex-bridge`），加 `--purge` 一起删除，不可恢复；Codex 那边的线程不受影响。macOS 和 Linux 上，`/tmp/cxb-<uid>` 可能还有回退套接字与锁文件，卸载后可以删除。

## 开发

见 [CONTRIBUTING.md](CONTRIBUTING.md)；每个 PR 都由 CI 在 Windows、macOS 和 Linux 上跑自动化测试。更新日志见 [CHANGELOG.zh-CN.md](CHANGELOG.zh-CN.md)。

## 许可

MIT，见 [LICENSE](LICENSE)。

## 参考

- [Kevin7Qi/codex-collab](https://github.com/Kevin7Qi/codex-collab)（MIT）：本项目的早期参考，部分命令命名和少量底层代码沿用自它，其余均为重新编写。
