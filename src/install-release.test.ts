import { afterAll, afterEach, beforeAll, beforeEach, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import pkg from "../package.json";
import { Processes, privateEnv, until } from "./cxb/test-fixtures/main-test-support";
import { BROKER_BIN, removeDirWithRetry, writeMockCodexScript } from "./test-support/broker-harness";
import { brokerExeName, homeEnv } from "./test-support/platform-fixtures";
import { secureUnixSocketDirectory, unixBrokerSocketPath } from "./cxb/workspace";

// 用本机的发布服务器走完「安装包安装 → 更新 → 卸载」；broker 用当前构建，CLI 改写版本号来模拟新旧两版。
const repo = join(import.meta.dir, "..");
const windows = process.platform === "win32";
const OLD = "0.0.1";
const NEW = "0.0.2";
const LIMIT = 120_000;
const asset = windows ? "cxb-windows-x64.zip"
  : `cxb-${process.platform === "darwin" ? "macos" : "linux"}-${process.arch}.tar.gz`;
const installer = windows ? "install.ps1" : "install.sh";

let releases: string;
let server: ReturnType<typeof Bun.serve>;
let latest = OLD;
let base: string;
/** 安装包开始下载时执行，用来模拟下载期间发生的事。 */
let onPackage: () => Promise<unknown> = async () => undefined;

let dir: string;
let prefix: string;
let skills: string;
let data: string;
let workspace: string;
let env: NodeJS.ProcessEnv;
let processes: Processes;

function sums(directory: string): string {
  return readdirSync(directory).map((name) => `${createHash("sha256").update(readFileSync(join(directory, name))).digest("hex")}  ${name}\n`).join("");
}

beforeAll(async () => {
  releases = mkdtempSync(join(tmpdir(), "cxb-releases-"));
  const built = await Bun.build({ entrypoints: [join(repo, "src/cxb/main.ts")], target: "bun" });
  const cli = await built.outputs[0]!.text();
  expect(cli.split(`version: "${pkg.version}"`)).toHaveLength(2);
  for (const version of [OLD, NEW]) {
    const stage = join(releases, `stage-${version}`);
    mkdirSync(join(stage, "scripts"), { recursive: true });
    writeFileSync(join(stage, "scripts", "cxb.js"), cli.replace(`version: "${pkg.version}"`, `version: "${version}"`));
    cpSync(BROKER_BIN, join(stage, "scripts", brokerExeName()));
    cpSync(join(repo, "src/prompts"), join(stage, "prompts"), { recursive: true });
    cpSync(join(repo, "plugin/skills/cxb"), join(stage, "skill/cxb"), { recursive: true });
    cpSync(join(repo, "plugin/SKILL.zh-CN.md"), join(stage, "skill/cxb/SKILL.zh-CN.md"));
    writeFileSync(join(stage, "skill/cxb/LICENSE.txt"), `版本 ${version}\n`);
    const out = join(releases, version);
    mkdirSync(out);
    const tar = windows ? join(process.env.SystemRoot!, "System32", "tar.exe") : "tar";
    const packed = Bun.spawnSync([tar, ...(windows ? ["-a", "-cf"] : ["-czf"]), join(out, asset), "scripts", "prompts", "skill"], { cwd: stage });
    expect(packed.exitCode).toBe(0);
    const script = readFileSync(join(repo, installer), "utf8");
    const stamped = script.replace(/^(\$ReleaseVersion = |release_version=)""/m, `$1"${version}"`);
    expect(stamped).not.toBe(script);
    writeFileSync(join(out, installer), stamped);
    writeFileSync(join(out, "SHA256SUMS"), sums(out));
  }
  server = Bun.serve({ port: 0, hostname: "127.0.0.1", async fetch(request) {
    const path = new URL(request.url).pathname;
    if (path.endsWith("/latest")) return new Response(null, { status: 302, headers: { location: `${base}/tag/v${latest}` } });
    const match = /^(?:\/broken-(package|installer))?\/download\/v([\d.]+)\/([\w.-]+)$/.exec(path);
    if (!match) return new Response("没有", { status: 404 });
    // /broken-package、/broken-installer 下的安装包、安装脚本内容不对，模拟下载损坏。
    if (match[3] === asset) await onPackage();
    if (match[3] === { package: asset, installer }[match[1]!]) return new Response("坏的");
    return new Response(Bun.file(join(releases, match[2]!, match[3]!)));
  } });
  base = `http://127.0.0.1:${server.port}`;
}, LIMIT);
afterAll(async () => { await server.stop(true); await removeDirWithRetry(releases); });

beforeEach(() => {
  latest = OLD;
  onPackage = async () => undefined;
  // macOS 的临时目录经过符号链接，而 bun 报告的脚本路径是解析后的；这里统一用解析后的路径。
  dir = realpathSync(mkdtempSync(join(tmpdir(), "cxb-release-")));
  prefix = join(dir, "安 装");
  skills = join(dir, "技 能");
  data = join(dir, "data");
  workspace = join(dir, "ws");
  const mock = join(dir, "mock");
  for (const path of [data, workspace, mock]) mkdirSync(path);
  writeMockCodexScript(mock, readFileSync(join(import.meta.dir, "cxb/test-fixtures/doctor-codex.ts"), "utf8"));
  if (process.platform === "linux") writeFileSync(join(mock, "bwrap"), "#!/bin/sh\n", { mode: 0o755 });
  env = { ...privateEnv(process.env), ...homeEnv(dir), CODEX_HOME: dir, CXB_HOME: data, CXB_RELEASE_BASE_URL: base,
    NO_PROXY: "127.0.0.1", PATH: `${mock}${delimiter}${process.env.PATH}`, DOCTOR_TEST_PIDS: join(dir, "pids") };
  delete env.CXB_BROKER_BIN;
  processes = new Processes();
});
afterEach(async () => {
  processes.readRegistry(join(dir, "pids"));
  await processes.cleanup();
  await removeDirWithRetry(dir);
}, 60_000);

const run = (file: string, args: string[], extra: NodeJS.ProcessEnv = {}) =>
  processes.run(file, args, { cwd: workspace, env: { ...env, ...extra }, limitMs: 60_000, onStderr: (line) => processes.log(line) });

/** 与 README 的一行命令同样的方式：不落成文件，直接执行下载到的脚本。 */
function installFromWeb(version: string, extra: NodeJS.ProcessEnv = {}) {
  const url = `${base}/download/v${version}/${installer}`;
  return windows
    ? run("pwsh", ["-NoProfile", "-c", `& ([scriptblock]::Create((irm ${url}))) -Prefix '${prefix}' -SkillDir '${skills}'`], extra)
    : run("bash", ["-c", `curl -fsSL ${url} | bash -s -- --prefix '${prefix}' --skill-dir '${skills}'`], extra);
}

const cxb = (...args: string[]) => windows
  ? run("pwsh", ["-NoProfile", "-c", `& cmd /d /c '"${join(prefix, "bin", "cxb.cmd")}" ${args.join(" ")}'; exit $LASTEXITCODE`])
  : run(join(prefix, "bin", "cxb"), args);

const marker = () => JSON.parse(readFileSync(join(prefix, ".cxb-install"), "utf8"));
const files = () => readdirSync(prefix, { recursive: true, encoding: "utf8" }).sort();
const license = (root: string) => readFileSync(join(root, "cxb", "LICENSE.txt"), "utf8");

async function installed() {
  const result = await installFromWeb(OLD);
  if (windows) expect(result.stderr).toBe("");
  expect(result.stdout).toContain(`安装完成：${prefix}`);
  expect(result.code).toBe(0);
  expect(marker()).toEqual({ version: OLD, source: "release", skillDir: skills });
}

test("更新会先让空闲的 broker 退出，换成新版并更新注册的技能；已是最新时不动", async () => {
  await installed();
  expect((await cxb("--version")).stdout.trim()).toBe(`cxb ${OLD}`);
  expect((await cxb("update")).stdout).toContain(`已是最新版本 ${OLD}`);
  // 拉起真实 broker 并让它空闲，Windows 上此时安装目录里的程序被占用。
  const listed = await cxb("ls", "--json", "-v");
  expect(listed.code).toBe(0);
  expect(listed.stderr).toContain("候选进程已拉起");
  writeFileSync(join(prefix, "用户文件.txt"), "x");
  latest = NEW;
  const updated = await cxb("update", "--json");
  expect(updated.stderr).not.toContain("找不到");
  expect(updated.code).toBe(0);
  expect(JSON.parse(updated.stdout)).toEqual({ ok: true, command: "update", updated: true, from: OLD, version: NEW, prefix });
  expect((await cxb("--version")).stdout.trim()).toBe(`cxb ${NEW}`);
  expect(marker()).toEqual({ version: NEW, source: "release", skillDir: skills });
  expect([license(join(prefix, "skill")), license(skills)]).toEqual([`版本 ${NEW}\n`, `版本 ${NEW}\n`]);
  expect(existsSync(join(prefix, "用户文件.txt"))).toBe(true);
}, LIMIT);

test("安装脚本和注册的技能跟着界面语言走，cxb 的 language 设置优先", async () => {
  const skill = () => readFileSync(join(skills, "cxb", "SKILL.md"), "utf8");
  const source = (path: string) => readFileSync(join(repo, path), "utf8");
  await installed();
  expect(skill()).toBe(source("plugin/SKILL.zh-CN.md"));
  expect(readdirSync(join(skills, "cxb")).sort()).toEqual(["LICENSE.txt", "SKILL.md"]);
  const english = await installFromWeb(OLD, { LC_ALL: "en_US.UTF-8" });
  expect(english.code).toBe(0);
  expect(english.stdout).toContain(`Installed: ${prefix}`);
  expect(english.stdout.replaceAll(prefix, "").replaceAll(skills, "")).not.toMatch(/\p{Script=Han}/u);
  expect(skill()).toBe(source("plugin/skills/cxb/SKILL.md"));
  mkdirSync(data, { recursive: true });
  writeFileSync(join(data, "config.json"), '{"other":{"language":"en"},"language" : "zh"}');
  expect((await installFromWeb(OLD, { LC_ALL: "en_US.UTF-8" })).stdout).toContain(`安装完成：${prefix}`);
  expect(skill()).toBe(source("plugin/SKILL.zh-CN.md"));
}, LIMIT);

test("安装包或安装脚本的校验和不对时停止，原有安装不变", async () => {
  await installed();
  latest = NEW;
  const before = files();
  for (const [broken, name] of [["package", asset], ["installer", installer]] as const) {
    env.CXB_RELEASE_BASE_URL = `${base}/broken-${broken}`;
    const result = await cxb("update");
    expect(result.code).toBe(1);
    expect(result.stderr).toContain(`${name} 的校验和不对`);
    expect(files()).toEqual(before);
    expect(marker().version).toBe(OLD);
  }
}, LIMIT);

test("用户删掉注册的技能后，更新不再装回去", async () => {
  await installed();
  rmSync(join(skills, "cxb"), { recursive: true });
  latest = NEW;
  expect((await cxb("update")).code).toBe(0);
  expect(marker()).toEqual({ version: NEW, source: "release", skillDir: null });
  expect(existsSync(join(skills, "cxb"))).toBe(false);
}, LIMIT);

/** 只应答握手、健康信息和关闭请求的 broker，关闭一律回「正忙」。 */
async function busyBroker(root: string): Promise<net.Server> {
  const key = "0123456789abcdef";
  mkdirSync(join(data, "workspaces", key), { recursive: true });
  const address = windows ? `\\\\.\\pipe\\cxb-${key}` : unixBrokerSocketPath(data, key);
  if (!windows) {
    mkdirSync(dirname(address), { recursive: true, mode: 0o700 });
    secureUnixSocketDirectory(address, true);
  }
  const fake = net.createServer((socket) => {
    let buffer = "";
    socket.on("error", () => undefined);
    socket.on("data", (chunk) => {
      buffer += chunk.toString("utf8");
      for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
        const message = JSON.parse(buffer.slice(0, end)); buffer = buffer.slice(end + 1);
        if (message.id === undefined) continue;
        const reply = message.method === "broker/shutdown" ? { error: { code: -32001, message: "忙" } }
          : { result: message.method === "broker/health" ? { workspace: root } : {} };
        socket.write(`${JSON.stringify({ jsonrpc: "2.0", id: message.id, ...reply })}\n`);
      }
    });
  });
  await new Promise<void>((done, reject) => { fake.once("error", reject); fake.listen(address, done); });
  return fake;
}

