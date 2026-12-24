// src/cxb/installation.ts — cxb update 与 cxb uninstall。
//
// update 不自己替换文件：查到新版后下载那一版的安装脚本并运行，安装目录与技能目录沿用安装标记里的记录，
// 安装步骤只在安装脚本里维护一份。两个命令动文件之前都先请各工作区空闲的 broker 退出；有任务在跑就停在这里，
// 因为换掉版本后，新 CLI 要等旧 broker 空闲才能连上，正在跑的任务会看不了进度。
// 下载安装包期间可能又有任务开始，所以安装脚本在替换文件前会用新版 CLI 的 update --prepare 再做一次。

import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { tr } from "../i18n";
import { config } from "../config";
import { BrokerNotRunning, connectBroker } from "./broker-conn";
import { autoArchiveMark } from "./auto-archive";
import { CxbError, EXIT, rpcFailure, type WorkspaceInfo } from "./contracts";
import type { CommandContext, CommandHandler } from "./main";
import { unixBrokerSocketPath } from "./workspace";

const MARKER = ".cxb-install";
const NETWORK_LIMIT_MS = 60_000;
const BROKER_EXIT_LIMIT_MS = 15_000;
const WORKSPACE_KEY = /^[0-9a-f]{16}$/;
const windows = process.platform === "win32";

interface Installation { prefix: string; skillDir: string | null }

/** 打包后的 CLI 在 <安装目录>/scripts/cxb.js；没有安装标记说明是从源码直接运行。 */
function readInstallation(): Installation {
  const prefix = resolve(dirname(process.argv[1] ?? ""), "..");
  let text: string;
  try { text = fs.readFileSync(join(prefix, MARKER), "utf8"); }
  catch { throw new CxbError("LOCAL_ERROR", tr(
    "当前运行的不是用安装脚本装好的 cxb，不能更新或卸载",
    "The running cxb was not installed by the installer, so it cannot be updated or uninstalled")); }
  try {
    const { skillDir } = JSON.parse(text) as { skillDir?: unknown };
    return { prefix, skillDir: typeof skillDir === "string" ? skillDir : null };
  } catch (cause) {
    throw new CxbError("LOCAL_ERROR", tr(
      `安装记录无法读取：${join(prefix, MARKER)}；请重新运行一次安装脚本`,
      `Cannot read the install record: ${join(prefix, MARKER)}; run the installer again`), { cause });
  }
}

const releaseBase = () => process.env.CXB_RELEASE_BASE_URL || "https://github.com/Dugumo2/codex-bridge/releases";

async function get(url: string, signal: AbortSignal, redirect: "follow" | "manual" = "follow"): Promise<Response> {
  let response: Response;
  try { response = await fetch(url, { redirect, signal: AbortSignal.any([signal, AbortSignal.timeout(NETWORK_LIMIT_MS)]) }); }
  catch (cause) {
    if (signal.aborted) throw new CxbError("INTERRUPTED", tr("命令已取消", "The command was cancelled"));
    throw new CxbError("LOCAL_ERROR", tr(`无法访问 ${url}，请检查网络或代理`, `Cannot reach ${url}; check your network or proxy`), { cause, retryable: true });
  }
  if (redirect === "follow" && !response.ok) throw new CxbError("LOCAL_ERROR", tr(
    `下载失败（HTTP ${response.status}）：${url}`,
    `Download failed (HTTP ${response.status}): ${url}`), { retryable: true });
  return response;
}

/** 读「最新版」页面的跳转地址取版本号，不调用有次数限制的 GitHub API。 */
async function latestVersion(signal: AbortSignal): Promise<string> {
  const url = `${releaseBase()}/latest`;
  const location = (await get(url, signal, "manual")).headers.get("location") ?? "";
  const version = /\/tag\/v(\d+\.\d+\.\d+)$/.exec(location)?.[1];
  if (!version) throw new CxbError("LOCAL_ERROR", tr(`无法从 ${url} 得到最新版本号`, `Cannot get the latest version from ${url}`), { retryable: true });
  return version;
}

function newer(candidate: string, current: string): boolean {
  const [a, b] = [candidate, current].map((version) => version.split(".").map(Number));
  const index = a!.findIndex((part, i) => part !== b![i]);
  return index >= 0 && a![index]! > b![index]!;
}

/** 目录里名字符合的条目的完整路径；目录不存在时为空。 */
function entries(directory: string, pattern: RegExp): string[] {
  try { return fs.readdirSync(directory).filter((name) => pattern.test(name)).map((name) => join(directory, name)); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw new CxbError("LOCAL_ERROR", tr(`无法读取目录：${directory}`, `Cannot read the directory: ${directory}`), { cause: error });
  }
}

