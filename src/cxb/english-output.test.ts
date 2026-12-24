// 英文界面：语言在进程启动时定下，所以每条都另起一个命令行进程。
import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import { BROKER_BIN, writeMockCodexScript } from "../test-support/broker-harness";
import { homeEnv } from "../test-support/platform-fixtures";
import { COMMANDS } from "./args";
import { Processes, privateEnv, removeTemp } from "./test-fixtures/main-test-support";

const CHINESE = /[\p{Script=Han}\u3000-\u303f\uff00-\uffef]/u;

let dir: string;
let home: string;
let processes: Processes;
let env: NodeJS.ProcessEnv;
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "cxb-english-"));
  home = join(dir, "home");
  const mock = join(dir, "mock");
  for (const path of [home, mock]) mkdirSync(path);
  writeMockCodexScript(mock, readFileSync(join(import.meta.dir, "test-fixtures/doctor-codex.ts"), "utf8"));
  if (process.platform === "linux") writeFileSync(join(mock, "bwrap"), "#!/bin/sh\n", { mode: 0o755 });
  env = { ...privateEnv(process.env), ...homeEnv(dir), CXB_HOME: home, CODEX_HOME: home, CXB_BROKER_BIN: BROKER_BIN,
    PATH: `${mock}${delimiter}${process.env.PATH}`, DOCTOR_TEST_PIDS: join(dir, "pids"), LC_ALL: "en_US.UTF-8" };
  processes = new Processes();
});
afterEach(async () => {
  processes.readRegistry(join(dir, "pids"));
  await processes.cleanup();
  await removeTemp(dir);
}, 30_000);

const cxb = (args: string[]) => processes.run(process.execPath, [join(import.meta.dir, "main.ts"), ...args], { cwd: dir, env, limitMs: 60_000 });

test("总帮助和每个命令的帮助都没有中文，每行不超过 100 列", async () => {
  const helps = await Promise.all([[], ...Object.keys(COMMANDS).map((name) => [name])].map((args) => cxb([...args, "--help"])));
  expect(helps).toHaveLength(14);
  for (const help of helps) {
    expect(help.code).toBe(0);
    expect(help.stdout).toContain("Usage");
    expect(help.stdout).not.toMatch(CHINESE);
    expect(Math.max(...help.stdout.split("\n").map((line) => line.length))).toBeLessThanOrEqual(100);
  }
  // 折行只换位置，不切断单词。
  expect(helps[0]!.stdout.replace(/\s+/g, " ")).toContain("The model catalog decides (cxb doctor -v lists it); values it does not list are still sent");
}, 60_000);

test("用法错误、配置与诊断输出是英文，JSON 代号不随语言变", async () => {
  const usage = await cxb(["show"]);
  expect(usage.stderr).toContain("show takes 1 positional argument(s).");
  const failed = JSON.parse((await cxb(["show", "--json"])).stderr);
  expect(failed.error).toMatchObject({ code: "USAGE", command: "show" });
  for (const args of [["config"], ["config", "timeout", "9", "-v"], ["config", "templates"], ["doctor", "-v"]]) {
    const result = await cxb(args);
    // 临时目录名是测试自己起的中文，不算输出文字。
    const text = `${result.stdout}${result.stderr}`.replaceAll(dir, "");
    expect(text).not.toBe("");
    expect(text).not.toMatch(CHINESE);
  }
}, 60_000);

test("language 设置优先于环境变量，从下一条命令起生效", async () => {
  expect((await cxb(["config", "language", "zh", "-v"])).stderr).toContain("from the next command");
  expect((await cxb(["config"])).stdout).toContain("配置文件：");
  await cxb(["config", "language", "--unset"]);
  expect((await cxb(["config"])).stdout).toContain("Config file: ");
  expect(JSON.parse(readFileSync(join(home, "config.json"), "utf8"))).toEqual({});
}, 60_000);
