import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { wait } from "./wait";
import { show } from "./show";
import { createRunHandler } from "./run";
import { observeConvergence } from "./convergence";
import { bounded } from "./wait-run";
import { cleanupContexts, context, gate, item, thread } from "./test-fixtures/command-support";
import { context as localContext, summary } from "./test-fixtures/cli-unit";
import { removeTemp } from "./test-fixtures/main-test-support";
import { FakeRpc, runResult } from "./test-fixtures/run-fakes";
import { fakeServerRequests } from "./test-fixtures/run-harness";
import type { SubagentJoin } from "./subagent-join-contracts";

const FULL = "结果覆盖：首次汇总前已确定统计不完整（覆盖表满，后续轮未计入）";
const BATCH = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 0（列出 0）";
const BATCH_BIT = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 至少 0（列出 0）；统计不完整";
const BATCH_FULL = `${BATCH_BIT}（覆盖表满，后续轮未计入）`;
const join0: SubagentJoin = { phase: "running", wakeupsStarted: 1, wakeupAttempts: 1, startRetriesUsed: 0,
  workEpoch: 1, deliveredEpoch: 1, reconciledEpoch: 1, deadlineAt: 0,
  resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0, unconfirmed: 0, unconfirmedListed: 0, unconfirmedIncomplete: false } };
const bit = (join: SubagentJoin): SubagentJoin => ({ ...join, resultCoverage: { ...join.resultCoverage!, unconfirmedIncomplete: true } });
const waitingSubtree: SubagentJoin = { ...join0, phase: "waitingSubtree" };
const updated = (runId: string) => ({ runId, diagnosticRevision: 1, state: "running", status: null, unconfirmedIncomplete: "coverageFull" });
const changed = (runId: string, revision: number, subagentJoin: SubagentJoin) => ({ runId, revision, subagentJoin });
const others = (make: (runId: string) => object) => Array.from({ length: 16 }, (_, i) => make(`run-other-${i}`));

