/** N6：真实 Rust broker 的分页补读；所有资源由钩子按创建句柄收束。 */
import { afterEach, beforeEach, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, watch, writeFileSync, type FSWatcher } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import type { Subprocess } from "bun";
import { BROKER_BIN, envWithPathPrefix, testSocketPath, endpointFor, serveMockOverSocket, writeMockCodexScript } from "./test-support/broker-harness";
import { reapTestProcess } from "./test-support/process-identity";

let dir: string;
let children: Array<{ child: ChildProcess; exited: Promise<number | null> }>;
let sockets: Set<net.Socket>;
let pids: Set<number>;
let watchers: FSWatcher[];
let timers: Set<ReturnType<typeof setTimeout>>;
let stderr: string;
let subprocesses: Subprocess[];
let stops: Array<() => void>;

function bounded<T>(promise: Promise<T>, ms: number, description: string): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { timers.delete(timer); reject(new Error(`${description}超时`)); }, ms);
    timers.add(timer);
    promise.then(resolve, reject).finally(() => { clearTimeout(timer); timers.delete(timer); });
  });
}
async function until(check: () => boolean | Promise<boolean>, ms: number, description: string) {
  const deadline = performance.now() + ms;
  while (!(await check())) {
    if (performance.now() >= deadline) throw new Error(`${description}超时：${stderr}`);
    await Bun.sleep(20);
  }
}
function alive(pid: number) {
  try { process.kill(pid, 0); return true; } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ESRCH") return false;
    throw error;
  }
}

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "cxb-n2c-paging-"));
  children = [];
  sockets = new Set();
  pids = new Set();
  watchers = [];
  timers = new Set();
  stderr = "";
  subprocesses = [];
  stops = [];
});

afterEach(async () => {
  const failures: string[] = [];
  const clean = async (label: string, action: () => unknown | Promise<unknown>) => {
    try { await action(); } catch (error) { failures.push(`${label}：${String(error)}`); }
  };
  for (const socket of sockets) await clean("关闭连接", () => socket.destroy());
  for (const stop of stops) await clean("关闭共享模拟服务", stop);
  for (const proc of subprocesses) await clean("结束共享模拟进程", () => proc.kill());
  for (const { child } of children) await clean("结束 broker", () => {
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
  });
  await Promise.all(children.map(({ exited }) => clean("确认 broker 退出", () => bounded(exited, 8000, "broker 退出"))));
  await Promise.all([...pids].map((pid) => clean(`回收进程 ${pid}`, async () => {
    try { await until(() => !alive(pid), 3000, "子进程退出"); }
    catch { await reapTestProcess(pid); }
  })));
  for (const watcher of watchers) await clean("关闭目录监测", () => watcher.close());
  for (const { child } of children) {
    await clean("关闭标准输入", () => child.stdin?.destroy());
    await clean("关闭标准输出", () => child.stdout?.destroy());
    await clean("关闭标准错误", () => child.stderr?.destroy());
  }
  for (const timer of timers) clearTimeout(timer);
  await clean("删除临时目录", async () => {
    let error: unknown;
    for (let i = 0; i < 40; i++) {
      try { rmSync(dir, { recursive: true, force: true }); error = undefined; break; }
      catch (caught) { error = caught; await Bun.sleep(50); }
    }
    if (error) throw error;
    expect(existsSync(dir)).toBe(false);
  });
  expect(failures).toEqual([]);
}, 35_000);

class Client {
  private pending = new Map<number, { resolve(value: any): void; reject(error: Error): void }>();
  private id = 0;
  private buffer = "";
  /** 收到的通知（有 method、无 id）。 */
  readonly notes: any[] = [];
  constructor(readonly socket: net.Socket) {
    socket.setEncoding("utf8");
    socket.on("data", (chunk: string) => {
      this.buffer += chunk;
      let end: number;
      while ((end = this.buffer.indexOf("\n")) >= 0) {
        const message = JSON.parse(this.buffer.slice(0, end));
        this.buffer = this.buffer.slice(end + 1);
        const pending = this.pending.get(message.id);
        if (message.method && message.id === undefined) this.notes.push(message);
        if (!pending || message.method) continue;
        if (message.error) pending.reject(new Error(JSON.stringify(message.error)));
        else pending.resolve(message.result);
      }
    });
    const fail = () => { for (const p of this.pending.values()) p.reject(new Error("测试连接已关闭")); };
    socket.on("error", fail);
    socket.on("close", fail);
  }
  async request(method: string, params: unknown = {}, ms = 5000) {
    const id = ++this.id;
    try {
      return await bounded(new Promise<any>((resolve, reject) => {
        this.pending.set(id, { resolve, reject });
        this.socket.write(JSON.stringify({ id, method, params }) + "\n");
      }), ms, method);
    } finally { this.pending.delete(id); }
  }
}