/** 请数据根下各工作区空闲的 broker 退出；有任务在跑或待回应时报错，不改动任何文件。 */
async function releaseBrokers(ctx: CommandContext, signal: AbortSignal): Promise<void> {
  const { dataRoot } = ctx.workspace;
  const busy: string[] = [];
  await Promise.all(entries(join(dataRoot, "workspaces"), WORKSPACE_KEY).map(async (workspaceDir) => {
    const key = basename(workspaceDir);
    const pipePath = windows ? `\\\\.\\pipe\\cxb-${key}` : unixBrokerSocketPath(dataRoot, key);
    const workspace: WorkspaceInfo = { ...ctx.workspace, key, pipePath, workspaceDir,
      endpoint: `${windows ? "pipe" : "unix"}:${pipePath}` };
    let connection;
    try { connection = await connectBroker({ workspace, probe: true, brokerBin: "", expectedBrokerVersion: "", timeoutMs: 5000, signal }); }
    catch (error) {
      if (error instanceof BrokerNotRunning) return;
      throw error;
    }
    try {
      const { workspace: root } = await connection.rpc.request<{ workspace?: string }>("broker/health", {}, { timeoutMs: 5000 });
      try { await connection.rpc.request("broker/shutdown", { ifIdle: true }, { timeoutMs: 5000 }); }
      catch (error) {
        if (rpcFailure(error).code !== -32001) throw error;
        busy.push(root ?? key);
      }
    } finally { await connection.close(); }
  }));
  if (busy.length) {
    throw new CxbError("THREAD_HELD", tr(
      `这些工作区还有任务在运行或等待回应，没有改动任何文件：${busy.sort().join("、")}。等任务结束，或用 cxb stop 停下后再试`,
      `These workspaces still have tasks running or waiting for an answer, so no files were changed: ${busy.sort().join(", ")}. Wait for them to end, or stop them with cxb stop, then try again`));
  }
}

/** Windows 不能删除正在运行的程序，等 broker 进程真正退出。 */
async function waitBrokerExit(prefix: string): Promise<void> {
  const broker = join(prefix, "scripts", "cxb-broker.exe");
  const deadline = Date.now() + BROKER_EXIT_LIMIT_MS;
  while (windows && fs.existsSync(broker)) {
    try { fs.closeSync(fs.openSync(broker, "r+")); break; }
    catch (cause) {
      if (Date.now() >= deadline) throw new CxbError("THREAD_HELD", tr(
        `${broker} 仍在运行，没有改动任何文件；请稍后再试`,
        `${broker} is still running, so no files were changed; try again later`), { cause });
      await Bun.sleep(100);
    }
  }
}

/** 下载指定版本的安装脚本并按 SHA256SUMS 核对。 */
async function downloadInstaller(version: string, directory: string, signal: AbortSignal): Promise<string> {
  const name = windows ? "install.ps1" : "install.sh";
  const url = `${releaseBase()}/download/v${version}`;
  const [sums, script] = await Promise.all([get(`${url}/SHA256SUMS`, signal).then((r) => r.text()), get(`${url}/${name}`, signal).then((r) => r.bytes())]);
  const expected = sums.split("\n").map((line) => line.trim().split(/\s+/)).find((fields) => fields[1] === name)?.[0];
  if (createHash("sha256").update(script).digest("hex") !== expected) {
    throw new CxbError("LOCAL_ERROR", tr(
      `${name} 的校验和不对，下载可能不完整；没有改动现有安装，请重试`,
      `The checksum of ${name} does not match; the download may be incomplete. The current install was not changed; try again`), { retryable: true });
  }
  const path = join(directory, name);
  fs.writeFileSync(path, script);
  return path;
}

function runInstaller(script: string, { prefix, skillDir }: Installation): Promise<number | null> {
  const [command, args] = windows
    ? ["pwsh", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script, "-Prefix", prefix, ...(skillDir ? ["-SkillDir", skillDir] : [])]] as const
    : ["bash", [script, "--prefix", prefix, ...(skillDir ? ["--skill-dir", skillDir] : [])]] as const;
  return new Promise((done, reject) => {
    // 标准输出只留给命令结果（--json 时是一个对象），安装过程写到标准错误。
    const child = spawn(command, args, { stdio: ["ignore", 2, 2], windowsHide: true });
    child.once("error", (cause) => reject(new CxbError("LOCAL_ERROR", tr(`无法运行 ${command}`, `Cannot run ${command}`), { cause })));
    child.once("exit", done);
  });
}

function cancellation(ctx: CommandContext): AbortSignal {
  const controller = new AbortController();
  ctx.registerCleanup(() => controller.abort());
  return controller.signal;
}

const PLUGIN_NOTE = tr(
  "技能如果是用 Claude Code 插件装的，请在 Claude Code 里用 /plugin 更新 cxb 插件。",
  "If you installed the skill as a Claude Code plugin, update the cxb plugin with /plugin in Claude Code.");

