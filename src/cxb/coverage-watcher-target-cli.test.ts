import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { wait } from "./wait";
import { show } from "./show";
import { ls } from "./ls";
import { observeConvergence } from "./convergence";
import { createCoverageTracker } from "./coverage";
import { bounded } from "./wait-run";
import { cleanupContexts, context, gate, thread } from "./test-fixtures/command-support";
import { context as localContext, ledger, summary } from "./test-fixtures/cli-unit";
import { removeTemp } from "./test-fixtures/main-test-support";
import { FakeRpc, modelSummary, runResult } from "./test-fixtures/run-fakes";
import type { SubagentJoin } from "./subagent-join-contracts";

const BATCH = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 0（列出 0）";
const BATCH_BIT = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 至少 0（列出 0）；统计不完整";
const BATCH_FULL = `${BATCH_BIT}（覆盖表满，后续轮未计入）`;
const FULL = { unconfirmedIncomplete: "coverageFull", coverageIncomplete: true } as const;
const join0: SubagentJoin = { phase: "running", wakeupsStarted: 1, wakeupAttempts: 1, startRetriesUsed: 0,
  workEpoch: 1, deliveredEpoch: 1, reconciledEpoch: 1, deadlineAt: 0,
  resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0, unconfirmed: 0, unconfirmedListed: 0, unconfirmedIncomplete: false } };
const bit = (join: SubagentJoin): SubagentJoin => ({ ...join, resultCoverage: { ...join.resultCoverage!, unconfirmedIncomplete: true } });
const children = { members: [], discovery: { complete: true, version: 1, incompleteReasons: [] }, inFlightSpawns: 0, stop: null };
const running = (patch: object = {}) => runResult({ state: "running", status: null, subagentJoin: join0, ...patch });
const final = () => runResult({ subagentJoin: join0, finalTurnId: "turn-test" });
const base = (run = running()) => ({ revision: 1, run, subagentJoin: join0, children });
const COVERAGE_KEYS = ["unconfirmedIncomplete", "coverageIncomplete", "subagentJoin"];

