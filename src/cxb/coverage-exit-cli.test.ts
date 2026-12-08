import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { wait } from "./wait";
import { show } from "./show";
import { stop } from "./stop";
import { ls } from "./ls";
import { createRunHandler } from "./run";
import { observeConvergence } from "./convergence";
import { createDiagnosticStore } from "./run-diagnostics";
import { convergenceFields } from "./run-result";
import { bounded } from "./wait-run";
import { cleanupContexts, context, gate, item, thread } from "./test-fixtures/command-support";
import { context as localContext, ledger, summary } from "./test-fixtures/cli-unit";
import { removeTemp } from "./test-fixtures/main-test-support";
import { FakeRpc, runResult } from "./test-fixtures/run-fakes";
import { fakeServerRequests } from "./test-fixtures/run-harness";
import type { RunResult } from "./contracts";
import type { SubagentJoin } from "./subagent-join-contracts";

const FULL = "结果覆盖：首次汇总前已确定统计不完整（覆盖表满，后续轮未计入）";
const BATCH = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 0（列出 0）";
const BATCH_FULL = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 至少 0（列出 0）；统计不完整（覆盖表满，后续轮未计入）";
const join0: SubagentJoin = { phase: "running", wakeupsStarted: 1, wakeupAttempts: 1, startRetriesUsed: 0,
  workEpoch: 1, deliveredEpoch: 1, reconciledEpoch: 1, deadlineAt: 0,
  resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0, unconfirmed: 0, unconfirmedListed: 0, unconfirmedIncomplete: false } };
const released: SubagentJoin = { ...join0, phase: "released" };
/** 去重后的覆盖行；首次显示不完整之后不得再出现不带「统计不完整」的覆盖行（实时摘要与终态可重复同一行）。 */
const coverage = (notices: string[]) => {
  const lines = notices.filter((line) => line.includes("结果覆盖："));
  const first = lines.findIndex((line) => line.includes("统计不完整"));
  if (first >= 0) expect(lines.slice(first).filter((line) => !line.includes("统计不完整"))).toEqual([]);
  return [...new Set(lines)];
};
/** 已结束、有旧批次（批次位为假）的运行；known 时运行级原因已写入记录。 */
const joined = (known: boolean, patch: Partial<RunResult> = {}) => runResult({ finalTurnId: "turn-test", subagentJoin: released,
  ...(known ? { unconfirmedIncomplete: "coverageFull" as const } : {}), ...patch });
/** 断言 JSON 的统一结论：有原因时顶层带原因、批次位为真；无原因时与原记录逐字相同。 */
function expectJson(json: any, known: boolean, join: SubagentJoin | null = released) {
  if (known) {
    expect(json).toHaveProperty("unconfirmedIncomplete", "coverageFull");
    if (join) expect(json.subagentJoin).toEqual({ ...join, resultCoverage: { ...join.resultCoverage!, unconfirmedIncomplete: true } });
  } else {
    expect(json).not.toHaveProperty("unconfirmedIncomplete");
    if (join) expect(json.subagentJoin).toEqual(join); else expect(json).not.toHaveProperty("subagentJoin");
  }
}

let dir: string;
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-coverage-exit-")); });
afterEach(async () => { await cleanupContexts(); await removeTemp(dir); }, 10_000);

/** 等两次 watch（命令快照与 waitRun）都发出后再推通知。 */
function waiting(args: string[], run = runResult({ state: "running", status: null }), extra: object = {}) {
  const c = context(["wait", "abcd1234", ...args]);
  const watching = gate<void>();
  let watches = 0;
  c.fake.handle = (m) => {
    if (m === "broker/threads/list") return { threads: [thread()] };
    if (++watches === 2) watching.resolve();
    return { thread: thread(), run, pending: [], ...extra };
  };
  return { c, watching };
}
const incomplete = { runId: "run-test", diagnosticRevision: 1, state: "running", status: null, unconfirmedIncomplete: "coverageFull" };
const unconfirmed = { runId: "run-test", diagnosticRevision: 2, state: "stopping", status: null, interruptReason: "stallTimeout", stopOutcome: "unconfirmed" };