test("有任务在跑或访问不了发布地址时，更新和卸载都不改动文件", async () => {
  await installed();
  latest = NEW;
  const before = files();
  const fake = await busyBroker("忙碌的工作区");
  try {
    for (const command of ["update", "uninstall"]) {
      const result = await cxb(command);
      expect(result.code).toBe(8);
      expect(result.stderr).toContain("忙碌的工作区");
    }
  } finally { fake.close(); }
  env.CXB_RELEASE_BASE_URL = "http://127.0.0.1:9";
  const offline = await cxb("update");
  expect(offline.code).toBe(1);
  expect(offline.stderr).toContain("请检查网络或代理");
  expect(files()).toEqual(before);
}, LIMIT);

test("下载安装包期间又开始了任务时，不替换文件", async () => {
  await installed();
  latest = NEW;
  const before = files();
  let fake: net.Server | undefined;
  onPackage = async () => { fake = await busyBroker("刚开始忙的工作区"); };
  try {
    const result = await cxb("update");
    expect(result.code).toBe(8);
    expect(result.stderr).toContain("刚开始忙的工作区");
    expect(files()).toEqual(before);
    expect(marker().version).toBe(OLD);
  } finally { fake?.close(); }
}, LIMIT);

for (const purge of [false, true]) test(`卸载只删 cxb 自己的文件，${purge ? "--purge 连设置和记录一起删" : "默认保留设置和记录"}`, async () => {
  await installed();
  writeFileSync(join(prefix, "用户文件.txt"), "x");
  writeFileSync(join(data, "config.json"), "{}");
  writeFileSync(join(prefix, "bin", "别的工具"), "x");
  for (const path of ["workspaces/0123456789abcdef", "workspaces/别的目录", "templates"]) mkdirSync(join(data, path), { recursive: true });
  for (const path of ["别的文件.txt", "templates/模板.md", "templates/别的.docx"]) writeFileSync(join(data, path), "x");
  const result = await cxb("uninstall", ...(purge ? ["--purge"] : []));
  expect(result.code).toBe(0);
  expect(result.stderr).not.toContain("找不到");
  await until(() => readdirSync(join(prefix, "bin")).length === 1, 15_000, "命令文件没有删掉");
  expect(files()).toEqual(["bin", join("bin", "别的工具"), "用户文件.txt"]);
  expect(existsSync(join(skills, "cxb"))).toBe(false);
  const kept = ["templates", join("templates", "别的.docx"), "workspaces", join("workspaces", "别的目录"), "别的文件.txt"];
  const removed = ["config.json", join("templates", "模板.md"), join("workspaces", "0123456789abcdef")];
  const left = readdirSync(data, { recursive: true, encoding: "utf8" }).sort();
  if (purge) expect(left).toEqual(kept.sort());
  else expect(left).toEqual(expect.arrayContaining([...kept, ...removed]));
}, LIMIT);
