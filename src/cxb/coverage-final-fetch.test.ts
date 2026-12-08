import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { wait } from "./wait";
import { show } from "./show";
import { stop } from "./stop";
import { createRunHandler } from "./run";
import { createReviewHandler } from "./review";
import { bounded } from "./wait-run";
import { fetchCoverage, finalCoverage } from "./final-coverage";
import { upstreamError } from "./test-fixtures/upstream-errors";
import { coverageLine, coverageVerdict } from "./coverage";
import { cleanupContexts, context, failure, gate, item, thread } from "./test-fixtures/command-support";
import { context as localContext, ledger, summary } from "./test-fixtures/cli-unit";
import { removeTemp } from "./test-fixtures/main-test-support";
import { runResult } from "./test-fixtures/run-fakes";
import { fakeServerRequests } from "./test-fixtures/run-harness";
import type { RunResult } from "./contracts";
import type { SubagentJoin } from "./subagent-join-contracts";

const BATCH = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0";
const BATCH_BIT = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0，归属未确认 至少 0（列出 0）；统计不完整";
const BATCH_FULL = `${BATCH_BIT}（覆盖表满，后续轮未计入）`;
const UNKNOWN = `${BATCH}；统计未能确认`;
const FULL = { unconfirmedIncomplete: "coverageFull", coverageIncomplete: true } as const;
const join0: SubagentJoin = { phase: "running", wakeupsStarted: 1, wakeupAttempts: 1, startRetriesUsed: 0,
  workEpoch: 1, deliveredEpoch: 1, reconciledEpoch: 1, deadlineAt: 0,
  resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0, unconfirmed: 0, unconfirmedListed: 0, unconfirmedIncomplete: false } };
const bit = (join: SubagentJoin): SubagentJoin => ({ ...join, resultCoverage: { ...join.resultCoverage!, unconfirmedIncomplete: true } });
const children = { members: [], discovery: { complete: true, version: 1, incompleteReasons: [] }, inFlightSpawns: 0, stop: null };
const running = (patch: Partial<RunResult> = {}) => runResult({ state: "running", status: null, subagentJoin: join0, turns: [], turnsTotal: 0, ...patch });
const final = (patch: Partial<RunResult> = {}) => runResult({ subagentJoin: join0, finalTurnId: "turn-test", ...patch });
const stopped = { state: "stopping", status: null, interruptReason: "stallTimeout", stopOutcome: "unconfirmed" } as const;

/** broker 当前值的三种形态：记录里的首因、快照顶层只带结论、批次真位。 */
type Form = "reason" | "flag" | "batch";
const truthRun = (run: RunResult, form: Form | null): RunResult => form === "reason" ? { ...run, unconfirmedIncomplete: "coverageFull" }
  : form === "batch" ? { ...run, subagentJoin: bit(run.subagentJoin ?? join0) } : run;
const truthTop = (form: Form | null) => form === "reason" ? FULL : form === "flag" ? { coverageIncomplete: true } : {};
const expected: Record<Form, { text: string; json: [string | undefined, boolean] }> = {
  reason: { text: BATCH_FULL, json: ["coverageFull", true] },
  flag: { text: BATCH_BIT, json: [undefined, true] },
  batch: { text: BATCH_BIT, json: [undefined, true] },
};

/** 按运行单调的 broker：得知之后，按 runId 的每次 watch 回包都带当前值。current 是 broker 内存里这次运行的记录。 */
function brokerState(form: Form | null) {
  const s = { known: false, ended: false, armed: false, current: running(), refetches: 0, other: null as null | { run: RunResult; form: Form | null },
    /** 结束后按 runId 的 watch 改由它回包（断线、退出、回收、超时、串运行）。 */
    fail: null as null | (() => unknown), disk: null as null | ((workspaceDir: string) => void), fake: null as null | { disconnect(): void } };
  const view = (run: RunResult, f: Form | null) => ({ thread: thread(), pending: [], revision: 9, ...truthTop(f),
    run: truthRun(run, f), subagentJoin: f === "batch" ? bit(run.subagentJoin ?? join0) : run.subagentJoin ?? join0, children });
  return Object.assign(s, {
    /** 按 runId 的 watch：这次运行的当前值；结束后计为一次现取。 */
    byRun(runId: string | undefined) {
      if (s.other && runId === s.other.run.runId) return view(s.other.run, s.other.form);
      if (s.ended) { s.refetches++; if (s.fail) return s.fail(); }
      return view(s.current, s.known ? form : null);
    },
    /** 不按 runId 的 watch：线程上最新的运行（接替后可能已是别的运行）。 */
    latest() { return s.other && s.ended ? view(s.other.run, s.other.form) : view(s.current, s.known ? form : null); },
    end(record: RunResult) { s.current = record; s.ended = true; },
  });
}
type Broker = ReturnType<typeof brokerState>;
type Emit = (method: string, params: unknown) => void;

/** broker 结论到达 CLI 的途径与先后；「仅现取」表示实时通道上什么也没收到。 */
type Source = { name: string; form: Form | null; early?: (emit: Emit) => void; deliver?: (emit: Emit) => void; record?: boolean; args?: string[];
  /** 失败路径：终态记录、交接后补取失败、show 读模型失败、stop 回包补丁、现取期间迟到内容、延迟结束。 */
  terminal?: () => RunResult; handoverFail?: "throw" | "disconnect"; modelFail?: "corrupt" | "disconnect";
  stopReply?: () => object; duringFetch?: (emit: Emit) => void; delayEnd?: number };
