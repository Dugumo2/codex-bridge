import type { Subprocess } from "bun";
import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import fs, { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, symlinkSync, writeFileSync } from "node:fs";
import net from "node:net";
import { basename, dirname, join, resolve } from "node:path";
import { createRpcEndpoint } from "../rpc";
import * as harness from "../test-support/broker-harness";
import { CxbError } from "./contracts";
import { canonicalWorkspacePath, normalizeCanonicalPath, physicalPath, resolveWorkspace, secureUnixSocketDirectory, socketDataRoot, unixBrokerSocketPath } from "./workspace";
import { upstreamBaselineCli } from "./test-fixtures/upstream-baseline";
import { bounded, CLEANUP_HOOK_TIMEOUT_MS, cleanupTestResources, eventually, makeTemp, privateTestEnv, ProcessTracker } from "./test-fixtures/ws-test-support";

let temporary: string;
let processes: ProcessTracker;
let env: NodeJS.ProcessEnv;
let substMappings: Set<string>;

beforeEach(() => {
  temporary = makeTemp("cxb-workspace-");
  processes = new ProcessTracker();
  env = { ...privateTestEnv(), CXB_HOME: join(temporary, "data") };
  substMappings = new Set();
});

afterEach(async () => {
  const errors: unknown[] = [];
  for (const drive of substMappings) {
    try { removeSubstMapping(drive); } catch (error) { errors.push(error); }
  }
  try { await cleanupTestResources(processes, temporary); } catch (error) { errors.push(error); }
  if (errors.length) throw new AggregateError(errors, "工作区测试资源清理失败");
}, CLEANUP_HOOK_TIMEOUT_MS);

function runTool(command: string, args: string[]) {
  const result = spawnSync(command, args, {
    cwd: temporary, env: privateTestEnv(), timeout: 30_000, windowsHide: true,
    encoding: "utf8", stdio: ["ignore", "pipe", "pipe"],
  });
  if (result.pid > 0) processes.descendants.add(result.pid);
  return result;
}

function removeSubstMapping(drive: string): void {
  const result = runTool("subst.exe", [drive, "/D"]);
  if (result.error || result.status !== 0) throw new Error(`清理 SUBST 映射 ${drive} 失败，退出码 ${result.status}`);
  substMappings.delete(drive);
}

function directory(name: string): string {
  const path = join(temporary, name);
  mkdirSync(path, { recursive: true });
  return path;
}

function expectedPipePath(key: string, dataRoot = expectedDataRoot(env.CXB_HOME!)): string {
  return process.platform === "win32" ? `\\\\.\\pipe\\cxb-${key}` : unixBrokerSocketPath(dataRoot, key);
}

function expectedEndpoint(pipePath: string): string {
  return process.platform === "win32" ? `pipe:${pipePath}` : `unix:${pipePath}`;
}

const unixTest = process.platform === "win32" ? test.skip : test;
const windowsTest = process.platform === "win32" ? test : test.skip;

function expectedDataRoot(raw: string): string {
  return process.platform === "win32" ? raw : physicalPath(raw);
}

function dataRootForSocketBytes(byteLength: number): string {
  // `<dataRoot>/run/<16 位键>.sock` 在 dataRoot 之外固定占 26 字节。
  return `/${"d".repeat(byteLength - 27)}`;
}

function mockMissingFallbackDir() {
  return spyOn(fs, "lstatSync").mockImplementation((() => {
    throw Object.assign(new Error("不存在"), { code: "ENOENT" });
  }) as unknown as typeof fs.lstatSync);
}

function mockFallbackStats(stats: { isDirectory: boolean; uid: number; mode: number }) {
  const value = { isDirectory: () => stats.isDirectory, uid: stats.uid, mode: stats.mode } as unknown as fs.Stats;
  return spyOn(fs, "lstatSync").mockImplementation((() => value) as unknown as typeof fs.lstatSync);
}

function initRepository(): string {
  const repo = directory("仓库 root");
  const result = runTool("git", ["init", "--quiet", repo]);
  if (result.error || result.status !== 0) throw new Error(`无法初始化临时测试仓库：${JSON.stringify({ status: result.status, error: result.error?.message, stderr: result.stderr })}`);
  mkdirSync(join(repo, "a", "b"), { recursive: true });
  return repo;
}

async function connect(path: string): Promise<net.Socket> {
  return new Promise((resolveConnection, reject) => {
    const socket = new net.Socket();
    const timer = setTimeout(() => { socket.destroy(); reject(new Error("连接测试管道超时")); }, 1000);
    socket.once("connect", () => { clearTimeout(timer); resolveConnection(socket); });
    socket.on("error", (error) => { clearTimeout(timer); socket.destroy(); reject(error); });
    socket.connect(path);
  });
}