export const update: CommandHandler = async (ctx) => {
  const signal = cancellation(ctx);
  if (ctx.parsed.options.prepare) {
    await releaseBrokers(ctx, signal);
    ctx.out.resultJson({ ok: true, command: "update", prepared: true });
    return 0;
  }
  const installation = readInstallation();
  // 用户已经删掉注册的技能（例如改用插件）时，不再装回去。
  if (installation.skillDir && !fs.existsSync(join(installation.skillDir, "cxb", "SKILL.md"))) installation.skillDir = null;
  const from = config.clientVersion;
  const latest = await latestVersion(signal);
  if (!newer(latest, from)) {
    ctx.out.result(tr(`已是最新版本 ${from}\n`, `Already at the latest version, ${from}\n`));
    ctx.out.resultJson({ ok: true, command: "update", updated: false, from, version: from });
    return 0;
  }
  const directory = fs.mkdtempSync(join(tmpdir(), "cxb-update-"));
  try {
    const script = await downloadInstaller(latest, directory, signal);
    await releaseBrokers(ctx, signal);
    const code = await runInstaller(script, installation);
    // 安装脚本替换文件前发现有任务在跑时，原样带回同一个退出码。
    if (code === EXIT.THREAD_HELD) throw new CxbError("THREAD_HELD", tr(
      "下载期间又有任务开始，没有更新；等任务结束后再试",
      "Another task started during the download, so nothing was updated; try again when it has ended"));
    if (code !== 0) throw new CxbError("LOCAL_ERROR", tr(
      `安装 ${latest} 失败（退出码 ${code ?? "无"}），原因见上方输出`,
      `Installing ${latest} failed (exit code ${code ?? "none"}); see the output above`));
  } finally { fs.rmSync(directory, { recursive: true, force: true }); }
  ctx.out.result(tr(`已从 ${from} 更新到 ${latest}\n${PLUGIN_NOTE}\n`, `Updated from ${from} to ${latest}\n${PLUGIN_NOTE}\n`));
  ctx.out.resultJson({ ok: true, command: "update", updated: true, from, version: latest, prefix: installation.prefix });
  return 0;
};

/** 目录里还有别的内容时保留目录。 */
function removeIfEmpty(directory: string): void {
  try { fs.rmdirSync(directory); }
  catch (error) { if (!["ENOTEMPTY", "EEXIST", "ENOENT"].includes((error as NodeJS.ErrnoException).code ?? "")) throw error; }
}

/**
 * cmd 执行完 cxb.cmd 还要回头读这个文件，先删会让它报错；交给后台进程在本命令退出后删除。
 * 必须 detached，否则后台进程会随本命令一起结束；后台不能再启动命令行程序，那会弹出窗口。
 */
function removeWindowsLauncher(bin: string, prefix: string): void {
  const script = `const fs = require("node:fs"); const [bin, prefix] = process.argv.slice(-2); await Bun.sleep(2000);
fs.rmSync(bin + "/cxb.cmd", { force: true }); for (const directory of [bin, prefix]) try { fs.rmdirSync(directory); } catch {}`;
  spawn(process.execPath, ["-e", script, bin, prefix], { cwd: tmpdir(), detached: true, stdio: "ignore", windowsHide: true }).unref();
}

export const uninstall: CommandHandler = async (ctx) => {
  const signal = cancellation(ctx);
  const { prefix, skillDir } = readInstallation();
  const { dataRoot } = ctx.workspace;
  await releaseBrokers(ctx, signal);
  await waitBrokerExit(prefix);
  const bin = join(prefix, "bin");
  // 只删 cxb 自己写的内容，数据根可能被设到放着其他文件的目录。
  const records = ctx.parsed.options.purge ? [join(dataRoot, "config.json"), autoArchiveMark(dataRoot), ...entries(join(dataRoot, "templates"), /\.md$/),
    ...entries(join(dataRoot, "workspaces"), WORKSPACE_KEY), ...entries(join(dataRoot, "run"), /^[0-9a-f]{16}\.sock(\.lock)?$/)] : [];
  // 标记最后删：中途失败时留着它，可以再次卸载或重装。
  for (const path of [join(prefix, "prompts"), join(prefix, "skill"), join(bin, "cxb"),
    ...(skillDir ? [join(skillDir, "cxb", "SKILL.md"), join(skillDir, "cxb", "LICENSE.txt")] : []),
    ...records,
    join(prefix, "scripts"), join(prefix, MARKER)]) fs.rmSync(path, { recursive: true, force: true });
  if (skillDir) removeIfEmpty(join(skillDir, "cxb"));
  if (ctx.parsed.options.purge) for (const name of ["templates", "workspaces", "run", ""]) removeIfEmpty(join(dataRoot, name));
  if (windows) removeWindowsLauncher(bin, prefix);
  else for (const directory of [bin, prefix]) removeIfEmpty(directory);
  const data = ctx.parsed.options.purge ? tr("设置和本地记录已删除", "Settings and local records were deleted") : tr(
    `设置和本地记录保留在 ${dataRoot}`,
    `Settings and local records were kept in ${dataRoot}`);
  ctx.out.result(tr(
    `已卸载 cxb；${data}\n如果把 ${bin} 加进过 PATH，请自行去掉。\n`,
    `cxb was uninstalled. ${data}\nIf you added ${bin} to PATH, remove it yourself.\n`));
  ctx.out.resultJson({ ok: true, command: "uninstall", prefix, skillDir, dataRoot, purged: ctx.parsed.options.purge === true });
  return 0;
};