async function start(mode: string) {
  const dataRoot = join(dir, "data");
  const codexHome = join(dir, "codex-home");
  mkdirSync(dataRoot);
  mkdirSync(codexHome);
  const pidFile = join(dir, "attempts.log");
  writeFileSync(pidFile, "");
  // 模拟程序创建时即写 PID，目录监测随事件登记，不依赖 broker.json。
  const register = () => {
    for (const line of readFileSync(pidFile, "utf8").trim().split("\n")) {
      if (/^\d+$/.test(line)) pids.add(Number(line));
    }
  };
  watchers.push(watch(dir, (_event, name) => { if (name === "attempts.log") register(); }));
  const fixture = resolve(import.meta.dir, "../broker-rs/tests/fixtures/app-server.ts");
  writeMockCodexScript(dir, `import ${JSON.stringify(fixture)};\n`);
  const env = Object.fromEntries(Object.entries(envWithPathPrefix(dir)).filter(([key]) =>
    !/^(CXB_HOME|CODEX_HOME|CXB_SERVER.*|.*SOCKET.*|.*ENDPOINT.*|MOCK_PROXY_.*|MOCK_PAGING_MODE)$/i.test(key)));
  Object.assign(env, { CXB_HOME: dataRoot, CODEX_HOME: codexHome, CXB_SERVER: "private", MOCK_PAGING_MODE: mode });
  const socketPath = testSocketPath(dir);
  const child = spawn(BROKER_BIN, ["serve", "--endpoint", endpointFor(socketPath), "--cwd", dir, "--idle-timeout", "60000"], {
    cwd: dir, env, windowsHide: true, stdio: ["pipe", "pipe", "pipe"],
  });
  const exited = new Promise<number | null>((resolve, reject) => { child.once("error", reject); child.once("close", resolve); });
  void exited.catch(() => {});
  children.push({ child, exited });
  if (child.pid) pids.add(child.pid);
  child.stdout!.on("data", () => {});
  child.stderr!.setEncoding("utf8");
  child.stderr!.on("data", (chunk: string) => { stderr += chunk; });
  await until(() => { register(); return pids.size >= 2; }, 12_000, "模拟进程启动");
  const socket = new net.Socket();
  sockets.add(socket);
  const client = new Client(socket);
  try {
    await bounded(new Promise<void>((resolve, reject) => {
      socket.once("connect", resolve);
      socket.once("error", reject);
      socket.connect(socketPath);
    }), 5000, "管道连接");
    await client.request("initialize", { clientInfo: { name: "分页测试", version: "1" }, capabilities: { cxb: { protocolVersion: 1 } } });
  } catch (error) { socket.destroy(); throw error; }
  await client.request("thread/resume", { threadId: "分页线程" });
  return { client, exited, dataRoot };
}

async function run(client: Client) {
  const started = await client.request("turn/start", { threadId: "分页线程", input: [{ type: "text", text: "分页测试" }] });
  let result: any;
  await until(async () => {
    const snapshot = await client.request("broker/threads/watch", { threadId: "分页线程" });
    result = snapshot.run;
    return result?.runId === started.runId && result.state === "ended" && ["ready", "unavailable"].includes(result.turns.at(-1)?.ready);
  }, 20_000, "补读结果落定");
  return result;
}

test("多页补读完整且按已知轮次定位，不读取长线程全历史", async () => {
  const { client } = await start("paging-multi");
  for (let turn = 1; turn <= 3; turn++) {
    const result = await run(client);
    expect(result.turns.at(-1).ready).toBe("ready");
    expect(result.turns.at(-1).output).toBe("分页一 中文\n分页二 中文");
  }
  const { calls } = await client.request("fixture/state");
  const pages = calls.filter((call: any) => call.method === "thread/items/list");
  expect(pages.length).toBe(9);
  expect(new Set(pages.map((call: any) => call.params.turnId)).size).toBe(3);
  expect(calls.filter((call: any) => call.method === "thread/read")).toEqual([]);
  expect(pages.every((call: any) => call.params.sortDirection === "asc")).toBe(true);
  await client.request("broker/shutdown");
}, 35_000);

