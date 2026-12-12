// src/cxb/workspace.ts — 工作区根、工作区键、数据目录。
//
// 工作区根取 git 顶层目录（不是仓库就取目录本身），作为 `--cwd` 传给 broker；工作区键与 Rust
// `store::path_key(canonicalize(root))` 逐字一致（去掉扩展路径前缀，UNC 保留 `UNC\` 形式）。Windows 使用
// 命名管道 `cxb-<键>`；其他平台使用数据根下的 Unix domain socket，超长路径按用户退到 /tmp。
// 同步文件操作没有应用层期限；本模块面向本机路径，网络路径或存储异常可能阻塞主线程，
// 此时定时器和信号处理不能中断同步 I/O。这是已接受的限制，不引入工作线程。

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs, { realpathSync, statSync } from "node:fs";
import { isAbsolute, join, resolve } from "node:path";
import { CxbError, CXB_HOME_ENV, type ResolveWorkspace } from "./contracts";

/** 对齐 Rust canonicalize → 去掉开头的 \\?\；UNC 不能还原成普通双反斜杠。 */
export function canonicalWorkspacePath(root: string): string {
  try { return normalizeCanonicalPath(realpathSync.native(root)); }
  catch {
    const absolute = resolve(root);
    return absolute.startsWith("\\\\?\\") ? absolute.slice(4) : absolute;
  }
}

/** Node 的普通 UNC 结果补回 Rust canonicalize 的 UNC 字面量；不做大小写折叠。 */
export function normalizeCanonicalPath(normalized: string): string {
  if (normalized.startsWith("\\\\?\\")) return normalized.slice(4);
  if (process.platform === "win32" && normalized.startsWith("\\\\")) {
    return `UNC\\${normalized.slice(2)}`;
  }
  return normalized;
}

/** Unix domain socket 的路径字节数上限；macOS 的 sun_path 为 104 字节，末位留给 NUL。 */
const UNIX_SOCKET_PATH_MAX_BYTES = 104;

/**
 * Unix 上 broker 套接字的稳定路径。默认放在数据根内；超过 sun_path 上限时退回 /tmp 下按用户隔离的目录。
 * 回退目录已经存在时必须归当前用户所有且权限恰好是 0700；不存在时由 broker 创建并做同样核验。
 */
export function unixBrokerSocketPath(dataRoot: string, key: string): string {
  const direct = join(dataRoot, "run", `${key}.sock`);
  if (Buffer.byteLength(direct, "utf8") < UNIX_SOCKET_PATH_MAX_BYTES) return direct;
  const uid = process.getuid!();
  const directory = join("/tmp", `cxb-${uid}`);
  let stats: ReturnType<typeof fs.lstatSync> | null = null;
  try { stats = fs.lstatSync(directory); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
      throw new CxbError("LOCAL_ERROR", `无法检查 Unix 套接字回退目录：${directory}`, { cause: error });
    }
  }
  if (stats && (!stats.isDirectory() || stats.uid !== uid || (stats.mode & 0o777) !== 0o700)) {
    throw new CxbError("LOCAL_ERROR", `Unix 套接字回退目录不安全：${directory}（必须归当前用户所有且权限为 0700）`);
  }
  const rootHash = createHash("sha256").update(dataRoot, "utf8").digest("hex").slice(0, 8);
  return join(directory, `${rootHash}-${key}.sock`);
}

export const resolveWorkspace: ResolveWorkspace = (dir, env = process.env) => {
  let absolute: string;
  try {
    absolute = resolve(dir);
    if (!statSync(absolute).isDirectory()) throw new Error("不是目录");
  } catch (cause) {
    throw new CxbError("USAGE", `工作区目录不存在或不是目录：${dir}`, { cause });
  }

  const configured = env[CXB_HOME_ENV];
  let dataRoot: string;
  if (configured) {
    if (!isAbsolute(configured)) throw new CxbError("USAGE", "CXB_HOME 必须是绝对路径。");
    dataRoot = configured;
  } else {
    const homeVariable = process.platform === "win32" ? "USERPROFILE" : "HOME";
    const home = env[homeVariable];
    if (!home) throw new CxbError("LOCAL_ERROR", `无法确定数据目录：CXB_HOME 和 ${homeVariable} 均未设置。`);
    dataRoot = join(home, ".codex-bridge");
  }

  let root = absolute;
  try {
    const result = spawnSync("git", ["rev-parse", "--show-toplevel"], {
      cwd: absolute, env, timeout: 5000, windowsHide: true, encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"], maxBuffer: 1024 * 1024,
    });
    if (!result.error && result.status === 0 && result.stdout.trim()) {
      root = resolve(result.stdout.trim());
    }
  } catch { /* git 不可用或不是仓库时，以传入目录为根。 */ }

  const key = createHash("sha256").update(canonicalWorkspacePath(root), "utf8").digest("hex").slice(0, 16);
  const pipePath = process.platform === "win32" ? `\\\\.\\pipe\\cxb-${key}` : unixBrokerSocketPath(dataRoot, key);
  const endpoint = process.platform === "win32" ? `pipe:${pipePath}` : `unix:${pipePath}`;
  return { dir: absolute, root, key, dataRoot, workspaceDir: join(dataRoot, "workspaces", key), pipePath, endpoint };
};
