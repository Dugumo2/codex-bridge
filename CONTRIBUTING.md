# 参与开发 codex-bridge（cxb）

## 前置条件

- Windows、macOS 或 Linux（x86_64、ARM64）：broker 在 Windows 上用命名管道与 Windows API，在 macOS 和 Linux 上用 Unix 套接字；Windows 还需要 PowerShell 7（`install.ps1`），Linux 还需要 bash；运行测试还需要 procps-ng 的 `ps`。WSL 2 按 [README.zh-CN.md](README.zh-CN.md) 的 Linux 文件系统条件使用，WSL 1 不支持
- [Bun](https://bun.sh/) >= 1.0、[Rust](https://rustup.rs/)（cargo）、[Codex CLI](https://github.com/openai/codex)（带 `app-server`）

## 开发环境

```
bun install
cargo build --manifest-path broker-rs/Cargo.toml
bun run src/cxb/main.ts --help
```

源码运行时 CLI 在 `broker-rs/target/debug/cxb-broker.exe`（macOS 和 Linux 为 `cxb-broker`）查找 broker；也可以用 `CXB_BROKER_BIN` 指定。编译目录可用 `CARGO_TARGET_DIR` 放到大容量盘。

## 验证

每个 PR 由 CI 在 Windows、macOS 和 Linux 上跑下面全部检查（格式与类型检查只在 Windows 上跑）。本地跑改动影响到的测试，以及 CI 覆盖不到的真实上游测试。

```
cargo fmt --check --manifest-path broker-rs/Cargo.toml
cargo clippy --all-targets --manifest-path broker-rs/Cargo.toml -- -D warnings
cargo test --manifest-path broker-rs/Cargo.toml
bun run typecheck
bun test
bun run test:shards
```

- `bun test` 是 TS 全量，包含 Rust broker 的黑盒（`src/broker-server.test.ts`）与扩展用例（`src/broker-ext*.test.ts`）。
- `bun run test:shards` 把 CLI 全量按文件分成 3 份并行；可加 `--shards 2`、`--update-timings`、`--log-dir 路径`、`--deadline-ms 1800000`。
- 测试的临时目录跟随系统临时目录变量（Windows 为 `TEMP`、`TMP`，macOS 和 Linux 为 `TMPDIR`），想放到大容量盘就先设好；真实上游测试（`CXB_UPSTREAM_REAL=1`）从 `PATH` 找 Codex，也可用 `CXB_CODEX_CMD` 指定。Linux 上用 Linux 版 Codex 跑真实上游；WSL 2 里仓库、数据根与临时目录都应放在 Linux 文件系统。
- `src/cxb/subagent-join-ondemand.test.ts` 要从 git 历史里取旧版本做对比，源码压缩包和 `--depth 1` 的克隆跑不了这个文件；要跑全部测试请用普通 `git clone`，也可用 `SUBAGENT_JOIN_BASELINE_CLI` 指定对照版本。
- 互不依赖的项可以并行跑；黑盒与扩展用例使用调试版 broker，`cargo test` 链接时若可执行文件被占用，等测试结束再跑或改用独立的 `CARGO_TARGET_DIR`。
- 给人看的新文字要同时写中文和英文：TypeScript 用 `tr("中文", "English")`，Rust 用 `tr` 或 `trf!`。测试固定用中文界面跑，英文输出另有用例。
- 新增判定逻辑要做变异检查：故意改坏，确认测试在预期位置失败，再还原。
- 测试不得读写真实的 `%USERPROFILE%\.codex-bridge`（macOS 和 Linux 为 `~/.codex-bridge`）、`.codex`、`.claude`：用 `CXB_HOME`、`USERPROFILE`（macOS 和 Linux 为 `HOME`）、`CODEX_HOME` 指向临时目录，工作区也用临时目录。

## 安装试用

```powershell
pwsh -File install.ps1 -FromSource -Prefix C:\tools\cxb-dev
C:\tools\cxb-dev\bin\cxb.cmd doctor
```

```bash
./install.sh --from-source --prefix ~/tools/cxb-dev
~/tools/cxb-dev/bin/cxb doctor
```

`-FromSource`、`--from-source` 安装当前源码；不加时下载已发布的安装包。安装不改 PATH、不注册技能；详见 `README.zh-CN.md`。

## 发布

1. 改 `package.json`、`broker-rs/Cargo.toml`、`broker-rs/Cargo.lock`、`plugin/.claude-plugin/plugin.json` 和两份 README 里的版本号，写好两份更新日志。
2. 合入后给该提交打 `v<版本>` 标签并推送。`release.yml` 编译各平台的 broker、打包、试装，最后建立带安装包的草稿 Release。
3. 填好说明，把草稿公开并设为最新版；`cxb update` 和一行安装命令从这时起使用新版。

## 提交

- 一次提交一个逻辑变更，提交信息用中文。
- 提交前跑改动影响到的检查；合入前 CI 必须全部通过。

## 行为准则

见 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。
