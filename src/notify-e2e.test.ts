// 主动推送端到端黑盒：真 broker、CLI 入口、模拟 codex 与假会话信箱。
import { afterEach, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { BROKER_BIN, removeDirWithRetry, waitForSocket, writeMockCodexScript } from "./test-support/broker-harness";
import { FakeInboxServer, type FakeInboxConnection } from "./test-support/fake-inbox-server";
import { homeEnv } from "./test-support/platform-fixtures";
import { killProcessGroup, killSpawnedProcess } from "./test-support/process-identity";
import { brokerVersionOf, connectBroker } from "./cxb/broker-conn";
import type { BrokerConnection, InboxItem } from "./cxb/contracts";
import { Processes, bounded, until, type Ran } from "./cxb/test-fixtures/main-test-support";
import { resolveWorkspace } from "./cxb/workspace";

const MAIN = join(import.meta.dir, "cxb", "main.ts");
const MOCK = join(import.meta.dir, "cxb", "test-fixtures", "e2e-codex.ts");
const TOKEN = "cxb-test-token-0123456789abcdef";
const PARENT = "thread-e2e";
const PARENT_TURN = "turn-001";
const TEST_TIMEOUT = 70_000;
const FAILURE_REASONS = ["地址无效", "信箱不存在", "连接被拒", "连接超时", "写入失败", "写入超时", "平台不支持"];
const TMP_ROOT = tmpdir();

mkdirSync(TMP_ROOT, { recursive: true });

function tempDir(): string {
  return mkdtempSync(join(TMP_ROOT, "cxb-notify-"));
}

function parseFrame(connection: FakeInboxConnection): { auth: any; body: any; text: string } {
  expect(connection.ended).toBe(true);
  expect(connection.lines).toHaveLength(2);
  const auth = JSON.parse(connection.lines[0]!);
  const body = JSON.parse(connection.lines[1]!);
  expect(auth).toEqual({ type: "auth", token: TOKEN });
  expect(body.type).toBe("user");
  expect(body.message?.role).toBe("user");
  expect(typeof body.message?.content).toBe("string");
  return { auth, body, text: body.message.content };
}

function jsonOf(result: Ran): any {
  return JSON.parse(result.stdout.trim());
}

function mockEntries(dir: string): any[] {
  const path = join(dir, "mock.log");
  if (!existsSync(path)) return [];
  return readFileSync(path, "utf8").split(/\r?\n/).filter(Boolean).map((line) => JSON.parse(line));
}

function filesContaining(root: string, needle: string): string[] {
  const hits: string[] = [];
  const missing = (error: unknown) => typeof error === "object" && error !== null && (error as { code?: string }).code === "ENOENT";
  const visit = (path: string) => {
    let info;
    try { info = statSync(path); } catch (error) {
      if (missing(error)) return;
      throw error;
    }
    if (info.isDirectory()) {
      let entries: string[];
      try { entries = readdirSync(path); } catch (error) {
        if (missing(error)) return;
        throw error;
      }
      for (const entry of entries) visit(join(path, entry));
      return;
    }
    if (!info.isFile()) return;
    let bytes: Buffer;
    try { bytes = readFileSync(path); } catch (error) {
      if (missing(error)) return;
      throw error;
    }
    if (bytes.includes(needle)) hits.push(path);
  };
  if (existsSync(root)) visit(root);
  return hits;
}

function endpointNeedles(endpoint: string): string[] {
  return [...new Set([
    endpoint,
    endpoint.replaceAll("\\", "/"),
    JSON.stringify(endpoint).slice(1, -1),
  ])];
}

interface CliChild {
  child: ChildProcess;
  done: Promise<Ran>;
  stdout: () => string;
  stderr: () => string;
}

class NotifyHarness {
  readonly dir: string;
  readonly ws: string;
  readonly mockDir: string;
  readonly cxbHome: string;
  env: NodeJS.ProcessEnv;
  readonly endpoint: string;
  readonly inbox: FakeInboxServer | null;
  readonly processes = new Processes();
  readonly outputs: Array<{ label: string; stdout: string; stderr: string }> = [];
  readonly launched: CliChild[] = [];
  connection: BrokerConnection | null = null;
  broker: ChildProcess | null = null;
  brokerDone: Promise<void> | null = null;
  brokerStdout = "";
  brokerStderr = "";

  private constructor(dir: string, env: NodeJS.ProcessEnv, endpoint: string, inbox: FakeInboxServer | null) {
    this.dir = dir;
    this.ws = join(dir, "ws");
    this.mockDir = join(dir, "mock");
    this.cxbHome = join(dir, "cxb-home");
    this.env = env;
    this.endpoint = endpoint;
    this.inbox = inbox;
  }

  static async create(opts: {
    scenario: string;
    notify?: "on" | "off";
    token?: string | null;
    listen?: boolean;
    subagents?: boolean;
  }): Promise<NotifyHarness> {
    const dir = tempDir();
    for (const sub of ["profile", "cxb-home", "codex-home", "mock", "ws"]) mkdirSync(join(dir, sub));
    writeMockCodexScript(join(dir, "mock"), readFileSync(MOCK, "utf8"));
    const inbox = opts.listen === false ? null : await FakeInboxServer.listen(dir);
    const endpoint = inbox?.endpoint ?? FakeInboxServer.endpointFor(dir);
    writeFileSync(join(dir, "cxb-home", "config.json"), `${JSON.stringify({ notify: opts.notify ?? "on" }, null, 2)}\n`, "utf8");

    const inheritedPath = process.env.PATH ?? process.env.Path ?? "";
    const env: NodeJS.ProcessEnv = {};
    for (const [key, value] of Object.entries(process.env)) {
      const upper = key.toUpperCase();
      if (upper === "PATH" || value === undefined) continue;
      if (["CXB_HOME", "CODEX_HOME", "HOME", "USERPROFILE", "CXB_SERVER", "CXB_SERVER_SOCKET", "RUST_LOG", "CXB_LOG",
        "CLAUDE_CODE_MESSAGING_SOCKET", "CLAUDE_CODE_MESSAGING_TOKEN"].includes(upper) || upper.startsWith("MOCK_")) continue;
      env[key] = value;
    }
    Object.assign(env, {
      PATH: `${join(dir, "mock")}${process.platform === "win32" ? ";" : ":"}${inheritedPath}`,
      ...homeEnv(join(dir, "profile")),
      CXB_HOME: join(dir, "cxb-home"),
      CODEX_HOME: join(dir, "codex-home"),
      CXB_BROKER_BIN: BROKER_BIN,
      CXB_SERVER: "private",
      TEMP: TMP_ROOT,
      TMP: TMP_ROOT,
      // broker 的日志开关是 CXB_LOG；RUST_LOG 只为兼容其他 Rust 组件保留。
      RUST_LOG: "trace",
      CXB_LOG: "trace",
      MOCK_E2E_SCENARIO: opts.scenario,
      MOCK_E2E_LOG: join(dir, "mock.log"),
      MOCK_SUBAGENTS: JSON.stringify({ enabled: opts.subagents !== false }),
      MOCK_STATUS_READ: JSON.stringify({ historyMode: "paged" }),
      CLAUDE_CODE_MESSAGING_SOCKET: endpoint,
    });
    if (opts.token !== null) env.CLAUDE_CODE_MESSAGING_TOKEN = opts.token ?? TOKEN;
    const harness = new NotifyHarness(dir, env, endpoint, inbox);
    await harness.startBroker();
    return harness;
  }

  workspace() {
    return resolveWorkspace(this.ws, this.env);
  }

  async startBroker(): Promise<void> {
    const workspace = this.workspace();
    const child = spawn(BROKER_BIN, ["serve", "--endpoint", workspace.endpoint, "--cwd", workspace.root, "--idle-timeout", "60000"], {
      cwd: workspace.root,
      env: this.env,
      windowsHide: true,
      detached: process.platform !== "win32",
      stdio: ["ignore", "pipe", "pipe"],
    });
    this.broker = child;
    child.stdout!.on("data", (chunk: Buffer) => { this.brokerStdout += chunk.toString("utf8"); });
    child.stderr!.on("data", (chunk: Buffer) => { this.brokerStderr += chunk.toString("utf8"); });
    this.brokerDone = new Promise<void>((resolvePromise, reject) => {
      child.once("close", () => resolvePromise());
      child.once("error", reject);
    });
    void this.brokerDone.catch(() => {});
    await waitForSocket(workspace.pipePath, 10_000);
    this.connection = await connectBroker({
      workspace,
      brokerBin: BROKER_BIN,
      expectedBrokerVersion: await brokerVersionOf(BROKER_BIN),
      timeoutMs: 15_000,
      env: this.env,
    });
    expect(this.connection.launched).toBe(false);
  }

  async shutdownBroker(): Promise<void> {
    if (this.connection) {
      try { await bounded(this.connection.rpc.request("broker/shutdown", {}, { timeoutMs: 5000 }), 6500, "关闭 broker 超时"); }
      catch { /* 清理阶段继续强杀 */ }
      try { await this.connection.close(); } catch { /* 已断开 */ }
      this.connection = null;
    }
    if (this.broker && this.broker.exitCode === null && this.broker.signalCode === null) killSpawnedProcess(this.broker);
    if (this.brokerDone) await bounded(this.brokerDone, 10_000, "broker 退出超时");
    this.broker = null;
  }

  async killBroker(): Promise<void> {
    try { await this.connection?.close(); } catch { /* 已断开 */ }
    this.connection = null;
    if (this.broker && this.broker.exitCode === null && this.broker.signalCode === null) {
      if (process.platform === "win32") this.broker.kill("SIGKILL");
      else if (this.broker.pid) killProcessGroup(this.broker.pid);
    }
    if (this.brokerDone) await bounded(this.brokerDone, 10_000, "强杀 broker 超时");
    this.broker = null;
  }

  cliEnv(overrides?: { without?: string[]; values?: NodeJS.ProcessEnv }): NodeJS.ProcessEnv {
    const env: NodeJS.ProcessEnv = { ...this.env, ...(overrides?.values ?? {}) };
    for (const key of overrides?.without ?? []) delete env[key];
    return env;
  }

  async cli(args: string[], opts?: { timeoutMs?: number; without?: string[]; values?: NodeJS.ProcessEnv }): Promise<Ran> {
    const result = await this.processes.run(process.execPath, [MAIN, ...args], {
      cwd: this.dir,
      env: this.cliEnv(opts),
      limitMs: opts?.timeoutMs ?? 30_000,
    });
    this.outputs.push({ label: args.join(" "), stdout: result.stdout, stderr: result.stderr });
    return result;
  }

  launchCli(args: string[], opts?: { without?: string[]; values?: NodeJS.ProcessEnv }): CliChild {
    const child = spawn(process.execPath, [MAIN, ...args], {
      cwd: this.dir,
      env: this.cliEnv(opts),
      windowsHide: true,
      detached: process.platform !== "win32",
      stdio: ["ignore", "pipe", "pipe"],
    });
    const stdout: Buffer[] = [];
    const stderr: Buffer[] = [];
    child.stdout!.on("data", (chunk: Buffer) => stdout.push(chunk));
    child.stderr!.on("data", (chunk: Buffer) => stderr.push(chunk));
    const done = new Promise<Ran>((resolvePromise) => {
      child.once("close", (code) => resolvePromise({
        code,
        stdout: Buffer.concat(stdout).toString("utf8"),
        stderr: Buffer.concat(stderr).toString("utf8"),
      }));
    });
    void done.then((result) => this.outputs.push({ label: args.join(" "), stdout: result.stdout, stderr: result.stderr }));
    const launched = { child, done, stdout: () => Buffer.concat(stdout).toString("utf8"), stderr: () => Buffer.concat(stderr).toString("utf8") };
    this.launched.push(launched);
    return launched;
  }

  async rpc<T = any>(method: string, params: object = {}): Promise<T> {
    if (!this.connection) throw new Error("broker 连接未建立");
    return this.connection.rpc.request<T>(method, params, { timeoutMs: 10_000 });
  }

  async pendingItems(includeClosed = false): Promise<InboxItem[]> {
    return (await this.rpc<{ items: InboxItem[] }>("broker/inbox/list", { includeClosed })).items;
  }

  async injectApproval(threadId: string, turnId: string, itemId: string, requestId: string): Promise<void> {
    await this.rpc("fixture/inject", {
      threadId,
      kind: "request",
      requestId,
      payload: {
        method: "item/commandExecution/requestApproval",
        params: { turnId, itemId, command: `echo ${itemId}`, cwd: "D:\\" },
      },
    });
  }

  async completeParentTurn(text = "完成"): Promise<void> {
    await this.rpc("fixture/inject", {
      threadId: PARENT,
      kind: "notification",
      payload: {
        method: "turn/completed",
        params: {
          turn: {
            id: PARENT_TURN,
            items: [{ type: "agentMessage", id: "final-1", text, phase: "final_answer" }],
            itemsView: "full",
            status: "completed",
            error: null,
          },
        },
      },
    });
  }

  async waitConnections(count: number, timeoutMs = 10_000): Promise<void> {
    if (!this.inbox) throw new Error("假信箱未监听");
    await until(() => this.inbox!.connections.length >= count
      && this.inbox!.connections.slice(0, count).every((connection) => connection.ended), timeoutMs, `假信箱连接数未达到 ${count}`);
  }

  async watchRun(threadId = PARENT): Promise<any> {
    return (await this.rpc<any>("broker/threads/watch", { threadId })).run;
  }

  // broker 账本写入异步排队；强杀前必须等登记落盘，否则测到的是崩溃丢账而不是重启 dropped。
  async waitRunPersisted(runId: string, shortId: string): Promise<void> {
    const workspaceDir = this.workspace().workspaceDir;
    const indexPath = join(workspaceDir, "threads.json");
    const runPath = join(workspaceDir, "runs", `${runId}.json`);
    await until(() => {
      try {
        if (!existsSync(indexPath) || !existsSync(runPath)) return false;
        const index = JSON.parse(readFileSync(indexPath, "utf8")).payload;
        const run = JSON.parse(readFileSync(runPath, "utf8")).payload;
        return index?.threads?.[shortId]?.lastRunId === runId
          && run?.runId === runId
          && run?.notify?.state === "registered"
          && run?.notify?.armed === true;
      } catch { return false; }
    }, 10_000, `运行登记未落盘：${runId}`);
  }

  async waitNotifyPersisted(runId: string, state: string): Promise<void> {
    const runPath = join(this.workspace().workspaceDir, "runs", `${runId}.json`);
    await until(() => {
      try { return JSON.parse(readFileSync(runPath, "utf8")).payload?.notify?.state === state; }
      catch { return false; }
    }, 10_000, `推送状态未落盘为 ${state}：${runId}`);
  }

  async waitRegisteredVia(via: string): Promise<void> {
    const deadline = Date.now() + 8000;
    for (;;) {
      const run = await this.watchRun();
      if (run?.notify?.state === "registered" && run.notify.via === via && run.notify.armed === true) return;
      if (Date.now() > deadline) throw new Error(`推送登记未按 ${via} 生效：${JSON.stringify(run?.notify)}`);
      await Bun.sleep(25);
    }
  }

  async showJson(id: string): Promise<any> {
    const result = await this.cli(["show", "--json", "-d", this.ws, id]);
    const detail = `code=${result.code}，stderr=${JSON.stringify(result.stderr)}，stdout=${JSON.stringify(result.stdout)}`;
    expect(result.code, `show --json 退出码异常：${detail}`).toBeLessThanOrEqual(5);
    try {
      return jsonOf(result);
    } catch (error) {
      throw new Error(`show --json 输出不可解析：${detail}`, { cause: error });
    }
  }

  scanSecrets(extraOutputs: Array<{ label: string; stdout: string; stderr: string }> = []): void {
    const tokenFiles = filesContaining(this.cxbHome, TOKEN);
    expect(tokenFiles, `令牌落盘：${tokenFiles.join("、")}`).toEqual([]);
    const endpointFiles = endpointNeedles(this.endpoint).flatMap((needle) => filesContaining(this.cxbHome, needle));
    expect(endpointFiles, `地址落盘：${endpointFiles.join("、")}`).toEqual([]);
    const outputs = [
      ...this.outputs,
      ...extraOutputs,
      { label: "broker stdout", stdout: this.brokerStdout, stderr: "" },
      { label: "broker stderr", stdout: "", stderr: this.brokerStderr },
    ];
    for (const output of outputs) {
      expect(output.stdout, `${output.label} stdout 含令牌`).not.toContain(TOKEN);
      expect(output.stderr, `${output.label} stderr 含令牌`).not.toContain(TOKEN);
      for (const needle of endpointNeedles(this.endpoint)) {
        expect(output.stdout, `${output.label} stdout 含地址`).not.toContain(needle);
        expect(output.stderr, `${output.label} stderr 含地址`).not.toContain(needle);
      }
    }
  }

  async cleanup(): Promise<void> {
    const errors: unknown[] = [];
    for (const launched of this.launched.splice(0)) {
      if (launched.child.exitCode === null && launched.child.signalCode === null) {
        if (process.platform === "win32") launched.child.kill("SIGKILL");
        else if (launched.child.pid) killProcessGroup(launched.child.pid);
      }
      try { await bounded(launched.done, 5000, "CLI 子进程退出超时"); } catch (error) { errors.push(error); }
    }
    try { await this.shutdownBroker(); } catch (error) { errors.push(error); }
    try { await this.processes.cleanup(); } catch (error) { errors.push(error); }
    try { await this.inbox?.close(); } catch (error) { errors.push(error); }
    try { await removeDirWithRetry(this.dir); } catch (error) { errors.push(error); }
    if (errors.length) throw new AggregateError(errors, "主动推送黑盒清理失败");
  }
}

const harnesses: NotifyHarness[] = [];
async function harness(opts: Parameters<typeof NotifyHarness.create>[0]): Promise<NotifyHarness> {
  const h = await NotifyHarness.create(opts);
  harnesses.push(h);
  return h;
}

afterEach(async () => {
  const errors: unknown[] = [];
  for (const h of harnesses.splice(0)) {
    try { await h.cleanup(); } catch (error) { errors.push(error); }
  }
  if (errors.length) throw new AggregateError(errors, "主动推送黑盒清理失败");
}, 40_000);

async function startDetached(h: NotifyHarness, prompt = "完成这项任务"): Promise<any> {
  const result = await h.cli(["run", "--detach", "--json", "-d", h.ws, prompt]);
  expect(result.code, JSON.stringify(result)).toBe(0);
  return jsonOf(result);
}

describe("主动推送端到端黑盒", () => {
  test("detach 后运行完成只投一帧，正文含短 ID 与完成状态", async () => {
    const h = await harness({ scenario: "hold" });
    const started = await startDetached(h);
    expect(started.notify).toBe("registered");
    await h.completeParentTurn();
    await h.waitConnections(1);
    await h.waitNotifyPersisted(started.runId, "sent");
    expect(h.inbox!.connections).toHaveLength(1);
    const frame = parseFrame(h.inbox!.connections[0]!);
    expect(frame.text).toBe(`[cxb] 线程 ${started.shortId} 运行已结束：完成。查看结果：cxb show ${started.shortId}`);
    const shown = await h.showJson(started.shortId);
    expect(shown.notify).toBe("sent");
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("退出 5 交接不推已有事项，新审批与结束各投一帧", async () => {
    const h = await harness({ scenario: "hold" });
    const running = h.launchCli(["run", "--json", "--approval", "on-request", "-d", h.ws, "需要审批的任务"]);
    await until(() => mockEntries(h.dir).some((entry) => entry.kind === "request" && entry.method === "turn/start"), 10_000, "turn/start 未到达模拟 codex");
    await h.injectApproval(PARENT, PARENT_TURN, "approve-before", "approval-before");
    const handover = await bounded(running.done, 15_000, "前台 run 未按待答交接退出");
    expect(handover.code).toBe(5);
    const waiting = jsonOf(handover);
    expect(waiting.status).toBe("waiting");
    expect(waiting.pending).toHaveLength(1);
    expect(waiting.notify).toBe("registered");
    const watched = await h.rpc<any>("broker/threads/watch", { threadId: PARENT });
    const shortId = watched.thread.shortId;
    expect(shortId).toBeString();

    await Bun.sleep(900);
    expect(h.inbox!.connections).toHaveLength(0);
    await h.injectApproval(PARENT, PARENT_TURN, "approve-after", "approval-after");
    await h.waitConnections(1);
    const pendingFrame = parseFrame(h.inbox!.connections[0]!);
    expect(pendingFrame.text).toBe(`[cxb] 线程 ${shortId} 有 1 个待答事项（审批 1）。查看：cxb inbox`);

    await h.completeParentTurn("审批后完成");
    await h.waitConnections(2);
    expect(h.inbox!.connections).toHaveLength(2);
    const endedFrame = parseFrame(h.inbox!.connections[1]!);
    expect(endedFrame.text).toContain("运行已结束：完成");
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("review 走同一交接路径：已有提问不推，新提问与结束各一帧", async () => {
    const h = await harness({ scenario: "hold" });
    const first = await startDetached(h, "先建立一个线程");
    await h.completeParentTurn();
    await h.waitConnections(1);
    expect(h.inbox!.connections).toHaveLength(1);

    const review = await h.cli(["review", "--resume", first.threadId, "--json", "-d", h.ws, "请审查"]);
    expect(review.code, JSON.stringify(review)).toBe(5);
    const waiting = jsonOf(review);
    expect(waiting.status).toBe("waiting");
    const firstQuestion = waiting.pending.find((item: any) => item.kind === "question");
    expect(firstQuestion).toBeDefined();
    await Bun.sleep(900);
    expect(h.inbox!.connections).toHaveLength(1);

    await h.rpc("broker/inbox/resolve", { id: firstQuestion.id, answer: { answers: { q1: { answers: ["b.txt"] } } } });
    await h.waitConnections(2);
    const pendingFrame = parseFrame(h.inbox!.connections[1]!);
    expect(pendingFrame.text).toContain("有 1 个待答事项（提问 1）");

    const second = (await h.pendingItems()).find((item) => item.id !== firstQuestion.id);
    expect(second).toBeDefined();
    await h.rpc("broker/inbox/resolve", { id: second!.id, answer: { answers: { q1: { answers: ["b.txt"] } } } });
    await h.waitConnections(3);
    const endedFrame = parseFrame(h.inbox!.connections[2]!);
    expect(endedFrame.text).toContain("运行已结束：完成");
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("子代理未收敛时父轮结束不推，收敛后只投一帧", async () => {
    const h = await harness({ scenario: "hold", subagents: true });
    const started = await startDetached(h);
    const spawned = await h.rpc<{ turnId: string }>("fixture/spawnChild", {
      parentThreadId: PARENT,
      parentTurnId: PARENT_TURN,
      itemId: "spawn-notify-child",
      childThreadId: "notify-child",
      version: "v1",
      started: "now",
    });
    expect(spawned.turnId).toBeString();
    await h.completeParentTurn("父轮阶段完成");
    await Bun.sleep(1000);
    expect(h.inbox!.connections).toHaveLength(0);

    await h.rpc("fixture/inject", { threadId: "notify-child", kind: "notification", payload: { method: "item/completed", params: {
      turnId: spawned.turnId, item: { id: "child-output", type: "agentMessage", text: "子代理结果" },
    } } });
    await h.rpc("fixture/turn", { threadId: "notify-child", action: "complete" });
    await h.waitConnections(1);
    expect(h.inbox!.connections).toHaveLength(1);
    const frame = parseFrame(h.inbox!.connections[0]!);
    expect(frame.text).toContain(`线程 ${started.shortId} 运行已结束`);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("detach 交接前就有的提问会推一帧", async () => {
    const h = await harness({ scenario: "early-ask" });
    const started = await startDetached(h);
    expect(started.notify).toBe("registered");
    await h.waitConnections(1);
    const frame = parseFrame(h.inbox!.connections[0]!);
    expect(frame.text).toContain("有 1 个待答事项（提问 1）");
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("wait 带着新审批退出后不再推同一事项", async () => {
    const h = await harness({ scenario: "hold", notify: "off" });
    const result = await h.cli(["run", "--detach", "--json", "--approval", "on-request", "-d", h.ws, "需要审批的任务"]);
    expect(result.code, JSON.stringify(result)).toBe(0);
    const started = jsonOf(result);
    writeFileSync(join(h.cxbHome, "config.json"), `${JSON.stringify({ notify: "on" }, null, 2)}\n`, "utf8");
    const waiting = h.launchCli(["wait", started.shortId, "--json", "-d", h.ws]);
    await h.waitRegisteredVia("wait");
    await h.injectApproval(PARENT, PARENT_TURN, "approve-wait", "approval-wait");
    const waited = await bounded(waiting.done, 15_000, "wait 未带待答事项退出");
    expect(waited.code).toBe(5);
    expect(jsonOf(waited).pending).toHaveLength(1);
    // 合并期是 500 毫秒，留足余量确认没有补推。
    await Bun.sleep(1500);
    expect(h.inbox!.connections).toHaveLength(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("wait 在线到结束不推；登记由 wait 建立", async () => {
    const h = await harness({ scenario: "hold", notify: "off" });
    const started = await startDetached(h);
    expect(started.notify).toBe("off");
    writeFileSync(join(h.cxbHome, "config.json"), `${JSON.stringify({ notify: "on" }, null, 2)}\n`, "utf8");
    const waiting = h.launchCli(["wait", started.shortId, "--json", "-d", h.ws]);
    await h.waitRegisteredVia("wait");
    await h.completeParentTurn("等待接收完成");
    const result = await bounded(waiting.done, 15_000, "wait 未随运行结束退出");
    expect(result.code).toBe(0);
    expect(jsonOf(result).notify).toBe("registered");
    await Bun.sleep(500);
    expect(h.inbox!.connections).toHaveLength(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("杀掉 wait 进程后结束运行会推一帧", async () => {
    const h = await harness({ scenario: "hold", notify: "off" });
    const started = await startDetached(h);
    writeFileSync(join(h.cxbHome, "config.json"), `${JSON.stringify({ notify: "on" }, null, 2)}\n`, "utf8");
    const waiting = h.launchCli(["wait", started.shortId, "--json", "-d", h.ws]);
    await h.waitRegisteredVia("wait");
    if (process.platform === "win32") waiting.child.kill("SIGKILL");
    else if (waiting.child.pid) killProcessGroup(waiting.child.pid);
    await bounded(waiting.done, 5000, "wait 进程未退出");
    await Bun.sleep(200);
    await h.completeParentTurn("wait 断开后完成");
    await h.waitConnections(1);
    const frame = parseFrame(h.inbox!.connections[0]!);
    expect(frame.text).toContain("运行已结束：完成");
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("开关 off 不登记不投递", async () => {
    const h = await harness({ scenario: "hold", notify: "off" });
    const off = await startDetached(h, "关闭开关的 detach");
    expect(off.notify).toBe("off");
    await h.completeParentTurn("开关关闭也完成");
    await Bun.sleep(500);
    expect(h.inbox!.connections).toHaveLength(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("缺 TOKEN 记 unavailable 且不投递", async () => {
    const h = await harness({ scenario: "hold", token: null });
    const missing = await h.cli(["run", "--detach", "--json", "-d", h.ws, "缺少令牌"], { without: ["CLAUDE_CODE_MESSAGING_TOKEN"] });
    expect(missing.code).toBe(0);
    expect(jsonOf(missing)).toMatchObject({ notify: "unavailable", notifyReason: "缺少 CLAUDE_CODE_MESSAGING_TOKEN" });
    await h.completeParentTurn("缺少令牌也完成");
    await Bun.sleep(500);
    expect(h.inbox!.connections).toHaveLength(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("前台 run 不登记不投递", async () => {
    const h = await harness({ scenario: "complete" });
    const foreground = await h.cli(["run", "--json", "-d", h.ws, "前台运行"]);
    expect(foreground.code).toBe(0);
    expect(jsonOf(foreground).status).toBe("completed");
    await Bun.sleep(500);
    expect(h.inbox!.connections).toHaveLength(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("信箱不存在记固定失败原因，之后启动信箱也不重试", async () => {
    const h = await harness({ scenario: "hold", listen: false });
    const started = await startDetached(h);
    await h.completeParentTurn();
    await h.waitNotifyPersisted(started.runId, "failed");
    const shown = await h.showJson(started.shortId);
    expect(shown.notify).toBe("failed");
    expect(FAILURE_REASONS).toContain(shown.notifyReason);

    const server = await FakeInboxServer.listenAt(h.endpoint);
    await Bun.sleep(2000);
    expect(server.connections).toHaveLength(0);
    await server.close();
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("broker 重启后登记标记 dropped 且不再投递", async () => {
    const h = await harness({ scenario: "hold" });
    const started = await startDetached(h);
    expect(started.notify).toBe("registered");
    await h.waitRunPersisted(started.runId, started.shortId);
    await h.killBroker();
    await h.startBroker();
    // 启动时先改内存、后排队写盘，端点可连接不代表已写完；show 读的是磁盘。
    await h.waitNotifyPersisted(started.runId, "dropped");
    const shown = await h.showJson(started.shortId);
    expect(shown.notify).toBe("dropped");
    await Bun.sleep(1000);
    expect(h.inbox!.connections).toHaveLength(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);

  test("doctor 与人为错误输出也不泄漏令牌或地址", async () => {
    const h = await harness({ scenario: "complete" });
    writeMockCodexScript(join(h.dir, "mock"), readFileSync(join(import.meta.dir, "cxb", "test-fixtures", "doctor-codex.ts"), "utf8"));
    const doctor = await h.cli(["doctor", "--json", "-d", h.ws], { timeoutMs: 40_000 });
    expect(doctor.code).toBe(0);
    const doctorJson = jsonOf(doctor);
    const notify = doctorJson.checks.find((check: any) => check.name === "notify");
    expect(notify).toMatchObject({ switch: "on", socket: true, token: true });
    const failure = await h.cli(["show", "--json", "-d", h.ws, "不存在的线程"]);
    expect(failure.code).not.toBe(0);
    h.scanSecrets();
  }, TEST_TIMEOUT);
});