/** 真 broker 作为 Rust canonicalize/path_key 的对照，不重编 Rust，不连接真实 Codex。 */
async function compareRust(dir: string): Promise<string> {
  const workspace = resolveWorkspace(dir, env);
  const data = directory(`broker-data-${randomUUID()}`);
  const mock = harness.createMockCodex(directory(`mock-${randomUUID()}`));
  const mockPid = join(mock, "pid.txt");
  // 两个平台的 codex 入口都转发到 codex-mock.ts；记录 PID 的代码只能写进这个脚本。
  const script = join(mock, "codex-mock.ts");
  const originalScript = readFileSync(script, "utf8");
  const instrumentation = `import { writeFileSync } from "node:fs";\nwriteFileSync(${JSON.stringify(mockPid)}, String(process.pid));\n`;
  writeFileSync(script, `${instrumentation}${originalScript.replace(/^#![^\n]*\n/, "")}`);
  const path = workspace.pipePath;
  const childEnv = privateTestEnv(harness.envWithPathPrefix(mock));
  const child = processes.add(Bun.spawn([harness.BROKER_BIN, "serve", "--endpoint", workspace.endpoint, "--cwd", workspace.root, "--idle-timeout", "30000"], {
    cwd: temporary,
    env: { ...childEnv, CXB_HOME: data, CODEX_HOME: directory(`codex-${randomUUID()}`), CXB_SERVER: "private" },
    stdin: "ignore", stdout: "pipe", stderr: "pipe", windowsHide: true,
  }));
  const stdout = new Response(child.stdout).text();
  const stderr = new Response(child.stderr).text();
  let socket: net.Socket | undefined;
  let rpc: ReturnType<typeof createRpcEndpoint> | undefined;
  try {
    const deadline = Date.now() + 10000;
    while (!socket) {
      if (child.exitCode !== null) throw new Error(`测试 broker 提前退出：${await bounded(stderr, 1000, "读取错误输出超时")}`);
      try { socket = await connect(path); }
      catch { if (Date.now() >= deadline) throw new Error("测试 broker 管道未就绪"); await Bun.sleep(20); }
    }
    const connected = socket;
    connected.setEncoding("utf8");
    rpc = createRpcEndpoint({
      label: "工作区对照测试", requestTimeout: 5000,
      send: (text) => { connected.write(text); },
      downReason: () => connected.destroyed ? "测试连接已关闭" : null,
      overflowReason: "测试响应超过上限", onOverflow: () => connected.destroy(), writeFailedPrefix: "测试写入失败：",
    });
    const endpoint = rpc;
    connected.on("data", (chunk: string) => endpoint.feed(chunk));
    connected.on("close", () => endpoint.fail("测试连接已断开"));
    connected.on("error", () => endpoint.fail("测试管道错误"));
    await rpc.request("initialize", { clientInfo: { name: "workspace-test", version: "0.0.1" }, capabilities: { cxb: { protocolVersion: 1 } } });
    rpc.notify("initialized");
    await eventually(() => existsSync(join(data, "workspaces")) && readdirSync(join(data, "workspaces")).length > 0);
    const rustDirectories = readdirSync(join(data, "workspaces"));
    console.info(`TS/Rust 路径对照：${JSON.stringify({ 输入: dir, 工作区根: workspace.root, TS规范化字符串: canonicalWorkspacePath(workspace.root), Rust工作区目录名: rustDirectories })}`);
    expect(rustDirectories).toEqual([workspace.key]);
    return workspace.key;
  } finally {
    try {
      if (existsSync(mockPid)) processes.descendants.add(Number(readFileSync(mockPid, "utf8")));
      if (rpc && !socket?.destroyed) await rpc.request("broker/shutdown", { ifIdle: true });
    } finally {
      rpc?.markClosed();
      socket?.destroy();
      // 即使断言或关闭失败，afterEach 仍按登记的 PID 清理，并将强制结束判为失败。
      expect(await processes.exited(child)).toBe(0);
      await bounded(Promise.all([stdout, stderr]), 1000, "读取 broker 输出超时");
    }
  }
}

test("临时仓库根及子目录得到同一根、键与端点", () => {
  const root = initRepository();
  const a = resolveWorkspace(root, env);
  const b = resolveWorkspace(join(root, "a", "b"), env);
  expect(a.root).toBe(process.platform === "win32" ? resolve(root) : realpathSync.native(root));
  expect(b.root).toBe(a.root);
  expect(b.key).toBe(a.key);
  expect(a.key).toMatch(/^[0-9a-f]{16}$/);
  expect(a.pipePath).toBe(expectedPipePath(a.key));
  expect(a.endpoint).toBe(expectedEndpoint(a.pipePath));
  expect(a.workspaceDir).toBe(join(expectedDataRoot(env.CXB_HOME!), "workspaces", a.key));
  expect(b.dir).toBe(resolve(root, "a", "b"));
});

