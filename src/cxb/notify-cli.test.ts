import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { parseArgv } from "./args";
import type { BrokerConnection, ThreadSummary } from "./contracts";
import type { CommandContext } from "./main";
import { createOutput, type Cleanup } from "./output";
import { createRunHandler } from "./run";
import { FakeRpc, runResult } from "./test-fixtures/run-fakes";
import { CLEANUP_BUDGET, fakeServerRequests, RunHarness } from "./test-fixtures/run-harness";
import type { UserConfig } from "./user-config";
import { NOTIFY_REASONS, resolveNotify, validNotifyEndpoint, validNotifyToken } from "./notify-target";
import { wait } from "./wait";
import { show } from "./show";

const TOKEN = "cxb-test-token-0123456789abcdef";
const ENDPOINT = process.platform === "win32" ? "\\\\.\\pipe\\cxb-notify-test" : join("/tmp", "cxb-notify-test.sock");

let h: RunHarness;
beforeEach(() => { h = new RunHarness(); });
afterEach(async () => { await h.cleanup(); }, CLEANUP_BUDGET);

function restoreEnv(before: { socket: string | undefined; token: string | undefined }) {
  if (before.socket === undefined) delete process.env.CLAUDE_CODE_MESSAGING_SOCKET; else process.env.CLAUDE_CODE_MESSAGING_SOCKET = before.socket;
  if (before.token === undefined) delete process.env.CLAUDE_CODE_MESSAGING_TOKEN; else process.env.CLAUDE_CODE_MESSAGING_TOKEN = before.token;
}

function messagingEnv(socket: string | null = ENDPOINT, token: string | null = TOKEN) {
  const before = { socket: process.env.CLAUDE_CODE_MESSAGING_SOCKET, token: process.env.CLAUDE_CODE_MESSAGING_TOKEN };
  if (socket === null) delete process.env.CLAUDE_CODE_MESSAGING_SOCKET; else process.env.CLAUDE_CODE_MESSAGING_SOCKET = socket;
  if (token === null) delete process.env.CLAUDE_CODE_MESSAGING_TOKEN; else process.env.CLAUDE_CODE_MESSAGING_TOKEN = token;
  return () => restoreEnv(before);
}

function userConfig(value: "on" | "off"): UserConfig {
  return { path: "测试配置", values: { notify: value }, unknownKeys: [] };
}

function connection(fake: FakeRpc): BrokerConnection {
  return { rpc: fake.rpc, handshake: { userAgent: "测试", brokerVersion: "0.1.0", protocolVersion: 1, epoch: 1, server: { kind: "private" } },
    launched: false, close: async () => {} };
}

function runUnit(args: string[], notify: "on" | "off") {
  const fake = new FakeRpc();
  const conn = connection(fake);
  const capture = h.capture();
  const callbacks = new Set<Cleanup>();
  h.disposers.push(async () => { await Promise.all([...callbacks].map((callback) => callback())); });
  h.disposers.push(() => { expect(fake.notificationErrors).toEqual([]); });
  const parsed = parseArgv(args);
  const out = createOutput({ command: "run", json: parsed.globals.json, verbose: parsed.globals.verbose, stdout: capture.output, stderr: capture.diagnostic });
  const ctx: CommandContext = { parsed, out, workspace: h.workspace, userConfig: userConfig(notify), connect: async () => conn,
    registerCleanup(callback) { callbacks.add(callback); return () => { callbacks.delete(callback); }; } };
  fake.handle = (method, params) => {
    if (method === "config/read") return { config: { mcp_servers: {} } };
    if (method === "broker/runs/modelSummaries") return { runs: [] };
    if (method === "model/list") return { data: [{ id: "mock-model", isDefault: true, upgrade: null,
      supportedReasoningEfforts: [{ reasoningEffort: "high" }] }], nextCursor: null };
    if (method === "thread/start") return { thread: { id: "thread-test" } };
    if (method === "broker/threads/annotate") return { shortId: "abcd1234" };
    if (method === "thread/goal/get") return { goal: null };
    if (method === "turn/start") { fake.emit("broker/run/started", { threadId: "thread-test", runId: "run-test" }); return { runId: "run-test" }; }
    if (method === "broker/threads/detach") return { outcome: "detached", turnId: "turn-test", pending: [],
      ...(params.notify?.endpoint ? { notify: "registered" } : { notify: params.notify?.state }) };
    if (method === "broker/threads/watch") return { run: runResult({ runId: "run-test", threadId: "thread-test", shortId: "abcd1234" }) };
    if (method === "broker/health") return { survivesParentJob: true };
    return {};
  };
  return { fake, ctx, out, output: capture.value };
}

