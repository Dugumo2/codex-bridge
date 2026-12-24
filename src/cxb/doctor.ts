import fs, { closeSync, fsyncSync, mkdirSync, openSync, readFileSync, realpathSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { randomUUID } from "node:crypto";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { language, tr } from "../i18n";
import { config } from "../config";
import type { AccountRead } from "../types";
import { BrokerNotRunning, connectBroker, resolveBrokerBin, safeSummary } from "./broker-conn";
import { CXB_PROTOCOL_VERSION, CxbError, EXIT, type BrokerConnection } from "./contracts";
import type { CommandHandler } from "./main";
import { enabledMcpServers, selectMcp } from "./mcp-select";
import { approvalPreflight } from "./preflight";
import { bounded } from "./wait-run";

type Status = "pass" | "warn" | "fail";
export interface DoctorCheck { name: string; status: Status; detail: string; [key: string]: unknown }
export interface DiagnosticLimit { timeoutMs: number; signal: AbortSignal }

/** 输出尚未认证的唯一证据是明确需要认证且没有账号；未知情况宁可放行。 */
export function describeAuth(read: AccountRead | "unknown"): { ready: boolean; detail: string } {
  if (read === "unknown") return { ready: true, detail: tr(
    "未能确认账号（服务器未报告）",
    "the account could not be confirmed (the server did not report it)") };
  const account = read.account;
  if (account?.type === "chatgpt") return { ready: true, detail: tr(
    `ChatGPT 已登录（${[account.planType, account.email].filter(Boolean).join("，")}）`,
    `signed in to ChatGPT (${[account.planType, account.email].filter(Boolean).join(", ")})`) };
  if (account?.type === "apiKey") return { ready: true, detail: tr(
    "已配置 API key（本次未验证有效性）",
    "an API key is configured (not verified this time)") };
  if (read.requiresOpenaiAuth === false) return { ready: true, detail: tr(
    "提供方不要求 OpenAI 认证",
    "the provider does not require OpenAI authentication") };
  if (account?.type) return { ready: true, detail: tr(
    `未知账号类型 ${account.type}，暂按可用处理`,
    `unknown account type ${account.type}; treated as usable for now`) };
  if (read.requiresOpenaiAuth === true) return { ready: false, detail: tr("明确未登录", "not signed in") };
  return { ready: true, detail: tr(
    "账号与认证要求未报告，暂按可用处理",
    "the account and authentication requirements were not reported; treated as usable for now") };
}

/** 所有外部文本在最终输出前统一脱敏；结构中的敏感字段也不展示原值。 */
export function safeDiagnostic(value: unknown): unknown {
  if (typeof value === "string") return safeSummary(value);
  if (Array.isArray(value)) return value.map(safeDiagnostic);
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, entry]) =>
    [safeSummary(key), /token|password|secret|api[_ -]?key|cookie|authorization/i.test(key) ? tr("[已隐藏]", "[hidden]") : safeDiagnostic(entry)]));
  return value;
}

export function findExecutable(name: string): string | null { return Bun.which(name); }

function detectWsl(): boolean {
  if (process.platform !== "linux") return false;
  if (process.env.WSL_DISTRO_NAME !== undefined) return true;
  try { return readFileSync("/proc/sys/kernel/osrelease", "utf8").toLowerCase().includes("microsoft"); }
  catch { return false; }
}

function missingCodexMessage(platform: NodeJS.Platform): string {
  const missing = tr("PATH 中找不到 codex", "codex was not found in PATH");
  if (platform === "win32") return missing;
  if (platform === "linux") return tr(
    `${missing}；请用 npm install -g @openai/codex 安装，或下载 GitHub Release 的 musl 版；用 nvm 安装 Node 时，非登录 shell 的 PATH 里可能没有 codex`,
    `${missing}; install it with npm install -g @openai/codex, or download the musl build from its GitHub Releases. If Node was installed with nvm, codex may be missing from the PATH of non-login shells`);
  return tr(
    `${missing}；请用 npm install -g @openai/codex 或 brew 安装，并注意 GUI 或 launchd 环境的 PATH 可能不同`,
    `${missing}; install it with npm install -g @openai/codex or brew. The PATH of GUI or launchd environments may differ`);
}

/** Codex 的 Linux 沙箱优先用 PATH 里的 bwrap，缺了会尝试自带的一份并在启动时警告；这里同样只提醒，不算失败。 */
const MISSING_BWRAP_NOTE = tr(
  "PATH 中找不到 bwrap，Codex 的沙箱会尝试自带的 bubblewrap，在限制非特权用户命名空间的系统上可能无法执行命令；建议安装（Ubuntu/Debian：sudo apt install bubblewrap；Fedora：sudo dnf install bubblewrap）",
  "bwrap was not found in PATH, so Codex's sandbox will try its bundled bubblewrap; on systems that restrict unprivileged user namespaces, commands may fail to run. Installing it is recommended (Ubuntu/Debian: sudo apt install bubblewrap; Fedora: sudo dnf install bubblewrap)");