test("非仓库目录以自身为根，解析过程不创建数据目录", () => {
  const dir = directory("plain");
  const workspace = resolveWorkspace(dir, env);
  expect(workspace.root).toBe(resolve(dir));
  expect(workspace.dataRoot).toBe(expectedDataRoot(env.CXB_HOME!));
  expect(workspace.key).toMatch(/^[0-9a-f]{16}$/);
  expect(workspace.pipePath).toBe(expectedPipePath(workspace.key));
  expect(workspace.endpoint).toBe(expectedEndpoint(workspace.pipePath));
  expect(workspace.workspaceDir).toBe(join(expectedDataRoot(env.CXB_HOME!), "workspaces", workspace.key));
  expect(existsSync(workspace.dataRoot)).toBe(false);
  expect(workspace.key).toBe(createHash("sha256").update(realpathSync.native(dir)).digest("hex").slice(0, 16));
});

test("git 不可用时退回指定目录", () => {
  const isolated = Object.fromEntries(Object.entries(env).filter(([key]) => key.toLowerCase() !== "path"));
  const dir = directory("without-git");
  expect(resolveWorkspace(dir, { ...isolated, PATH: directory("empty-bin") }).root).toBe(dir);
});

test("模拟服务环境清除所有大小写形式的开发者接入选择", () => {
  const isolated = privateTestEnv({
    cXb_SeRvEr: "shared", CXB_SERVER_SOCKET: "真实服务路径", CXB_SERVER: "shared",
    cxb_server_socket: "另一个真实服务路径", PATH: "保留路径",
  });
  expect(isolated).toEqual({ PATH: "保留路径", CXB_SERVER: "private" });
});

test("不存在的路径及普通文件都是 USAGE", () => {
  const file = join(temporary, "file");
  writeFileSync(file, "不是目录");
  for (const dir of [file, join(temporary, "missing")]) {
    try { resolveWorkspace(dir, env); throw new Error("应该报错"); }
    catch (error) { expect(error).toBeInstanceOf(CxbError); expect((error as CxbError).code).toBe("USAGE"); }
  }
});

test("CXB_HOME 必须绝对，空值回退平台主目录变量，缺少主目录是 LOCAL_ERROR", () => {
  for (const value of ["relative", "D:relative"]) {
    expect(() => resolveWorkspace(temporary, { ...env, CXB_HOME: value })).toThrow(CxbError);
  }
  const homeVariable = process.platform === "win32" ? "USERPROFILE" : "HOME";
  const homeEnv = { ...env, CXB_HOME: "", USERPROFILE: undefined, HOME: undefined, [homeVariable]: temporary };
  const emptyHome = resolveWorkspace(temporary, homeEnv);
  expect(emptyHome.dataRoot).toBe(expectedDataRoot(join(temporary, ".codex-bridge")));
  const absentHome = resolveWorkspace(temporary, { ...homeEnv, CXB_HOME: undefined });
  expect(absentHome.dataRoot).toBe(emptyHome.dataRoot);
  try { resolveWorkspace(temporary, { CXB_HOME: "" }); throw new Error("应该报错"); }
  catch (error) {
    expect(error).toBeInstanceOf(CxbError);
    expect((error as CxbError).code).toBe("LOCAL_ERROR");
    expect((error as Error).message).toContain(`CXB_HOME 和 ${homeVariable} 均未设置`);
  }
});

test("路径不存在时规范化退回绝对路径", () => {
  const missing = join(temporary, "missing", "..", "absent");
  expect(canonicalWorkspacePath(missing)).toBe(resolve(missing));
});

unixTest("Unix 套接字路径在 103 字节内使用数据根，104 字节起使用安全回退", () => {
  const key = "0123456789abcdef";
  const directRoot = dataRootForSocketBytes(103);
  const direct = unixBrokerSocketPath(directRoot, key);
  expect(direct).toBe(join(directRoot, "run", `${key}.sock`));
  expect(Buffer.byteLength(direct, "utf8")).toBe(103);

  const longRoot = dataRootForSocketBytes(104);
  const missing = mockMissingFallbackDir();
  try {
    const fallback = unixBrokerSocketPath(longRoot, key);
    const rootHash = createHash("sha256").update(longRoot, "utf8").digest("hex").slice(0, 8);
    expect(fallback).toBe(join("/tmp", `cxb-${process.getuid!()}`, `${rootHash}-${key}.sock`));
    expect(Buffer.byteLength(fallback, "utf8")).toBeLessThan(104);
    const workspace = resolveWorkspace(temporary, { ...env, CXB_HOME: longRoot });
    expect(workspace.endpoint).toBe(`unix:${workspace.pipePath}`);
  } finally { missing.mockRestore(); }
});

