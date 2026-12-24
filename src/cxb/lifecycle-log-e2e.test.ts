/**
 * 经真实 broker、模拟 Codex 和 cxb CLI 真实入口的生命周期与日志端到端验收。
 * 所有等待都有期限，所有子进程按句柄登记并在收尾回收。
 */
import { tmpdir } from "node:os";
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { NO_RESPONSE } from "../rpc";
import { until as untilAsync } from "./test-fixtures/run-harness";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { delimiter, join } from "node:path";
import { BROKER_BIN, writeMockCodexScript } from "../test-support/broker-harness";
import { brokerVersionOf, connectBroker } from "./broker-conn";
import type { BrokerConnection } from "./contracts";
import { Processes, alive, bounded, privateEnv, removeTemp, until, type Ran } from "./test-fixtures/main-test-support";
import { reapTestProcess } from "../test-support/process-identity";
import { resolveWorkspace } from "./workspace";
import { homeEnv } from "../test-support/platform-fixtures";

const MAIN = join(import.meta.dir, "main.ts");
const MOCK = join(import.meta.dir, "test-fixtures", "e2e-codex.ts");
const COMMAND_LIMIT_MS = 130_000;
const TEST_LIMIT_MS = 180_000;

let sandbox = "";
let gateDir = "";
let deleteModeFile = "";
let processes: Processes;
let connection: BrokerConnection | null = null;
let legacyReview = false;
let innerReview = false;
let english = false;

beforeEach(() => {
  english = false;
  legacyReview = false;
  innerReview = false;
  sandbox = mkdtempSync(join(tmpdir(), "cxb-lifecycle-e2e-"));
  gateDir = join(sandbox, "gates");
  deleteModeFile = join(gateDir, "delete-mode");
  processes = new Processes();
  for (const sub of ["profile", "cxb-home", "codex-home", "mock", "ws", "gates"]) mkdirSync(join(sandbox, sub));
  writeMockCodexScript(join(sandbox, "mock"), readFileSync(MOCK, "utf8"));
});

afterEach(async () => {
  const errors: unknown[] = [];
  try {
    if (!connection && existsSync(brokerJsonPath()) && alive(brokerPid())) await bounded(attach("complete"), 20_000, "清理时连接 broker 超时");
  } catch (error) { errors.push(error); }
  try {
    if (connection) await bounded(connection.rpc.request("broker/shutdown", {}, { timeoutMs: 5000 }), 6000, "关闭 broker 超时");
  } catch (error) { errors.push(error); }
  try { await connection?.close(); } catch (error) { errors.push(error); }
  connection = null;
  try { registerMockPids(); await processes.cleanup(); } catch (error) { errors.push(error); }
  try {
    if (!processes.allExited()) throw new Error("仍有存活进程，保留临时目录供排查");
    await removeTemp(sandbox);
  } catch (error) { errors.push(error); }
  if (errors.length) throw new AggregateError(errors, "日志与生命周期端到端清理失败");
}, 45_000);

function cliEnv(scenario: string): NodeJS.ProcessEnv {
  const base = privateEnv(process.env);
  let inheritedPath = "";
  const env: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(base)) {
    const upper = key.toUpperCase();
    if (upper === "PATH") { inheritedPath = value ?? ""; continue; }
    if (["CXB_HOME", "CODEX_HOME", "USERPROFILE", "HOME"].includes(upper) || upper.startsWith("MOCK_")) continue;
    env[key] = value;
  }
  return {
    ...env,
    PATH: `${join(sandbox, "mock")}${delimiter}${inheritedPath}`,
    ...homeEnv(join(sandbox, "profile")),
    CXB_HOME: join(sandbox, "cxb-home"), CODEX_HOME: join(sandbox, "codex-home"),
    CXB_BROKER_BIN: BROKER_BIN, CXB_SERVER: "private",
    ...(english ? { LC_ALL: "en_US.UTF-8" } : {}),
    MOCK_E2E_LEGACY_REVIEW: legacyReview ? "1" : "",
    MOCK_E2E_REVIEW_INNER_TURN: innerReview ? "1" : "",
    MOCK_BACKGROUND_TERMINALS: JSON.stringify({ enabled: true }), MOCK_E2E_SCENARIO: scenario, MOCK_E2E_LOG: join(sandbox, "mock.log"),
    MOCK_E2E_GATE_DIR: gateDir, MOCK_E2E_SERVER_DELETE_MODE_FILE: deleteModeFile,
    MOCK_E2E_BUSY: join(sandbox, "busy.flag"),
    MOCK_E2E_CONFIRM_INTERRUPT: scenario === "lost-stop" ? "1" : "",
    MOCK_E2E_REVIEW_THREAD: scenario === "lost-stop" ? "deadbeef" : "",
    MOCK_E2E_HOLD_ARCHIVE: scenario === "unknown" || scenario === "restart-unknown" ? "1" : "",
    MOCK_E2E_HOLD_DELETE: scenario === "purge" ? "1" : "",
  };
}

