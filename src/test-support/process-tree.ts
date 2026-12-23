/**
 * 跟踪某个进程的全部后代，只用于发现残留，不结束任何进程。
 * Windows 走 Toolhelp 快照；Unix 走 ps 快照，并用进程组补上父进程退出后被收养的后代。
 * 局限：两次采样之间生灭的中间进程看不到，它留下的孙进程可能漏报。
 */
import { spawnSync } from "node:child_process";
import { dlopen, FFIType, ptr } from "bun:ffi";
import { parsePsUtcDate, psUtcEnv } from "./platform-fixtures";

export interface ProcessEntry { pid: number; parent: number; name: string; group?: number }
export interface TrackedProcess { created: bigint; name: string; group?: number }

/**
 * 用一次快照更新跟踪表：父进程在表内的新进程纳入，退出的移除。
 * Windows 的父 PID 不会随父进程退出而更新；Unix 会收养重建父子关系，因此同时按进程组认领。
 * 要先纳入、后移除：父进程在两次采样之间退出时，它新起的子进程还认得出来。
 * 比父进程还早创建的只能是 PID 或进程组号复用的巧合，不算后代。
 */
export function updateDescendants(tracked: Map<number, TrackedProcess>, snapshot: ProcessEntry[], createdOf: (pid: number) => bigint | undefined): void {
  const present = new Set(snapshot.map(entry => entry.pid));
  // 同一 PID 换了进程：原进程已退出，这个 PID 不能再当父进程用。查询失败时无法确认，继续跟踪，不当成已退出。
  for (const [pid, info] of tracked) {
    if (!present.has(pid)) continue;
    const created = createdOf(pid);
    if (created !== undefined && created !== info.created) tracked.delete(pid);
  }
  for (const entry of snapshot) {
    const current = tracked.get(entry.pid);
    if (current && current.group === undefined && entry.group !== undefined) current.group = entry.group;
  }
  // 快照顺序与父子关系无关，纳入到不再增长为止。
  for (let grew = true; grew;) {
    grew = false;
    for (const entry of snapshot) {
      if (tracked.has(entry.pid)) continue;
      let owner = tracked.get(entry.parent);
      if (!owner && entry.group !== undefined) {
        for (const candidate of tracked.values()) {
          if (candidate.group === entry.group && (!owner || candidate.created < owner.created)) owner = candidate;
        }
      }
      if (!owner) continue;
      const created = createdOf(entry.pid);
      if (created === undefined || created < owner.created) continue;
      tracked.set(entry.pid, { created, name: entry.name, group: entry.group ?? owner.group });
      grew = true;
    }
  }
  for (const pid of tracked.keys()) {
    if (!present.has(pid)) tracked.delete(pid);
  }
}

/** 枚举中途失败和枚举结束都表现为 Process32 返回 0；快照里连本进程都没有，就不能当成别的进程都退出了。 */
export function checkSnapshot(entries: ProcessEntry[], selfPid: number): ProcessEntry[] {
  if (!entries.some(entry => entry.pid === selfPid)) throw new Error("进程快照不完整：没有本进程");
  return entries;
}

const TH32CS_SNAPPROCESS = 2;
const PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
const INVALID_HANDLE = 0xffffffffffffffffn;
// PROCESSENTRY32W 在 64 位下的布局。
const ENTRY_SIZE = 568, PID_OFFSET = 8, PARENT_OFFSET = 32, NAME_OFFSET = 44;

let kernel32: ReturnType<typeof loadKernel32> | undefined;
function loadKernel32() {
  return dlopen("kernel32.dll", {
    CreateToolhelp32Snapshot: { args: [FFIType.u32, FFIType.u32], returns: FFIType.u64 },
    Process32FirstW: { args: [FFIType.u64, FFIType.ptr], returns: FFIType.i32 },
    Process32NextW: { args: [FFIType.u64, FFIType.ptr], returns: FFIType.i32 },
    CloseHandle: { args: [FFIType.u64], returns: FFIType.i32 },
    OpenProcess: { args: [FFIType.u32, FFIType.i32, FFIType.u32], returns: FFIType.u64 },
    GetProcessTimes: { args: [FFIType.u64, FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr], returns: FFIType.i32 },
  }).symbols;
}
function api() {
  if (process.platform !== "win32") throw new Error("进程快照的 Windows API 只在 Windows 可用");
  return kernel32 ??= loadKernel32();
}

