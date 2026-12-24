// src/cxb/auto-archive.ts — 自动归档：派活结束后顺带检查，每天最多一次，由后台进程归档很久没动的对话。
// 只归档不删除；子代理对话由 Codex 随父对话一起归档和恢复。

import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tr } from "../i18n";
import { config } from "../config";
import { createRpcEndpoint } from "../rpc";
import { RpcError } from "../types";
import type { Output } from "./output";
import { readUserConfig } from "./user-config";

export const AUTO_ARCHIVE_WORKER = "auto-archive-worker";
const DAY_MS = 86_400_000;
const PARALLEL = 4;
const REQUEST_MS = 60_000;
/** broker 以这个名字连接 Codex，据此只认 cxb 派出的对话。 */
const ORIGINATOR = "codex-bridge";

export interface ServerThread {
  id: string; originator?: string | null; section?: unknown; source?: unknown; ephemeral?: boolean;
  status?: { type?: string }; updatedAt: number; recencyAt?: number | null;
}
interface Mark { checkedAt: number; archived?: number; days?: number }

export const autoArchiveMark = (dataRoot: string): string => join(dataRoot, "auto-archive.json");

function readMark(dataRoot: string): Mark | null {
  try { return JSON.parse(readFileSync(autoArchiveMark(dataRoot), "utf8")) as Mark; }
  catch { return null; }
}

function writeMark(dataRoot: string, mark: Mark): void {
  mkdirSync(dataRoot, { recursive: true });
  // 先写临时文件再改名：并发的命令不会读到写了一半的内容。
  const path = autoArchiveMark(dataRoot);
  writeFileSync(`${path}.${process.pid}.tmp`, JSON.stringify(mark), "utf8");
  renameSync(`${path}.${process.pid}.tmp`, path);
}

/** cxb 派出的主对话，没放进任何分组（置顶也是分组）、没在使用、超过期限没动过。 */
export function shouldArchive(thread: ServerThread, cutoffMs: number): boolean {
  return thread.originator === ORIGINATOR && typeof thread.source === "string" && !thread.section && !thread.ephemeral
    && thread.status?.type === "notLoaded" && Math.max(thread.updatedAt, thread.recencyAt ?? 0) * 1000 < cutoffMs;
}

/** 整理失败不影响派活；上次归档了多少，在下一次派活时提示一次。 */
export function startAutoArchive(dataRoot: string, out: Output, now = Date.now(), launch = launchWorker): void {
  try {
    // 派活可能跑了很久，期间用户会改设置，所以现读。
    const days = readUserConfig(dataRoot).values["auto-archive"];
    if (typeof days !== "number") return;
    const mark = readMark(dataRoot);
    if (mark?.archived) out.notice(tr(
      `[cxb] 已自动归档 ${mark.archived} 个超过 ${mark.days} 天没动的 Codex 对话（没有删除，可在 Codex 里恢复）`,
      `[cxb] Auto-archived ${mark.archived} Codex conversation(s) idle for more than ${mark.days} days (not deleted; you can restore them in Codex)`));
    const due = !mark || now - mark.checkedAt >= DAY_MS;
    if (due || mark.archived) writeMark(dataRoot, { checkedAt: due ? now : mark.checkedAt });
    if (due) launch(dataRoot, days);
  } catch (error) { out.progress(tr(
    `[cxb] 自动归档没有启动：${error instanceof Error ? error.message : String(error)}`,
    `[cxb] Auto-archive did not start: ${error instanceof Error ? error.message : String(error)}`)); }
}

function launchWorker(dataRoot: string, days: number): void {
  spawn(process.execPath, [process.argv[1]!, AUTO_ARCHIVE_WORKER, dataRoot, String(days)],
    { detached: true, stdio: "ignore", windowsHide: true }).on("error", () => {}).unref();
}

export async function runAutoArchiveWorker(dataRoot: string, days: number): Promise<void> {
  const codex = Bun.which("codex");
  if (!codex) return;
  const child = Bun.spawn([codex, "app-server"], { stdin: "pipe", stdout: "pipe", stderr: "ignore", windowsHide: true });
  let exited = false;
  const endpoint = createRpcEndpoint({
    label: "codex", requestTimeout: REQUEST_MS, writeFailedPrefix: tr("写入失败：", "Write failed: "), log: () => {},
    send: (data) => { child.stdin.write(data); child.stdin.flush(); }, downReason: () => exited ? tr("Codex 已退出", "Codex has exited") : null,
    overflowReason: tr("Codex 回包过大", "Codex's reply is too large"), onOverflow: () => {},
  });
  void child.exited.then(() => { exited = true; endpoint.fail(tr("Codex 已退出", "Codex has exited")); });
  void (async () => {
    const decoder = new TextDecoder();
    for await (const chunk of child.stdout) endpoint.feed(decoder.decode(chunk, { stream: true }));
  })().catch(() => {});
  let archived = 0;
  try {
    await endpoint.request("initialize", { clientInfo: { name: ORIGINATOR, title: null, version: config.clientVersion }, capabilities: { experimentalApi: true } });
    endpoint.notify("initialized");
    const cutoff = Date.now() - days * DAY_MS;
    const query = { archived: false, modelProviders: [], sourceKinds: ["cli", "vscode", "exec", "appServer"], useStateDbOnly: true };
    const targets: string[] = [];
    // 从最久没更新的开始翻，翻到期限以内就停。
    for (let cursor: string | null = null, more = true; more;) {
      const page: { data: ServerThread[]; nextCursor: string | null } = await endpoint.request("thread/list", {
        ...query, cursor, limit: 100, sortKey: "updated_at", sortDirection: "asc" });
      targets.push(...page.data.filter((thread) => shouldArchive(thread, cutoff)).map((thread) => thread.id));
      more = page.nextCursor !== null && page.nextCursor !== cursor && page.data.every((thread) => thread.updatedAt * 1000 < cutoff);
      cursor = page.nextCursor;
    }
    await Promise.all(Array.from({ length: PARALLEL }, async () => {
      for (let id = targets.shift(); id && !exited; id = targets.shift()) {
        try {
          // 列出之后用户可能又接着聊或置顶了，归档前按编号重新核实。
          const [thread] = (await endpoint.request<{ data: ServerThread[] }>("thread/list", { ...query, limit: 1, includedThreadIds: [id] })).data;
          if (!thread || !shouldArchive(thread, cutoff)) continue;
          await endpoint.request("thread/archive", { threadId: id });
          archived++;
        } catch (error) {
          // Codex 拒绝的只跳过这一个，明天再试；超时说明它已经不响应，不再继续。
          if (!(error instanceof RpcError)) targets.length = 0;
        }
      }
    }));
  } finally {
    endpoint.markClosed();
    await child.stdin.end();
    // Codex 读到输入结束会自己退出。npm 装的 codex 外面套了一层命令脚本，强制结束时 Windows 要连同里面的一起结束。
    if (await Promise.race([child.exited.then(() => false), Bun.sleep(5_000).then(() => true)])) {
      if (process.platform === "win32") spawnSync("taskkill", ["/T", "/F", "/PID", String(child.pid)], { windowsHide: true, stdio: "ignore" });
      else child.kill();
    }
  }
  if (archived) writeMark(dataRoot, { checkedAt: readMark(dataRoot)?.checkedAt ?? Date.now(), archived, days });
}