test("统一出口：运行级原因与批次位取或，首个原因优先，完整时不变", async () => {
  const { coverageJson, coverageLine, coverageVerdict, createIncompleteMemo, incompleteLines } = await import("./coverage");
  const bit = (v: boolean): SubagentJoin => ({ ...join0, resultCoverage: { ...join0.resultCoverage!, unconfirmedIncomplete: v } });
  expect(coverageVerdict({}).incomplete).toBe(false);
  expect(coverageVerdict({ subagentJoin: bit(false) }).incomplete).toBe(false);
  expect(coverageVerdict({ subagentJoin: bit(true) }).incomplete).toBe(true);
  expect(coverageVerdict({ unconfirmedIncomplete: "coverageFull" }).incomplete).toBe(true);
  expect(coverageLine({})).toBeUndefined();
  expect(coverageLine({ subagentJoin: bit(false) })).toBe(BATCH);
  expect(coverageLine({ subagentJoin: bit(false), unconfirmedIncomplete: "coverageFull" })).toBe(BATCH_FULL);
  expect(coverageLine({ unconfirmedIncomplete: "coverageFull" })).toBe(FULL);
  expect(incompleteLines({ subagentJoin: bit(false) })).toEqual([]);
  expect(incompleteLines({ subagentJoin: bit(true) })).toEqual(["结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 至少 0（列出 0）；统计不完整"]);
  const plain = bit(false);
  expect(coverageJson({ subagentJoin: plain }).subagentJoin).toBe(plain);
  expect(coverageJson({ subagentJoin: plain, unconfirmedIncomplete: "unresolvedGaps" })).toEqual({ subagentJoin: bit(true), unconfirmedIncomplete: "unresolvedGaps" });
  expect(plain.resultCoverage!.unconfirmedIncomplete).toBe(false);
  expect(coverageJson({})).toEqual({});
  const memo = createIncompleteMemo(1);
  memo.note("a", { unconfirmedIncomplete: "coverageFull" }); memo.note("a", { unconfirmedIncomplete: "unresolvedGaps" });
  expect(memo.apply({}, "a")).toEqual({ unconfirmedIncomplete: "coverageFull" });
  expect(memo.apply({ unconfirmedIncomplete: "suspectGapsFull" as const }, "a")).toEqual({ unconfirmedIncomplete: "suspectGapsFull" });
  memo.note("b", { unconfirmedIncomplete: "unresolvedGaps" });
  expect(memo.apply({}, "a")).toEqual({});
});

test("来源合成：诊断缓存与收敛观察器都把仅由运行更新送达的原因并入同一结论", () => {
  const store = createDiagnosticStore();
  store.accept(incomplete as never);
  expectJson(convergenceFields(store.merge(joined(false, { diagnosticRevision: 0 }))), true);
  const fake = new FakeRpc(), notices: string[] = [];
  const observer = observeConvergence(fake.rpc, () => "run-test", (line) => notices.push(line));
  observer.accept({ runId: "run-test", revision: 1, subagentJoin: released });
  const live = notices.length;
  fake.emit("broker/run/updated", incomplete);
  fake.emit("broker/run/updated", { ...incomplete, unconfirmedIncomplete: "unresolvedGaps" });
  expectJson(observer.fields(), true);
  expect(notices.slice(live).filter((line) => line.includes("结果覆盖："))).toEqual([BATCH_FULL]);
  observer.dispose();
});