for (const [label, stats] of [
  ["属主不对", { isDirectory: true, uid: process.platform === "win32" ? 0 : process.getuid!() + 1, mode: 0o40700 }],
  ["权限不对", { isDirectory: true, uid: process.platform === "win32" ? 0 : process.getuid!(), mode: 0o40770 }],
  ["不是目录", { isDirectory: false, uid: process.platform === "win32" ? 0 : process.getuid!(), mode: 0o100700 }],
] as const) unixTest(`Unix 套接字回退目录${label}时拒绝使用`, () => {
  const spy = mockFallbackStats(stats);
  try {
    expect(() => unixBrokerSocketPath(dataRootForSocketBytes(104), "0123456789abcdef")).toThrow("必须归当前用户所有且权限为 0700");
  } finally { spy.mockRestore(); }
});

unixTest("Unix 回退套接字按规范化数据根计算：末尾斜杠、点段与符号链接得到同一端点", () => {
  const key = "0123456789abcdef";
  const real = join(directory("回退规范化"), "d".repeat(120));
  mkdirSync(real);
  const link = join("/tmp", `cxb-ws-root-link-${randomUUID()}`);
  symlinkSync(real, link, "dir");
  try {
    const stats = mockFallbackStats({ isDirectory: true, uid: process.getuid!(), mode: 0o40700 });
    try {
      const canonical = unixBrokerSocketPath(real, key);
      expect(dirname(canonical)).toBe(join("/tmp", `cxb-${process.getuid!()}`));
      for (const alias of [`${real}/`, `${real}//`, join(real, ".") + "/.", `${real}/../${basename(real)}`, link, `${link}/`]) {
        expect(unixBrokerSocketPath(alias, key)).toBe(canonical);
      }
      const rootHash = createHash("sha256").update(realpathSync.native(real), "utf8").digest("hex").slice(0, 8);
      expect(basename(canonical)).toBe(`${rootHash}-${key}.sock`);
    } finally { stats.mockRestore(); }
  } finally { fs.unlinkSync(link); }
});

unixTest("Unix 直连还是回退按规范化数据根判断：长短不同的两种写法落在上限两侧时仍得到同一端点", () => {
  const key = "0123456789abcdef";
  const fixed = Buffer.byteLength(join("/", "run", `${key}.sock`), "utf8");
  const uid = process.getuid!();
  const created: string[] = [];
  const named = (bytes: number, tag: string) => {
    const prefix = join(realpathSync.native("/tmp"), `cxb-ws-${tag}-`);
    return prefix + "x".repeat(bytes - fixed - Buffer.byteLength(prefix, "utf8"));
  };
  try {
    // 真实目录走直连、长链接写法超过上限；以及反过来，短链接写法走直连、真实目录超过上限。
    for (const [realBytes, linkBytes] of [[90, 110], [110, 90]]) {
      const real = named(realBytes, `real${realBytes}`);
      mkdirSync(real);
      created.push(real);
      const link = named(linkBytes, `link${linkBytes}`);
      symlinkSync(real, link, "dir");
      created.push(link);
      const stats = mockFallbackStats({ isDirectory: true, uid, mode: 0o40700 });
      try {
        const expected = unixBrokerSocketPath(real, key);
        expect(unixBrokerSocketPath(link, key)).toBe(expected);
        if (realBytes < 104) expect(expected).toBe(join(real, "run", `${key}.sock`));
        else expect(dirname(expected)).toBe(join("/tmp", `cxb-${uid}`));
      } finally { stats.mockRestore(); }
    }
  } finally { for (const path of created.reverse()) fs.rmSync(path, { recursive: true, force: true }); }
});

