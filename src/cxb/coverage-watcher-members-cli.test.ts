import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { wait } from "./wait";
import { show } from "./show";
import { createRunHandler } from "./run";
import { observeConvergence } from "./convergence";
import { coverageVerdict } from "./coverage";
import { bounded } from "./wait-run";
import { cleanupContexts, context, gate, item, thread } from "./test-fixtures/command-support";
import { context as localContext, summary } from "./test-fixtures/cli-unit";
import { removeTemp } from "./test-fixtures/main-test-support";
import { FakeRpc, runResult } from "./test-fixtures/run-fakes";
import { fakeServerRequests } from "./test-fixtures/run-harness";
import type { SubagentJoin } from "./subagent-join-contracts";

const BATCH = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 0（列出 0）";
const BATCH_BIT = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 至少 0（列出 0）；统计不完整";
const BATCH_FULL = `${BATCH_BIT}（覆盖表满，后续轮未计入）`;
const join0: SubagentJoin = { phase: "running", wakeupsStarted: 1, wakeupAttempts: 1, startRetriesUsed: 0,
  workEpoch: 1, deliveredEpoch: 1, reconciledEpoch: 1, deadlineAt: 0,
  resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0, unconfirmed: 0, unconfirmedListed: 0, unconfirmedIncomplete: false } };
