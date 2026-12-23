# codex-bridge（cxb）

Claude 与 Codex 协作的命令行工具：`cxb` CLI（TypeScript，bun 运行）经工作区 broker（Rust，`cxb-broker`）连接 `codex app-server` 的 JSON-RPC 协议。支持 Windows、macOS 与原生 Linux x86_64；x86_64 架构的 WSL 2 在 Linux 文件系统条件下支持，WSL 1 不支持。

## 开发

```
bun install
bun run src/cxb/main.ts --help          # 源码直接运行 CLI
cargo build --manifest-path broker-rs/Cargo.toml   # 调试版 broker（CLI 源码运行时按 broker-rs/target/debug 查找，或设 CXB_BROKER_BIN）
bun run typecheck
bun test                                # TS 全量（含 Rust broker 的黑盒与扩展用例，需先编好调试版 broker）
cargo test --manifest-path broker-rs/Cargo.toml
pwsh -File install.ps1 -Prefix <目录>    # 打包安装到并行目录试用（macOS/Linux：./install.sh --prefix <目录>）
```

提交前跑相关检查；编译目录、测试临时目录可用 `CARGO_TARGET_DIR`、`TEMP`、`TMP`（macOS/Linux 为 `TMPDIR`）放到空间充足的磁盘。

## 关键位置

| 位置 | 作用 |
|---|---|
| `src/cxb/main.ts` | CLI 入口：参数解析、工作区、连接 broker、命令分发（`HANDLERS`）、输出与清理 |
| `src/cxb/args.ts`、`help.ts` | 11 个命令的参数规格、帮助 |
| `src/cxb/contracts.ts` | 共用类型、退出码、`CxbError` |
| `src/cxb/broker-conn.ts` | 拉起与连接 broker、版本握手 |
| `src/cxb/run.ts`、`review.ts` | 派任务与审查；`continue-prompt.ts` 续跑；`ask-instructions.ts` 提问开关与开发者指令 |
| `src/cxb/show.ts`、`ls.ts`、`rm.ts`、`inbox.ts`、`reply.ts`、`wait.ts`、`stop.ts`、`config-cmd.ts`、`doctor.ts` | 其余命令；`command-session.ts` 是它们共用的请求包装与退出码归类 |
| `src/cxb/server-requests.ts`、`preflight.ts` | 服务端请求（审批、提问、MCP、Guardian）的处理与交接；审批预检 |
| `src/cxb/notify-target.ts`、`broker-rs/src/notify/` | 主动推送：读取会话信箱的环境变量；登记、正文与投递 |
| `src/cxb/ledger.ts`、`thread-ref.ts`、`wait-run.ts`、`stop-thread.ts` | 本地账本只读、线程 ID 解析、等待运行结果、停止 |
| `src/cxb/workspace.ts`、`config-schema.ts` | 工作区键与数据根、持久配置键表 |
| `src/cxb/terminal-text.ts` | 终端输出清洗与提问摘要 |
| `src/config.ts`、`rpc.ts`、`types.ts`、`models.ts`、`guardian.ts`、`git.ts` | 复用的底层模块（常量与模板、JSON-RPC 端点、协议类型、模型选择、Guardian 映射、git） |
| `broker-rs/` | Rust broker：认领与运行账本、inbox、停止、刹车、存储、app-server 接入 |
| `src/test-support/broker-harness.ts`、`src/cxb/test-fixtures/` | 测试夹具（拉起真实 broker、模拟 codex） |
| `src/prompts/*.md` | 内置模板 |
| `SKILL.md` | Claude Code 技能（安装时生成模板表） |

## 架构要点

- 数据根 `CXB_HOME`，默认 `~/.codex-bridge`（Windows 为 `%USERPROFILE%\.codex-bridge`）：`config.json`（CLI 写、broker 只读 `server`）、`templates/`、`workspaces/<键>/`（broker 写的线程索引、运行记录、日志，CLI 只读）。
- 工作区根取 git 顶层目录；工作区键是规范路径的 sha256 前 16 位；Windows 管道名 `\\.\pipe\cxb-<键>`，macOS 和 Linux 为数据根下的 Unix 套接字，路径超出统一按 104 字节判断的上限时改用 `/tmp/cxb-<uid>`。
- Linux 支持范围是原生 x86_64 与满足 Linux 文件系统条件的 x86_64 架构的 WSL 2；WSL 1 不支持。Linux 上不使用 `PR_SET_PDEATHSIG`（它按线程触发，tokio 的工作线程退出就会误杀子进程）；broker 被 `kill -9` 后，私有 app-server 发现标准输入关闭会自行退出。
- broker 每个工作区一个，空闲 5 分钟退出；CLI 版本与 broker 不符时，在 broker 空闲时替换它。
- 主动推送按运行登记在 broker 内存里，信箱地址和令牌不写进任何文件、日志或输出，broker 重启即失效。只在整次运行收敛结束、出现新的待答事项时推送；命令自己会展示的事项不重复推，投递失败不重试。正文不带 Codex 的输出。
- 退出码见 `src/cxb/contracts.ts` 的 `EXIT`。
- 只用 bun 运行 TypeScript，不用 npm、yarn、pnpm。