unixTest("Unix 数据根规范化先解析已存在部分的符号链接，再按字面处理缺失尾部", () => {
  const key = "0123456789abcdef";
  const workspaceDir = directory("规范化对照工作区");
  const cleanup: string[] = [];
  // 与 Rust store 测试使用同一组符号链接加 .. 布局，两端互为镜像。
  const layout = (longBase: boolean) => {
    const base = join(realpathSync.native("/tmp"), `cxb-ws-dotdot-${longBase ? "l".repeat(80) : "s"}-${randomUUID()}`);
    const long = join(base, "long");
    const child = join(long, "child");
    mkdirSync(child, { recursive: true });
    const link = join("/tmp", `cxb-ws-dotdot-link-${randomUUID()}`);
    symlinkSync(child, link, "dir");
    symlinkSync(child, join(base, "lnk"), "dir");
    cleanup.push(link, base);
    return { base, long, link };
  };
  try {
    for (const longBase of [false, true]) {
      const { base, long, link } = layout(longBase);
      const realLong = realpathSync.native(long);
      const expectedData = join(realLong, "data");
      const rows = [
        ["已存在的尾部", `${link}/../data`, true, expectedData],
        ["缺失的尾部", `${link}/../data`, false, expectedData],
        ["末尾斜杠", `${link}/../data/`, false, expectedData],
        ["点段与上级段", `${link}/./../data`, false, expectedData],
        ["缺失尾部里的上级段", `${link}/../missing/../data`, false, expectedData],
        ["缺失尾部最后回到已存在目录", `${base}/missing/..`, false, realpathSync.native(base)],
        ["缺失段经上级段回到已存在目录后再经符号链接", `${base}/missing2/../lnk/../data`, false, expectedData],
      ] as const;
      for (const [label, raw, createData, expected] of rows) {
        if (createData) mkdirSync(expected, { recursive: true });
        expect(socketDataRoot(raw)).toBe(expected);
        const workspace = resolveWorkspace(workspaceDir, { ...env, CXB_HOME: raw });
        expect(workspace.dataRoot).toBe(expected);
        expect(workspace.workspaceDir).toBe(join(expected, "workspaces", workspace.key));
        const stats = mockFallbackStats({ isDirectory: true, uid: process.getuid!(), mode: 0o40700 });
        try {
          const canonicalSocket = unixBrokerSocketPath(expected, key);
          expect(unixBrokerSocketPath(raw, key)).toBe(canonicalSocket);
          expect(workspace.pipePath).toBe(unixBrokerSocketPath(expected, workspace.key));
          if (longBase) expect(dirname(canonicalSocket)).toBe(join("/tmp", `cxb-${process.getuid!()}`));
          else expect(canonicalSocket).toBe(join(expected, "run", `${key}.sock`));
        } finally { stats.mockRestore(); }
        if (!expected.endsWith("data")) continue;
        expect(expected).not.toBe(join("/tmp", "data"));
        if (createData) fs.rmSync(expected, { recursive: true, force: true });
      }
      const withoutHome = { ...env, CXB_HOME: undefined, HOME: `${link}/..` };
      expect(resolveWorkspace(workspaceDir, withoutHome).dataRoot).toBe(join(realLong, ".codex-bridge"));
    }
  } finally {
    for (const path of cleanup.reverse()) fs.rmSync(path, { recursive: true, force: true });
  }
}, 30_000);