function workspaceDir(): string { return resolveWorkspace(join(sandbox, "ws"), cliEnv("complete")).workspaceDir; }
function brokerJsonPath(): string { return join(workspaceDir(), "broker.json"); }
function brokerPid(): number { return JSON.parse(readFileSync(brokerJsonPath(), "utf8")).payload.pid; }

async function cxb(scenario: string, command: string, ...args: string[]): Promise<Ran> {
  const ran = await processes.run(process.execPath, [MAIN, command, "-v", "-d", join(sandbox, "ws"), ...args], {
    cwd: sandbox, env: cliEnv(scenario), limitMs: COMMAND_LIMIT_MS,
    onStderr: (chunk) => processes.log(chunk),
  });
  if (existsSync(brokerJsonPath())) processes.add(brokerPid());
  return ran;
}

/** 命令应当成功；失败时把报错、模拟 Codex 的收发、待回应事项、运行记录和 broker 日志一起抛出，单看退出码分不清是哪一种失败。 */
function expectOk(ran: Ran): void {
  if (ran.code === 0) return;
  const listed = ["logs", "runs"].map((name) => join(workspaceDir(), name))
    .flatMap((dir) => existsSync(dir) ? readdirSync(dir).map((name) => join(dir, name)) : []);
  const files = [join(sandbox, "mock.log"), join(workspaceDir(), "inbox.json"), ...listed].filter((path) => existsSync(path));
  const details = files.map((path) => `── ${path}\n${readFileSync(path, "utf8").trimEnd()}`);
  throw new Error([`命令退出码 ${ran.code}`, ran.stderr.trimEnd(), ...details].join("\n"));
}

async function attach(scenario: string): Promise<BrokerConnection> {
  if (connection) return connection;
  const env = cliEnv(scenario);
  const workspace = resolveWorkspace(join(sandbox, "ws"), env);
  if (existsSync(brokerJsonPath()) && alive(brokerPid())) processes.add(brokerPid());
  connection = await connectBroker({ workspace, brokerBin: BROKER_BIN, expectedBrokerVersion: await brokerVersionOf(BROKER_BIN), timeoutMs: 15_000, env });
  return connection;
}

function registerMockPids(): void {
  const path = join(sandbox, "mock.log");
  if (!existsSync(path)) return;
  for (const line of readFileSync(path, "utf8").split(/\r?\n/).filter(Boolean)) {
    const entry = JSON.parse(line) as { kind?: string; pid?: number };
    if (entry.kind === "boot") processes.add(entry.pid);
  }
}

function mockLog(): Array<{ kind: string; method?: string; params?: any; pid?: number }> {
  const path = join(sandbox, "mock.log");
  if (!existsSync(path)) return [];
  return readFileSync(path, "utf8").split(/\r?\n/).filter(Boolean).map((line) => JSON.parse(line));
}

function json(stdout: string): any {
  const lines = stdout.trim().split(/\r?\n/).filter(Boolean);
  return JSON.parse(lines.at(-1)!);
}

function release(name: string): void { writeFileSync(join(gateDir, name), "release\n", "utf8"); }

