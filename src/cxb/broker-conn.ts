// src/cxb/broker-conn.ts — 查找 cxb-broker、读取版本、拉起、连接与版本握手。
//
// 只有连接地址不存在（ENOENT；Unix 上残留套接字拒绝连接也是 ECONNREFUSED）才经 `cxb-broker launch` 拉起，
// 同一次连接最多拉起 3 次；地址存在但连上就被断开（broker 关闭中）或忙时只退避重连（100 ms 起翻倍、最长 2 秒）。
// 握手声明 capabilities.cxb，版本不符
// 先请求 ifIdle 关闭：忙则 PROTOCOL_MISMATCH（退出 12）；之后照常握手，可复用另一 CLI 拉起的新版。
// 替换只做一轮。连接受 opts.timeoutMs 与 signal 约束，超时为 BROKER_UNAVAILABLE，取消为 INTERRUPTED。

import childProcess from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { config } from "../config";
import { language, tr } from "../i18n";
import { safeSummary } from "./user-config";
export { safeSummary } from "./user-config";
import { createRpcEndpoint } from "../rpc";
import { RpcError } from "../types";
import { secureUnixSocketDirectory } from "./workspace";
import {
  CXB_BROKER_BIN_ENV,
  CXB_PROTOCOL_VERSION,
  CxbError,
  type BrokerHandshake,
  type BrokerRpc,
  type BrokerRequestOptions,
  type ConnectOptions,
  type BrokerConnection,
  type ResolveBrokerBin,
} from "./contracts";

const MAX_TIMER_MS = 2_147_483_647;

function unavailable(message: string, cause?: unknown, retryable = false): CxbError {
  return new CxbError("BROKER_UNAVAILABLE", message, { cause, retryable });
}

/** 当前平台的 broker 可执行文件名；测试夹具统一从这里取，不写死 `.exe`。 */
export function brokerExeName(): string {
  return process.platform === "win32" ? "cxb-broker.exe" : "cxb-broker";
}

/** 显式配置即为唯一选择，不能悄悄回退到另一份可执行文件。 */
export const resolveBrokerBin: ResolveBrokerBin = (env = process.env) => {
  const explicit = env[CXB_BROKER_BIN_ENV];
  const executable = brokerExeName();
  const candidates = explicit !== undefined
    ? [explicit === "" ? "" : resolve(explicit)]
    : [
      join(dirname(resolve(process.argv[1] ?? process.execPath)), executable),
      resolve(dirname(fileURLToPath(import.meta.url)), "../../broker-rs/target/debug", executable),
    ];
  for (const candidate of candidates) {
    try {
      if (fs.statSync(candidate).isFile()) return candidate;
    } catch { /* 找不到或不可访问时，按查找顺序继续。 */ }
  }
  throw unavailable(tr(
    `找不到 cxb-broker 可执行文件，已查找：${candidates.map((p) => p || "（空路径）").join("；")}`,
    `Cannot find the cxb-broker executable; looked in: ${candidates.map((p) => p || "(empty path)").join("; ")}`));
};


function runBinary(bin: string, args: string[], timeoutMs: number, env?: NodeJS.ProcessEnv): Promise<string> {
  return new Promise((resolveResult, reject) => {
    const child = childProcess.execFile(bin, args, {
      env,
      windowsHide: true,
      encoding: "utf8",
      timeout: Math.max(1, Math.ceil(timeoutMs)),
      killSignal: "SIGKILL",
      maxBuffer: 64 * 1024,
    }, (error, stdout, stderr) => {
      if (error) {
        reject(unavailable(
          tr(
            `执行 cxb-broker ${args[0]} 失败（${bin}）：${safeSummary(stderr) || "进程未成功结束"}`,
            `Running cxb-broker ${args[0]} failed (${bin}): ${safeSummary(stderr) || "the process did not end successfully"}`),
          error,
          error.killed === true,
        ));
      } else {
        resolveResult(stdout);
      }
    });
    // execFile 不使用 shell；立即关闭输入，子进程不能等待交互输入。
    child.stdin?.destroy();
  });
}

export async function brokerVersionOf(bin: string): Promise<string> {
  try {
    const output = await runBinary(bin, ["--version"], 5000);
    const match = /^cxb-broker (\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)$/.exec(output.trim());
    if (!match) throw unavailable(tr(`无法解析 cxb-broker 版本（${bin}）`, `Cannot parse the cxb-broker version (${bin})`));
    return match[1];
  } catch (error) {
    if (error instanceof CxbError) throw error;
    throw unavailable(tr(`读取 cxb-broker 版本失败（${bin}）`, `Failed to read the cxb-broker version (${bin})`), error);
  }
}