test("不支持条目分页时不回退全历史：降级为摘要快照并标 unavailable，整个 broker 只告警一次", async () => {
  const { client, exited } = await start("paging-unsupported");
  for (let turn = 0; turn < 2; turn++) {
    const result = await run(client);
    expect(result.turns.at(-1).ready).toBe("unavailable");
    expect(result.turns.at(-1).output).toBe("分页二 中文");
  }
  const { calls } = await client.request("fixture/state");
  // 每轮只试一次条目分页，不重试、不发整线程读取。
  expect(calls.filter((call: any) => call.method === "thread/items/list").length).toBe(2);
  expect(calls.filter((call: any) => call.method === "thread/read")).toEqual([]);
  await client.request("broker/shutdown");
  await bounded(exited, 10_000, "正常退出");
  expect(stderr.match(/上游不支持条目分页/g)?.length).toBe(1);
}, 35_000);

test("分页中途失败按一二四秒退避三次后可辨认地降级", async () => {
  const { client } = await start("paging-fail-middle");
  const started = performance.now();
  const result = await run(client);
  expect(performance.now() - started).toBeGreaterThanOrEqual(7000);
  expect(result.turns.at(-1).ready).toBe("unavailable");
  expect(result.turns.at(-1).output).toBe("分页二 中文");
  const { calls } = await client.request("fixture/state");
  const pages = calls.filter((call: any) => call.method === "thread/items/list");
  expect(pages.length).toBe(8);
  expect(pages.filter((call: any) => call.params.cursor === null).length).toBe(4);
  expect(calls.filter((call: any) => call.method === "thread/read")).toEqual([]);
  await client.request("broker/shutdown");
}, 35_000);

type Transport = "private" | "shared";

/** 超大消息夹具（`src/test-support/oversize-app-server.ts`）上的 broker；私有接入由 broker 拉起夹具，共享接入经 WebSocket 桥接。 */
async function startOversize(mode: string, transport: Transport) {
  const dataRoot = join(dir, "data");
  const codexHome = join(dir, "codex-home");
  mkdirSync(dataRoot);
  mkdirSync(codexHome);
  const pidFile = join(dir, "attempts.log");
  writeFileSync(pidFile, "");
  const register = () => {
    for (const line of readFileSync(pidFile, "utf8").trim().split("\n")) {
      if (/^\d+$/.test(line)) pids.add(Number(line));
    }
  };
  watchers.push(watch(dir, (_event, name) => { if (name === "attempts.log") register(); }));
  const fixture = resolve(import.meta.dir, "test-support/oversize-app-server.ts");
  writeMockCodexScript(dir, [
    `process.env.MOCK_OVERSIZE_MODE = ${JSON.stringify(mode)};`,
    `process.env.MOCK_OVERSIZE_DIR = ${JSON.stringify(dir)};`,
    `await import(${JSON.stringify(fixture)});`,
  ].join("\n") + "\n");
  const env = Object.fromEntries(Object.entries(envWithPathPrefix(dir)).filter(([key]) =>
    !/^(CXB_HOME|CODEX_HOME|CXB_SERVER.*|CXB_LOG|.*SOCKET.*|.*ENDPOINT.*|MOCK_PROXY_.*|MOCK_PAGING_MODE|MOCK_OVERSIZE_.*)$/i.test(key)));
  Object.assign(env, { CXB_HOME: dataRoot, CODEX_HOME: codexHome, CXB_SERVER: transport, CXB_LOG: "debug" });
  if (transport === "shared") {
    const codexSock = join(dir, "cx.sock");
    const served = serveMockOverSocket({ tempDir: dir, spawnedProcesses: subprocesses }, dir, codexSock);
    stops.push(served.stop);
    Object.assign(env, { CXB_SERVER_SOCKET: codexSock });
  }
  const socketPath = testSocketPath(dir);
  const child = spawn(BROKER_BIN, ["serve", "--endpoint", endpointFor(socketPath), "--cwd", dir, "--idle-timeout", "60000"], {
    cwd: dir, env, windowsHide: true, stdio: ["pipe", "pipe", "pipe"],
  });
  const exited = new Promise<number | null>((resolve, reject) => { child.once("error", reject); child.once("close", resolve); });
  void exited.catch(() => {});
  children.push({ child, exited });
  if (child.pid) pids.add(child.pid);
  child.stdout!.on("data", () => {});
  child.stderr!.setEncoding("utf8");
  child.stderr!.on("data", (chunk: string) => { stderr += chunk; });
  const connect = async (capabilities: unknown) => {
    const socket = new net.Socket();
    sockets.add(socket);
    const client = new Client(socket);
    await bounded(new Promise<void>((resolve, reject) => {
      socket.once("connect", resolve);
      socket.once("error", reject);
      socket.connect(socketPath);
    }), 5000, "管道连接");
    await client.request("initialize", { clientInfo: { name: "超大消息测试", version: "1" }, capabilities });
    return client;
  };
  await until(() => existsSync(socketPath) || pids.size >= 2, 12_000, "broker 启动");
  let client: Client | undefined;
  await until(async () => {
    try { client ??= await connect({ cxb: { protocolVersion: 1 } }); return true; }
    catch { client = undefined; return false; }
  }, 12_000, "broker 管道就绪");
  await until(() => { register(); return pids.size >= 2; }, 12_000, "模拟进程启动");
  await client!.request("thread/resume", { threadId: "分页线程" });
  return { client: client!, child, exited, dataRoot, connect };
}