unixTest("真 broker 仍按原始 CXB_HOME 访问同一数据根，TS 端点与账本目录一致", async () => {
  const base = join(realpathSync.native("/tmp"), `cxb-ws-broker-dotdot-${randomUUID()}`);
  const long = join(base, "long");
  const childDirectory = join(long, "child");
  mkdirSync(childDirectory, { recursive: true });
  // 链接放在本测试独占的父目录里：按字面折叠的错误结果落在这个父目录下，不依赖全局 /tmp/data。
  const linkParent = join(realpathSync.native("/tmp"), `cxb-ws-broker-links-${randomUUID()}`);
  mkdirSync(linkParent, { recursive: true });
  const link = join(linkParent, "link");
  symlinkSync(childDirectory, link, "dir");
  const raw = `${link}/../data`;
  const repo = directory("真 broker 数据根对照");
  const workspace = resolveWorkspace(repo, { ...env, CXB_HOME: raw });
  const mock = harness.createMockCodex(directory(`mock-dotdot-${randomUUID()}`));
  const mockPid = join(mock, "pid.txt");
  const script = join(mock, "codex-mock.ts");
  const originalScript = readFileSync(script, "utf8");
  const instrumentation = `import { writeFileSync } from "node:fs";\nwriteFileSync(${JSON.stringify(mockPid)}, String(process.pid));\n`;
  writeFileSync(script, `${instrumentation}${originalScript.replace(/^#![^\n]*\n/, "")}`);
  const childEnv = privateTestEnv(harness.envWithPathPrefix(mock));
  const child = processes.add(Bun.spawn([harness.BROKER_BIN, "serve", "--endpoint", workspace.endpoint, "--cwd", workspace.root, "--idle-timeout", "30000"], {
    cwd: temporary,
    env: { ...childEnv, CXB_HOME: raw, CODEX_HOME: directory(`codex-dotdot-${randomUUID()}`), CXB_SERVER: "private" },
    stdin: "ignore", stdout: "pipe", stderr: "pipe", windowsHide: true,
  }));
  const stdout = new Response(child.stdout).text();
  const stderr = new Response(child.stderr).text();
  let socket: net.Socket | undefined;
  let rpc: ReturnType<typeof createRpcEndpoint> | undefined;
  try {
    const deadline = Date.now() + 10000;
    while (!socket) {
      if (child.exitCode !== null) throw new Error(`测试 broker 提前退出：${await bounded(stderr, 1000, "读取错误输出超时")}`);
      try { socket = await connect(workspace.pipePath); }
      catch { if (Date.now() >= deadline) throw new Error("测试 broker 管道未就绪"); await Bun.sleep(20); }
    }
    const connected = socket;
    connected.setEncoding("utf8");
    rpc = createRpcEndpoint({
      label: "数据根对照测试", requestTimeout: 5000,
      send: (text) => { connected.write(text); },
      downReason: () => connected.destroyed ? "测试连接已关闭" : null,
      overflowReason: "测试响应超过上限", onOverflow: () => connected.destroy(), writeFailedPrefix: "测试写入失败：",
    });
    const endpoint = rpc;
    connected.on("data", (chunk: string) => endpoint.feed(chunk));
    connected.on("close", () => endpoint.fail("测试连接已断开"));
    connected.on("error", () => endpoint.fail("测试管道错误"));
    await rpc.request("initialize", { clientInfo: { name: "workspace-test", version: "0.0.1" }, capabilities: { cxb: { protocolVersion: 1 } } });
    rpc.notify("initialized");
    const brokerWorkspace = `${raw}/workspaces/${workspace.key}`;
    await eventually(() => existsSync(brokerWorkspace), 10_000);
    expect(realpathSync.native(brokerWorkspace)).toBe(workspace.workspaceDir);
    expect(existsSync(join(linkParent, "data"))).toBe(false);
  } finally {
    try {
      if (existsSync(mockPid)) processes.descendants.add(Number(readFileSync(mockPid, "utf8")));
      if (rpc && !socket?.destroyed) await rpc.request("broker/shutdown", { ifIdle: true });
    } finally {
      rpc?.markClosed();
      socket?.destroy();
      expect(await processes.exited(child)).toBe(0);
      await bounded(Promise.all([stdout, stderr]), 1000, "读取 broker 输出超时");
      fs.rmSync(linkParent, { recursive: true, force: true });
      fs.rmSync(base, { recursive: true, force: true });
    }
  }
}, 45_000);

unixTest("固定基线 CLI 与现行 CLI 按同一算法计算 Unix 端点：数据根的长链接写法与短真实目录得到同一端点", async () => {
  const baseline = upstreamBaselineCli();
  const created: string[] = [];
  try {
    const frozen = await import(join(dirname(baseline.main), "workspace.ts")) as typeof import("./workspace");
    const prefix = join(realpathSync.native("/tmp"), `cxb-ws-frozen-${randomUUID().slice(0, 8)}-`);
    const real = `${prefix}r`;
    mkdirSync(real);
    created.push(real);
    // 链接写法超过 104 字节上限、真实目录走直连：按原始写法判断的算法会退到 /tmp，与现行 CLI 分叉。
    const link = prefix + "l".repeat(120);
    symlinkSync(real, link, "dir");
    created.push(link);
    const repo = directory("基线对照");
    const expected = resolveWorkspace(repo, { ...process.env, CXB_HOME: real }).endpoint;
    expect(expected.startsWith(`unix:${real}/run/`)).toBe(true);
    for (const home of [real, link]) {
      const env = { ...process.env, CXB_HOME: home };
      expect(resolveWorkspace(repo, env).endpoint).toBe(expected);
      expect(frozen.resolveWorkspace(repo, env).endpoint).toBe(expected);
    }
  } finally {
    for (const path of created.reverse()) fs.rmSync(path, { recursive: true, force: true });
    baseline.dispose();
  }
}, 30_000);