function realPathOrSelf(path: string, realpath: (path: string) => string): string {
  try { return realpath(path); }
  catch { return path; }
}

function statfsType(path: string): { type: number } {
  return { type: Number(fs.statfsSync(path).type) };
}

const NETWORK_FILESYSTEM_TYPES = new Set([
  0x6969, // NFS
  0xff534d42, // CIFS
  0xfe534d42, // SMB2
  0x517b, // SMB
]);

/** 数据根所在的存储能不能用：只在 Linux 上判断，识别不了文件系统时不下结论。 */
function dataRootStorage(dataRoot: string, deps: Pick<DoctorDeps, "platform" | "isWsl" | "realpath" | "statfs">): { status: Status; note?: string } {
  if (deps.platform !== "linux") return { status: "pass" };
  if (deps.isWsl() && realPathOrSelf(dataRoot, deps.realpath).startsWith("/mnt/")) {
    return { status: "fail", note: tr(
      "数据根在 /mnt/ 下，Windows 挂载盘的权限和套接字行为不符合要求，请用 CXB_HOME 改到 Linux 文件系统里",
      "the data root is under /mnt/; permissions and sockets on mounted Windows drives do not behave as required. Set CXB_HOME to a directory on the Linux file system") };
  }
  let type: number | undefined;
  try { type = deps.statfs?.(dataRoot).type; } catch { /* 识别失败不影响诊断。 */ }
  if (type !== undefined && NETWORK_FILESYSTEM_TYPES.has(type)) {
    return { status: "warn", note: tr(
      "数据根在网络文件系统上，不能多台主机同时使用同一数据根",
      "the data root is on a network file system; do not use the same data root from several hosts at once") };
  }
  return { status: "pass" };
}

/** diag-exec 期限到后终止 Job、等进程退出（最多 2 秒）并写状态文件的预留，再加 1 秒余量。 */
const DIAG_RESERVE_MS = 3000;
/** 结束进程后确认退出与读取落定的等待上限。 */
const FINAL_WAIT_MS = 1000;

interface DiagStatus { outcome: "exited" | "timeout" | "failed"; exitCode?: number; reason?: string }

/** 读 diag-exec 的状态文件；缺失或损坏返回 null（调用方按 diag-exec 异常处理）。 */
function readDiagStatus(path: string): DiagStatus | null {
  try {
    const value = JSON.parse(readFileSync(path, "utf8")) as DiagStatus;
    // Windows 退出码是 u32：越界的值说明状态文件损坏，按 diag-exec 异常处理，不能当成诊断程序的结果。
    if (value?.outcome === "exited" && Number.isSafeInteger(value.exitCode) && value.exitCode! >= 0 && value.exitCode! <= 0xffff_ffff) return value;
    if (value?.outcome === "timeout") return value;
    if (value?.outcome === "failed" && typeof value.reason === "string") return value;
    return null;
  } catch { return null; }
}

/**
 * 运行诊断程序（如 `codex --version`）。给了 `broker` 时经 `cxb-broker diag-exec` 运行：
 * 诊断程序在创建时即属于关闭即结束的 Job，正常退出或期限到时 diag-exec 终止整个 Job，
 * 诊断程序先退出、后代仍占着输出管道的情况也随之回收；结果以状态文件为准（退出码 124、125 可能与诊断程序自己的退出码重叠）。
 * 不给 `broker` 时直接运行（只用于不会派生子进程的 `cxb-broker --version`）。
 * 超出期限或取消时结束本端启动的进程（diag-exec 的 Job 句柄随之关闭，整棵树由系统结束）并取消读取；
 * 等待、结束、收尾共用一个绝对截止时间，整体不超过 `limit.timeoutMs`。
 */