/** 收紧版 `run`：等待中要求 broker 进程一直是同一个。 */
async function settle(client: Client, child: ChildProcess) {
  const started = await client.request("turn/start", { threadId: "分页线程", input: [{ type: "text", text: "超大消息测试" }] });
  let result: any;
  await until(async () => {
    expect(child.exitCode).toBeNull();
    const snapshot = await client.request("broker/threads/watch", { threadId: "分页线程" });
    result = snapshot.run;
    return result?.runId === started.runId && result.state === "ended" && ["ready", "unavailable"].includes(result.turns.at(-1)?.ready);
  }, 40_000, "补读结果落定");
  return result;
}

const pageRequests = (calls: any[]) => calls.filter((call) => call.method === "thread/items/list")
  .map((call) => ({ turnId: call.params.turnId, cursor: call.params.cursor, limit: call.params.limit, sortDirection: call.params.sortDirection }));
const runRecords = (dataRoot: string) => (readdirSync(dataRoot, { recursive: true }) as string[])
  .filter((file) => /[/\\]runs[/\\].+\.json$/.test(file))
  .map((file) => JSON.parse(readFileSync(join(dataRoot, file), "utf8")).payload);

/** 运行记录落盘是异步的（可能先落一份还没有轮次的记录）：等到盘上的最后一轮已落定再读。 */
async function storedRecords(dataRoot: string) {
  let records: any[] = [];
  await until(() => {
    try { records = runRecords(dataRoot); } catch { return false; }
    return records.length > 0 && records.every((record) => ["ready", "unavailable"].includes(record?.turns?.at(-1)?.ready));
  }, 10_000, "运行记录落盘");
  return records;
}