unixTest("Unix 连接前核验回退目录：只探测时不存在即视为未运行，需要时新建，已存在但不安全则拒绝且不改权限", () => {
  const socket = join("/tmp", `cxb-${process.getuid!()}`, "0123abcd-0123456789abcdef.sock");
  const missing = mockMissingFallbackDir();
  const mkdir = spyOn(fs, "mkdirSync").mockImplementation((() => undefined) as unknown as typeof fs.mkdirSync);
  const chmod = spyOn(fs, "chmodSync").mockImplementation((() => undefined) as unknown as typeof fs.chmodSync);
  try {
    expect(secureUnixSocketDirectory(socket, false)).toBe(false);
    expect(mkdir).not.toHaveBeenCalled();
  } finally { missing.mockRestore(); }
  for (const stats of [
    { isDirectory: true, uid: process.getuid!() + 1, mode: 0o40700 },
    { isDirectory: true, uid: process.getuid!(), mode: 0o40777 },
    { isDirectory: false, uid: process.getuid!(), mode: 0o120777 },
  ]) {
    mkdir.mockImplementation((() => { throw Object.assign(new Error("已存在"), { code: "EEXIST" }); }) as unknown as typeof fs.mkdirSync);
    const spy = mockFallbackStats(stats);
    try {
      expect(() => secureUnixSocketDirectory(socket, true)).toThrow("必须归当前用户所有且权限为 0700");
      expect(() => secureUnixSocketDirectory(socket, false)).toThrow("必须归当前用户所有且权限为 0700");
      expect(chmod).not.toHaveBeenCalled();
    } finally { spy.mockRestore(); }
  }
  mkdir.mockImplementation((() => undefined) as unknown as typeof fs.mkdirSync);
  const safe = mockFallbackStats({ isDirectory: true, uid: process.getuid!(), mode: 0o40700 });
  try {
    expect(secureUnixSocketDirectory(socket, true)).toBe(true);
    expect(chmod).toHaveBeenCalledTimes(1);
  } finally { safe.mockRestore(); mkdir.mockRestore(); chmod.mockRestore(); }
  expect(secureUnixSocketDirectory(join(temporary, "run", "0123456789abcdef.sock"), true)).toBe(true);
});

windowsTest("UNC 与扩展 UNC 的前缀规则保留 Rust 的 UNC 字面量", () => {
  // 纯字符串验证，避免无共享环境中的网络路径解析阻塞。
  const tail = "server\\share\\目录";
  expect(normalizeCanonicalPath(`\\\\?\\UNC\\${tail}`)).toBe(`UNC\\${tail}`);
  expect(normalizeCanonicalPath(`\\\\${tail}`)).toBe(`UNC\\${tail}`);
});

test("TS/Rust 对照：同仓库根与不同子目录", async () => {
  const root = initRepository();
  const a = await compareRust(root);
  expect(await compareRust(join(root, "a"))).toBe(a);
  expect(await compareRust(join(root, "a", "b"))).toBe(a);
}, 60000);

test("TS/Rust 对照：非仓库、空格与中文", async () => {
  const root = directory("混合 Case 与空格");
  const key = await compareRust(root);
  if (process.platform === "win32") {
    expect(await compareRust(root.toLowerCase())).toBe(key);
    expect(await compareRust(root.replaceAll("\\", "/"))).toBe(key);
  } else {
    expect(await compareRust(root)).toBe(key);
  }
}, 60000);

unixTest("TS/Rust 对照：/tmp 下的目录符号链接", async () => {
  const target = directory("Unix 符号链接目标");
  const link = join("/tmp", `cxb-ws-link-${randomUUID()}`);
  symlinkSync(target, link, "dir");
  try {
    const key = await compareRust(link);
    expect(await compareRust(target)).toBe(key);
  } finally {
    try { fs.unlinkSync(link); } catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error; }
  }
}, 45000);

windowsTest("TS/Rust 对照：目录 junction", async () => {
  const target = directory("junction 目标");
  const junction = join(temporary, "junction 入口");
  const result = runTool("cmd.exe", ["/d", "/c", "mklink", "/J", junction, target]);
  if (result.error || result.status !== 0) {
    console.warn(`跳过 junction 对照：mklink /J 失败，退出码 ${result.status}，错误码 ${result.error?.message ?? "未提供"}`);
    return;
  }
  expect(await compareRust(junction)).toBe(await compareRust(target));
}, 45000);

windowsTest("TS/Rust 对照：目录符号链接（mklink /D）", async () => {
  const target = directory("符号链接目标");
  const link = join(temporary, "目录符号链接");
  const result = runTool("cmd.exe", ["/d", "/c", "mklink", "/D", link, target]);
  if (result.error || result.status !== 0) {
    const reason = `mklink /D 不可用（需开发者模式或管理员权限），退出码 ${result.status}，错误码 ${(result.error as NodeJS.ErrnoException | undefined)?.code ?? "无"}`;
    console.warn(`跳过目录符号链接对照：${reason}`);
    return;
  }
  expect(await compareRust(link)).toBe(await compareRust(target));
}, 45000);

