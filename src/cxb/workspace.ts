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
import { basename, dirname, isAbsolute, join, resolve } from "node:path";
import { tr } from "../i18n";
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

/** Unix domain socket 的路径字节数上限；macOS 的 sun_path 为 104 字节，Linux 的 sun_path 为 108 字节；统一按 104 判断，末位留给 NUL。 */
const UNIX_SOCKET_PATH_MAX_BYTES = 104;

/**
 * 回退套接字名按数据根的规范形式计算：末尾斜杠、`.`、`..` 与已存在部分的符号链接不得得到不同端点，
 * 否则同一份工作区存储会对应两个端点与两把锁。尚不存在的尾部按字面拼回。
 */
/**
 * Unix 上按操作系统语义取得物理路径：已存在部分先跟符号链接再处理 `..`。
 * 缺失部分会由 broker 逐层创建为真实目录，所以缺失尾部也要逐段走：`..` 回到物理上一级，
 * 回到已存在目录后的下一段若存在（含符号链接）仍按物理路径解析，不能整段按字面折叠。
 */
export function physicalPath(raw: string): string {
  let current = isAbsolute(raw) ? raw : `${process.cwd()}/${raw}`;
  while (current.length > 1 && current.endsWith("/")) current = current.slice(0, -1);
  const missing: string[] = [];
  while (true) {
    try { return walkMissingTail(realpathSync.native(current), missing.reverse()); }
    catch {
      const parent = dirname(current);
      if (parent === current) return walkMissingTail(current, missing.reverse());
      missing.push(basename(current));
      current = parent;
    }
  }
}

/** 从已解析的物理路径出发逐段处理缺失尾部，模拟「逐层创建后再由操作系统解析」的结果。 */
function walkMissingTail(base: string, tail: string[]): string {
  let current = base;
  for (const part of tail) {
    if (part === "" || part === ".") continue;
    if (part === "..") { current = dirname(current); continue; }
    const next = current === "/" ? `/${part}` : `${current}/${part}`;
    try { current = realpathSync.native(next); } catch { current = next; }
  }
  return current;
}

export function socketDataRoot(dataRoot: string): string {
  if (process.platform !== "win32") return physicalPath(dataRoot);
  const absolute = resolve(dataRoot);
  const missing: string[] = [];
  let current = absolute;
  while (true) {
    try { return join(realpathSync.native(current), ...missing.reverse()); }
    catch {
      const parent = dirname(current);
      if (parent === current) return absolute;
      missing.push(basename(current));
      current = parent;
    }
  }
}

function unixFallbackDirectory(uid: number): string {
  return join("/tmp", `cxb-${uid}`);
}

function checkFallbackDirectory(directory: string, stats: fs.Stats, uid: number): void {
  if (!stats.isDirectory() || stats.uid !== uid || (stats.mode & 0o777) !== 0o700) {
    throw new CxbError("LOCAL_ERROR", tr(
      `Unix 套接字回退目录不安全：${directory}（必须归当前用户所有且权限为 0700）`,
      `The fallback directory for Unix sockets is not safe: ${directory} (it must belong to the current user with mode 0700)`));
  }
}

/**
 * Unix 上 broker 套接字的稳定路径。默认放在数据根内；超过 sun_path 上限时退回 /tmp 下按用户隔离的目录。
 * 回退目录已经存在时必须归当前用户所有且权限恰好是 0700；不存在时只返回地址，连接前由 `secureUnixSocketDirectory` 创建并核验。
 */
export function unixBrokerSocketPath(dataRoot: string, key: string): string {
  // 直连还是回退也按规范形式判断：同一数据根的不同写法长度可能落在上限两侧。
  const canonical = socketDataRoot(dataRoot);
  const direct = join(canonical, "run", `${key}.sock`);
  if (Buffer.byteLength(direct, "utf8") < UNIX_SOCKET_PATH_MAX_BYTES) return direct;
  const uid = process.getuid!();
  const directory = unixFallbackDirectory(uid);
  let stats: fs.Stats | null = null;
  try { stats = fs.lstatSync(directory); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
      throw new CxbError("LOCAL_ERROR", tr(
        `无法检查 Unix 套接字回退目录：${directory}`,
        `Cannot check the fallback directory for Unix sockets: ${directory}`), { cause: error });
    }
  }
  if (stats) checkFallbackDirectory(directory, stats, uid);
  const rootHash = createHash("sha256").update(canonical, "utf8").digest("hex").slice(0, 8);
  return join(directory, `${rootHash}-${key}.sock`);
}

/**
 * 连接前确认 /tmp 回退目录归当前用户独占：`create` 时不存在就按 0700 创建，已存在则先核验、绝不改权限。
 * 目录一旦通过核验，粘滞位的 /tmp 里别的用户既不能替换它也不能往里放套接字，之后的重试无需再查。
 * 返回 false 表示目录不存在且未创建（只探测时，等同 broker 未运行）。不在回退目录里的套接字不处理。
 */
export function secureUnixSocketDirectory(socketPath: string, create: boolean): boolean {
  if (process.platform === "win32") return true;
  const uid = process.getuid!();
  const directory = unixFallbackDirectory(uid);
  if (dirname(socketPath) !== directory) return true;
  if (create) {
    try {
      fs.mkdirSync(directory, { mode: 0o700 });
      // umask 可能去掉属主位；只对本次新建的目录收紧权限。
      fs.chmodSync(directory, 0o700);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") {
        throw new CxbError("LOCAL_ERROR", tr(
          `无法创建 Unix 套接字回退目录：${directory}`,
          `Cannot create the fallback directory for Unix sockets: ${directory}`), { cause: error });
      }
    }
  }
  let stats: fs.Stats;
  try { stats = fs.lstatSync(directory); }
  catch (error) {
    if (!create && (error as NodeJS.ErrnoException).code === "ENOENT") return false;
    throw new CxbError("LOCAL_ERROR", tr(
      `无法检查 Unix 套接字回退目录：${directory}`,
      `Cannot check the fallback directory for Unix sockets: ${directory}`), { cause: error });
  }
  checkFallbackDirectory(directory, stats, uid);
  return true;
}

export const resolveWorkspace: ResolveWorkspace = (dir, env = process.env) => {
  let absolute: string;
  try {
    absolute = resolve(dir);
    if (!statSync(absolute).isDirectory()) throw new Error(tr("不是目录", "not a directory"));
  } catch (cause) {
    throw new CxbError("USAGE", tr(`工作区目录不存在或不是目录：${dir}`, `The workspace directory does not exist or is not a directory: ${dir}`), { cause });
  }

  const configured = env[CXB_HOME_ENV];
  let dataRoot: string;
  if (configured) {
    if (!isAbsolute(configured)) throw new CxbError("USAGE", tr("CXB_HOME 必须是绝对路径。", "CXB_HOME must be an absolute path."));
    dataRoot = process.platform === "win32" ? configured : physicalPath(configured);
  } else {
    const homeVariable = process.platform === "win32" ? "USERPROFILE" : "HOME";
    const home = env[homeVariable];
    if (!home) throw new CxbError("LOCAL_ERROR", tr(
      `无法确定数据目录：CXB_HOME 和 ${homeVariable} 均未设置。`,
      `Cannot determine the data directory: neither CXB_HOME nor ${homeVariable} is set.`));
    dataRoot = process.platform === "win32" ? join(home, ".codex-bridge") : physicalPath(`${home}/.codex-bridge`);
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