async function completedRun(scenario = "complete"): Promise<any> {
  const result = await cxb(scenario, "run", "--json", "端到端测试运行");
  expectOk(result);
  const handle = json(result.stdout);
  expect(handle).toMatchObject({ status: "completed" });
  return { ...handle, threadId: handle.threadId ?? handle.thread?.id, shortId: handle.shortId ?? handle.thread?.shortId };
}

describe("日志与生命周期真实入口", () => {
  for (const legacy of [false, true]) test(`${legacy ? "legacy broker 互操作" : "inline CLI"} 审查日志按 runId 分段与 follow`, async () => {
    legacyReview = legacy;
    const first = await completedRun();
    const review = await startReview(first.threadId);
    expect(review.code).toBe(5);
    const waiting = json(review.stdout);
    expect(waiting).toMatchObject({ threadId: first.threadId, status: "waiting" });
    const firstQuestion = waiting.pending.find((item: any) => item.kind === "question");
    expect(firstQuestion).toBeDefined();
    expectOk(await cxb("complete", "reply", firstQuestion.id, "a.txt"));
    let next: any;
    const inboxDeadline = Date.now() + 10_000;
    while (!next && Date.now() < inboxDeadline) {
      const second = await cxb("complete", "inbox", "--json");
      expectOk(second);
      next = json(second.stdout).items.find((item: any) => item.kind === "question");
    }
    expect(next).toBeDefined();
    expectOk(await cxb("complete", "reply", next.id, "b.txt"));
    expectOk(await cxb("complete", "wait", "--json", first.threadId));

    const logPath = join(workspaceDir(), "runs", `${first.shortId}.log`);
    // 日志由 broker 的写入任务排队落盘，会晚于命令返回；两次运行的结尾都写下后再读，也免得改写时与追加相撞。
    await until(() => existsSync(logPath) && readFileSync(logPath, "utf8").split(" runEnded ").length > 2, 10_000, "两次运行的日志未落盘");
    const raw = readFileSync(logPath, "utf8");
    const lines = raw.trimEnd().split(/\r?\n/);
    const runIds = [...new Set(lines.map((line) => line.split(" ")[1]).filter((id) => /^run-/.test(id)))];
    expect(runIds.length).toBeGreaterThanOrEqual(2);
    const markerTs = "2026-10-07T00:00:00.000Z";
    writeFileSync(logPath, `${raw}${markerTs} - 丢行 丢了 2 行\n`, "utf8");
    const shown = await cxb("complete", "show", "--log", "--json", first.shortId);
    expectOk(shown);
    const out = json(shown.stdout);
    expect(out.runs.length).toBeGreaterThanOrEqual(2);
    for (const run of out.runs) {
      for (const item of run.items) expect(item.kind === "droppedLines" || item.ts).toBeTruthy();
      expect(run.items.some((item: any) => item.kind === "droppedLines") || run.items.length > 0).toBe(true);
    }
    const follow = await cxb("complete", "show", "--follow", "--json", first.shortId);
    expectOk(follow);
    const followedLines = follow.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => JSON.parse(line));
    const followed = followedLines.at(-1);
    expect(followed).toMatchObject({ terminal: true, status: "completed" });
    expect(runIds).toContain(followed.runId);
    expect(followedLines.filter((item) => typeof item.text === "string").every((item) => !item.text.includes("undefined"))).toBe(true);
  }, TEST_LIMIT_MS);

  test("英文界面下命令输出、运行日志与写给 Codex 的规则都是英文", async () => {
    english = true;
    const chinese = /[\p{Script=Han}\u3000-\u303f\uff00-\uffef]/u;
    const ran = await cxb("complete", "run", "run in English");
    expectOk(ran);
    expect(ran.stderr).toContain("Model: ");
    expect(ran.stderr.replaceAll(sandbox, "")).not.toMatch(chinese);
    const listed = json((await cxb("complete", "ls", "--local", "--json")).stdout).items[0];
    const logPath = join(workspaceDir(), "runs", `${listed.shortId}.log`);
    await until(() => existsSync(logPath) && readFileSync(logPath, "utf8").includes(" runEnded "), 10_000, "运行日志未落盘");
    const shown = await cxb("complete", "show", "--log", listed.shortId);
    expectOk(shown);
    expect(shown.stdout).toContain("Run started");
    expect(shown.stdout).toContain("User: run in English");
    const started = mockLog().find((entry) => entry.method === "thread/start");
    expect(started?.params.developerInstructions).toContain("[cxb sub-agent rules v");
    expect(started?.params.developerInstructions).not.toMatch(chinese);
  }, TEST_LIMIT_MS);

  for (const legacy of [false, true]) test(`${legacy ? "legacy broker 互操作" : "inline CLI"} review 的 rm 便利停止并归档`, async () => {
    legacyReview = legacy;
    const first = await completedRun();
    const review = await startReview(first.threadId);
    expect(review.code).toBe(5);
    const pending = json(review.stdout);
    const runId = pending.pending?.[0]?.runId;
    expect(runId).toMatch(/^run-/);
    await until(() => existsSync(join(workspaceDir(), "runs", `${runId}.json`)), 10_000, "review 运行记录未落盘");
    let removed = await cxb("complete", "rm", "--json", first.shortId);
    const deferred = removed.code === 8;
    if (deferred) {
      // 停止确认后自动退订仍可能在途；生命周期门禁此时合法拒绝，等服务器屏障后再归档。
      expect(json(removed.stdout).blockers).toEqual([{ threadId: first.threadId, runId: null, reason: "reading" }]);
      const conn = await attach("complete");
      await conn.rpc.request("thread/read", { threadId: first.threadId, includeTurns: false }, { timeoutMs: 5000 });
      removed = await cxb("complete", "rm", "--json", first.shortId);
    }
    expect(removed.code, JSON.stringify(removed)).toBe(0);
    expect(json(removed.stdout)).toMatchObject({ mode: "archive", stopped: !deferred, archived: true, localIndex: "removed", recoverable: true });
    const record = JSON.parse(readFileSync(join(workspaceDir(), "runs", `${runId}.json`), "utf8"));
    const payload = record.payload ?? record;
    expect(payload.state).not.toBe("running");
    expect(payload.stopOutcome).toBe("confirmed");
    const log = mockLog();
    const interruptAt = log.findIndex((entry) => entry.kind === "request" && entry.method === "turn/interrupt");
    const archiveAt = log.findIndex((entry) => entry.kind === "request" && entry.method === "thread/archive");
    expect(interruptAt).toBeGreaterThanOrEqual(0);
    expect(log[interruptAt]!.params?.threadId).toBe(legacyReview ? "review-e2e" : first.threadId);
    expect(interruptAt).toBeLessThan(archiveAt);
    const threads = JSON.parse(readFileSync(join(workspaceDir(), "threads.json"), "utf8"));
    expect(Object.values((threads.payload ?? threads).threads ?? {}).some((entry: any) => entry.threadId === first.threadId)).toBe(false);
  }, TEST_LIMIT_MS);

  for (const legacy of [false, true]) test(`${legacy ? "legacy broker 关系闭包" : "inline CLI"} 失联审查阻止归档直到指定运行停止`, async () => {
    legacyReview = legacy;
    const parent = await completedRun();
    const started = await startReview(parent.threadId);
    expect(started.code).toBe(5);
    const waiting = json(started.stdout);
    const handle = { threadId: parent.threadId, shortId: parent.shortId };
    const childRunId = waiting.pending?.[0]?.runId;
    expect(childRunId).toMatch(/^run-/);
    await until(() => existsSync(join(workspaceDir(), "runs", `${childRunId}.json`)), 10_000, "review 运行记录未落盘");
    writeFileSync(join(sandbox, "busy.flag"), "失联后仍在运行\n", "utf8");
    const oldPid = brokerPid(); processes.add(oldPid); registerMockPids();
    expect(await reapTestProcess(oldPid, 10_000)).toBe("killed");

    await connection?.close();
    connection = null;
    // 用已发出但未结算的归档意图重现重启后的 outcomeUnknown；该意图要求 rm 跳过便利停止，直接走生命周期门禁。
    if (legacyReview) writeFileSync(join(workspaceDir(), "lifecycle.json"), JSON.stringify({ epoch: 1, revision: 1, payload: { records: {
      [handle.threadId]: { operationId: "seed-outcome-unknown", kind: "archive", threadId: handle.threadId,
        shortId: handle.shortId, preview: "", phase: "forwarded", attempts: [{ attempt: 1, settled: false, serverKind: "private", instance: null }],
        createdAt: Date.now(), updatedAt: Date.now() },
    } } }), "utf8");

    // inline 用 purge 直接验证阻塞门禁；原线程有归档意图时 stop 本身也被门禁拒绝。
    const refused = await cxb("lost-stop", "rm", "--json", ...(legacyReview ? [] : ["--purge"]), handle.shortId);
    expect(refused.code).toBe(8);
    const refusedJson = json(refused.stdout);
    expect(refusedJson.blockers).toEqual(expect.arrayContaining([expect.objectContaining({ runId: childRunId, reason: "lostUnconfirmed" })]));
    // inline 审查的阻塞项与 stop 提示都定位原线程。
    const blocker = refusedJson.blockers.find((b: any) => b.runId === childRunId);
    expect(blocker.threadId).toBe(legacyReview ? "review-e2e" : handle.threadId);
    expect(refused.stderr).toContain(`cxb stop ${blocker.threadId} --run ${childRunId}`);

    // 夹具按文件是否存在报告活跃；清空内容仍表示活跃，必须移除标记。
    unlinkSync(join(sandbox, "busy.flag"));
    const stopped = await cxb("lost-stop", "stop", "--json", blocker.threadId, "--run", childRunId);
    expect(stopped.code, JSON.stringify(stopped)).toBe(0);
    expect(json(stopped.stdout)).toMatchObject({ stopOutcome: "confirmed", runId: childRunId });
    const removed = await cxb("lost-stop", "rm", "--json", handle.shortId);
    expectOk(removed);
    expect(json(removed.stdout)).toMatchObject({ archived: true, localIndex: "removed", recoverable: true });
  }, TEST_LIMIT_MS);

  test("服务器不回包形成结果未知，list/watch 可见且写入口被拒，恢复后重试完成", async () => {
    const first = await completedRun("unknown");
    const pending = cxb("unknown", "rm", "--json", first.shortId);
    await until(() => mockLog().some((entry) => entry.kind === "request" && entry.method === "thread/archive"), 10_000, "归档请求未发出");
    const oldPid = brokerPid(); processes.add(oldPid); registerMockPids();
    expect(await reapTestProcess(oldPid, 10_000)).toBe("killed");
    writeFileSync(join(workspaceDir(), "lifecycle.json"), JSON.stringify({ epoch: 1, revision: 1, payload: { records: {
      [first.threadId]: { operationId: "shared-outcome-unknown", kind: "archive", threadId: first.threadId,
        shortId: first.shortId, preview: "", phase: "forwarded", attempts: [{ attempt: 1, settled: false, serverKind: "shared", instance: null }],
        createdAt: Date.now(), updatedAt: Date.now() },
    } } }), "utf8");
    const unknown = await pending;
    expect(unknown.code).toBe(6);
    expect(unknown.stderr).toMatch(/未按期回复|结果未知|outcomeUnknown/);
    const list = await cxb("unknown", "ls", "--json");
    expectOk(list);
    expect(JSON.stringify(json(list.stdout))).toMatch(/outcomeUnknown|待核实/);
    const write = await cxb("unknown", "run", "--resume", first.shortId, "--json", "生命周期门禁期间写入");
    expect(write.code).toBe(8);
    release("archive.release");
    const retried = await cxb("unknown", "rm", "--json", first.shortId);
    expectOk(retried);
    expect(json(retried.stdout)).toMatchObject({ mode: "archive", recoverable: true });
  }, TEST_LIMIT_MS);

  test("broker 重启后结果未知显示待核实，短 ID 重试归档完成", async () => {
    const first = await completedRun("restart-unknown");
    const pending = cxb("restart-unknown", "rm", "--json", first.shortId);
    await until(() => mockLog().some((entry) => entry.kind === "request" && entry.method === "thread/archive"), 10_000, "归档请求未发出");
    const pid = brokerPid(); processes.add(pid); registerMockPids();
    expect(await reapTestProcess(pid, 10_000)).toBe("killed");
    const unknown = await pending;
    expect(unknown.code).toBe(6);
    writeFileSync(join(workspaceDir(), "lifecycle.json"), JSON.stringify({ epoch: 1, revision: 1, payload: { records: {
      [first.threadId]: { operationId: "restart-outcome-unknown", kind: "archive", threadId: first.threadId,
        shortId: first.shortId, preview: "", phase: "forwarded", attempts: [{ attempt: 1, settled: false, serverKind: "shared", instance: null }],
        createdAt: Date.now(), updatedAt: Date.now() },
    } } }), "utf8");
    const listed = await cxb("restart-unknown", "ls", "--json");
    expectOk(listed);
    const listedJson = json(listed.stdout);
    expect(listedJson.items.find((item: any) => item.threadId === first.threadId)?.lifecycle?.phase).toBe("outcomeUnknown");
    const shown = await cxb("restart-unknown", "show", "--json", first.shortId);
    expectOk(shown);
    expect(shown.stderr).toContain("归档待核实");
    release("archive.release");
    const retried = await cxb("restart-unknown", "rm", "--json", first.shortId);
    expectOk(retried);
    expect(json(retried.stdout)).toMatchObject({ mode: "archive", recoverable: true });
  }, TEST_LIMIT_MS);

  test("rm --purge 一次完成本地和服务器删除，不存在已删除，-32601 保留本地删除结果", async () => {
    writeFileSync(deleteModeFile, "missing\n", "utf8");
    const missing = await completedRun("purge");
    release("delete.release");
    const purged = await cxb("purge", "rm", "--purge", "--json", missing.shortId);
    expectOk(purged);
    const missingOut = json(purged.stdout);
    expect(missingOut).toMatchObject({ mode: "purge", recoverable: false });
    expect(missingOut.operationId).toMatch(/^op|.+/);
    expect([...missingOut.deleted, ...(missingOut.alreadyDeleted ?? [])]).toContain("server-thread");

    writeFileSync(deleteModeFile, "unsupported\n", "utf8");
    const unsupported = await completedRun("purge");
    const failed = await cxb("purge", "rm", "--purge", "--json", unsupported.shortId);
    expect(failed.code).toBe(1);
    const failedOut = json(failed.stdout);
    expect(failedOut.failed).toEqual(expect.arrayContaining([expect.objectContaining({ path: "server-thread" })]));
    expect(failedOut.deleted.some((item: string) => item.startsWith("runs/") || item === "threads.json")).toBe(true);
  }, TEST_LIMIT_MS);
});