function errorCode(error: unknown): string | undefined {
  if (error instanceof CxbError) return errorCode(error.cause);
  return (error as NodeJS.ErrnoException | null)?.code;
}

function interrupted(): CxbError {
  return new CxbError("INTERRUPTED", tr("连接 broker 已取消", "Connecting to the broker was cancelled"));
}

function checkCancelled(signal?: AbortSignal): void {
  if (signal?.aborted) throw interrupted();
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((done, reject) => {
    const cancel = () => { clearTimeout(timer); signal?.removeEventListener("abort", cancel); reject(interrupted()); };
    const timer = setTimeout(() => { signal?.removeEventListener("abort", cancel); done(); }, ms);
    signal?.addEventListener("abort", cancel, { once: true });
    if (signal?.aborted) cancel();
  });
}

/** 安装接收和断开处理后才发起连接，避免瞬间断开漏掉 pending 的拒绝。 */
function openPipe(pipePath: string, timeoutMs: number, log?: (line: string) => void) {
  const socket = new net.Socket();
  socket.setEncoding("utf8");
  let reason: string | null = null;
  const endpoint = createRpcEndpoint({
    label: "cxb",
    log: log ?? (() => {}),
    requestTimeout: config.requestTimeout,
    send(data: string) {
      if (socket.destroyed) throw unavailable(reason ?? tr("broker 连接已断开", "The broker connection is closed"));
      socket.write(data);
    },
    downReason: () => reason ?? (socket.destroyed ? tr("broker 连接已断开", "The broker connection is closed") : null),
    overflowReason: tr("broker 回包缓冲区超过上限", "The broker reply buffer exceeded its limit"),
    onOverflow: () => socket.destroy(),
    writeFailedPrefix: tr("写入 broker 管道失败：", "Writing to the broker pipe failed: "),
  });
  function fail(message: string): void {
    reason ??= message;
    endpoint.fail(reason);
  }
  /** 逐请求期限（不传用 30 秒）；超时只拒绝这一个请求，连接与其他在途请求不受影响。 */
  function request<T>(method: string, params?: unknown, opts?: BrokerRequestOptions): Promise<T> {
    const timeoutMs = opts?.timeoutMs ?? config.requestTimeout;
    if (!Number.isFinite(timeoutMs) || timeoutMs <= 0 || timeoutMs > MAX_TIMER_MS) {
      throw new CxbError("USAGE", tr(
        `broker 请求期限必须大于 0 且不超过 ${MAX_TIMER_MS} 毫秒`,
        `A broker request timeout must be greater than 0 and at most ${MAX_TIMER_MS} ms`));
    }
    return endpoint.request<T>(method, params, { timeoutMs: Math.ceil(timeoutMs) });
  }

  socket.on("data", (chunk: string) => endpoint.feed(chunk));
  socket.on("error", () => {
    fail(tr("broker 管道发生错误，连接已断开", "The broker pipe failed; the connection is closed"));
  });
  socket.on("close", () => {
    fail(tr("broker 连接意外断开", "The broker connection closed unexpectedly"));
  });

  function destroy(): void {
    reason ??= tr("broker 连接已关闭", "The broker connection has been closed");
    endpoint.rejectAllPending(reason);
    endpoint.markClosed();
    socket.destroy();
  }

  let closing: Promise<void> | undefined;
  function close(): Promise<void> {
    return closing ??= new Promise<void>((done) => {
      if (socket.closed) { destroy(); done(); return; }
      const finish = () => {
        clearTimeout(timer);
        socket.off("close", finish);
        done();
      };
      const timer = setTimeout(finish, 1000);
      socket.once("close", finish);
      destroy();
    });
  }

  const connected = new Promise<void>((done, reject) => {
    const finish = (error?: unknown) => {
      clearTimeout(timer);
      socket.off("connect", onConnect);
      socket.off("error", onError);
      socket.off("close", onClose);
      if (error) { destroy(); reject(error); } else done();
    };
    const onConnect = () => finish();
    const onError = (error: Error) => finish(unavailable(tr("无法连接 broker 管道", "Cannot connect to the broker pipe"), error, true));
    const onClose = () => finish(unavailable(tr(
      "broker 在连接完成前断开",
      "The broker disconnected before the connection was established"), undefined, true));
    const timer = setTimeout(() => finish(unavailable(tr("连接 broker 管道超时", "Connecting to the broker pipe timed out"), undefined, true)), timeoutMs);
    socket.once("connect", onConnect);
    socket.once("error", onError);
    socket.once("close", onClose);
    try { socket.connect(pipePath); } catch (error) { onError(error as Error); }
  });
  return { connected, endpoint, request, destroy, close, disconnected: () => reason !== null || socket.destroyed };
}