const bit = (join: SubagentJoin): SubagentJoin => ({ ...join, resultCoverage: { ...join.resultCoverage!, unconfirmedIncomplete: true } });
const updated = (runId: string, known = true) => ({ runId, diagnosticRevision: 1, state: "running", status: null, unconfirmedIncomplete: known ? "coverageFull" : null });
const changed = (revision: number, subagentJoin: SubagentJoin) => ({ runId: "run-test", rootThreadId: "thread-test", revision, subagentJoin });
const others = () => Array.from({ length: 16 }, (_, i) => ["broker/run/updated", updated(`run-other-${i}`)] as [string, object]);
const children = { members: [], discovery: { complete: true, version: 1, incompleteReasons: [] }, inFlightSpawns: 0, stop: null };
const running = (patch: object = {}) => runResult({ state: "running", status: null, subagentJoin: join0, ...patch });
const final = () => runResult({ subagentJoin: join0, finalTurnId: "turn-test" });
const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** 不变式：首次显示不完整之后不再出现不带「统计不完整」的覆盖行；返回最后一行覆盖。 */
function lastCoverage(notices: string[]) {
  const lines = notices.filter((line) => line.includes("结果覆盖："));
  const first = lines.findIndex((line) => line.includes("统计不完整"));
  if (first >= 0) expect(lines.slice(first).filter((line) => !line.includes("统计不完整"))).toEqual([]);
  return lines.at(-1);
}
/** JSON 的统一结论：reason 为顶层原因，batch 为批次不完整位（undefined 表示没有批次）；有批次或原因时不另带 coverageIncomplete。 */
function expectJson(json: any, reason: string | undefined, batch: boolean | undefined) {
  if (reason) expect(json).toHaveProperty("unconfirmedIncomplete", reason); else expect(json).not.toHaveProperty("unconfirmedIncomplete");
  if (batch === undefined) expect(json).not.toHaveProperty("subagentJoin");
  else expect(json.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(batch);
  expect(json).not.toHaveProperty("coverageIncomplete");
}

let dir: string;
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-watcher-members-")); });
afterEach(async () => { await cleanupContexts(); await removeTemp(dir); }, 10_000);

test("收敛观察器：当前视图无批次时，迟到的批次真位仍显示不完整", () => {
  for (const known of [true, false]) {
    const fake = new FakeRpc(), notices: string[] = [];
    const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
    observer.accept({ runId: "run-test", revision: 2 });
    fake.emit("broker/run/convergenceChanged", changed(1, known ? bit(join0) : join0));
    expect(lastCoverage(notices)).toBe(known ? "结果覆盖：统计不完整" : undefined);
    expect(observer.fields()).toEqual(known ? { coverageIncomplete: true } : {});
    observer.dispose();
  }
});

test("收敛观察器：只带 broker 结论的成员变更也显示不完整", () => {
  for (const known of [true, false]) {
    const fake = new FakeRpc(), notices: string[] = [];
    const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
    observer.accept({ runId: "run-test", revision: 1, subagentJoin: join0 });
    fake.emit("broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: null, revision: 2, ...(known ? { coverageIncomplete: true } : {}) });
    expect(lastCoverage(notices)).toBe(known ? BATCH_BIT : BATCH);
    expectJson(observer.fields(), undefined, known);
    expect(coverageVerdict(observer.fields()).incomplete).toBe(known);
    observer.dispose();
  }
});

test("收敛观察器：先只得知不完整、后到首因时原因仍补上", () => {
  for (const known of [true, false]) {
    const fake = new FakeRpc(), notices: string[] = [];
    const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
    observer.accept({ runId: "run-test", revision: 1 });
    fake.emit("broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: null, revision: 2, coverageIncomplete: true });
    fake.emit("broker/run/updated", { runId: "run-test", ...(known ? { unconfirmedIncomplete: "coverageFull", coverageIncomplete: true } : { unconfirmedIncomplete: null }) });
    expect(observer.fields()).toEqual(known ? { unconfirmedIncomplete: "coverageFull" } : { coverageIncomplete: true });
    expect(lastCoverage(notices)).toBe(known ? "结果覆盖：首次汇总前已确定统计不完整（覆盖表满，后续轮未计入）" : "结果覆盖：统计不完整");
    observer.dispose();
  }
});

type Expect = [string | undefined, boolean | undefined];
type Source = { name: string; treeOnly?: boolean; snapshot?: (known: boolean) => object; pre?: (known: boolean) => Array<[string, object]>;
  events: (known: boolean) => Array<[string, object]>; refresh?: (known: boolean) => object; json: Expect; text: string };
const base = (run = running()) => ({ revision: 1, run, subagentJoin: join0, children });
/** 每个来源成对：得知不完整时期望 json／text，完整时一律为批次假位与普通批次行。 */
const sources: Source[] = [
  { name: "仅由运行更新送达首因", events: (k) => [["broker/run/updated", updated("run-test", k)]], json: ["coverageFull", true], text: BATCH_FULL },
  { name: "阶段通知置上批次位后回落", events: (k) => [["broker/run/convergenceChanged", changed(2, k ? bit(join0) : join0)],
    ["broker/run/convergenceChanged", changed(3, join0)]], json: [undefined, true], text: BATCH_BIT },
  { name: "成员变更只带 broker 结论", events: (k) => [["broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: null,
    revision: 2, ...(k ? { coverageIncomplete: true } : {}) }]], json: [undefined, true], text: BATCH_BIT },
  { name: "快照记录真位被顶层假位覆盖", snapshot: (k) => base(running({ subagentJoin: k ? bit(join0) : join0 })), events: () => [], json: [undefined, true], text: BATCH_BIT },
  // broker 只升不降，watch 回包带当前值；观察器在目标确定前只做有界暂存。
  { name: "首次回包前另 16 个运行送达首因", snapshot: (k) => ({ ...base(), ...(k ? { unconfirmedIncomplete: "coverageFull", coverageIncomplete: true } : {}) }),
    pre: (k) => [...(k ? [["broker/run/updated", updated("run-test")] as [string, object]] : []), ...others()],
    events: () => [], json: ["coverageFull", true], text: BATCH_FULL },
  { name: "树补快照独有首因", treeOnly: true, events: () => [["broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: "child",
    parentThreadId: "thread-test", relationKind: "subagent", activity: "running", pendingCount: 0, revision: 2 }]],
    refresh: (k) => ({ ...base(running(k ? { unconfirmedIncomplete: "coverageFull" } : {})), revision: 2 }), json: ["coverageFull", true], text: BATCH_FULL },
];
const exits = { 待答: 5, 正常结束: 0, 被接替: 10 } as const;

for (const tree of [false, true]) for (const path of ["待答", "正常结束", "被接替"] as const) for (const json of [false, true])
for (const s of sources) for (const known of [true, false]) {
  if (s.treeOnly && !tree || tree && path === "被接替") continue;
  test(`wait${tree ? " --tree" : ""} ${path}（${json ? "JSON" : "文本"}）：${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
    const c = context(["wait", "abcd1234", ...(tree ? ["--tree"] : []), ...(json ? ["--json"] : [])]);
    const watching = gate<void>();
    let fact = false;
    c.fake.handle = (m, p: any) => {
      if (m === "broker/threads/list") return { threads: [thread()] };
      if (m.startsWith("thread/")) return { data: [], nextCursor: null };
      if (p?.exclusiveWaiter) for (const [method, event] of s.pre?.(known) ?? []) c.fake.emit(method, event);
      else watching.resolve();
      const view = fact && s.refresh ? s.refresh(known) : s.snapshot?.(known) ?? base();
      return { thread: thread(), pending: [], ...view };
    };
    const work = wait(c.ctx);
    await watching.wait();
    await new Promise<void>((resolve) => setImmediate(resolve));
    fact = true;
    for (const [method, event] of s.events(known)) c.fake.emit(method, event);
    if (s.refresh) await sleep(450);
    if (path === "待答") c.fake.emit("broker/inbox/added", { item: item() });
    else if (path === "正常结束") c.fake.emit("broker/run/ended", { threadId: "thread-test", run: final() });
    else c.fake.emit("broker/wait/superseded", { threadId: "thread-test" });
    expect(await bounded(work, 3000)).toBe(exits[path]);
    const out = json ? c.json.at(-1) : undefined;
    if (json) expectJson(out, ...(known ? s.json : [undefined, path === "被接替" ? undefined : false] as Expect));
    else expect(lastCoverage(c.notices)).toBe(known ? s.text : BATCH);
    c.checkClean();
  });
}

const followSources = sources.slice(0, 3);
for (const json of [false, true]) for (const s of followSources) for (const known of [true, false])
test(`show --follow 终态（${json ? "JSON" : "文本"}）：${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
  const t = localContext(dir, ["show", "abcd", "--follow", ...(json ? ["--json"] : [])]);
  const watching = gate<void>();
  t.fake.handle = (m) => {
    if (m === "broker/threads/list") return { threads: [summary()] };
    if (m === "broker/threads/watch") watching.resolve();
    return { thread: summary(), ...base() };
  };
  const work = show(t.ctx);
  await watching.wait();
  await new Promise<void>((resolve) => setImmediate(resolve));
  for (const [method, event] of s.events(known)) t.emit(method, event);
  t.emit("broker/run/ended", { run: final() });
  expect(await bounded(work, 3000)).toBe(0);
  if (json) expectJson(t.json.at(-1), ...(known ? s.json : [undefined, false] as Expect));
  else expect(lastCoverage(t.notices)).toBe(known ? s.text : BATCH);
});

async function withHome<T>(work: () => Promise<T>) {
  mkdirSync(join(dir, "home"));
  const oldHome = process.env.CODEX_HOME;
  process.env.CODEX_HOME = join(dir, "home");
  try { return await work(); } finally { if (oldHome === undefined) delete process.env.CODEX_HOME; else process.env.CODEX_HOME = oldHome; }
}
function runContext(args: string[], handle: (m: string, emit: (method: string, params: unknown) => void) => unknown) {
  const t = localContext(dir, ["run", "提示", ...args]);
  t.ctx.connect = async () => ({ rpc: t.fake.rpc, launched: false, close: async () => {},
    handshake: { userAgent: "模拟", brokerVersion: "0.1", protocolVersion: 1, epoch: 1, server: { kind: "private" } } });
  t.fake.handle = (m) => {
    if (m === "thread/start") return { thread: { id: "thread-test" } };
    if (m === "broker/threads/annotate") return { shortId: "abcd1234" };
    if (m === "turn/start") return { runId: "run-test" };
    if (m === "broker/threads/list") return { threads: [summary()] };
    if (m === "broker/runs/modelSummaries") return { runs: [] };
    return handle(m, t.emit);
  };
  return t;
}

for (const json of [false, true]) for (const s of followSources) for (const known of [true, false])
test(`run 终态（${json ? "JSON" : "文本"}）：${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
  await withHome(async () => {
    const watching = gate<void>();
    const t = runContext(["--timeout", "5", ...(json ? ["--json"] : [])], (m) => {
      if (m === "broker/threads/watch") { watching.resolve(); return { thread: summary(), ...base(running({ turns: [], turnsTotal: 0 })) }; }
      return {};
    });
    const work = createRunHandler(fakeServerRequests())(t.ctx);
    await watching.wait();
    await new Promise<void>((resolve) => setImmediate(resolve));
    for (const [method, event] of s.events(known)) t.emit(method, event);
    t.emit("broker/run/ended", { run: final() });
    expect(await bounded(work, 3000)).toBe(0);
    if (json) expectJson(t.json.at(-1), ...(known ? s.json : [undefined, false] as Expect));
    else expect(lastCoverage(t.notices)).toBe(known ? s.text : BATCH);
  });
});

for (const json of [false, true]) for (const known of [true, false])
test(`run --detach（${json ? "JSON" : "文本"}）：交接快照后只收到 broker 结论，${known ? "得知不完整" : "完整"}`, async () => {
  await withHome(async () => {
    const t = runContext(["--detach", ...(json ? ["--json"] : [])], (m, emit) => {
      if (m === "broker/threads/watch") return { thread: summary(), pending: [], ...base(running({ turns: [], turnsTotal: 0 })) };
      if (m === "broker/health") {
        emit("broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: null, revision: 2, ...(known ? { coverageIncomplete: true } : {}) });
        return { survivesParentJob: true };
      }
      return {};
    });
    const deps = { ...fakeServerRequests(), handover: async () => ({ outcome: "detached" as const, turnId: "turn-test", pending: [] }) };
    expect(await bounded(createRunHandler(deps)(t.ctx), 3000)).toBe(0);
    if (json) expectJson(t.json[0], undefined, known);
    else expect(lastCoverage(t.notices)).toBe(known ? BATCH_BIT : BATCH);
  });
});