/** legacy 用例直接模拟其他 broker 客户端；CLI 生产请求仍始终为 inline。 */
async function startReview(parent?: string): Promise<{ code: number | null; stdout: string }> {
  if (!legacyReview) return cxb("complete", "review", ...(parent ? ["--resume", parent] : []), "--json", "请审查");
  const conn = await attach("complete");
  conn.rpc.onAnyRequest(() => NO_RESPONSE);
  if (!parent) parent = (await conn.rpc.request<any>("thread/start", { sandbox: "read-only", approvalPolicy: "never" }, { timeoutMs: 5000 })).thread.id;
  const run = await conn.rpc.request<any>("review/start", { threadId: parent, delivery: "detached", target: { type: "uncommittedChanges" } }, { timeoutMs: 5000 });
  await conn.rpc.request("broker/threads/detach", { threadId: parent, runId: run.runId, policy: "never" }, { timeoutMs: 5000 });
  let pending: any[] = [];
  await untilAsync(async () => {
    pending = (await conn.rpc.request<any>("broker/inbox/list", { threadId: run.reviewThreadId }, { timeoutMs: 5000 })).items;
    return pending.length > 0;
  }, 10_000);
  return { code: 5, stdout: JSON.stringify({ threadId: parent, status: "waiting", pending }) };
}