const updated = (emit: Emit) => emit("broker/run/updated", { runId: "run-test", diagnosticRevision: 1, state: "running", status: null,
  unconfirmedIncomplete: "coverageFull", coverageIncomplete: true });
const sources: Source[] = [
  { name: "仅现取：记录首因", form: "reason" },
  { name: "仅现取：快照顶层结论", form: "flag" },
  { name: "仅现取：批次真位", form: "batch" },
  { name: "运行更新先到", form: "reason", deliver: updated },
  { name: "阶段通知乱序", form: "batch", deliver: (emit) => {
    emit("broker/run/convergenceChanged", { runId: "run-test", rootThreadId: "thread-test", revision: 5, subagentJoin: join0 });
    emit("broker/run/convergenceChanged", { runId: "run-test", rootThreadId: "thread-test", revision: 3, subagentJoin: bit(join0) });
  } },
  { name: "成员变更只带结论", form: "flag", deliver: (emit) => emit("broker/run/childChanged", { runId: "run-test",
    rootThreadId: "thread-test", threadId: null, revision: 10, coverageIncomplete: true }) },
  { name: "首次回包前收到运行更新", form: "reason", early: updated },
  { name: "终态记录带首因", form: "reason", record: true },
  { name: "完整", form: null },
];

type Outcome = { code: number; notices: string[]; json: any[] };
type Exit = { name: string; code: number; live: boolean; recordable: boolean; run(json: boolean, b: Broker, s: Source): Promise<Outcome> };
const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

let dir: string;
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-final-fetch-")); });
afterEach(async () => { await cleanupContexts(); await removeTemp(dir); }, 10_000);

/** 按 runId 的 watch 交给 broker 当前值，其余交给线程最新运行；首个回包前先投递 early。 */
function watchReply(b: Broker, s: Source, emit: Emit, ready: () => void) {
  let first = true;
  return (p: any) => {
    if (first) { first = false; if (s.early) { b.known = true; s.early(emit); } ready(); }
    if (p?.runId && b.armed && s.duringFetch) { const late = s.duringFetch; s.duringFetch = undefined; late(emit); }
    return p?.runId ? b.byRun(p.runId) : b.latest();
  };
}
function arrive(b: Broker, s: Source, emit: Emit) { b.known ||= s.form !== null; s.deliver?.(emit); }
const record = (s: Source, base: RunResult) => s.terminal ? s.terminal() : s.record ? truthRun(base, s.form) : base;

function waitExit(kind: "end" | "unconfirmed" | "pending" | "superseded", tree: boolean): Exit {
  return { name: `wait${tree ? " --tree" : ""} ${{ end: "正常结束", unconfirmed: "停止未确认", pending: "待答返回", superseded: "被接替返回" }[kind]}`,
    code: { end: 0, unconfirmed: 3, pending: 5, superseded: 10 }[kind], live: true, recordable: kind === "end",
    async run(json, b, s) {
      const c = context(["wait", "abcd1234", ...(tree ? ["--tree"] : []), ...(json ? ["--json"] : []), ...(s.args ?? [])]);
      b.disk?.(c.ctx.workspace.workspaceDir); b.fake = c.fake;
      const emit: Emit = (m, p) => c.fake.emit(m, p);
      const watching = gate<void>();
      const reply = watchReply(b, s, emit, () => watching.resolve());
      c.fake.handle = (m, p: any) => m === "broker/threads/list" ? { threads: [thread()] }
        : m.startsWith("thread/") ? { data: [], nextCursor: null } : m === "broker/threads/watch" ? reply(p) : {};
      const work = wait(c.ctx);
      await watching.wait(); await tick(); await tick();
      if (s.delayEnd) await new Promise((resolve) => setTimeout(resolve, s.delayEnd));
      arrive(b, s, emit);
      if (kind === "pending") emit("broker/inbox/added", { item: item() });
      else if (kind === "superseded") { b.ended = true; emit("broker/wait/superseded", { threadId: "thread-test" }); }
      else if (kind === "unconfirmed") {
        // 新原因停止未确认经运行更新交付，不等结束通知。
        b.end(running(stopped)); emit("broker/run/updated", { runId: "run-test", diagnosticRevision: 2, ...stopped });
      } else { const end = record(s, final()); b.end(end); emit("broker/run/ended", { threadId: "thread-test", run: end }); }
      b.armed = true;
      return { code: await bounded(work, 12_000), notices: c.notices, json: c.json };
    } };
}

const showFollow: Exit = { name: "show --follow 结束", code: 0, live: true, recordable: true, async run(json, b, s) {
  const t = localContext(dir, ["show", "abcd", "--follow", ...(json ? ["--json"] : [])]);
  b.disk?.(dir); b.fake = t.fake;
  const watching = gate<void>();
  const reply = watchReply(b, s, t.emit, () => watching.resolve());
  const modelReply = () => {
    if (s.modelFail !== "disconnect") return { runs: [] };
    t.fake.disconnect(); throw failure("brokerExited");
  };
  t.fake.handle = (m, p: any) => m === "broker/threads/list" ? { threads: [summary()] } : m === "broker/runs/modelSummaries" ? modelReply()
    : m === "broker/threads/watch" ? { ...(reply(p) as object), thread: summary() } : { data: [], nextCursor: null };
  const work = show(t.ctx);
  await watching.wait(); await tick(); await tick();
  arrive(b, s, t.emit);
  const end = record(s, final()); b.end(end); t.emit("broker/run/ended", { run: end });
  // 终态之后才出现的坏记录：读模型时全量读账本会失败。
  if (s.modelFail === "corrupt") { mkdirSync(join(dir, "runs"), { recursive: true }); writeFileSync(join(dir, "runs", "run-bad.json"), "{"); }
  return { code: await bounded(work, 12_000), notices: t.notices, json: t.json };
} };