export async function runDiagnosticProcess(bin: string, args: string[], limit: DiagnosticLimit, broker?: string): Promise<string> {
  if (limit.signal.aborted) throw new CxbError("INTERRUPTED", tr("诊断已取消", "The diagnosis was cancelled"));
  // 尾部预算不足时不再创建无法保证按期回收的新进程。
  if (limit.timeoutMs <= DIAG_RESERVE_MS + FINAL_WAIT_MS) throw new CxbError("TIMEOUT", tr(
    "剩余期限不足以执行并回收诊断程序",
    "Not enough time is left to run the diagnostic program and clean up after it"));
  const deadline = performance.now() + limit.timeoutMs;
  const left = () => Math.max(0, deadline - performance.now());
  const statusFile = broker ? join(tmpdir(), `cxb-diag-${randomUUID()}.json`) : null;
  const argv = broker
    ? [broker, "diag-exec", "--timeout-ms", String(Math.floor(limit.timeoutMs - DIAG_RESERVE_MS - FINAL_WAIT_MS)), "--status-file", statusFile!, "--language", language(), "--", bin, ...args]
    : [bin, ...args];
  let child: ReturnType<typeof Bun.spawn>;
  try { child = Bun.spawn(argv, { stdin: "ignore", stdout: "pipe", stderr: "pipe", windowsHide: true }); }
  catch (cause) { throw new CxbError("LOCAL_ERROR", tr("无法执行诊断程序", "Cannot run the diagnostic program"), { cause }); }
  // Unix 的 diag-exec 让诊断程序自成进程组，SIGKILL 会让它来不及结束这一组；先发 SIGTERM 让它收尾，
  // 等待落定后仍未退出才补 SIGKILL。Windows 的 Job 随 diag-exec 退出关闭，直接结束即可。
  const graceful = broker !== undefined && process.platform !== "win32";
  let exited = false;
  const kill = (signal: NodeJS.Signals) => { try { child.kill(signal); } catch { /* 可能已经退出，仍等 exited 确认。 */ } };
  const stop = () => kill(graceful ? "SIGTERM" : "SIGKILL");
  const abort = () => stop();
  const readers: Array<ReadableStreamDefaultReader<Uint8Array>> = [];
  /** 每路读取是否仍未结束；一路先失败时另一路可能还挂着，要分别记录。 */
  const open = [true, true];
  const collect = async (stream: ReadableStream<Uint8Array>, index: number): Promise<string> => {
    const reader = stream.getReader();
    readers[index] = reader;
    const chunks: Uint8Array[] = [];
    let size = 0;
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        size += value.byteLength;
        if (size > 64 * 1024) throw new CxbError("LOCAL_ERROR", tr("诊断程序输出超过上限", "The diagnostic program's output exceeded the limit"));
        chunks.push(value);
      }
      return Buffer.concat(chunks).toString("utf8");
    } finally { open[index] = false; reader.releaseLock(); }
  };
  limit.signal.addEventListener("abort", abort, { once: true });
  const outputs = [collect(child.stdout as ReadableStream<Uint8Array>, 0), collect(child.stderr as ReadableStream<Uint8Array>, 1)];
  void child.exited.then(() => { exited = true; }, () => { exited = true; });
  const io = Promise.all([child.exited, ...outputs]);
  try {
    const [code, stdout, stderr] = await bounded(io, left() - FINAL_WAIT_MS, limit.signal);
    if (!statusFile) {
      if (code !== 0) throw new CxbError("LOCAL_ERROR", tr(
        `诊断程序退出 ${code}：${safeSummary(stderr)}`,
        `The diagnostic program exited with ${code}: ${safeSummary(stderr)}`));
      return stdout;
    }
    const status = readDiagStatus(statusFile);
    if (!status) throw new CxbError("LOCAL_ERROR", tr(
      `diag-exec 异常（退出 ${code}，没有有效的状态文件）：${safeSummary(stderr)}`,
      `diag-exec failed (exit ${code}, no valid status file): ${safeSummary(stderr)}`));
    if (status.outcome === "timeout") throw new CxbError("TIMEOUT", tr(
      "诊断程序超过期限，已结束其进程树",
      "The diagnostic program took too long; its process tree was ended"));
    if (status.outcome === "failed") throw new CxbError("LOCAL_ERROR", tr(
      `diag-exec 失败：${safeSummary(status.reason!)}`,
      `diag-exec failed: ${safeSummary(status.reason!)}`));
    if (status.exitCode !== 0) throw new CxbError("LOCAL_ERROR", tr(
      `诊断程序退出 ${status.exitCode}：${safeSummary(stderr)}`,
      `The diagnostic program exited with ${status.exitCode}: ${safeSummary(stderr)}`));
    return stdout;
  } finally {
    limit.signal.removeEventListener("abort", abort);
    stop();
    // 无论哪一路先失败，未结束的读取都要取消。
    readers.forEach((reader, index) => { if (open[index]) void reader.cancel().catch(() => undefined); });
    // 收尾只在剩余期限内尽力等待，超时不覆盖原来的诊断错误。
    try { await bounded(Promise.allSettled([child.exited, ...outputs]), Math.max(1, Math.min(FINAL_WAIT_MS, left()))); }
    catch { /* 已按期限放弃等待。 */ }
    if (graceful && !exited) kill("SIGKILL");
    if (statusFile) { try { unlinkSync(statusFile); } catch { /* 未写出或已删除。 */ } }
  }
}