/** RPC 的线上错误保留在 cause 中，供命令层读取 rpcCode；对外统一使用 CxbError。 */
function publicRpc(transport: ReturnType<typeof openPipe>): BrokerRpc {
  return {
    ...transport.endpoint,
    async request<T>(method: string, params?: unknown, opts?: BrokerRequestOptions): Promise<T> {
      try {
        return await transport.request<T>(method, params, opts);
      } catch (error) {
        if (error instanceof CxbError) throw error;
        const detail = error instanceof RpcError ? tr(`远端错误 ${error.rpcCode}`, `remote error ${error.rpcCode}`) : tr("连接断开或请求超时", "disconnected or timed out");
        throw unavailable(tr(`broker 请求 ${method} 失败：${detail}`, `Broker request ${method} failed: ${detail}`), error);
      }
    },
  };
}

/** 探测只连接现有实例；缺管道用独立错误区分，旧版本仍交回句柄供只读诊断。 */
export class BrokerNotRunning extends CxbError {
  constructor() { super("BROKER_UNAVAILABLE", tr("broker 未运行", "The broker is not running")); }
}

export type ProbeConnectOptions = ConnectOptions & { probe?: boolean };

export const connectBroker = async (opts: ProbeConnectOptions): Promise<BrokerConnection> => {
  checkCancelled(opts.signal);
  // 版本查询与连接之间回退目录可能被别的用户抢先创建；任何连接尝试之前都要先确认目录归本用户独占。
  if (!secureUnixSocketDirectory(opts.workspace.pipePath, !opts.probe)) throw new BrokerNotRunning();
  const deadline = performance.now() + opts.timeoutMs;
  const timedOut = () => unavailable(tr("连接 broker 已超过总期限，请稍后重试", "Connecting to the broker took too long; try again later"), undefined, true);
  const remaining = (cap = MAX_TIMER_MS) => {
    checkCancelled(opts.signal);
    const left = deadline - performance.now();
    if (!Number.isFinite(left) || left <= 0) throw timedOut();
    return Math.max(1, Math.ceil(Math.min(left, cap)));
  };
  let backoff = 100;
  let launches = 0;
  let replaced = false;
  let oldHandshake: BrokerHandshake | undefined;
  let observedGone = false;
  let active: ReturnType<typeof openPipe> | undefined;
  const cancel = () => active?.destroy();
  opts.signal?.addEventListener("abort", cancel, { once: true });

  async function retry(): Promise<void> {
    const delay = Math.min(backoff, remaining());
    opts.log?.(tr(`等待 ${delay} 毫秒后重试连接 broker`, `Retrying the broker connection in ${delay} ms`));
    await sleep(delay, opts.signal);
    backoff = Math.min(backoff * 2, 2000);
  }

  async function request<T>(method: string, params?: unknown): Promise<T> {
    const transport = active!;
    return transport.request<T>(method, params, { timeoutMs: remaining(config.requestTimeout) });
  }

  async function launch(): Promise<void> {
    if (launches >= 3) throw unavailable(tr(
      "已尝试拉起 broker 三次，仍无法连接",
      "Tried to start the broker three times and still cannot connect"), undefined, true);
    launches++;
    const args = ["launch", "--endpoint", opts.workspace.endpoint, "--cwd", opts.workspace.root, "--language", language()];
    if (opts.idleTimeoutMs !== undefined) args.push("--idle-timeout", String(opts.idleTimeoutMs));
    opts.log?.(tr(`拉起 broker（第 ${launches} 次）：${opts.brokerBin}`, `Starting the broker (attempt ${launches}): ${opts.brokerBin}`));
    // 已开始的 launch 等它在原期限内结束，解析候选 PID 后再响应取消，不能遗失进程信息。
    const output = await runBinary(opts.brokerBin, args, remaining(10_000), opts.env);
    let result: { pid?: unknown; breakaway?: unknown };
    try { result = JSON.parse(output.trim()); } catch (error) {
      throw unavailable(tr("broker launch 未返回有效的进程信息", "broker launch did not return valid process information"), error);
    }
    if (!result || !Number.isSafeInteger(result.pid) || (result.pid as number) <= 0) {
      throw unavailable(tr("broker launch 未返回有效的进程编号", "broker launch did not return a valid process ID"));
    }
    opts.log?.(tr(`broker 候选进程已拉起：pid=${result.pid}`, `Broker candidate process started: pid=${result.pid}`));
    checkCancelled(opts.signal);
  }

  try {
    while (true) {
      remaining();
      opts.log?.(tr(`连接 broker：${opts.workspace.pipePath}`, `Connecting to the broker: ${opts.workspace.pipePath}`));
      active = openPipe(opts.workspace.pipePath, remaining(5000), opts.log);
      try {
        await active.connected;
      } catch (error) {
        active.destroy();
        remaining();
        const code = errorCode(error);
        const absent = code === "ENOENT" || (process.platform !== "win32" && code === "ECONNREFUSED");
        if (absent) {
          if (opts.probe) throw new BrokerNotRunning();
          observedGone = true;
          await launch();
        } else if (!["EBUSY", "EAGAIN", "ECONNREFUSED", "ECONNRESET"].includes(code ?? "")) {
          throw error;
        }
        await retry();
        continue;
      }

      let handshake: BrokerHandshake;
      try {
        handshake = await request<BrokerHandshake>("initialize", {
          clientInfo: { name: "cxb", version: config.clientVersion },
          capabilities: {
            cxb: { protocolVersion: CXB_PROTOCOL_VERSION },
            experimentalApi: true,
            optOutNotificationMethods: ["item/reasoning/textDelta"],
          },
        });
      } catch (error) {
        const disconnected = active.disconnected();
        active.destroy();
        remaining();
        if (disconnected || (error instanceof RpcError && error.rpcCode === -32001)) {
          await retry();
          continue;
        }
        throw unavailable(tr("broker 初始化失败或未在期限内响应", "The broker failed to initialize or did not respond in time"), error, true);
      }
      remaining();
      active.endpoint.notify("initialized");
      const versions = tr(
        `CLI 期望 broker ${opts.expectedBrokerVersion}、协议 ${CXB_PROTOCOL_VERSION}；当前 broker ${handshake?.brokerVersion ?? "缺失"}、协议 ${handshake?.protocolVersion ?? "缺失"}`,
        `the CLI expects broker ${opts.expectedBrokerVersion}, protocol ${CXB_PROTOCOL_VERSION}; the running broker is ${handshake?.brokerVersion ?? "missing"}, protocol ${handshake?.protocolVersion ?? "missing"}`);
      opts.log?.(safeSummary(tr(`broker 版本：${versions}`, `Broker version: ${versions}`)));
      if (opts.probe || (handshake?.brokerVersion === opts.expectedBrokerVersion &&
          handshake?.protocolVersion === CXB_PROTOCOL_VERSION &&
          Number.isSafeInteger(handshake?.epoch))) {
        checkCancelled(opts.signal);
        return { rpc: publicRpc(active), handshake, launched: launches > 0, close: active.close };
      }
      if (replaced) {
        if (!observedGone && handshake?.epoch === oldHandshake?.epoch &&
            handshake?.brokerVersion === oldHandshake?.brokerVersion &&
            handshake?.protocolVersion === oldHandshake?.protocolVersion) {
          active.destroy();
          await retry();
          continue;
        }
        throw new CxbError("PROTOCOL_MISMATCH", tr(
          `重新连接后版本仍不匹配：${versions}`,
          `Versions still do not match after reconnecting: ${versions}`));
      }
      try {
        await request("broker/shutdown", { ifIdle: true });
      } catch (error) {
        remaining();
        if (error instanceof RpcError && error.rpcCode === -32001) {
          throw new CxbError("PROTOCOL_MISMATCH", tr(
            `${versions}；broker 正忙，等任务结束再试`,
            `${versions}; the broker is busy, try again when its tasks have ended`), { cause: error });
        }
        throw unavailable(tr(
          `版本不匹配，无法确认旧 broker 已接受关闭请求：${versions}`,
          `Versions do not match, and it is not certain that the old broker accepted the shutdown request: ${versions}`), error, true);
      }
      active.destroy();
      replaced = true;
      oldHandshake = handshake;
      observedGone = false;
      await retry();
    }
  } catch (error) {
    active?.destroy();
    checkCancelled(opts.signal);
    if (performance.now() >= deadline) throw timedOut();
    if (error instanceof CxbError) throw error;
    throw unavailable(tr("无法连接 cxb-broker", "Cannot connect to cxb-broker"), error);
  } finally {
    opts.signal?.removeEventListener("abort", cancel);
  }
};