function snapshotProcessesWindows(): ProcessEntry[] {
  const k = api();
  const snapshot = BigInt(k.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0));
  if (snapshot === INVALID_HANDLE) throw new Error("CreateToolhelp32Snapshot 失败");
  try {
    const buffer = new Uint8Array(ENTRY_SIZE), view = new DataView(buffer.buffer), entries: ProcessEntry[] = [];
    view.setUint32(0, ENTRY_SIZE, true);
    for (let ok = k.Process32FirstW(snapshot, ptr(buffer)); ok; ok = k.Process32NextW(snapshot, ptr(buffer))) {
      let name = "";
      for (let offset = NAME_OFFSET; offset + 1 < ENTRY_SIZE; offset += 2) {
        const unit = view.getUint16(offset, true);
        if (!unit) break;
        name += String.fromCharCode(unit);
      }
      entries.push({ pid: view.getUint32(PID_OFFSET, true), parent: view.getUint32(PARENT_OFFSET, true), name });
    }
    return checkSnapshot(entries, process.pid);
  } finally { k.CloseHandle(snapshot); }
}

function ps(args: string[]): string {
  const result = spawnSync("ps", args, { encoding: "utf8", env: psUtcEnv() });
  if (result.error) throw result.error;
  return result.stdout;
}

/** 解析 Unix `pid=,ppid=,pgid=,comm=` 快照；最后的进程名列可以含空格，也可以为空。 */
export function parseUnixProcessSnapshot(output: string, selfPid = process.pid): ProcessEntry[] {
  const entries: ProcessEntry[] = [];
  for (const line of output.split(/\r?\n/)) {
    if (!line.trim()) continue;
    const match = /^\s*(\d+)\s+(\d+)\s+(\d+)(?:\s+(.*?))?\s*$/.exec(line);
    if (!match) throw new Error(`进程快照行无法解析：${line}`);
    entries.push({ pid: Number(match[1]), parent: Number(match[2]), group: Number(match[3]), name: match[4] ?? "" });
  }
  return checkSnapshot(entries, selfPid);
}

function snapshotProcessesUnix(): ProcessEntry[] {
  const nameColumn = process.platform === "darwin" ? "ucomm" : "comm";
  return parseUnixProcessSnapshot(ps(["-axww", "-o", `pid=,ppid=,pgid=,${nameColumn}=`]));
}

export function snapshotProcesses(): ProcessEntry[] {
  return process.platform === "win32" ? snapshotProcessesWindows() : snapshotProcessesUnix();
}

function processCreatedWindows(pid: number): bigint | undefined {
  const k = api();
  const handle = BigInt(k.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
  if (handle === 0n) return undefined;
  try {
    const times = new BigUint64Array(4);
    if (!k.GetProcessTimes(handle, ptr(times, 0), ptr(times, 8), ptr(times, 16), ptr(times, 24))) return undefined;
    return times[0];
  } finally { k.CloseHandle(handle); }
}

function processCreatedUnix(pid: number): bigint | undefined {
  const text = ps(["-o", "lstart=", "-p", String(pid)]).trim();
  if (!text) return undefined;
  const startedAtMs = parsePsUtcDate(text);
  return startedAtMs === undefined ? undefined : BigInt(startedAtMs);
}

/** 进程创建时间；进程已退出或无权查询时返回 undefined。数值只在同一平台内比较。 */
export function processCreated(pid: number): bigint | undefined {
  return process.platform === "win32" ? processCreatedWindows(pid) : processCreatedUnix(pid);
}

function processGroupId(pid: number): number | undefined {
  if (process.platform === "win32") return undefined;
  const text = ps(["-o", "pgid=", "-p", String(pid)]).trim();
  const group = Number(text);
  return Number.isSafeInteger(group) && group > 0 ? group : undefined;
}

export class DescendantWatcher {
  readonly tracked = new Map<number, TrackedProcess>();

  addRoot(pid: number, name: string): void {
    const created = processCreated(pid);
    if (created !== undefined) this.tracked.set(pid, { created, name, group: processGroupId(pid) });
  }

  sample(): void {
    updateDescendants(this.tracked, snapshotProcesses(), processCreated);
  }
}
