import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

// 只验证安装前的前缀检查：被拒绝的前缀在构建前就失败，且不删除任何内容。
const repo = join(import.meta.dir, "..");
const roots: string[] = [];
afterEach(() => { for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true }); });

function prefixWith(entries: Record<string, string>): string {
  const root = mkdtempSync(join(tmpdir(), "cxb-install-prefix-"));
  roots.push(root);
  for (const [path, content] of Object.entries(entries)) {
    mkdirSync(join(root, path, ".."), { recursive: true });
    writeFileSync(join(root, path), content);
  }
  return root;
}

function pwshPath(): string {
  const pwsh = Bun.which("pwsh");
  if (!pwsh) throw new Error("找不到 pwsh：install.ps1 需要 PowerShell 7");
  return pwsh;
}

// 放行的前缀会走到依赖检查；PATH 里不放 bun、codex、cargo，让脚本停在那里，不会真的构建或替换。
function withoutToolchain(): NodeJS.ProcessEnv {
  const path = process.platform === "win32"
    ? [dirname(pwshPath()), join(process.env.SystemRoot ?? process.env.windir!, "System32")].join(";")
    : "/usr/bin:/bin";
  for (const tool of ["bun", "codex", "cargo"]) {
    const found = Bun.which(tool, { PATH: path });
    if (found) throw new Error(`受限 PATH 里仍能找到 ${tool}（${found}），无法让安装脚本停在依赖检查`);
  }
  const env: NodeJS.ProcessEnv = {};
  for (const [name, value] of Object.entries(process.env)) if (name.toUpperCase() !== "PATH") env[name] = value;
  env.PATH = path;
  return env;
}

function install(prefix: string, env?: NodeJS.ProcessEnv) {
  if (process.platform === "win32") {
    return spawnSync(pwshPath(), ["-NoProfile", "-File", join(repo, "install.ps1"), "-Prefix", prefix], { encoding: "utf8", timeout: 60_000, env });
  }
  return spawnSync("bash", [join(repo, "install.sh"), "--prefix", prefix], { encoding: "utf8", timeout: 60_000, env });
}

function listing(root: string): string[] {
  return readdirSync(root, { recursive: true, encoding: "utf8" }).sort();
}

for (const [label, entries] of [
  ["共享前缀里有别的工具", { "bin/other-tool": "x", "share/doc.txt": "x", "scripts/cxb.js": "x" }],
  ["只有 cxb 子目录名但没有装过 cxb", { "bin/other-tool": "x" }],
  ["根下有其他文件", { "notes.txt": "x" }],
] as const) test(`安装前缀非空且没有安装标记时拒绝并保留原内容：${label}`, () => {
  const prefix = prefixWith(entries);
  const before = listing(prefix);
  const result = install(prefix);
  expect(result.status).not.toBe(0);
  expect(`${result.stdout}${result.stderr}`).toContain("没有 cxb 安装标记");
  expect(listing(prefix)).toEqual(before);
  for (const path of Object.keys(entries)) expect(existsSync(join(prefix, path))).toBe(true);
}, 60_000);

const brokerFile = process.platform === "win32" ? "scripts/cxb-broker.exe" : "scripts/cxb-broker";
const legacyLayout = {
  "scripts/cxb.js": "x", [brokerFile]: "x", "skill/cxb/SKILL.md": "x", "prompts/run.md": "x", "bin/cxb": "x",
};

function expectAccepted(prefix: string, exists: boolean) {
  const before = exists ? listing(prefix) : [];
  const result = install(prefix, withoutToolchain());
  const output = `${result.stdout}${result.stderr}`;
  expect(result.status).not.toBe(0);
  expect(output).not.toContain("没有 cxb 安装标记");
  expect(output).toContain("缺少");
  if (exists) expect(listing(prefix)).toEqual(before);
  else expect(existsSync(prefix)).toBe(false);
}

for (const [label, entries] of [
  ["有安装标记，即使还有别的内容", { ".cxb-install": "x", "notes.txt": "x", "scripts/cxb.js": "x" }],
  ["空目录", {}],
  ["加标记以前的旧安装布局", legacyLayout],
] as const) test(`安装前缀可以安装时通过前缀检查并保留原内容：${label}`, () => {
  expectAccepted(prefixWith(entries), true);
}, 60_000);

test("安装前缀可以安装时通过前缀检查：目录不存在", () => {
  expectAccepted(join(prefixWith({}), "absent"), false);
}, 60_000);

const unixTest = process.platform === "win32" ? test.skip : test;

unixTest("macOS 留下的 .DS_Store 不算外来条目：旧安装布局与只有 .DS_Store 的目录都可以安装", () => {
  expectAccepted(prefixWith({ ...legacyLayout, ".DS_Store": "x" }), true);
  expectAccepted(prefixWith({ ".DS_Store": "x" }), true);
}, 60_000);