async function invokeRun(unit: ReturnType<typeof runUnit>) {
  const code = await createRunHandler(fakeServerRequests())(unit.ctx);
  await unit.out.flush();
  return { code, ...unit.output() };
}

test("推送目标解析：关、缺变量、非法形状与有效目标", () => {
  const restore = messagingEnv(ENDPOINT, TOKEN);
  try {
    expect(resolveNotify({ notify: "off" })).toEqual({ state: "off", reason: NOTIFY_REASONS.off });
    expect(resolveNotify({ notify: "on" }, {})).toEqual({ state: "unavailable", reason: NOTIFY_REASONS.missingSocket });
    expect(resolveNotify({ notify: "on" }, { CLAUDE_CODE_MESSAGING_SOCKET: ENDPOINT })).toEqual({ state: "unavailable", reason: NOTIFY_REASONS.missingToken });
    expect(resolveNotify({ notify: "on" }, { CLAUDE_CODE_MESSAGING_SOCKET: "bad-endpoint", CLAUDE_CODE_MESSAGING_TOKEN: TOKEN }))
      .toEqual({ state: "unavailable", reason: NOTIFY_REASONS.badEndpoint });
    expect(resolveNotify({ notify: "on" }, { CLAUDE_CODE_MESSAGING_SOCKET: ENDPOINT, CLAUDE_CODE_MESSAGING_TOKEN: "bad\ntoken" }))
      .toEqual({ state: "unavailable", reason: NOTIFY_REASONS.badToken });
    expect(resolveNotify({ notify: "on" }, { CLAUDE_CODE_MESSAGING_SOCKET: ENDPOINT, CLAUDE_CODE_MESSAGING_TOKEN: TOKEN })).toEqual({ endpoint: ENDPOINT, token: TOKEN });
  } finally { restore(); }
});

test("推送地址与令牌形状按边界校验", () => {
  expect(validNotifyEndpoint(`\\\\.\\pipe\\${"x".repeat(247)}`, "win32")).toBe(true);
  expect(validNotifyEndpoint(`\\\\.\\pipe\\${"x".repeat(248)}`, "win32")).toBe(false);
  expect(validNotifyEndpoint("pipe\\cxb", "win32")).toBe(false);
  expect(validNotifyEndpoint("\\\\.\\pipe\\bad\nendpoint", "win32")).toBe(false);
  expect(validNotifyEndpoint(`/${"x".repeat(106)}`, "linux")).toBe(true);
  expect(validNotifyEndpoint(`/${"x".repeat(107)}`, "linux")).toBe(false);
  expect(validNotifyEndpoint(`/${"x".repeat(102)}`, "darwin")).toBe(true);
  expect(validNotifyEndpoint(`/${"x".repeat(103)}`, "darwin")).toBe(false);
  expect(validNotifyEndpoint("relative.sock", "linux")).toBe(false);
  expect(validNotifyEndpoint("/bad\u0000endpoint", "linux")).toBe(false);
  expect(validNotifyToken("x")).toBe(true);
  expect(validNotifyToken("x".repeat(4096))).toBe(true);
  expect(validNotifyToken("x".repeat(4097))).toBe(false);
  expect(validNotifyToken("bad\ttoken")).toBe(false);
});