export function probeWritable(directory: string): void {
  const source = join(directory, `.cxb-doctor-${randomUUID()}.tmp`);
  const target = `${source}.probe`;
  let fd: number | undefined;
  try {
    mkdirSync(directory, { recursive: true });
    fd = openSync(source, "wx");
    writeFileSync(fd, tr("cxb 诊断探测\n", "cxb diagnostic probe\n"));
    fsyncSync(fd);
    closeSync(fd); fd = undefined;
    renameSync(source, target);
    unlinkSync(target);
  } catch (cause) { throw new CxbError("LOCAL_ERROR", tr(
    `目录不可原子写入：${directory}`,
    `the directory cannot be written atomically: ${directory}`), { cause }); }
  finally {
    if (fd !== undefined) closeSync(fd);
    for (const path of [source, target]) {
      try { unlinkSync(path); }
      catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw new CxbError("LOCAL_ERROR", tr("无法清除诊断探测文件", "Cannot remove the diagnostic probe file"), { cause: error }); }
    }
  }
}

export interface DoctorDeps {
  findExecutable: typeof findExecutable;
  runProcess: typeof runDiagnosticProcess;
  resolveBrokerBin: typeof resolveBrokerBin;
  connectBroker: typeof connectBroker;
  preflight: (policy: Parameters<typeof approvalPreflight>[0], env: NodeJS.ProcessEnv, limit: DiagnosticLimit) => ReturnType<typeof approvalPreflight>;
  probeWritable: typeof probeWritable;
  now: () => number;
  totalMs: number;
  itemMs: number;
  platform: NodeJS.Platform;
  isWsl: () => boolean;
  realpath: (path: string) => string;
  statfs: ((path: string) => { type: number }) | undefined;
}