const stopExit: Exit = { name: "stop", code: 0, live: false, recordable: true, async run(json, b, s) {
  const c = context(["stop", "abcd1234", ...(s.args ?? []), ...(json ? ["--json"] : [])]);
  b.disk?.(c.ctx.workspace.workspaceDir); b.fake = c.fake;
  arrive(b, s, (m, p) => c.fake.emit(m, p));
  const end = record(s, final()); b.end(end);
  c.fake.handle = (m, p: any) => m === "broker/threads/list" ? { threads: [thread()] } : m === "broker/threads/watch" ? b.byRun(p?.runId)
    : { threadId: "thread-test", runId: "run-test", interruptSent: true, stopOutcome: "confirmed", goal: "none", alreadyStopped: false, run: end, ...s.stopReply?.() };
  return { code: await bounded(stop(c.ctx), 12_000), notices: c.notices, json: c.json };
} };

async function withHome<T>(work: () => Promise<T>) {
  mkdirSync(join(dir, "home"), { recursive: true });
  const oldHome = process.env.CODEX_HOME;
  process.env.CODEX_HOME = join(dir, "home");
  try { return await work(); } finally { if (oldHome === undefined) delete process.env.CODEX_HOME; else process.env.CODEX_HOME = oldHome; }
}
function runExit(kind: "end" | "review" | "detach" | "pending"): Exit {
  return { name: { end: "run 结束", review: "review 结束", detach: "run --detach 交接", pending: "run 待答交接" }[kind],
    code: kind === "pending" ? 5 : 0, live: true, recordable: kind === "end" || kind === "review",
    run: (json, b, s) => withHome(async () => {
      const argv = kind === "review" ? ["review", "--mode", "uncommitted"] : ["run", "提示", ...(s.args ?? ["--timeout", "5"]), ...(kind === "detach" ? ["--detach"] : [])];
      const t = localContext(dir, [...argv, ...(json ? ["--json"] : [])]);
      b.disk?.(dir); b.fake = t.fake;
      t.ctx.connect = async () => ({ rpc: t.fake.rpc, launched: false, close: async () => {},
        handshake: { userAgent: "模拟", brokerVersion: "0.1", protocolVersion: 1, epoch: 1, server: { kind: "private" } } });
      const watching = gate<void>();
      const reply = watchReply(b, s, t.emit, () => watching.resolve());
      let handedOver = false;
      t.fake.handle = (m, p: any) => {
        if (handedOver && s.handoverFail && (m === "broker/threads/watch" || m === "broker/health")) {
          if (s.handoverFail === "disconnect") t.fake.disconnect();
          throw failure(s.handoverFail === "disconnect" ? "brokerExited" : "connectionClosed");
        }
        if (m === "thread/start") return { thread: { id: "thread-test" } };
        if (m === "broker/threads/annotate") return { shortId: "abcd1234" };
        if (m === "turn/start" || m === "review/start") return { runId: "run-test" };
        if (m === "broker/threads/list") return { threads: [summary()] };
        if (m === "broker/runs/modelSummaries") return { runs: [] };
        if (m === "broker/threads/watch") return reply(p);
        // 交接快照之后、输出之前才得知。
        if (m === "broker/health") { if (kind === "detach" || kind === "pending") { arrive(b, s, t.emit); b.armed = true; } return { survivesParentJob: true }; }
        return {};
      };
      const deps = kind === "detach" || kind === "pending"
        ? { ...fakeServerRequests(), handover: async () => { handedOver = true; return { outcome: "detached" as const, turnId: "turn-test", pending: kind === "pending" ? [item()] : [] }; } }
        : fakeServerRequests();
      const work = (kind === "review" ? createReviewHandler(deps) : createRunHandler(deps))(t.ctx);
      if (kind === "detach") return { code: await bounded(work, 12_000), notices: t.notices, json: t.json };
      await watching.wait(); await tick(); await tick();
      if (kind === "pending") void t.fake.serverRequest("item/tool/requestUserInput", { threadId: "thread-test" }, 1);
      else {
        arrive(b, s, t.emit);
        const end = record(s, final()); b.end(end); t.emit("broker/run/ended", { run: end });
      }
      return { code: await bounded(work, 12_000), notices: t.notices, json: t.json };
    }) };
}

const exits: Exit[] = [waitExit("end", false), waitExit("end", true), waitExit("unconfirmed", false), waitExit("pending", false),
  waitExit("pending", true), waitExit("superseded", false), waitExit("superseded", true), showFollow, stopExit,
  runExit("end"), runExit("review"), runExit("detach"), runExit("pending")];