/** 不变式：首次显示不完整之后不再出现不带「统计不完整」的覆盖行；返回最后一行覆盖。 */
function lastCoverage(notices: string[]) {
  const lines = notices.filter((line) => line.includes("结果覆盖："));
  const first = lines.findIndex((line) => line.includes("统计不完整"));
  if (first >= 0) expect(lines.slice(first).filter((line) => !line.includes("统计不完整"))).toEqual([]);
  return lines.at(-1);
}
/** JSON 的统一结论：reason 为顶层原因，batch 为批次不完整位（undefined 表示没有批次）。 */
function expectJson(json: any, reason: string | undefined, batch: boolean | undefined) {
  if (reason) expect(json).toHaveProperty("unconfirmedIncomplete", reason); else expect(json).not.toHaveProperty("unconfirmedIncomplete");
  if (batch === undefined) expect(json).not.toHaveProperty("subagentJoin");
  else expect(json.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(batch);
}

let dir: string;
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-watcher-complete-")); });
afterEach(async () => { await cleanupContexts(); await removeTemp(dir); }, 10_000);

for (const revision of [undefined, 1]) for (const order of ["通知先", "阶段先"] as const)
test(`收敛观察器（${revision ? "带" : "无"} revision 快照，${order}）：得知不完整后实时行与字段都显示不完整`, () => {
  const fake = new FakeRpc(), notices: string[] = [];
  const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
  observer.accept({ runId: "run-test", revision, subagentJoin: join0 });
  if (order === "通知先") fake.emit("broker/run/updated", updated("run-test"));
  fake.emit("broker/run/convergenceChanged", changed("run-test", 2, waitingSubtree));
  if (order === "阶段先") fake.emit("broker/run/updated", updated("run-test"));
  fake.emit("broker/run/convergenceChanged", changed("run-test", 3, join0));
  expect(lastCoverage(notices)).toBe(BATCH_FULL);
  expectJson(observer.fields(), "coverageFull", true);
  observer.dispose();
});

for (const [name, first, later, json] of [
  ["运行级原因", { subagentJoin: join0, unconfirmedIncomplete: "coverageFull" }, { subagentJoin: join0, unconfirmedIncomplete: null }, ["coverageFull", true]],
  ["批次不完整位", { subagentJoin: bit(join0) }, { subagentJoin: { ...join0, deliveredEpoch: 2 } }, [undefined, true]],
] as const)
test(`收敛观察器：已得知的${name}不因后来版本的视图回落而消失`, () => {
  const fake = new FakeRpc(), notices: string[] = [];
  const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
  observer.accept({ runId: "run-test", revision: 1, ...first });
  fake.emit("broker/run/convergenceChanged", { runId: "run-test", revision: 2, ...later });
  expect(lastCoverage(notices)).toContain("统计不完整");
  expectJson(observer.fields(), json[0], json[1]);
  observer.dispose();
});

test("收敛观察器：还没有任何视图时仅由运行更新得知不完整，实时提示一次", () => {
  const fake = new FakeRpc(), notices: string[] = [];
  const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
  fake.emit("broker/run/updated", updated("run-test"));
  fake.emit("broker/run/updated", { ...updated("run-test"), unconfirmedIncomplete: "unresolvedGaps" });
  expect(notices).toEqual([FULL]);
  expectJson(observer.fields(), "coverageFull", undefined);
  observer.dispose();
});

test("收敛观察器：目标运行的视图与不完整不被另 16 个运行挤掉", () => {
  const fake = new FakeRpc(), notices: string[] = [];
  const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
  observer.accept({ runId: "run-test", revision: 1, subagentJoin: join0 });
  fake.emit("broker/run/updated", updated("run-test"));
  for (const event of others((id) => changed(id, 1, join0))) fake.emit("broker/run/convergenceChanged", event);
  for (const event of others(updated)) fake.emit("broker/run/updated", event);
  expect(lastCoverage(notices)).toBe(BATCH_FULL);
  expectJson(observer.fields(), "coverageFull", true);
  observer.dispose();
});

test("收敛观察器：完整运行的实时行与字段不变", () => {
  const fake = new FakeRpc(), notices: string[] = [];
  const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
  observer.accept({ runId: "run-test", revision: 1, subagentJoin: join0 });
  fake.emit("broker/run/updated", { ...updated("run-test"), unconfirmedIncomplete: null });
  fake.emit("broker/run/convergenceChanged", changed("run-test", 2, waitingSubtree));
  for (const event of others(updated)) fake.emit("broker/run/updated", event);
  expect(notices.filter((line) => line.includes("结果覆盖："))).toEqual([BATCH, BATCH]);
  expect(observer.fields().subagentJoin).toEqual(waitingSubtree);
  expectJson(observer.fields(), undefined, false);
  observer.dispose();
});

type Scenario = { name: string; phase: boolean; snapshot: object; before: Array<[string, object]>; incomplete: Array<[string, object]>;
  text: [string | undefined, string | undefined]; json: [[string | undefined, boolean | undefined], [string | undefined, boolean | undefined]] };
/** 每个场景成对：[得知不完整, 完整]；text、json 依次为两者的期望。 */
const scenarios: Scenario[] = [
  { name: "无 revision 快照仅批次位为真", phase: false, snapshot: { run: runResult({ state: "running", status: null, subagentJoin: bit(join0) }), subagentJoin: bit(join0) },
    before: [], incomplete: [], text: [BATCH_BIT, BATCH], json: [[undefined, true], [undefined, false]] },
  { name: "运行更新先到再变更阶段", phase: true, snapshot: { revision: 1, run: runResult({ state: "running", status: null, subagentJoin: join0 }), subagentJoin: join0 },
    before: [], incomplete: [["broker/run/updated", updated("run-test")]], text: [BATCH_FULL, BATCH], json: [["coverageFull", true], [undefined, false]] },
  { name: "首因之后另有 16 个运行送达首因", phase: false, snapshot: { run: runResult({ state: "running", status: null }) },
    before: [], incomplete: [["broker/run/updated", updated("run-test")]], text: [FULL, undefined], json: [["coverageFull", undefined], [undefined, undefined]] },
  { name: "目标视图之后另有 16 个运行变更阶段", phase: false, snapshot: { revision: 1, run: runResult({ state: "running", status: null, subagentJoin: join0 }), subagentJoin: join0 },
    before: others((id) => changed(id, 1, join0)).map((e) => ["broker/run/convergenceChanged", e] as [string, object]),
    incomplete: [["broker/run/updated", updated("run-test")]], text: [BATCH_FULL, BATCH], json: [["coverageFull", true], [undefined, false]] },
];
/** 得知不完整之后还会有的事件：阶段变更与别的运行挤占。 */
const after: Array<[string, object]> = [["broker/run/convergenceChanged", changed("run-test", 2, join0)],
  ...others(updated).map((e) => ["broker/run/updated", e] as [string, object])];

for (const json of [false, true]) for (const s of scenarios) for (const [k, known] of [[0, true], [1, false]] as const)
test(`wait 待答退出（${json ? "JSON" : "文本"}）：${s.name}，${known ? "得知不完整" : "完整"}`, async () => {
  const c = context(["wait", "abcd1234", ...(json ? ["--json"] : [])]);
  const watching = gate<void>();
  let watches = 0;
  const unbit = (v: any) => known || !v?.subagentJoin ? v : { ...v, subagentJoin: join0, ...(v.run ? { run: { ...v.run, subagentJoin: join0 } } : {}) };
  c.fake.handle = (m) => {
    if (m === "broker/threads/list") return { threads: [thread()] };
    if (++watches === 2) watching.resolve();
    return { thread: thread(), pending: [], ...unbit(s.snapshot) };
  };
  const work = wait(c.ctx);
  await watching.wait();
  for (const [method, event] of s.before) c.fake.emit(method, event);
  if (known) for (const [method, event] of s.incomplete) c.fake.emit(method, event);
  for (const [method, event] of s.phase ? after : after.slice(1)) c.fake.emit(method, event);
  c.fake.emit("broker/inbox/added", { item: item() });
  expect(await bounded(work, 2000)).toBe(5);
  if (json) expectJson(c.json[0], ...s.json[k]);
  else expect(lastCoverage(c.notices)).toBe(s.text[k]);
  c.checkClean();
});

for (const json of [false, true]) for (const known of [true, false])
test(`run --detach（${json ? "JSON" : "文本"}）：交接快照后${known ? "才收到首因" : "无首因"}`, async () => {
  mkdirSync(join(dir, "home"));
  const oldHome = process.env.CODEX_HOME;
  process.env.CODEX_HOME = join(dir, "home");
  try {
    const t = localContext(dir, ["run", "提示", "--detach", ...(json ? ["--json"] : [])]);
    t.ctx.connect = async () => ({ rpc: t.fake.rpc, launched: false, close: async () => {},
      handshake: { userAgent: "模拟", brokerVersion: "0.1", protocolVersion: 1, epoch: 1, server: { kind: "private" } } });
    t.fake.handle = (m) => {
      if (m === "thread/start") return { thread: { id: "thread-test" } };
      if (m === "broker/threads/annotate") return { shortId: "abcd1234" };
      if (m === "turn/start") return { runId: "run-test" };
      if (m === "broker/threads/list") return { threads: [summary()] };
      if (m === "broker/runs/modelSummaries") return { runs: [] };
      if (m === "broker/threads/watch") return { thread: summary(), revision: 1, subagentJoin: join0, pending: [],
        run: runResult({ state: "running", status: null, subagentJoin: join0, turns: [], turnsTotal: 0 }) };
      if (m === "broker/health") { if (known) t.emit("broker/run/updated", updated("run-test")); return { survivesParentJob: true }; }
      return {};
    };
    const deps = { ...fakeServerRequests(), handover: async () => ({ outcome: "detached" as const, turnId: "turn-test", pending: [] }) };
    expect(await bounded(createRunHandler(deps)(t.ctx), 3000)).toBe(0);
    if (json) expectJson(t.json[0], known ? "coverageFull" : undefined, known);
    else expect(lastCoverage(t.notices)).toBe(known ? BATCH_FULL : BATCH);
  } finally { if (oldHome === undefined) delete process.env.CODEX_HOME; else process.env.CODEX_HOME = oldHome; }
});

/** 原因只随终态记录到达（观察器从未见到）：终态文本仍须经统一出口给出不完整。 */
const endedRecord = (known: boolean) => runResult({ state: "ended", status: "interrupted", interruptReason: "stallTimeout", stopOutcome: "unconfirmed",
  turns: [], turnsTotal: 0, ...(known ? { unconfirmedIncomplete: "coverageFull" as const } : {}) });

for (const known of [true, false]) test(`wait 停止未确认（文本）：原因只在终态记录里，${known ? "带" : "无"}`, async () => {
  const c = context(["wait", "abcd1234"]);
  const watching = gate<void>();
  let watches = 0;
  c.fake.handle = (m) => {
    if (m === "broker/threads/list") return { threads: [thread()] };
    if (++watches === 2) watching.resolve();
    return { thread: thread(), run: runResult({ state: "running", status: null }), pending: [] };
  };
  const work = wait(c.ctx);
  await watching.wait();
  c.fake.emit("broker/run/ended", { run: endedRecord(known) });
  await bounded(work, 2000);
  expect(lastCoverage(c.notices)).toBe(known ? FULL : undefined);
  c.checkClean();
});

for (const known of [true, false]) test(`run 停止未确认（文本）：原因只在终态记录里，${known ? "带" : "无"}`, async () => {
  mkdirSync(join(dir, "home"));
  const oldHome = process.env.CODEX_HOME;
  process.env.CODEX_HOME = join(dir, "home");
  try {
    const t = localContext(dir, ["run", "提示", "--timeout", "5"]);
    t.ctx.connect = async () => ({ rpc: t.fake.rpc, launched: false, close: async () => {},
      handshake: { userAgent: "模拟", brokerVersion: "0.1", protocolVersion: 1, epoch: 1, server: { kind: "private" } } });
    const watching = gate<void>();
    t.fake.handle = (m) => {
      if (m === "thread/start") return { thread: { id: "thread-test" } };
      if (m === "broker/threads/annotate") return { shortId: "abcd1234" };
      if (m === "turn/start") return { runId: "run-test" };
      if (m === "broker/threads/list") return { threads: [summary()] };
      if (m === "broker/runs/modelSummaries") return { runs: [] };
      if (m === "broker/threads/watch") { watching.resolve(); return { thread: summary(), run: runResult({ state: "running", status: null, turns: [], turnsTotal: 0 }), pending: [] }; }
      return {};
    };
    const work = createRunHandler(fakeServerRequests())(t.ctx);
    await watching.wait();
    await new Promise<void>((resolve) => setImmediate(resolve));
    t.emit("broker/run/ended", { run: endedRecord(known) });
    await bounded(work, 3000);
    expect(lastCoverage(t.notices)).toBe(known ? FULL : undefined);
  } finally { if (oldHome === undefined) delete process.env.CODEX_HOME; else process.env.CODEX_HOME = oldHome; }
});

for (const known of [true, false]) test(`show --follow（文本）：原因只在终态记录里，${known ? "带" : "无"}`, async () => {
  const t = localContext(dir, ["show", "abcd", "--follow"]);
  const watching = gate<void>();
  t.fake.handle = (m) => {
    if (m === "broker/threads/list") return { threads: [summary()] };
    if (m === "broker/threads/watch") watching.resolve();
    return { thread: summary(), run: runResult({ state: "running", status: null }) };
  };
  const work = show(t.ctx);
  await watching.wait();
  await new Promise<void>((resolve) => setImmediate(resolve));
  t.emit("broker/run/ended", { run: { ...endedRecord(known), stopOutcome: undefined, interruptReason: null, status: "completed" } });
  expect(await bounded(work, 3000)).toBe(0);
  expect(lastCoverage(t.notices)).toBe(known ? FULL : undefined);
});