export function createDoctorHandler(overrides: Partial<DoctorDeps> = {}): CommandHandler {
  const deps: DoctorDeps = { findExecutable, runProcess: runDiagnosticProcess, resolveBrokerBin, connectBroker,
    preflight: (policy, env, limit) => approvalPreflight(policy, env, { deadline: performance.now() + limit.timeoutMs, signal: limit.signal }), probeWritable, now: () => performance.now(), totalMs: 60_000, itemMs: 10_000,
    platform: process.platform, isWsl: detectWsl, realpath: realpathSync, statfs: typeof fs.statfsSync === "function" ? statfsType : undefined, ...overrides };
  return async (ctx) => {
    const controller = new AbortController();
    const unregister = ctx.registerCleanup(() => controller.abort());
    const deadline = deps.now() + deps.totalMs;
    const checks: DoctorCheck[] = [];
    let connection: BrokerConnection | undefined;
    let closing: Promise<void> | undefined;
    const close = () => connection ? (closing ??= connection.close()) : Promise.resolve();
    let codex: string | null = null;
    /** 运行 codex 诊断用的 broker 可执行文件（diag-exec）。 */
    let diagBroker: string | undefined;
    let brokerBin: string | undefined;
    let brokerVersion: string | undefined;
    let brokerUsable = false;
    let exhausted = false;
    const processes = new Set<Promise<string>>();
    const runProcess: DoctorDeps["runProcess"] = (bin, args, limit, broker) => {
      const work = deps.runProcess(bin, args, limit, broker);
      processes.add(work);
      void work.finally(() => processes.delete(work)).catch(() => undefined);
      return work;
    };
    const markBudget = () => {
      if (exhausted) return;
      exhausted = true;
      checks.push({ name: "doctorBudget", status: "fail", detail: tr("诊断总期限用尽", "The overall time for the diagnosis is used up") });
    };
    const check = async (name: string, failure: Status, work: (limit: DiagnosticLimit) => Promise<Omit<DoctorCheck, "name">>, cap = deps.itemMs) => {
      if (controller.signal.aborted) throw new CxbError("INTERRUPTED", tr("诊断已取消", "The diagnosis was cancelled"));
      const remaining = deadline - deps.now();
      if (remaining <= 0 || exhausted) {
        markBudget(); checks.push({ name, status: "warn", detail: tr("未检查（总期限用尽）", "not checked (the overall time is used up)") }); return;
      }
      const item = new AbortController();
      const cancel = () => item.abort();
      controller.signal.addEventListener("abort", cancel, { once: true });
      const timeoutMs = Math.max(1, Math.min(cap, remaining));
      // 单项期限等于剩余总预算时，期限计时器触发即总预算用尽；计时器可能早于时钟到点触发，不能再比较 now()。
      const byBudget = remaining <= cap;
      let expired = false;
      const timer = setTimeout(() => { expired = true; cancel(); }, timeoutMs);
      try {
        const result = await bounded(work({ timeoutMs, signal: item.signal }), null, item.signal);
        checks.push({ ...result, name } as DoctorCheck);
      } catch (error) {
        if (controller.signal.aborted) throw new CxbError("INTERRUPTED", tr("诊断已取消", "The diagnosis was cancelled"));
        checks.push({ name, status: failure, detail: tr(
          `${name === "account" ? "未能确认" : "检查失败或超过期限"}：${error instanceof Error ? error.message : "未知错误"}`,
          `${name === "account" ? "could not be confirmed" : "the check failed or timed out"}: ${error instanceof Error ? error.message : "unknown error"}`) });
      } finally {
        clearTimeout(timer); item.abort(); controller.signal.removeEventListener("abort", cancel);
      }
      if (deps.now() >= deadline || (expired && byBudget)) markBudget();
    };
    const unchecked = () => ({ status: "warn" as const, detail: tr(
      "未检查（broker 未运行或不可用）",
      "not checked (the broker is not running or not available)") });
    const request = async <T>(method: string, params: unknown, limit: DiagnosticLimit): Promise<T> => {
      // 诊断连接没有写操作，取消时直接关闭，终止底层 RPC 的 pending，不能只丢弃外层 Promise。
      const abort = () => { brokerUsable = false; void close(); };
      limit.signal.addEventListener("abort", abort, { once: true });
      try {
        if (limit.signal.aborted) { abort(); throw new CxbError("INTERRUPTED", tr("诊断请求已取消", "The diagnostic request was cancelled")); }
        return await bounded(connection!.rpc.request<T>(method, params, { timeoutMs: Math.max(1, Math.min(limit.timeoutMs, deadline - deps.now())) }), limit.timeoutMs, limit.signal);
      } finally { limit.signal.removeEventListener("abort", abort); }
    };
    try {
      await check("cxb", "fail", async () => ({ status: "pass", detail: tr(
        `cxb ${config.clientVersion}，Bun ${Bun.version}`,
        `cxb ${config.clientVersion}, Bun ${Bun.version}`) }));
      await check("codex", "fail", async (limit) => {
        codex = deps.findExecutable("codex");
        if (!codex) throw new CxbError("LOCAL_ERROR", missingCodexMessage(deps.platform));
        // Windows 版在 WSL 里多半连版本号都报不出来，先说明原因，不去运行它。
        if (deps.platform === "linux" && deps.isWsl() && realPathOrSelf(codex, deps.realpath).startsWith("/mnt/")) {
          throw new CxbError("LOCAL_ERROR", tr(
            `找到的是 Windows 版 Codex，WSL 里请安装 Linux 版；${codex}`,
            `this is the Windows version of Codex; install the Linux version inside WSL; ${codex}`));
        }
        // codex 经 broker 的 diag-exec 在 Job 里运行，broker 找不到时不直接运行（无法保证回收进程树）。
        diagBroker = deps.resolveBrokerBin();
        const version = await runProcess(codex, ["--version"], limit, diagBroker);
        if (!version.trim()) throw new CxbError("LOCAL_ERROR", tr("codex 未报告版本", "codex did not report a version"));
        const detail = tr(`${codex}；${version}`, `${codex}; ${version}`);
        // 详情输出时会截断，提醒放在路径前面。
        if (deps.platform === "linux" && !deps.findExecutable("bwrap")) {
          return { status: "warn", detail: tr(`${MISSING_BWRAP_NOTE}；${detail}`, `${MISSING_BWRAP_NOTE}; ${detail}`), path: codex, version };
        }
        return { status: "pass", detail, path: codex, version };
      });
      await check("config", "fail", async () => {
        if (ctx.userConfigError) throw ctx.userConfigError;
        if (!ctx.userConfig) throw new CxbError("LOCAL_ERROR", tr("入口未提供配置快照", "The entry point did not provide a settings snapshot"));
        const { values, unknownKeys, path } = ctx.userConfig;
        const idleTimeout = values["broker-idle-timeout"] ?? 300;
        const source = Object.hasOwn(values, "broker-idle-timeout") ? "config" : "default";
        return { status: unknownKeys.length ? "warn" : "pass", detail: tr(
          `空闲期限 ${idleTimeout} 秒（${source === "config" ? "配置，broker 重启后生效" : "缺省"}）；${unknownKeys.length ? `未知键：${unknownKeys.join("、")}` : "配置正常"}；${path}`,
          `idle timeout ${idleTimeout} seconds (${source === "config" ? "config, takes effect after the broker restarts" : "default"}); ${unknownKeys.length ? `unknown keys: ${unknownKeys.join(", ")}` : "settings are fine"}; ${path}`), idleTimeout, source, unknownKeys, path };
      });
      await check("notify", "fail", async () => {
        const enabled = ctx.userConfig?.values.notify === "on";
        const socket = typeof process.env.CLAUDE_CODE_MESSAGING_SOCKET === "string" && process.env.CLAUDE_CODE_MESSAGING_SOCKET.length > 0;
        const token = typeof process.env.CLAUDE_CODE_MESSAGING_TOKEN === "string" && process.env.CLAUDE_CODE_MESSAGING_TOKEN.length > 0;
        return { status: "pass", detail: tr(
          `推送 ${enabled ? "开" : "关"}；CLAUDE_CODE_MESSAGING_SOCKET ${socket ? "在" : "不在"}；CLAUDE_CODE_MESSAGING_TOKEN ${token ? "在" : "不在"}`,
          `notifications ${enabled ? "on" : "off"}; CLAUDE_CODE_MESSAGING_SOCKET ${socket ? "present" : "absent"}; CLAUDE_CODE_MESSAGING_TOKEN ${token ? "present" : "absent"}`),
          switch: enabled ? "on" : "off", socket, token };
      });
      await check("workspace", "fail", async () => {
        for (const directory of new Set([ctx.workspace.root, ctx.workspace.dataRoot, ctx.workspace.workspaceDir])) deps.probeWritable(directory);
        const transport = process.platform === "win32" ? tr("管道", "pipe") : tr("套接字", "socket");
        const detail = tr(
          `目录可原子写入；工作区 ${ctx.workspace.root}；键 ${ctx.workspace.key}；${transport} ${ctx.workspace.pipePath}`,
          `the directory can be written atomically; workspace ${ctx.workspace.root}; key ${ctx.workspace.key}; ${transport} ${ctx.workspace.pipePath}`);
        const { status, note } = dataRootStorage(ctx.workspace.dataRoot, deps);
        return { status, detail: note ? tr(`${note}；${detail}`, `${note}; ${detail}`) : detail, root: ctx.workspace.root, key: ctx.workspace.key, pipePath: ctx.workspace.pipePath, dataRoot: ctx.workspace.dataRoot };
      });
      await check("brokerBinary", "fail", async (limit) => {
        brokerBin = deps.resolveBrokerBin();
        const output = await runProcess(brokerBin, ["--version"], limit);
        const match = /^cxb-broker (\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)$/.exec(output.trim());
        if (!match) throw new CxbError("LOCAL_ERROR", tr("无法读取 broker 版本", "Cannot read the broker version"));
        brokerVersion = match[1];
        return { status: "pass", detail: tr(`${brokerBin}；版本 ${brokerVersion}`, `${brokerBin}; version ${brokerVersion}`), path: brokerBin, version: brokerVersion };
      });
      await check("broker", "fail", async (limit) => {
        const began = deps.now();
        if (!brokerBin || !brokerVersion) throw new CxbError("LOCAL_ERROR", tr(
          "broker 二进制不可用，未连接",
          "the broker binary is not available, so no connection was made"));
        try {
          const connecting = deps.connectBroker({ workspace: ctx.workspace, brokerBin, expectedBrokerVersion: brokerVersion, probe: true,
            timeoutMs: limit.timeoutMs, signal: limit.signal });
          // 迟到的连接由取得方关闭；检查退出不能丢掉句柄。
          const conn = await connecting.then(async (value) => {
            connection = value;
            if (limit.signal.aborted) { await close(); throw new CxbError("INTERRUPTED", tr("探测连接已取消", "The probe connection was cancelled")); }
            return value;
          });
          const health = await request<Record<string, unknown>>("broker/health", {}, { ...limit, timeoutMs: Math.max(1, Math.min(deps.itemMs, limit.timeoutMs - (deps.now() - began))) });
          const handshake = conn.handshake;
          const compatible = handshake?.brokerVersion === brokerVersion && handshake?.protocolVersion === CXB_PROTOCOL_VERSION && Number.isSafeInteger(handshake?.epoch)
            && health.brokerVersion === brokerVersion && health.protocolVersion === CXB_PROTOCOL_VERSION;
          brokerUsable = compatible;
          return { status: !compatible ? "fail" : health.storage === "degraded" ? "warn" : "pass",
            detail: !compatible ? tr(
              "版本或协议不符；下一个普通命令会在 broker 空闲时自动替换",
              "the version or protocol does not match; the next regular command replaces the broker when it is idle") : tr(
              `运行中实例的空闲期限未知；storage=${health.storage}，epoch=${health.epoch}，uptimeMs=${health.uptimeMs}，claims=${health.claims}，pending=${health.pending}；本次未拉起实例`,
              `the running instance's idle timeout is unknown; storage=${health.storage}, epoch=${health.epoch}, uptimeMs=${health.uptimeMs}, claims=${health.claims}, pending=${health.pending}; no instance was started by this check`),
            launched: false, storage: health.storage, epoch: health.epoch, uptimeMs: health.uptimeMs, claims: health.claims, pending: health.pending,
            survivesParentJob: health.survivesParentJob, parentJob: health.parentJob };
        } catch (error) {
          if (error instanceof BrokerNotRunning) return { status: "pass", detail: tr(
            "未运行（空闲退出属正常，下个命令会自动拉起）",
            "not running (exiting when idle is normal; the next command starts it)"), launched: false };
          throw error;
        }
      }, 30_000);
      await check("appServer", "warn", async () => {
        if (!brokerUsable) return unchecked();
        const { server, userAgent } = connection!.handshake;
        return { status: "pass", detail: tr(
          `只验证了当前接入路径，其他路径未探测；${server.kind === "shared" ? "本机 features 结果不能代表共享服务器；" : ""}${JSON.stringify(safeDiagnostic(server))}；握手标识 ${userAgent}（broker 自报，不是 app-server 版本）`,
          `only the current connection path was verified, others were not probed; ${server.kind === "shared" ? "the local features result does not represent the shared server; " : ""}${JSON.stringify(safeDiagnostic(server))}; handshake identifier ${userAgent} (reported by the broker, not the app-server version)`), server, userAgent };
      });
      await check("account", "warn", async (limit) => {
        if (!brokerUsable) return unchecked();
        const result = describeAuth(await request<AccountRead>("account/read", { refreshToken: false }, limit));
        return { status: result.ready ? "pass" : "warn", detail: result.detail };
      });
      await check("models", "warn", async (limit) => {
        if (!brokerUsable) return unchecked();
        const models: Array<Record<string, unknown>> = [];
        const seen = new Set<string>();
        let cursor: string | undefined;
        const end = deps.now() + limit.timeoutMs;
        for (let page = 0; page < 20; page++) {
          if (limit.signal.aborted) throw new CxbError("TIMEOUT", tr("模型检查超过期限", "The model check took too long"));
          const result = await request<{ data: Array<Record<string, unknown>>; nextCursor?: string | null }>("model/list", { ...(cursor ? { cursor } : {}), limit: 100 }, { ...limit, timeoutMs: Math.max(1, end - deps.now()) });
          if (!Array.isArray(result.data)) throw new CxbError("LOCAL_ERROR", tr("模型分页数据异常", "The model pages contain invalid data"));
          models.push(...result.data);
          if (!result.nextCursor) {
            const defaults = models.filter((model) => model.isDefault).map((model) => model.model ?? model.id);
            return { status: "pass", detail: tr(
              `共 ${models.length} 个模型；默认模型：${defaults.join("、") || "未报告"}`,
              `${models.length} models; default model: ${defaults.join(", ") || "not reported"}`),
              count: models.length, defaults, ...(ctx.parsed.globals.verbose ? { models: models.map((m) => ({ id: m.id, model: m.model, isDefault: m.isDefault, supportedReasoningEfforts: m.supportedReasoningEfforts })) } : {}) };
          }
          if (typeof result.nextCursor !== "string" || seen.has(result.nextCursor)) throw new CxbError("LOCAL_ERROR", tr("模型分页游标没有前进", "The model page cursor did not advance"));
          cursor = result.nextCursor; seen.add(cursor);
        }
        throw new CxbError("LOCAL_ERROR", tr(
          "模型分页超过 20 页，未能完整检查",
          "There are more than 20 pages of models; the check is incomplete"));
      });
      await check("mcpApprovalRisk", "warn", async (limit) => {
        const mcpDeadline = deps.now() + limit.timeoutMs;
        const result = await deps.preflight(ctx.parsed.globals.approval, process.env, limit);
        const stored = ctx.userConfig?.values ?? {};
        const mcpDisabled = typeof stored["mcp-disabled"] === "string" ? stored["mcp-disabled"].split(",") : [];
        const mcpWhenNever = stored["mcp-when-never"] === "off" ? "off" : "keep";
        const hasClosingRequest = mcpDisabled.length > 0 || (ctx.parsed.globals.approval === "never" && mcpWhenNever === "off");
        let configured: string[] | null = null;
        if (brokerUsable) {
          try {
            // 给降级展示留出时间；有效服务名含受信任的项目层配置。
            configured = enabledMcpServers(await request("config/read", { cwd: ctx.workspace.root },
              { ...limit, timeoutMs: Math.max(1, Math.min(5000, (mcpDeadline - deps.now()) / 2)) }));
          } catch (error) {
            if (controller.signal.aborted) throw error;
            // broker 不支持、读取失败或超时均不推断关闭名单。
          }
        }
        const selection = selectMcp({ configured, disabled: mcpDisabled, extraOff: [], on: [],
          policy: ctx.parsed.globals.approval, whenNever: mcpWhenNever });
        const mcpUnverified = configured === null ? mcpDisabled : [];
        const servers = result.servers.filter((server) => !selection.off.includes(server.name));
        const riskStatus = !hasClosingRequest ? result.status : result.status === "unavailable" ? "unavailable" : servers.some((server) => server.risk) ? "warn" : "ok";
        const closingUnverified = hasClosingRequest && configured === null;
        const names = [
          ...(mcpUnverified.length ? [tr(`未能核实：${mcpUnverified.join("、")}`, `could not be verified: ${mcpUnverified.join(", ")}`)] : []),
          ...(selection.unknown.length ? [tr(
            `不存在或已停用：${selection.unknown.join("、")}`,
            `unknown or disabled: ${selection.unknown.join(", ")}`)] : []),
          ...(selection.dotted.length ? [tr(
            `名字含「.」，无法按线程关闭：${selection.dotted.join("、")}`,
            `names containing "." cannot be turned off per thread: ${selection.dotted.join(", ")}`)] : []),
        ];
        const closing = tr(
          `配置名单：mcp-disabled=${mcpDisabled.join(",") || "无"}，mcp-when-never=${mcpWhenNever}`,
          `configured: mcp-disabled=${mcpDisabled.join(",") || "none"}, mcp-when-never=${mcpWhenNever}`)
          + tr(
            `；预计有效关闭名单：${closingUnverified ? "未能核实" : selection.off.join("、") || "无"}`,
            `; expected to be turned off: ${closingUnverified ? "could not be verified" : selection.off.join(", ") || "none"}`)
          + tr(
            `；无法核实或无效的名字：${names.join("；") || (closingUnverified ? "未能核实" : "无")}`,
            `; unverifiable or invalid names: ${names.join("; ") || (closingUnverified ? "could not be verified" : "none")}`)
          + tr("；运行中线程的实际连接状态用 cxb show <线程> 查看", "; to see the actual connections of a running thread, use cxb show <thread-id>");
        return { status: riskStatus === "ok" && !closingUnverified && !names.length ? "pass" : "warn", detail: tr(
          `${riskStatus === "unavailable" ? "未能检查 MCP 审批风险" : `有效审批 ${ctx.parsed.globals.approval}；${riskStatus === "warn" ? "MCP 工具可能被拒绝" : "未发现审批风险"}`}；${closing}`,
          `${riskStatus === "unavailable" ? "the MCP approval risk could not be checked" : `effective approval ${ctx.parsed.globals.approval}; ${riskStatus === "warn" ? "MCP tools may be rejected" : "no approval risk found"}`}; ${closing}`),
          servers: servers.map((server) => ({ name: server.name, source: server.source, mode: server.effectiveMode, risk: server.risk, recommendation: server.suggestion })),
          mcpDisabled, mcpWhenNever, mcpEffectiveDisabled: selection.off, mcpUnknown: selection.unknown,
          mcpDotted: selection.dotted, mcpUnverified, mcpConfigVerified: configured !== null };
      });
      await check("askUserInput", "warn", async (limit) => {
        if (!codex || !diagBroker) return { status: "warn", detail: tr("未检查（codex 不可用）", "not checked (codex is not available)") };
        const output = await runProcess(codex, ["features", "list"], limit, diagBroker);
        const line = output.split(/\r?\n/).find((line) => /^\s*default_mode_request_user_input\s/.test(line));
        return line ? { status: "pass", detail: tr(
          `提问开关存在，cxb 会按线程打开；当前状态：${line}`,
          `the question switch exists and cxb turns it on per thread; current state: ${line}`) } : { status: "warn", detail: tr("提问将退回文字提问", "questions fall back to plain text") };
      });
      const safeChecks = safeDiagnostic(checks) as DoctorCheck[];
      // notify 的布尔值只是变量存在性标记；通用脱敏按键名隐藏后，这里单独恢复这三个非秘密字段。
      const notifyCheck = checks.find((check) => check.name === "notify");
      const safeNotify = safeChecks.find((check) => check.name === "notify");
      if (notifyCheck && safeNotify) Object.assign(safeNotify, { switch: notifyCheck.switch, socket: notifyCheck.socket, token: notifyCheck.token });
      const summary = { pass: 0, warn: 0, fail: 0 };
      for (const check of safeChecks) summary[check.status]++;
      const ok = summary.fail === 0;
      ctx.out.resultJson({ ok, command: "doctor", version: safeSummary(config.clientVersion), checks: safeChecks, summary });
      const lines = safeChecks.map((check) => {
        // 每个外部模型名分别脱敏并限长，详细模式仍在同一检查行列出所有模型。
        const allModels = check.name === "models" && Array.isArray(check.models)
          ? tr(
            `；全部模型：${check.models.map((model) => safeSummary(String(model.model ?? model.id ?? "未命名"))).join("、")}`,
            `; all models: ${check.models.map((model) => safeSummary(String(model.model ?? model.id ?? "unnamed"))).join(", ")}`) : "";
        return `${check.status.toUpperCase()} ${check.name}: ${check.detail}${allModels}`;
      });
      ctx.out.result(`${lines.join("\n")}\nDoctor result: ${ok ? "PASS" : "FAIL"} (warnings: ${summary.warn}, failures: ${summary.fail})\n`);
      return ok ? EXIT.OK : EXIT.USAGE_OR_LOCAL_ERROR;
    } finally {
      controller.abort(); unregister();
      try { await bounded(Promise.allSettled([...processes]), 4500); }
      finally { await close(); }
    }
  };
}

export const doctor = createDoctorHandler();
