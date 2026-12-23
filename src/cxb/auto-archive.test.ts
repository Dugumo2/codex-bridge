import { afterEach, beforeEach, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import { writeMockCodexScript } from "../test-support/broker-harness";
import { AUTO_ARCHIVE_WORKER, autoArchiveMark, shouldArchive, startAutoArchive, type ServerThread } from "./auto-archive";
import type { Output } from "./output";
import { writeUserConfig } from "./user-config";
import { waitForProcessGone } from "../test-support/process-identity";

const DAY = 86_400_000;
const NOW = Date.now();
const ago = (days: number) => Math.floor((NOW - days * DAY) / 1000);
const thread = (id: string, over: Partial<ServerThread> = {}): ServerThread => ({ id, originator: "codex-bridge", section: null, source: "vscode",
  ephemeral: false, status: { type: "notLoaded" }, updatedAt: ago(40), recencyAt: ago(40), ...over });
const SKIPPED = {
  别的程序开的: { originator: "codex_work_desktop" }, 置顶: { section: { id: "s", name: "Pinned" } },
  子代理: { source: { subAgent: "review" } as never }, 在使用: { status: { type: "idle" } },
  最近在桌面版打开过: { recencyAt: ago(3) }, 期限以内: { updatedAt: ago(29), recencyAt: ago(29) },
} satisfies Record<string, Partial<ServerThread>>;

/** 模拟 Codex：每页两条；归档失败的编号带 bad，编号带“刚置顶”的在核实时已经置顶；收到的归档请求写进日志。 */
const MOCK = `
import { appendFileSync, readFileSync } from "node:fs";
const all = JSON.parse(readFileSync(process.env.MOCK_THREADS, "utf8")); let buffer = "";
process.stdin.on("data", (chunk) => { buffer += chunk; let i;
  while ((i = buffer.indexOf("\\n")) >= 0) { const m = JSON.parse(buffer.slice(0, i)); buffer = buffer.slice(i + 1); if (m.id === undefined) continue;
    const send = (body) => process.stdout.write(JSON.stringify({ id: m.id, ...body }) + "\\n");
    const only = m.params?.includedThreadIds;
    if (only) send({ result: { data: all.filter((t) => only.includes(t.id)).map((t) => t.id.includes("刚置顶") ? { ...t, section: { name: "Pinned" } } : t), nextCursor: null } });
    else if (m.method === "thread/list") { const at = Number(m.params.cursor ?? 0); send({ result: { data: all.slice(at, at + 2), nextCursor: at + 2 < all.length ? String(at + 2) : null } }); }
    else if (m.method === "thread/archive") { appendFileSync(process.env.MOCK_THREADS + ".log", m.params.threadId + "\\n"); send(m.params.threadId.includes("bad") ? { error: { code: -32600, message: "不行" } } : { result: {} }); }
    else send({ result: {} }); } });
process.stdin.on("end", () => { if (!process.env.MOCK_STAY) process.exit(0); });
if (process.env.MOCK_STAY) { appendFileSync(process.env.MOCK_THREADS + ".pid", String(process.pid)); setInterval(() => {}, 1000); }
`;

let dir = "";
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-auto-archive-")); });
afterEach(() => { rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 }); });

function output() {
  const notices: string[] = [];
  return { notices, out: { notice: (text: string) => { notices.push(text); }, progress: () => {} } as unknown as Output };
}

test("只归档 cxb 派出、没分组、没在使用且超期的主对话", () => {
  const cutoff = NOW - 30 * DAY;
  expect(shouldArchive(thread("旧对话"), cutoff)).toBe(true);
  for (const [name, over] of Object.entries(SKIPPED)) expect(shouldArchive(thread(name, over), cutoff), name).toBe(false);
});

test("没打开时什么都不做；打开后每天最多启动一次", () => {
  const { out } = output();
  const started: number[] = [];
  const start = (now: number, days?: number | "off") => {
    if (days !== undefined) writeUserConfig(dir, { "auto-archive": days });
    startAutoArchive(dir, out, now, (_, value) => { started.push(value); });
  };
  start(NOW); start(NOW, "off");
  expect(existsSync(autoArchiveMark(dir))).toBe(false);
  start(NOW, 30); start(NOW + DAY - 1);
  expect(started).toEqual([30]);
  start(NOW + DAY, 365);
  expect(started).toEqual([30, 365]);
});

test("上次归档的数量只提示一次，且不因此提前再跑", () => {
  const { out, notices } = output();
  let started = 0;
  writeFileSync(autoArchiveMark(dir), JSON.stringify({ checkedAt: NOW, archived: 3, days: 30 }));
  writeUserConfig(dir, { "auto-archive": 30 });
  for (let i = 0; i < 2; i++) startAutoArchive(dir, out, NOW + 1000, () => { started++; });
  expect(notices).toHaveLength(1);
  expect(notices[0]).toContain("已自动归档 3 个超过 30 天没动");
  expect(started).toBe(0);
});

for (const stay of [false, true]) test(`后台进程翻页归档，跳过失败和刚置顶的，记下数量${stay ? "；Codex 不肯退出时连同它一起结束" : ""}`, async () => {
  const bin = join(dir, "bin");
  mkdirSync(bin);
  writeMockCodexScript(bin, MOCK);
  const list = join(dir, "threads.json");
  writeFileSync(list, JSON.stringify([thread("a"), thread("bad"), thread("刚置顶"), thread("c"), thread("置顶", SKIPPED.置顶), thread("b"), thread("期限以内", SKIPPED.期限以内), thread("期限以内二", SKIPPED.期限以内), thread("翻不到这一页")]));
  // 和正式启动一样脱离终端、不接管道：这时没有明确退出的话进程会一直留着。
  const child = spawn(process.execPath, [join(import.meta.dir, "main.ts"), AUTO_ARCHIVE_WORKER, dir, "30"], {
    env: { ...process.env, PATH: `${bin}${delimiter}${process.env.PATH}`, MOCK_THREADS: list, ...(stay ? { MOCK_STAY: "1" } : {}) }, detached: true, stdio: "ignore", windowsHide: true });
  const code = await Promise.race([new Promise((done) => child.once("exit", done)), Bun.sleep(20_000).then(() => "没有退出")]);
  if (code === "没有退出") child.kill();
  expect(code).toBe(0);
  expect(readFileSync(`${list}.log`, "utf8").trim().split("\n").sort()).toEqual(["a", "b", "bad", "c"]);
  expect(JSON.parse(readFileSync(autoArchiveMark(dir), "utf8"))).toMatchObject({ archived: 3, days: 30 });
  if (stay) await waitForProcessGone(Number(readFileSync(`${list}.pid`, "utf8")), 5_000, "模拟 Codex 仍在运行");
}, 30_000);