test("detach 开关关闭仍只登记状态，JSON 标 off，文本保持基线", async () => {
  const restore = messagingEnv();
  try {
    const unit = runUnit(["run", "任务", "--detach", "--json"], "off");
    const result = await invokeRun(unit);
    expect(result.code).toBe(0);
    const detach = unit.fake.calls.find((call) => call.method === "broker/threads/detach");
    expect(detach?.params.notify).toEqual({ state: "off", reason: NOTIFY_REASONS.off });
    const payload = JSON.parse(result.stdout);
    expect(payload).toMatchObject({ threadId: "thread-test", shortId: "abcd1234", runId: "run-test", status: "running", notify: "off" });
    expect(payload).not.toHaveProperty("notifyReason");
    expect(result.stderr).not.toContain("推送：");

    const plainUnit = runUnit(["run", "任务", "--detach"], "off");
    const plain = await invokeRun(plainUnit);
    expect(plain.code).toBe(0);
    expect(plain.stdout).toBe("thread-test abcd1234 run-test 运行中\n");
    expect(plain.stderr).not.toContain("推送：");
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

for (const missing of ["socket", "token"] as const) test(`detach 缺少 ${missing} 不登记目标，退出码不变`, async () => {
  const restore = messagingEnv(missing === "socket" ? null : ENDPOINT, missing === "token" ? null : TOKEN);
  try {
    const unit = runUnit(["run", "任务", "--detach", "--json"], "on");
    const result = await invokeRun(unit);
    expect(result.code).toBe(0);
    const reason = missing === "socket" ? NOTIFY_REASONS.missingSocket : NOTIFY_REASONS.missingToken;
    const notify = unit.fake.calls.find((call) => call.method === "broker/threads/detach")?.params.notify;
    expect(notify).toEqual({ state: "unavailable", reason });
    expect(notify).not.toHaveProperty("endpoint");
    expect(notify).not.toHaveProperty("token");
    expect(JSON.parse(result.stdout)).toMatchObject({ notify: "unavailable", notifyReason: reason });
  } finally { restore(); }
});

test("detach 目标有效且 broker 回显时参数带目标，输出不带令牌", async () => {
  const restore = messagingEnv();
  try {
    const unit = runUnit(["run", "任务", "--detach", "--json", "-v"], "on");
    const result = await invokeRun(unit);
    expect(result.code).toBe(0);
    // 主动 detach 不展示已有待答，要由 broker 推送。
    expect(unit.fake.calls.find((call) => call.method === "broker/threads/detach")?.params)
      .toMatchObject({ notify: { endpoint: ENDPOINT, token: TOKEN }, pendingShown: false });
    expect(JSON.parse(result.stdout)).toMatchObject({ notify: "registered" });
    expect(result.stderr).toContain("推送：已登记");
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

test("detach broker 不回显时记为不支持推送且不泄露令牌", async () => {
  const restore = messagingEnv();
  try {
    const unit = runUnit(["run", "任务", "--detach", "--json"], "on");
    const original = unit.fake.handle;
    unit.fake.handle = (method, params) => method === "broker/threads/detach"
      ? { outcome: "detached", turnId: "turn-test", pending: [] }
      : original(method, params);
    const result = await invokeRun(unit);
    expect(result.code).toBe(0);
    expect(JSON.parse(result.stdout)).toMatchObject({ notify: "unavailable", notifyReason: NOTIFY_REASONS.brokerUnsupported });
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

test("前台运行不登记推送，所有 RPC 参数都不带通知字段", async () => {
  const restore = messagingEnv();
  try {
    const unit = runUnit(["run", "任务", "--json"], "on");
    const result = await invokeRun(unit);
    expect(result.code).toBe(0);
    expect(unit.fake.calls.some((call) => call.method === "broker/threads/detach" || call.method === "broker/notify/register")).toBe(false);
    for (const call of unit.fake.calls) expect(JSON.stringify(call.params ?? {})).not.toContain("notify");
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

test("待答交接登记推送，退出五 JSON 不含令牌", async () => {
  const restore = messagingEnv();
  try {
    const unit = runUnit(["run", "任务", "--json"], "on");
    const original = unit.fake.handle;
    unit.fake.handle = async (method, params) => {
      if (method === "turn/start") {
        unit.fake.emit("broker/run/started", { threadId: "thread-test", runId: "run-test" });
        await unit.fake.serverRequest("item/tool/requestUserInput", { threadId: "thread-test", turnId: "turn-test",
          itemId: "ask-1", questions: [{ id: "q1", header: "选择", question: "选哪个？", isOther: false, isSecret: false, options: null }] }, "ask-1");
        return { runId: "run-test" };
      }
      if (method === "broker/threads/watch" && unit.fake.calls.some((call) => call.method === "turn/start")) {
        return { run: runResult({ runId: "run-test", threadId: "thread-test", shortId: "abcd1234", state: "running", status: null, endedAt: null }) };
      }
      return original(method, params);
    };
    const result = await invokeRun(unit);
    expect(result.code).toBe(5);
    // 退出 5 会展示已有待答，不用再推。
    expect(unit.fake.calls.find((call) => call.method === "broker/threads/detach")?.params)
      .toMatchObject({ notify: { endpoint: ENDPOINT, token: TOKEN }, pendingShown: true });
    expect(JSON.parse(result.stdout)).toMatchObject({ status: "waiting", notify: "registered" });
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

function threadSummary(): ThreadSummary {
  return { threadId: "thread-test", shortId: "abcd1234", state: "running", owner: "broker", turnId: "turn-test", goalActive: false,
    pendingCount: 0, lastRunId: "run-test", updatedAt: 1, model: null, preview: null, cwd: null, meta: null };
}

function waitUnit(args: string[], notify: "on" | "off", firstRunning = true) {
  const fake = new FakeRpc();
  const conn = connection(fake);
  const capture = h.capture();
  const callbacks = new Set<Cleanup>();
  const parsed = parseArgv(args);
  const out = createOutput({ command: "wait", json: parsed.globals.json, verbose: parsed.globals.verbose, stdout: capture.output, stderr: capture.diagnostic });
  const ctx: CommandContext = { parsed, out, workspace: h.workspace, userConfig: userConfig(notify), connect: async () => conn,
    registerCleanup(callback) { callbacks.add(callback); return () => { callbacks.delete(callback); }; } };
  let watches = 0;
  fake.handle = (method) => {
    if (method === "broker/threads/list") return { threads: [threadSummary()] };
    if (method === "broker/notify/register") return { notify: "registered" };
    if (method === "broker/threads/watch") {
      watches++;
      const running = firstRunning && watches === 1;
      return { thread: threadSummary(), pending: [], revision: 0,
        run: running
          ? runResult({ runId: "run-test", threadId: "thread-test", shortId: "abcd1234", state: "running", status: null, endedAt: null })
          : runResult({ runId: "run-test", threadId: "thread-test", shortId: "abcd1234" }) };
    }
    if (method === "broker/inbox/wait") return { event: "resolved", item: { kind: "question" } };
    return {};
  };
  return { fake, ctx, out, output: capture.value };
}

async function invokeWait(unit: ReturnType<typeof waitUnit>) {
  const code = await wait(unit.ctx);
  await unit.out.flush();
  return { code, ...unit.output() };
}

test("线程等待开启时登记推送，关闭时不登记", async () => {
  const restore = messagingEnv();
  try {
    const on = waitUnit(["wait", "abcd1234", "--json"], "on");
    const onResult = await invokeWait(on);
    expect(onResult.code).toBe(0);
    const register = on.fake.calls.find((call) => call.method === "broker/notify/register");
    expect(register?.params).toEqual({ threadId: "thread-test", runId: "run-test", endpoint: ENDPOINT, token: TOKEN });
    expect(JSON.parse(onResult.stdout)).toMatchObject({ notify: "registered" });
    expect(onResult.stdout).not.toContain(TOKEN);
    expect(onResult.stderr).not.toContain(TOKEN);

    const off = waitUnit(["wait", "abcd1234", "--json"], "off");
    const offResult = await invokeWait(off);
    expect(offResult.code).toBe(0);
    expect(off.fake.calls.some((call) => call.method === "broker/notify/register")).toBe(false);
    expect(JSON.parse(offResult.stdout)).toMatchObject({ notify: "off" });
  } finally { restore(); }
});

test("线程等待 broker 不支持登记时记不可用且不泄露令牌", async () => {
  const restore = messagingEnv();
  try {
    const unit = waitUnit(["wait", "abcd1234", "--json"], "on");
    const original = unit.fake.handle;
    unit.fake.handle = (method, params) => method === "broker/notify/register" ? {} : original(method, params);
    const result = await invokeWait(unit);
    expect(result.code).toBe(0);
    expect(JSON.parse(result.stdout)).toMatchObject({ notify: "unavailable", notifyReason: NOTIFY_REASONS.brokerUnsupported });
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

test("线程等待发现运行已结束时不登记", async () => {
  const restore = messagingEnv();
  try {
    const unit = waitUnit(["wait", "abcd1234", "--json"], "on", false);
    const result = await invokeWait(unit);
    expect(result.code).toBe(0);
    expect(unit.fake.calls.some((call) => call.method === "broker/notify/register")).toBe(false);
    expect(JSON.parse(result.stdout)).toMatchObject({ alreadyDone: true, notify: "ended" });
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

test("事项等待不登记推送", async () => {
  const restore = messagingEnv();
  try {
    const unit = waitUnit(["wait", "qu_test", "--json"], "on");
    const result = await invokeWait(unit);
    expect(result.code).toBe(0);
    expect(unit.fake.calls.some((call) => call.method === "broker/notify/register")).toBe(false);
    expect(result.stdout).not.toContain(TOKEN);
    expect(result.stderr).not.toContain(TOKEN);
  } finally { restore(); }
});

function writeThreadFiles(notify: NonNullable<Parameters<typeof runResult>[0]>["notify"]) {
  writeFileSync(join(h.workspace.workspaceDir, "threads.json"), JSON.stringify({ payload: { threads: {
    abcd1234: { threadId: "thread-test", shortId: "abcd1234", updatedAt: 1000, lastRunId: "run-test", model: null },
  } } }));
  const run = runResult({ runId: "run-test", threadId: "thread-test", shortId: "abcd1234", notify });
  const dir = join(h.workspace.workspaceDir, "runs");
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "run-test.json"), JSON.stringify({ epoch: 1, revision: 1, payload: run }));
}

function showUnit() {
  const fake = new FakeRpc();
  const conn = connection(fake);
  const capture = h.capture();
  const callbacks = new Set<Cleanup>();
  const parsed = parseArgv(["show", "abcd1234", "--json"]);
  const out = createOutput({ command: "show", json: true, verbose: false, stdout: capture.output, stderr: capture.diagnostic });
  const ctx: CommandContext = { parsed, out, workspace: h.workspace, connect: async () => conn,
    registerCleanup(callback) { callbacks.add(callback); return () => { callbacks.delete(callback); }; } };
  fake.handle = (method) => {
    if (method === "broker/runs/modelSummaries") return { runs: [] };
    return {};
  };
  return { fake, ctx, out, output: capture.value };
}

test("show 文本与 JSON 显示推送状态，不显示令牌", async () => {
  const cases = [
    { notify: { state: "registered" }, text: "推送：已登记", reason: undefined },
    { notify: { state: "sent", lastEvent: "ended" }, text: "推送：已投出（结束）", reason: undefined },
    { notify: { state: "failed", reason: "连接超时" }, text: "推送：失败（连接超时）", reason: "连接超时" },
    { notify: { state: "dropped" }, text: "推送：已丢弃（broker 重启）", reason: undefined },
    { notify: { state: "registered", armed: false, reason: "wait 已接收" }, text: "推送：未推送（wait 已接收）", reason: "wait 已接收" },
  ] as const;
  for (const item of cases) {
    writeThreadFiles(item.notify);
    const unit = showUnit();
    const code = await show(unit.ctx);
    await unit.out.flush();
    expect(code).toBe(0);
    const output = unit.output();
    const payload = JSON.parse(output.stdout);
    expect(payload.notify).toBe(item.notify.state);
    if (item.reason) expect(payload.notifyReason).toBe(item.reason);
    else expect(payload).not.toHaveProperty("notifyReason");
    expect(output.stderr).toContain(item.text);
    expect(output.stdout).not.toContain(TOKEN);
    expect(output.stderr).not.toContain(TOKEN);
  }
});