const MARKS = ["统计不完整", "统计未能确认"];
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
  expect(json).not.toHaveProperty("coverageUnknown");
}
function expectComplete(out: Outcome, json: boolean) {
  expect(out.notices.filter((line) => MARKS.some((mark) => line.includes(mark)))).toEqual([]);
  if (!json) return;
  const last = out.json.at(-1);
  for (const key of ["unconfirmedIncomplete", "coverageIncomplete", "coverageUnknown"]) expect(last).not.toHaveProperty(key);
  if (last.subagentJoin) expect(last.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(false);
}

// ② 每个最终出口 × 来源与到达顺序 × 文本／JSON：得知不完整就显示，文本与 JSON 同源；完整对照不加任何字样或字段。
for (const exit of exits) for (const json of [false, true]) for (const s of sources) {
  if (s.record && !exit.recordable) continue;
  if ((s.early || s.deliver) && !exit.live) continue;
  test(`${exit.name}（${json ? "JSON" : "文本"}）：${s.name}`, async () => {
    const b = brokerState(s.form);
    const out = await exit.run(json, b, s);
    expect(out.code).toBe(exit.code);
    if (!s.form) return expectComplete(out, json);
    const e = expected[s.form];
    if (json) expectJson(out.json.at(-1), ...e.json);
    else expect(lastCoverage(out.notices)).toBe(e.text);
  });
}

// ③ 被接替、乱序与串运行：只认原运行。
const newer = (patch: Partial<RunResult> = {}) => running({ runId: "run-new", ...patch });
for (const tree of [false, true]) for (const json of [false, true]) for (const [orig, other] of [["reason", null], [null, "reason"]] as const)
test(`wait${tree ? " --tree" : ""} 被接替（${json ? "JSON" : "文本"}）：线程上已是新运行，取原运行${orig ? "得知不完整" : "完整"}、新运行${other ? "得知不完整" : "完整"}`, async () => {
  const b = brokerState(orig);
  b.other = { run: newer(), form: other };
  const out = await waitExit("superseded", tree).run(json, b, { name: "接替", form: orig });
  expect(out.code).toBe(10);
  expect(b.refetches).toBeGreaterThan(0);
  if (!orig) return expectComplete(out, json);
  if (json) expectJson(out.json.at(-1), ...expected.reason.json); else expect(lastCoverage(out.notices)).toBe(BATCH_FULL);
});

for (const exit of [waitExit("end", false), runExit("end"), showFollow]) for (const json of [false, true])
test(`${exit.name}（${json ? "JSON" : "文本"}）：别的运行乱序到达的不完整不算进本运行`, async () => {
  const b = brokerState(null);
  const s: Source = { name: "别的运行", form: null, deliver: (emit) => {
    emit("broker/run/updated", { runId: "run-new", diagnosticRevision: 1, state: "running", status: null, ...FULL });
    emit("broker/run/convergenceChanged", { runId: "run-new", rootThreadId: "thread-test", revision: 99, subagentJoin: bit(join0) });
  } };
  const out = await exit.run(json, b, s);
  expect(out.code).toBe(exit.code);
  expectComplete(out, json);
});

const strays: Array<[string, () => RunResult]> = [["别的运行", () => newer({ state: "ended" })], ["同 runId 却属别的线程", () => final({ threadId: "thread-other" })]];
for (const exit of [waitExit("end", false), runExit("end"), stopExit]) for (const json of [false, true]) for (const [stray, run] of strays)
test(`${exit.name}（${json ? "JSON" : "文本"}）：现取回包里的 run 是${stray}时不采纳，记录缺失标未知`, async () => {
  const b = brokerState(null);
  b.fail = () => ({ thread: thread(), pending: [], revision: 9, ...FULL, run: truthRun(run(), "reason"), subagentJoin: bit(join0), children });
  const out = await exit.run(json, b, { name: "串运行", form: null });
  expect(out.code).toBe(exit.code);
  expect(out.notices.filter((line) => line.includes("统计不完整"))).toEqual([]);
  if (json) {
    const last = out.json.at(-1);
    expect(last).not.toHaveProperty("unconfirmedIncomplete");
    expect(last.coverageUnknown).toBe(true);
    expect(last.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(false);
  } else expect(lastCoverage(out.notices)).toBe(UNKNOWN);
});

// ④ 现取失败时退到落盘记录；记录缺失或损坏时保住已选结果里的证据，其余标未知；退出码不变。
const fails: Array<{ name: string; fail: (fake: { disconnect(): void }) => () => unknown }> = [
  { name: "断线", fail: () => () => { throw failure("connectionClosed"); } },
  { name: "broker 退出", fail: (fake) => () => { fake.disconnect(); throw failure("brokerExited"); } },
  { name: "运行已回收", fail: () => () => ({ thread: thread(), pending: [], run: null }) },
];
const disks: Array<{ name: string; write: ((workspaceDir: string) => void) | null; chosen?: boolean; text: string; json: [string | undefined, boolean] | "unknown" | "complete" }> = [
  { name: "记录带首因", write: (d) => ledger(d, [truthRun(final(), "reason")]), text: BATCH_FULL, json: ["coverageFull", true] },
  { name: "旧记录只有批次真位", write: (d) => ledger(d, [final({ subagentJoin: bit(join0) })]), text: BATCH_BIT, json: [undefined, true] },
  { name: "记录完整", write: (d) => ledger(d, [final()]), text: BATCH, json: "complete" },
  { name: "记录缺失", write: null, text: UNKNOWN, json: "unknown" },
  { name: "记录损坏", write: (d) => { mkdirSync(join(d, "runs"), { recursive: true }); writeFileSync(join(d, "runs", "run-test.json"), "{"); }, text: UNKNOWN, json: "unknown" },
  { name: "已选结果带首因、记录缺失", write: null, chosen: true, text: BATCH_FULL, json: ["coverageFull", true] },
];
for (const exit of [waitExit("end", false), runExit("end"), stopExit]) for (const json of [false, true]) for (const f of fails) for (const d of disks)
test(`${exit.name}（${json ? "JSON" : "文本"}）：现取${f.name}，${d.name}`, async () => {
  const b = brokerState(null);
  b.disk = d.write;
  b.fail = () => f.fail(b.fake!)();
  const s: Source = { name: d.name, form: d.chosen ? "reason" : null, record: d.chosen };
  // 只有结束后的现取失败；运行期间的通道正常。
  const out = await exit.run(json, b, s);
  expect(out.code).toBe(exit.code);
  expect(b.refetches).toBeGreaterThan(0);
  if (json) {
    const last = out.json.at(-1);
    if (d.json === "complete") expectComplete(out, json);
    else if (d.json === "unknown") {
      expect(last.coverageUnknown).toBe(true);
      expect(last).not.toHaveProperty("unconfirmedIncomplete");
      expect(last.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(false);
    } else expectJson(last, ...d.json);
  } else {
    expect(lastCoverage(out.notices)).toBe(d.text);
    if (d.json === "complete") expectComplete(out, json);
  }
}, 15_000);

for (const exit of [waitExit("end", false), runExit("end")]) for (const chosen of [false, true])
test(`${exit.name}：现取超时退到记录，${chosen ? "已选结果带首因" : "记录带首因"}，退出码不变`, async () => {
  const b = brokerState(null);
  b.disk = chosen ? null : (d) => ledger(d, [truthRun(final(), "reason")]);
  b.fail = () => new Promise(() => {});
  const out = await exit.run(false, b, { name: "超时", form: chosen ? "reason" : null, record: chosen });
  expect(out.code).toBe(exit.code);
  expect(lastCoverage(out.notices)).toBe(BATCH_FULL);
}, 15_000);

test("wait 正常结束：剩余期限短于现取上限时，现取在期限内超时退到记录，退出码不变", async () => {
  const b = brokerState(null);
  b.disk = (d) => ledger(d, [truthRun(final(), "reason")]);
  b.fail = () => new Promise(() => {});
  const started = performance.now();
  const out = await waitExit("end", false).run(false, b, { name: "短期限", form: null, args: ["--timeout", "3"] });
  expect(out.code).toBe(0);
  expect(lastCoverage(out.notices)).toBe(BATCH_FULL);
  expect(performance.now() - started).toBeLessThan(4500);
}, 15_000);

test("run 结束：剩余期限短于现取上限时，现取按剩余期限超时退到记录，不拖过命令期限", async () => {
  const b = brokerState(null);
  b.disk = (d) => ledger(d, [truthRun(final(), "reason")]);
  b.fail = () => new Promise(() => {});
  const started = performance.now();
  const out = await runExit("end").run(false, b, { name: "短期限", form: null, args: ["--timeout", "3"] });
  expect(out.code).toBe(0);
  expect(lastCoverage(out.notices)).toBe(BATCH_FULL);
  expect(performance.now() - started).toBeLessThan(4500);
}, 15_000);

for (const tree of [false, true]) for (const json of [false, true])
test(`wait${tree ? " --tree" : ""} 被接替（${json ? "JSON" : "文本"}）：现取断线且无记录时标未知，退出码不变`, async () => {
  const b = brokerState(null);
  b.fail = () => { throw failure("connectionClosed"); };
  const out = await waitExit("superseded", tree).run(json, b, { name: "接替未知", form: null });
  expect(out.code).toBe(10);
  expect(out.notices.filter((line) => line.includes("统计不完整"))).toEqual([]);
  if (json) {
    const last = out.json.at(-1);
    expect(last.coverageUnknown).toBe(true);
    expect(last).not.toHaveProperty("unconfirmedIncomplete");
  } else expect(lastCoverage(out.notices)).toBe(UNKNOWN);
}, 15_000);

// ===== 现取与各最终出口的失败路径 =====
const hang = () => new Promise<never>(() => {});
const fakeRpc = (reply: (p: any) => unknown, delayMs = 0) => ({ request: async (_m: string, p: unknown) => {
  if (delayMs) await new Promise((resolve) => setTimeout(resolve, delayMs));
  return reply(p);
} }) as any;
const viewOf = (run: RunResult | null, top: object = {}) => ({ thread: thread(), pending: [], ...top, run, subagentJoin: run?.subagentJoin });
const at = (timeoutMs: number | null) => ({ threadId: "thread-test", runId: "run-test", workspaceDir: dir, timeoutMs });
/** 旧版批次：只有计数，没有归属未确认三项。 */
const legacyBatch = { ...join0, resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0 } as any };
const badBit = { ...join0, resultCoverage: { ...join0.resultCoverage!, unconfirmedIncomplete: "yes" } as any };
const corrupt = (d: string) => { mkdirSync(join(d, "runs"), { recursive: true }); writeFileSync(join(d, "runs", "run-test.json"), "{"); };
const REASON = { reason: "coverageFull" as const, incomplete: true };

// 现取：剩余期限极小（0、小于余量、刚够）时在线能立即确认就采纳，不报未知；不回包时限时退到记录。
for (const [name, timeoutMs] of [["期限已到 0", 0], ["小于余量 40", 40], ["刚够 51", 51], ["无期限", null]] as const) {
  for (const [label, run, want] of [["不完整", truthRun(final(), "reason"), REASON],
    ["完整", final(), { reason: undefined, incomplete: false }]] as const) {
    test(`现取（${name}）：在线可立即确认${label}时直接采纳`, async () => {
      // 本机 broker 回包也要几毫秒：按 20 毫秒后回包模拟「立即」。
      expect(await fetchCoverage(fakeRpc(() => viewOf(run), 20), at(timeoutMs))).toEqual(want);
    });
  }
  test(`现取（${name}）：watch 不回包时限时退到记录`, async () => {
    ledger(dir, [truthRun(final(), "reason")]);
    const started = performance.now();
    expect(await fetchCoverage(fakeRpc(hang), at(timeoutMs ?? 300))).toEqual(REASON);
    expect(performance.now() - started).toBeLessThan(1500);
  });
}

// 现取输入 × 记录输入：现取不可采纳时只认合法、属本运行本线程的记录；类型不合法按缺失处理。
const watchInputs: Array<[string, () => unknown]> = [
  ["run 为空", () => viewOf(null)],
  ["runId 有但 run 空", () => ({ thread: thread(), pending: [], runId: "run-test" })],
  ["run 属别的线程", () => viewOf(final({ threadId: "thread-other", unconfirmedIncomplete: "coverageFull" }), FULL)],
  ["run 属别的运行", () => viewOf(final({ runId: "run-other", unconfirmedIncomplete: "coverageFull" }), FULL)],
  ["watch 抛错", () => { throw failure("connectionClosed"); }],
  ["watch 超时", hang],
  ["broker 退出", () => { throw failure("brokerExited"); }],
  ["原因为布尔 false", () => viewOf(final({ unconfirmedIncomplete: false as any }))],
  ["原因为数字", () => viewOf(final({ unconfirmedIncomplete: 1 as any }))],
  ["未知原因字符串", () => viewOf(final({ unconfirmedIncomplete: "bogus" as any }))],
  ["批次不完整位类型错", () => viewOf(final({ subagentJoin: badBit }))],
  ["批次类型错", () => viewOf(final({ subagentJoin: { ...join0, resultCoverage: 1 as any } }))],
  ["顶层结论类型错", () => viewOf(final(), { coverageIncomplete: false })],
];
type Want = { reason: "coverageFull" | undefined; incomplete: boolean } | null;
const recordInputs: Array<[string, ((d: string) => void) | null, Want]> = [
  ["缺失", null, null],
  ["JSON 损坏", corrupt, null],
  ["原因为布尔 false", (d) => ledger(d, [final({ unconfirmedIncomplete: false as any })]), null],
  ["原因为数字", (d) => ledger(d, [final({ unconfirmedIncomplete: 1 as any })]), null],
  ["未知原因字符串", (d) => ledger(d, [final({ unconfirmedIncomplete: "bogus" as any })]), null],
  ["批次不完整位类型错", (d) => ledger(d, [final({ subagentJoin: badBit })]), null],
  ["批次类型错", (d) => ledger(d, [final({ subagentJoin: { ...join0, resultCoverage: 1 as any } })]), null],
  ["旧版完整记录", (d) => ledger(d, [final({ subagentJoin: legacyBatch })]), { reason: undefined, incomplete: false }],
  ["属别的线程", (d) => ledger(d, [final({ threadId: "thread-other", unconfirmedIncomplete: "coverageFull" })]), null],
  ["合法首因", (d) => ledger(d, [truthRun(final(), "reason")]), REASON],
  ["合法完整", (d) => ledger(d, [final()]), { reason: undefined, incomplete: false }],
];
for (const [watchName, reply] of watchInputs) for (const [recordName, write, want] of recordInputs) {
  test(`现取「${watchName}」× 记录「${recordName}」`, async () => {
    write?.(dir);
    expect(await fetchCoverage(fakeRpc(reply), at(300))).toEqual(want);
  });
}

for (const value of [false, 0, 1, "bogus", "", {}]) test(`覆盖原因 ${JSON.stringify(value)} 类型不合法：不宣称不完整`, () => {
  expect(coverageVerdict({ unconfirmedIncomplete: value as any })).toMatchObject({ reason: undefined, incomplete: false });
});

const marks = (out: Outcome, mark: string) => out.notices.filter((line) => line.includes(mark));
function expectNoIncomplete(out: Outcome, json: boolean) {
  expect(marks(out, "统计不完整")).toEqual([]);
  if (!json) return;
  const last = out.json.at(-1);
  expect(last).not.toHaveProperty("unconfirmedIncomplete");
  expect(last).not.toHaveProperty("coverageIncomplete");
  if (last.subagentJoin) expect(last.subagentJoin.resultCoverage.unconfirmedIncomplete).toBe(false);
}
function expectIncomplete(out: Outcome, json: boolean) {
  if (json) expect(out.json.at(-1)).toHaveProperty("unconfirmedIncomplete", "coverageFull");
  else expect(marks(out, "统计不完整").length).toBeGreaterThan(0);
}

// 各出口 × 坏记录（现取断线）：普通运行不报不完整也不报未知；协调运行报未知、不宣称完整。
const badRecords = recordInputs.filter(([, write, want]) => write && !want) as Array<[string, (d: string) => void, Want]>;
for (const exit of [waitExit("end", false), runExit("end"), stopExit]) for (const json of [false, true])
  for (const [recordName, write] of badRecords) for (const coordinated of [false, true]) {
    test(`${exit.name}（${json ? "JSON" : "文本"}）：现取断线、记录${recordName}、${coordinated ? "协调运行" : "普通运行"}`, async () => {
      const b = brokerState(null);
      b.fail = () => { throw failure("connectionClosed"); };
      b.disk = write;
      const terminal = () => coordinated ? final() : final({ subagentJoin: undefined, unconfirmedIncomplete: false as any });
      const out = await exit.run(json, b, { name: recordName, form: null, terminal });
      expect(out.code).toBe(exit.code);
      expectNoIncomplete(out, json);
      if (json) {
        if (coordinated) expect(out.json.at(-1)).toHaveProperty("coverageUnknown", true);
        else expect(out.json.at(-1)).not.toHaveProperty("coverageUnknown");
      } else expect(marks(out, "统计未能确认").length > 0).toBe(coordinated);
    });
  }

// stop：回包有 runId 但没带运行记录时仍按 runId 现取或读记录。
const stopCases: Array<[string, (b: Broker) => void, boolean]> = [
  ["在线首因", (b) => { b.known = true; }, true],
  ["现取断线、记录首因", (b) => { b.fail = () => { throw failure("connectionClosed"); }; b.disk = (d) => ledger(d, [truthRun(final(), "reason")]); }, true],
  ["都拿不到", (b) => { b.fail = () => { throw failure("connectionClosed"); }; }, false],
];
for (const json of [false, true]) for (const [name, setup, incomplete] of stopCases) test(`stop（${json ? "JSON" : "文本"}）：有 runId 无运行记录，${name}`, async () => {
  const b = brokerState("reason");
  setup(b);
  const out = await stopExit.run(json, b, { name, form: null, stopReply: () => ({ run: null }) });
  expect(out.code).toBe(0);
  if (incomplete) expectIncomplete(out, json);
  else { expectNoIncomplete(out, json); expect(marks(out, "统计未能确认")).toEqual([]); }
});

// stop --abandon 回包带的是别的线程的运行：不采纳它的首因，也不宣称完整。
for (const json of [false, true]) test(`stop --abandon（${json ? "JSON" : "文本"}）：别的线程的运行不采纳`, async () => {
  const b = brokerState("reason");
  const other = truthRun(final({ runId: "run-other", threadId: "thread-other" }), "reason");
  b.other = { run: other, form: "reason" };
  b.disk = (d) => ledger(d, [other]);
  const out = await stopExit.run(json, b, { name: "abandon", form: null, args: ["--run", "run-other", "--abandon"], stopReply: () => ({ runId: "run-other", run: other }) });
  expectNoIncomplete(out, json);
  if (json) expect(out.json.at(-1)).toHaveProperty("coverageUnknown", true);
  else expect(marks(out, "统计未能确认").length).toBeGreaterThan(0);
});

// run 交接成功后补取断线或 broker 退出：退出码与交接结果不变。
for (const kind of ["detach", "pending"] as const) for (const json of [false, true])
  for (const fail of ["throw", "disconnect"] as const) for (const recorded of [false, true]) {
    const exit = runExit(kind);
    test(`${exit.name}（${json ? "JSON" : "文本"}）：交接后${fail === "throw" ? "watch 断线" : "broker 退出"}，${recorded ? "记录首因" : "无记录"}`, async () => {
      const b = brokerState(null);
      if (recorded) b.disk = (d) => ledger(d, [truthRun(running(), "reason")]);
      const out = await exit.run(json, b, { name: fail, form: null, handoverFail: fail });
      expect(out.code).toBe(exit.code);
      if (json) {
        expect(out.json).toHaveLength(1);
        if (kind === "detach") expect(out.json[0]).toMatchObject({ threadId: "thread-test", runId: "run-test", status: "running" });
      }
      if (recorded && (json || kind === "pending")) expectIncomplete(out, json);
      else if (!recorded) expectNoIncomplete(out, json);
    });
  }

// show --follow 已取得终态后读模型遇坏记录或断线：最终 JSON 行与退出码不丢。
for (const fail of ["corrupt", "disconnect"] as const) for (const json of [false, true]) for (const form of [null, "reason"] as const) {
  test(`show --follow（${json ? "JSON" : "文本"}）：终态后读模型${fail === "corrupt" ? "遇坏记录" : "时断线"}，${form ? "终态带首因" : "完整"}`, async () => {
    const b = brokerState(form);
    const out = await showFollow.run(json, b, { name: fail, form, record: !!form, modelFail: fail });
    expect(out.code).toBe(0);
    if (json) { expect(out.json).toHaveLength(1); expect(out.json[0]).toMatchObject({ terminal: true, runId: "run-test" }); }
    if (form) expectIncomplete(out, json); else expectNoIncomplete(out, json);
  });
}

// wait --tree 已选定待答出口：现取期间迟到的成员不进最终 JSON。
for (const form of [null, "reason"] as const) test(`wait --tree 待答返回（JSON）：现取期间迟到成员不进最终输出，${form ? "不完整" : "完整"}`, async () => {
  const b = brokerState(form);
  let fired = false;
  const out = await waitExit("pending", true).run(true, b, { name: "late", form, duringFetch: (emit) => {
    fired = true;
    emit("broker/run/childChanged", { runId: "run-test", rootThreadId: "thread-test", threadId: "late-child", parentThreadId: "thread-test",
      activity: "running", pendingCount: 1, revision: 99 });
  } });
  expect(fired).toBe(true);
  expect(out.code).toBe(5);
  expect(out.json).toHaveLength(1);
  expect(JSON.stringify(out.json[0].tree)).not.toContain("late-child");
  if (form) expectIncomplete(out, true); else expectNoIncomplete(out, true);
});

// 结束恰在命令期限前：现取（含下限）不让命令期限改判退出码。
const nearCases: Array<[string, (b: Broker) => void]> = [
  ["在线立即确认", () => {}],
  ["现取不回包、记录首因", (b) => { b.fail = hang; b.disk = (d) => ledger(d, [truthRun(final(), "reason")]); }],
];
for (const tree of [false, true]) for (const [name, setup] of nearCases) test(`wait${tree ? " --tree" : ""} 正常结束（JSON）：期限前约 100 毫秒结束，${name}`, async () => {
  const b = brokerState("reason");
  b.known = true;
  setup(b);
  const out = await waitExit("end", tree).run(true, b, { name, form: "reason", args: ["--timeout", "1"], delayEnd: 880 });
  expect(out.code).toBe(0);
  expectIncomplete(out, true);
}, 15_000);

// 已选结果只在属于本运行、本线程时保留覆盖证据（现取与记录都拿不到）。
const chosenCases: Array<[string, Partial<RunResult>, boolean]> = [
  ["本运行", { runId: "run-test", threadId: "thread-test", unconfirmedIncomplete: "coverageFull" }, true],
  ["本运行（review 线程）", { runId: "run-test", threadId: "thread-review", reviewThreadId: "thread-test", unconfirmedIncomplete: "coverageFull" }, true],
  ["同线程别的运行", { runId: "run-other", threadId: "thread-test", unconfirmedIncomplete: "coverageFull" }, false],
  ["别的线程", { runId: "run-test", threadId: "thread-other", unconfirmedIncomplete: "coverageFull" }, false],
  ["别的线程（批次真位）", { runId: "run-test", threadId: "thread-other", subagentJoin: bit(join0) }, false],
  ["别的线程（只带结论）", { runId: "run-test", threadId: "thread-other", coverageIncomplete: true }, false],
];
for (const [name, chosen, kept] of chosenCases) test(`最终合成：已选结果属${name}${kept ? "保留" : "不采纳"}其覆盖证据`, async () => {
  const merged = await finalCoverage(fakeRpc(() => { throw failure("connectionClosed"); }), at(300), chosen);
  expect(coverageVerdict(merged).incomplete).toBe(kept);
});

// 现取期间迟到的上游错误不进最终 JSON（观察器已冻结）。
for (const exit of [waitExit("pending", false), runExit("detach"), runExit("pending")]) test(`${exit.name}（JSON）：现取期间迟到的上游错误不进最终输出`, async () => {
  const b = brokerState(null);
  let fired = false;
  const out = await exit.run(true, b, { name: "late", form: null, duringFetch: (emit) => {
    fired = true;
    emit("broker/run/updated", { runId: "run-test", threadId: "thread-test", diagnosticRevision: 50, upstreamError: upstreamError({ willRetry: false }),
      lastProgressAt: null, state: "running", status: null });
  } });
  expect(fired).toBe(true);
  expect(out.code).toBe(exit.code);
  expect(out.json).toHaveLength(1);
  expect(out.json[0]).not.toHaveProperty("upstreamError");
});

// ===== 旧版记录不误报未知、完整批次文案与旧版逐字相同 =====
const MAIN_BATCH = "结果覆盖：批次 1，共 1 项，可用 1，截断 0，不可用 0，省略 0";

test("现取：在线回包为旧版完整批次（无归属未确认三项）时按完整采纳", async () => {
  expect(await fetchCoverage(fakeRpc(() => viewOf(final({ subagentJoin: legacyBatch }))), at(300))).toEqual({ reason: undefined, incomplete: false });
});

test("现取：在线回包批次为 null 时按没有批次处理，不报未知", async () => {
  expect(await fetchCoverage(fakeRpc(() => viewOf(final({ subagentJoin: { ...join0, resultCoverage: null as any } }))), at(300))).toEqual({ reason: undefined, incomplete: false });
});

for (const json of [false, true]) test(`wait 正常结束（${json ? "JSON" : "文本"}）：broker 已回收、磁盘为旧版完整记录时不报未知`, async () => {
  const b = brokerState(null);
  b.fail = () => { throw failure("connectionClosed"); };
  b.disk = (d) => ledger(d, [final({ subagentJoin: legacyBatch })]);
  const out = await waitExit("end", false).run(json, b, { name: "legacy", form: null, terminal: () => final({ subagentJoin: legacyBatch }) });
  expect(out.code).toBe(0);
  expect(marks(out, "统计不完整")).toEqual([]);
  expect(marks(out, "统计未能确认")).toEqual([]);
  if (!json) return;
  const last = out.json.at(-1);
  for (const key of ["unconfirmedIncomplete", "coverageIncomplete", "coverageUnknown"]) expect(last).not.toHaveProperty(key);
  // 旧版批次本来就没有不完整位：只要求不被改成 true。
  expect(last.subagentJoin?.resultCoverage?.unconfirmedIncomplete).not.toBe(true);
});

test("覆盖行：完整批次与旧版逐字相同；有归属未确认或不完整时才带这一段", () => {
  const batch = (patch: object) => ({ ...join0, resultCoverage: { ...join0.resultCoverage!, ...patch } });
  expect(coverageLine({ subagentJoin: join0 })).toBe(MAIN_BATCH);
  expect(coverageLine({ subagentJoin: legacyBatch })).toBe(MAIN_BATCH);
  expect(coverageLine({ subagentJoin: batch({ unconfirmed: 2, unconfirmedListed: 1 }) })).toBe(`${MAIN_BATCH}，归属未确认 2（列出 1）`);
  expect(coverageLine({ subagentJoin: batch({ unconfirmed: 3, unconfirmedListed: 0 }) })).toBe(`${MAIN_BATCH}，归属未确认 3（列出 0）`);
  expect(coverageLine({ subagentJoin: batch({ unconfirmedIncomplete: true }) })).toBe(`${MAIN_BATCH}，归属未确认 至少 0（列出 0）；统计不完整`);
  expect(coverageLine({ subagentJoin: join0, coverageUnknown: true })).toBe(`${MAIN_BATCH}；统计未能确认`);
});