windowsTest("TS/Rust 对照：SUBST 映射盘符，结束后移除映射", async () => {
  const target = directory("SUBST 映射目标");
  const drive = [..."ZYXWVUTSRQPONMLKJI"].map((letter) => `${letter}:`).find((candidate) => !existsSync(`${candidate}\\`));
  if (!drive) {
    console.warn("跳过 SUBST 对照：没有可用的测试盘符。");
    return;
  }
  const result = runTool("subst.exe", [drive, target]);
  if (result.error || result.status !== 0) {
    const reason = `无法创建 ${drive} 映射，退出码 ${result.status}，错误码 ${(result.error as NodeJS.ErrnoException | undefined)?.code ?? "无"}`;
    console.warn(`跳过 SUBST 对照：${reason}`);
    return;
  }
  substMappings.add(drive);
  try {
    // 映射路径是否折叠到物理盘符以 Rust 实测为准，不预设两种路径必须同键。
    await compareRust(`${drive}\\`);
    await compareRust(target);
  } finally { removeSubstMapping(drive); }
  expect(existsSync(`${drive}\\`)).toBe(false);
}, 45000);

windowsTest("TS/Rust 对照：扩展长度路径", async () => {
  const target = directory("extended-path");
  expect(await compareRust(`\\\\?\\${target}`)).toBe(await compareRust(target));
}, 45000);

windowsTest("TS/Rust 对照：Windows 短文件名", async () => {
  const target = directory("long-directory-name-for-short-alias");
  const child = processes.add(Bun.spawn([
    join(process.env.SystemRoot ?? "C:\\Windows", "System32", "WindowsPowerShell", "v1.0", "powershell.exe"),
    "-NoProfile", "-NonInteractive", "-Command",
    '[Console]::OutputEncoding = [Text.UTF8Encoding]::new(); $fs = New-Object -ComObject Scripting.FileSystemObject; $fs.GetFolder($env:CXB_WORKSPACE_PROBE_PATH).ShortPath',
  ], { env: { ...privateTestEnv(), CXB_WORKSPACE_PROBE_PATH: target }, stdin: "ignore", stdout: "pipe", stderr: "pipe", windowsHide: true }));
  const stdout = new Response(child.stdout).text();
  const stderr = new Response(child.stderr).text();
  expect(await processes.exited(child)).toBe(0);
  const short = (await bounded(stdout, 1000, "读取短路径超时")).trim();
  await bounded(stderr, 1000, "读取短路径错误输出超时");
  if (short.toLowerCase() === target.toLowerCase()) {
    console.warn("跳过短文件名对照：测试卷未为目录分配 8.3 别名。");
    return;
  }
  expect(await compareRust(short)).toBe(await compareRust(target));
}, 45000);

windowsTest("TS/Rust 对照：本机可访问的 UNC 共享", async () => {
  const target = directory("UNC 中文路径");
  const unc = `\\\\localhost\\${target[0]}$${target.slice(2)}`;
  const child = processes.add(Bun.spawn([process.execPath, "-e",
    'import { statSync } from "node:fs"; try { if (!statSync(process.argv[1]).isDirectory()) process.exitCode = 2; } catch { process.exitCode = 2; }', unc,
  ], { env: privateTestEnv(), stdin: "ignore", stdout: "ignore", stderr: "ignore", windowsHide: true }));
  const code = await processes.exited(child);
  if (code === 2) {
    console.warn("跳过真实 UNC 对照：当前用户无法访问本机测试卷的管理共享；纯字符串前缀用例仍会执行。");
    return;
  }
  expect(code).toBe(0);
  // UNC 路径与盘符路径本就不是同一字符串；这里只断言各自与 Rust 一致。
  await compareRust(unc);
  await compareRust(`\\\\?\\UNC\\${unc.slice(2)}`);
}, 45000);

test("子进程已退出时，即使它的 PID 又被别的进程占用也不算遗留；没退出的照常上报", async () => {
  // 用本进程的 PID 模拟 PID 复用：这个 PID 上确实有活进程，但已经不是那个子进程了。
  let kills = 0;
  const fake = (exitCode: number | null) => ({ pid: process.pid, exitCode, exited: Promise.resolve(0), kill() { kills++; } }) as unknown as Subprocess;
  const reused = new ProcessTracker();
  reused.add(fake(0));
  await reused.cleanup();
  expect(kills).toBe(0);

  const leaked = new ProcessTracker();
  leaked.add(fake(null));
  const error = await leaked.cleanup().then(() => null, (reason: AggregateError) => reason);
  expect(kills).toBe(1);
  expect(String(error?.errors?.[0])).toContain("测试遗留进程已强制结束");
});