for (const transport of ["private", "shared"] as const) {
  const label = transport === "private" ? "私有" : "共享";
  /**
   * 用例 21：超大消息只影响它自己，同一个 broker 进程活下来——之前建立的连接继续可用、
   * 之前发出且在途的请求正常完成、broker 与 app-server 进程号都不变。
   */
  const survives = async (mode: string, trigger: (s: Awaited<ReturnType<typeof startOversize>>) => Promise<void>) => {
    const s = await startOversize(mode, transport);
    const brokerPid = s.child.pid!;
    const { pid: fixturePid } = await s.client.request("fixture/state");
    const hold = s.client.request("fixture/hold", {}, 60_000);
    await trigger(s);
    const held = await bounded(hold, 20_000, "超大消息之前在途的请求");
    expect(held.heldBefore).toBe(0);
    expect(held.oversized).toBeGreaterThanOrEqual(1);
    const after = await s.client.request("fixture/state");
    expect(after.pid).toBe(fixturePid);
    expect(after.oversized).toBeGreaterThanOrEqual(1);
    expect(s.child.exitCode).toBeNull();
    expect(s.child.pid).toBe(brokerPid);
    expect(alive(brokerPid)).toBe(true);
    expect(stderr).not.toMatch(/意外退出|正在关闭/);
    await s.client.request("broker/shutdown");
    await bounded(s.exited, 10_000, "正常退出");
    return after.calls as any[];
  };

  test(`用例21（${label}）单条超过十兆：缩到每页一条仍超限即降级为摘要并标 unavailable，broker 不断开`, async () => {
    const calls = await survives("huge-item", async ({ client, child, dataRoot }) => {
      const result = await settle(client, child);
      expect(result.turns.at(-1).ready).toBe("unavailable");
      expect(result.turns.at(-1).output).toBe("分页二 中文");
      const records = await storedRecords(dataRoot);
      expect(records.length).toBe(1);
      expect(records[0].turns.at(-1).ready).toBe("unavailable");
      expect(records[0].turns.at(-1).output).toBe("分页二 中文");
    });
    const pages = pageRequests(calls);
    expect(pages.map((page) => [page.cursor, page.limit])).toEqual([64, 32, 16, 8, 4, 2, 1].map((limit) => [null, limit]));
    expect(calls.filter((call) => call.method === "thread/read" && call.params?.includeTurns)).toEqual([]);
    expect(stderr.match(/无法再缩小/g)?.length).toBe(1);
  }, 90_000);

  test(`用例21（${label}）一页累计超过十兆而单条不大：同一游标减半后读完，结果 ready 且正文完整`, async () => {
    const calls = await survives("heavy-page", async ({ client, child, dataRoot }) => {
      const result = await settle(client, child);
      expect(result.turns.at(-1).ready).toBe("ready");
      expect(result.turns.at(-1).output).toBe("分页一 中文\n分页二 中文");
      expect((await storedRecords(dataRoot))[0].turns.at(-1).output).toBe("分页一 中文\n分页二 中文");
    });
    expect(pageRequests(calls).map((page) => [page.cursor, page.limit])).toEqual([
      [null, 64], [null, 32], ["条目游标:32", 32], ["条目游标:64", 32],
    ]);
    expect(stderr).not.toMatch(/无法再缩小/);
  }, 90_000);

  test(`用例21（${label}）非 cxb 客户端的 thread/read{includeTurns:true} 回包超大：只有该请求收到错误`, async () => {
    await survives("thread-read", async ({ connect }) => {
      const plain = await connect(undefined);
      const error = await plain.request("thread/read", { threadId: "分页线程", includeTurns: true }).then(
        () => { throw new Error("超大回包不应当作成功"); },
        (caught: Error) => JSON.parse(caught.message),
      );
      expect(error.code).toBe(-32000);
      expect(error.data).toMatchObject({ reason: "upstreamMessageTooLarge", upstreamReply: "result" });
      expect(error.data.bytes).toBeGreaterThan(error.data.limit);
      // 同一条普通连接上的下一条请求照常。
      expect((await plain.request("thread/read", { threadId: "分页线程" })).thread.id).toBe("分页线程");
    });
  }, 90_000);

  test(`用例21（${label}）运行中收到超大的 rawResponseItem/completed：这一轮照常结束并写出结果`, async () => {
    const calls = await survives("raw-notify", async ({ client, child, dataRoot }) => {
      const result = await settle(client, child);
      expect(result.turns.at(-1).ready).toBe("ready");
      expect(result.turns.at(-1).output).toBe("分页一 中文\n分页二 中文");
      const records = await storedRecords(dataRoot);
      expect(records.length).toBe(1);
      expect(records[0].turns.at(-1).ready).toBe("ready");
      expect(records[0].turns.at(-1).output).toBe("分页一 中文\n分页二 中文");
    });
    expect(pageRequests(calls).map((page) => page.limit)).toEqual([64, 64, 64]);
  }, 90_000);

  test(`用例22（${label}）正常路径零误报：逐页游标与条数不变、零缩页、近上限的通知和回包原样送达、无告警`, async () => {
    const s = await startOversize("normal", transport);
    // 先成为该线程的 watcher，线程通知才会转发到这条连接。
    await s.client.request("broker/threads/watch", { threadId: "分页线程" });
    const near = await s.client.request("fixture/near", { threadId: "分页线程" }, 20_000);
    const result = await settle(s.client, s.child);
    expect(result.turns.at(-1).ready).toBe("ready");
    expect(result.turns.at(-1).output).toBe("分页一 中文\n分页二 中文");
    const state = await s.client.request("fixture/state");
    expect(state.oversized).toBe(0);
    expect(near.pad.length).toBe(state.near.reply);
    expect(/^x+$/.test(near.pad)).toBe(true);
    const note = s.client.notes.find((message) => message.method === "item/agentMessage/delta" && message.params?.itemId === "近限条目");
    expect(note?.params.delta.length).toBe(state.near.note);
    const pages = pageRequests(state.calls);
    expect(pages).toEqual([null, "条目游标:64", "条目游标:128"].map((cursor) => ({ turnId: "分页轮-1", cursor, limit: 64, sortDirection: "asc" })));
    expect(state.calls.filter((call: any) => call.method === "thread/read" && call.params?.includeTurns)).toEqual([]);
    await s.client.request("broker/shutdown");
    await bounded(s.exited, 10_000, "正常退出");
    // 等价于 assert_no_alarm：从启动到退出没有告警、错误、缩页或超限日志（broker 以 debug 级别输出）。
    expect(stderr).toContain("DEBUG");
    expect(stderr).not.toMatch(/\b(WARN|ERROR)\b/);
    expect(stderr).not.toMatch(/重发|无法再缩小|超过消息上限|意外退出/);
  }, 90_000);
}