/** 首次显示不完整之后不再出现不带「统计不完整」的覆盖行；返回最后一行覆盖。 */
function lastCoverage(notices: string[]) {
  const lines = notices.filter((line) => line.includes("结果覆盖："));
  const first = lines.findIndex((line) => line.includes("统计不完整"));
  if (first >= 0) expect(lines.slice(first).filter((line) => !line.includes("统计不完整"))).toEqual([]);
  return lines.at(-1);
}
function expectJson(json: any, reason: string | undefined, batch: boolean | undefined) {
  if (reason) expect(json).toHaveProperty("unconfirmedIncomplete", reason); else expect(json).not.toHaveProperty("unconfirmedIncomplete");
  if (batch === undefined) expect(json).not.toHaveProperty("subagentJoin");
  else expect(json.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(batch);
  expect(json).not.toHaveProperty("coverageIncomplete");
}

let dir: string;
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-watcher-target-")); });
afterEach(async () => { await cleanupContexts(); await removeTemp(dir); }, 10_000);

/** 首快照里 broker 给的结论来源；接替与快照同批到达，先于 await 续体。 */
const firstSnapshots: Array<{ name: string; view: (known: boolean) => object; json: [string | undefined, boolean]; text: string }> = [
  { name: "快照顶层带首因", view: (k) => ({ ...base(), ...(k ? FULL : {}) }), json: ["coverageFull", true], text: BATCH_FULL },
  { name: "快照记录带首因", view: (k) => base(running(k ? { unconfirmedIncomplete: "coverageFull" } : {})), json: ["coverageFull", true], text: BATCH_FULL },
  { name: "快照记录带批次真位", view: (k) => base(running({ subagentJoin: k ? bit(join0) : join0 })), json: [undefined, true], text: BATCH_BIT },
  { name: "快照顶层只带 broker 结论", view: (k) => ({ ...base(), ...(k ? { coverageIncomplete: true } : {}) }), json: [undefined, true], text: BATCH_BIT },
];

for (const tree of [false, true]) for (const json of [false, true]) for (const s of firstSnapshots) for (const known of [true, false])
test(`wait${tree ? " --tree" : ""} 首快照与接替同批（${json ? "JSON" : "文本"}）：${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
  const c = context(["wait", "abcd1234", ...(tree ? ["--tree"] : []), ...(json ? ["--json"] : [])]);
  c.fake.handle = (m, p: any) => {
    if (m === "broker/threads/list") return { threads: [thread()] };
    if (m.startsWith("thread/")) return { data: [], nextCursor: null };
    if (p?.exclusiveWaiter) c.fake.emit("broker/wait/superseded", { threadId: "thread-test" });
    return { thread: thread(), pending: [], ...s.view(known) };
  };
  expect(await bounded(wait(c.ctx), 3000)).toBe(10);
  const coverage = c.notices.filter((line) => line.includes("结果覆盖："));
  if (json) {
    const out = c.json.at(-1);
    expect(out).toMatchObject({ ok: false, command: "wait", event: "superseded", superseded: true });
    if (known) expectJson(out, ...s.json);
    else for (const key of COVERAGE_KEYS) expect(out).not.toHaveProperty(key);
  }
  if (!json || !tree) {
    // 完整运行接替时不输出协调或覆盖行，与原输出逐字一致。
    if (known) { expect(lastCoverage(c.notices)).toBe(s.text); expect(coverage.length).toBe(1); }
    else expect(coverage).toEqual([]);
  }
  expect(c.notices.at(-1)).toBe("[cxb] 本次等待已被同一线程的新等待接替，已退出。");
  c.checkClean();
});

/** 运行结束后、读模型期间才到达的 broker 结论。 */
const lateSources: Array<{ name: string; event: (known: boolean) => [string, object]; json: [string | undefined, boolean]; text: string }> = [
  { name: "运行更新带首因", event: (k) => ["broker/run/updated", { runId: "run-test", diagnosticRevision: 1, state: "ended", status: "completed",
    unconfirmedIncomplete: k ? "coverageFull" : null, ...(k ? { coverageIncomplete: true } : {}) }], json: ["coverageFull", true], text: BATCH_FULL },
  { name: "成员变更只带 broker 结论", event: (k) => ["broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: null,
    revision: 2, ...(k ? { coverageIncomplete: true } : {}) }], json: [undefined, true], text: BATCH_BIT },
  { name: "阶段通知带批次真位", event: (k) => ["broker/run/convergenceChanged", { runId: "run-test", rootThreadId: "thread-test", revision: 2,
    subagentJoin: k ? bit(join0) : join0 }], json: [undefined, true], text: BATCH_BIT },
];

for (const json of [false, true]) for (const s of lateSources) for (const known of [true, false])
test(`show --follow 读模型期间到达结论（${json ? "JSON" : "文本"}）：${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
  const t = localContext(dir, ["show", "abcd", "--follow", ...(json ? ["--json"] : [])]);
  const watching = gate<void>();
  let ended = false, late = false;
  t.fake.handle = (m) => {
    if (m === "broker/threads/list") return { threads: [summary()] };
    if (m === "broker/threads/watch") { watching.resolve(); return { thread: summary(), ...base() }; }
    if (ended && !late) { late = true; t.emit(...s.event(known)); }
    if (m === "broker/runs/modelSummaries") return { runs: [] };
    return { thread: summary(), ...base() };
  };
  const work = show(t.ctx);
  await watching.wait();
  await new Promise<void>((resolve) => setImmediate(resolve));
  ended = true;
  t.emit("broker/run/ended", { run: final() });
  expect(await bounded(work, 3000)).toBe(0);
  expect(late).toBe(true);
  if (json) expectJson(t.json.at(-1), ...(known ? s.json : [undefined, false] as [undefined, boolean]));
  else expect(lastCoverage(t.notices)).toBe(known ? s.text : BATCH);
});

/** 在线 ls：broker 内存里的结论先于落盘；落盘记录可能还是完整的旧值，也可能还没写出。 */
const liveFacts: Array<{ name: string; fields: object; disk: { reason: string | undefined; batch: boolean }; none: { reason?: string; flag?: true } }> = [
  { name: "运行级原因", fields: FULL, disk: { reason: "coverageFull", batch: true }, none: { reason: "coverageFull" } },
  { name: "仅 broker 结论", fields: { coverageIncomplete: true }, disk: { reason: undefined, batch: true }, none: { flag: true } },
];
for (const json of [false, true]) for (const onDisk of [true, false]) for (const s of liveFacts) for (const known of [true, false])
test(`ls 在线（${json ? "JSON" : "文本"}）：落盘${onDisk ? "仍为旧值" : "前"}，${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
  const disk = running({ turns: [], turnsTotal: 0 });
  ledger(dir, onDisk ? [disk] : [], [summary()]);
  const t = localContext(dir, ["ls", ...(json ? ["--json"] : [])]);
  t.fake.handle = (m) => m === "broker/threads/list" ? { threads: [summary()] }
    : m === "broker/runs/modelSummaries" ? { runs: [{ ...modelSummary(disk), ...(known ? s.fields : {}) }] } : { data: [], nextCursor: null };
  expect(await ls(t.ctx)).toBe(0);
  const coverage = t.notices.filter((line) => line.includes("结果覆盖："));
  if (json) {
    const item = t.json[0].items[0];
    if (!known && !onDisk) for (const key of COVERAGE_KEYS) expect(item).not.toHaveProperty(key);
    else if (!known) expectJson(item, undefined, false);
    else if (onDisk) expectJson(item, s.disk.reason, s.disk.batch);
    else {
      expect(item.unconfirmedIncomplete).toBe(s.none.reason);
      expect(item.coverageIncomplete).toBe(s.none.flag);
      expect(item).not.toHaveProperty("subagentJoin");
    }
  } else if (!known) expect(coverage).toEqual(onDisk ? [`abcd1234 ${BATCH}`] : []);
  else {
    expect(coverage.length).toBe(1);
    expect(coverage[0]).toContain("统计不完整");
    if (onDisk) expect(coverage[0]).toBe(`abcd1234 ${s.disk.reason ? BATCH_FULL : BATCH_BIT}`);
  }
});

test("覆盖结论暂存：目标未知时有界，只留最近 16 个运行", () => {
  let target: string | null = null;
  const tracker = createCoverageTracker(() => target);
  for (let i = 0; i < 20; i++) expect(tracker.note(`run-${i}`, { unconfirmedIncomplete: "coverageFull" })).toBe(true);
  expect(tracker.apply({}, "run-3")).toEqual({});
  expect(tracker.apply({}, "run-4")).toEqual({ unconfirmedIncomplete: "coverageFull", coverageIncomplete: true });
  target = "run-19";
  expect(tracker.note("run-19", { coverageIncomplete: true })).toBe(false);
  expect(tracker.apply({}, "run-4")).toEqual({});
  expect(tracker.apply({}, "run-19")).toEqual({ unconfirmedIncomplete: "coverageFull", coverageIncomplete: true });
});

test("收敛观察器：目标未知时视图有界，目标确定后不缓存非目标运行", () => {
  let target: string | null = null;
  const observer = observeConvergence(new FakeRpc().rpc, () => target, () => {});
  for (let i = 0; i < 20; i++) observer.accept({ runId: `run-${i}`, revision: 1, subagentJoin: join0 });
  target = "run-3";
  expect(observer.fields()).toEqual({});
  target = "run-19";
  expect(observer.fields()).toEqual({ subagentJoin: join0 });
  observer.accept({ runId: "run-other", revision: 1, subagentJoin: join0 });
  target = "run-4";
  expect(observer.fields()).toEqual({});
  target = "run-other";
  expect(observer.fields()).toEqual({});
  observer.dispose();
});

for (const json of [false, true])
test(`wait --tree 完整运行（${json ? "JSON" : "文本"}）：同一成员变更的树行先于协调摘要行，与原顺序一致`, async () => {
  const c = context(["wait", "abcd1234", "--tree", "--verbose", ...(json ? ["--json"] : [])]);
  const watching = gate<void>();
  c.fake.handle = (m, p: any) => {
    if (m === "broker/threads/list") return { threads: [thread()] };
    if (m.startsWith("thread/")) return { data: [], nextCursor: null };
    if (!p?.exclusiveWaiter) watching.resolve();
    return { thread: thread(), pending: [], ...base() };
  };
  const work = wait(c.ctx);
  await new Promise<void>((resolve) => setTimeout(resolve, 50));
  const before = c.notices.length;
  c.fake.emit("broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: "child", parentThreadId: "thread-test",
    relationKind: "subagent", activity: "running", pendingCount: 0, revision: 2, subagentJoin: { ...join0, wakeupsStarted: 2, wakeupAttempts: 2 } });
  const added = c.notices.slice(before);
  expect(added[0]).toBe("  child（父 abcd1234）新增：运行中；待处理 0 项");
  expect(added[1]).toBe("运行协调：运行中；唤醒 2/5 次，提交 2 次，重试 0 次");
  c.fake.emit("broker/run/ended", { threadId: "thread-test", run: final() });
  expect(await bounded(work, 3000)).toBe(0);
});