for (const json of [false, true]) {
  const out = json ? ["--json"] : [];
  const kind = json ? "JSON" : "文本";

  for (const known of [true, false]) test(`wait 正常结束（${kind}）：${known ? "旧批次带运行级原因" : "完整时不变"}`, async () => {
    const { c } = waiting(out, joined(known));
    expect(await bounded(wait(c.ctx), 2000)).toBe(0);
    if (json) expectJson(c.json[0], known); else expect(coverage(c.notices)).toEqual([known ? BATCH_FULL : BATCH]);
    c.checkClean();
  });

  for (const known of [true, false]) test(`wait 停止未确认提前返回（${kind}）：${known ? "带" : "无"}等待中确定的不完整`, async () => {
    const { c, watching } = waiting(out);
    const work = wait(c.ctx);
    await watching.wait();
    if (known) c.fake.emit("broker/run/updated", incomplete);
    c.fake.emit("broker/run/updated", unconfirmed);
    expect(await bounded(work, 2000)).toBe(3);
    if (json) expectJson(c.json[0], known, null); else expect(coverage(c.notices)).toEqual(known ? [FULL] : []);
    c.checkClean();
  });

  for (const known of [true, false]) test(`wait 有旧批次时停止未确认（${kind}）：${known ? "批次带原因" : "完整时不加覆盖行"}`, async () => {
    const { c, watching } = waiting(out, runResult({ state: "running", status: null, subagentJoin: join0 }));
    const work = wait(c.ctx);
    await watching.wait();
    if (known) c.fake.emit("broker/run/updated", incomplete);
    c.fake.emit("broker/run/updated", unconfirmed);
    expect(await bounded(work, 2000)).toBe(3);
    if (json) expectJson(c.json[0], known, join0); else expect(coverage(c.notices).filter((l) => l.includes("统计不完整"))).toEqual(known ? [BATCH_FULL] : []);
    c.checkClean();
  });

  for (const known of [true, false]) test(`wait --tree 停止未确认（${kind}）：${known ? "带" : "无"}运行级原因`, async () => {
    const child = { threadId: "child", parentThreadId: "thread-test", relationKind: "subagent" as const,
      turnIds: ["child-turn"], evidence: "v2Started" as const, finalState: "settled" as const };
    const run = joined(known, { children: [child], state: "stopping", status: null, interruptReason: "stallTimeout", stopOutcome: "unconfirmed" });
    const children = { members: [{ ...child, activity: "settled", pendingCount: 0, conflict: null }],
      discovery: { complete: true, version: 1, incompleteReasons: [] }, inFlightSpawns: 0, stop: null };
    const { c } = waiting(["--tree", ...out], run, { revision: 1, children });
    expect(await bounded(wait(c.ctx), 2000)).toBe(3);
    if (json) { expectJson(c.json[0], known); expect(c.json[0].tree.view).toBe("partial"); }
    else {
      // 树模式实时摘要先按快照显示过一次，终态行须是带原因的结论。
      const marked = coverage(c.notices).filter((l) => l.includes("统计不完整"));
      if (known) expect(marked.at(-1)).toBe(BATCH_FULL); else expect(marked).toEqual([]);
    }
    c.checkClean();
  });

  for (const known of [true, false]) test(`wait 先到待答事项（${kind}）：${known ? "带" : "无"}仅由运行更新送达的不完整`, async () => {
    const { c, watching } = waiting(out);
    const work = wait(c.ctx);
    await watching.wait();
    if (known) c.fake.emit("broker/run/updated", incomplete);
    c.fake.emit("broker/inbox/added", { item: item() });
    expect(await bounded(work, 2000)).toBe(5);
    if (json) expectJson(c.json[0], known, null); else expect(coverage(c.notices)).toEqual(known ? [FULL] : []);
    c.checkClean();
  });

  for (const known of [true, false]) test(`wait 快照即有待答事项（${kind}）：${known ? "带" : "无"}记录里的原因`, async () => {
    const c = context(["wait", "abcd1234", ...out]);
    c.fake.handle = (m) => m === "broker/threads/list" ? { threads: [thread()] }
      : { thread: thread(), run: runResult({ state: "running", status: null, ...(known ? { unconfirmedIncomplete: "coverageFull" as const } : {}) }), pending: [item()] };
    expect(await bounded(wait(c.ctx), 2000)).toBe(5);
    if (json) expectJson(c.json[0], known, null); else expect(coverage(c.notices)).toEqual(known ? [FULL] : []);
    c.checkClean();
  });

  for (const known of [true, false]) test(`run 停止未确认提前返回（${kind}）：${known ? "带" : "无"}等待中确定的不完整`, async () => {
    mkdirSync(join(dir, "home"));
    const oldHome = process.env.CODEX_HOME;
    process.env.CODEX_HOME = join(dir, "home");
    try {
      const t = localContext(dir, ["run", "提示", "--timeout", "5", ...out]);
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
      if (known) t.emit("broker/run/updated", incomplete);
      t.emit("broker/run/updated", unconfirmed);
      expect(await bounded(work, 3000)).toBe(3);
      if (json) expectJson(t.json[0], known, null); else expect(coverage(t.notices)).toEqual(known ? [FULL] : []);
    } finally { if (oldHome === undefined) delete process.env.CODEX_HOME; else process.env.CODEX_HOME = oldHome; }
  });

  for (const known of [true, false]) test(`show 结果（${kind}）：${known ? "旧批次带运行级原因" : "完整时不变"}`, async () => {
    ledger(dir, [joined(known)]);
    const t = localContext(dir, ["show", "abcd", ...out]);
    expect(await show(t.ctx)).toBe(0);
    if (json) expectJson(t.json.at(-1), known); else expect(coverage(t.notices)).toEqual([known ? BATCH_FULL : BATCH]);
  });

  for (const join of [undefined, released]) for (const known of [true, false])
  test(`show --follow（${kind}）：${join ? "有批次" : "无协调字段"}${known ? "带" : "无"}运行级原因`, async () => {
    const run = join ? joined(known) : runResult(known ? { unconfirmedIncomplete: "coverageFull" } : {});
    ledger(dir, [run]);
    const t = localContext(dir, ["show", "abcd", "--follow", ...out]);
    t.fake.handle = (m) => m === "broker/threads/list" ? { threads: [summary()] } : { thread: summary(), run };
    expect(await show(t.ctx)).toBe(0);
    if (json) {
      expectJson(t.json.at(-1), known, join ?? null);
      if (!join && !known) expect(t.json.at(-1)).toEqual({ terminal: true, status: "completed", runId: "run-test", model: "模型", reasoning: null, modelSource: "index", reroute: null });
    } else {
      expect(coverage(t.notices)).toEqual(join ? [known ? BATCH_FULL : BATCH] : known ? [FULL] : []);
      if (!join) expect(t.texts.join("")).toBe("运行结束：completed（run-test）\n");
    }
  });

  for (const join of [undefined, released]) for (const known of [true, false])
  test(`show --log（${kind}）：${join ? "有批次" : "无协调字段"}${known ? "带" : "无"}运行级原因`, async () => {
    ledger(dir, [join ? joined(known) : runResult(known ? { unconfirmedIncomplete: "coverageFull" } : {})]);
    const t = localContext(dir, ["show", "abcd", "--log", ...out]);
    expect(await show(t.ctx)).toBe(0);
    if (json) expectJson(t.json.at(-1).runs[0], known, join ?? null);
    else expect(coverage(t.notices)).toEqual(known ? [join ? BATCH_FULL : FULL] : []);
  });

  for (const known of [true, false]) test(`stop（${kind}）：${known ? "旧批次带运行级原因" : "完整时不变"}`, async () => {
    const c = context(["stop", "abcd1234", ...out]);
    c.fake.handle = (m) => m === "broker/threads/list" ? { threads: [thread()] } : { threadId: "thread-test", runId: "run-test",
      interruptSent: true, stopOutcome: "confirmed", goal: "none", alreadyStopped: false, run: joined(known) };
    expect(await stop(c.ctx)).toBe(0);
    if (json) expectJson(c.json[0], known); else expect(coverage(c.notices)).toEqual([known ? BATCH_FULL : BATCH]);
    c.checkClean();
  });

  for (const known of [true, false]) test(`ls（${kind}）：${known ? "旧批次带运行级原因" : "完整时不变"}`, async () => {
    ledger(dir, [joined(known)]);
    const t = localContext(dir, ["ls", "--local", ...out]);
    t.ctx.connect = async () => { throw new Error("本地列表不应连接 broker"); };
    expect(await ls(t.ctx)).toBe(0);
    if (json) expectJson(t.json[0].items[0], known);
    else expect(coverage(t.notices)).toEqual([`abcd1234 ${known ? BATCH_FULL : BATCH}`]);
  });
}
