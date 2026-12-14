import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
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
function withoutToolchain(locale?: string): NodeJS.ProcessEnv {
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
  if (locale) {
    for (const name of ["LC_ALL", "LANG", "LC_CTYPE"]) delete env[name];
    env.LC_CTYPE = locale;
  }
  return env;
}

function installShell(): string {
  return process.platform === "darwin" ? "/bin/bash" : "bash";
}

function install(prefix: string, env?: NodeJS.ProcessEnv) {
  if (process.platform === "win32") {
    return spawnSync(pwshPath(), ["-NoProfile", "-File", join(repo, "install.ps1"), "-Prefix", prefix], { encoding: "utf8", timeout: 60_000, env });
  }
  return spawnSync(installShell(), [join(repo, "install.sh"), "--prefix", prefix], { encoding: "utf8", timeout: 60_000, env });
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
  "scripts/cxb.js": "x", [brokerFile]: "x", "skill/cxb/SKILL.md": "x", "prompts/collab.md": "x", "bin/cxb": "x",
};

function expectAccepted(prefix: string, exists: boolean, locale?: string) {
  const before = exists ? listing(prefix) : [];
  const result = install(prefix, withoutToolchain(locale));
  const output = `${result.stdout}${result.stderr}`;
  expect(result.status).not.toBe(0);
  expect(output).not.toContain("没有 cxb 安装标记");
  expect(output).toContain("缺少 bun、codex、cargo");
  if (exists) expect(listing(prefix)).toEqual(before);
  else expect(existsSync(prefix)).toBe(false);
}

for (const [label, entries, relative] of [
  ["旧安装的 bin 混有别的工具", { ...legacyLayout, "bin/other-tool": "x" }, join("bin", "other-tool")],
  ["旧安装的 scripts 混有别的文件", { ...legacyLayout, "scripts/notes.txt": "x" }, join("scripts", "notes.txt")],
  ["旧安装的 prompts 里有多余子目录", { ...legacyLayout, "prompts/sub/x.md": "x" }, join("prompts", "sub")],
  ["旧安装的 skill 里有多余目录", { ...legacyLayout, "skill/other/SKILL.md": "x" }, join("skill", "other")],
  ["旧安装的 prompts 里有用户自己的 .md", { ...legacyLayout, "prompts/my-notes.md": "x" }, join("prompts", "my-notes.md")],
  ["旧安装的 bin 里有同名 .DS_Store 目录", { ...legacyLayout, "bin/.DS_Store/notes.txt": "x" }, join("bin", ".DS_Store")],
] as const) test(`安装前缀拒绝并保留原内容：${label}`, () => {
  const prefix = prefixWith(entries);
  const before = listing(prefix);
  const result = install(prefix, withoutToolchain());
  const output = `${result.stdout}${result.stderr}`;
  expect(result.status).not.toBe(0);
  expect(output).toContain("不属于 cxb");
  expect(output).toContain(relative);
  expect(output).not.toContain("缺少");
  expect(listing(prefix)).toEqual(before);
}, 60_000);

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

unixTest("旧安装子目录是符号链接时拒绝并保留链接目标", () => {
  const prefix = prefixWith(legacyLayout);
  const outside = mkdtempSync(join(tmpdir(), "cxb-install-target-"));
  roots.push(outside);
  writeFileSync(join(outside, "other-tool"), "x");
  rmSync(join(prefix, "bin"), { recursive: true, force: true });
  symlinkSync(outside, join(prefix, "bin"), "dir");
  const before = listing(prefix);
  const result = install(prefix, withoutToolchain());
  const output = `${result.stdout}${result.stderr}`;
  expect(result.status).not.toBe(0);
  expect(output).toContain("不属于 cxb");
  expect(output).toContain("bin");
  expect(output).not.toContain("缺少");
  expect(listing(prefix)).toEqual(before);
  expect(readdirSync(outside)).toEqual(["other-tool"]);
}, 60_000);

for (const [label, target] of [
  ["空前缀目录", ""],
  ["旧安装的 bin 目录", "bin"],
] as const) unixTest(`无法列出${label}时拒绝安装且不改动原内容`, () => {
  const prefix = prefixWith(target ? legacyLayout : {});
  const protectedDir = target ? join(prefix, target) : prefix;
  const before = listing(prefix);
  chmodSync(protectedDir, 0o300);
  let result;
  try {
    // root 等环境下 0300 仍可列出，这条用例在那里不适用；只在确实列不出时断言拒绝。
    let listable = true;
    try { readdirSync(protectedDir); } catch { listable = false; }
    if (listable) {
      console.warn(`跳过：当前用户在权限 0300 下仍能列出 ${protectedDir}`);
      return;
    }
    result = install(prefix, withoutToolchain());
  } finally {
    chmodSync(protectedDir, 0o700);
  }
  const output = `${result!.stdout}${result!.stderr}`;
  expect(result!.status).not.toBe(0);
  expect(output).toContain("无法列出安装目录");
  expect(output).not.toContain("缺少");
  expect(listing(prefix)).toEqual(before);
}, 60_000);

unixTest("安装中的展开错误经退出钩子仍非零退出", () => {
  const root = mkdtempSync(join(tmpdir(), "cxb-install-trap-"));
  roots.push(root);
  const copied = join(root, "install.sh");
  const source = readFileSync(join(repo, "install.sh"), "utf8");
  const traps = source.match(/^trap .* EXIT$/gm) ?? [];
  expect(traps).toHaveLength(1);
  const trapLine = traps[0];
  writeFileSync(copied, source.replace(trapLine + "\n", trapLine + "\n" + ': "${cxb_trap_probe_unset}"' + "\n"));
  const result = spawnSync(installShell(), [copied, "--prefix", join(root, "prefix")], { encoding: "utf8", timeout: 60_000, env: withoutToolchain() });
  expect(result.status).not.toBe(0);
  expect(result.stderr).toContain("unbound variable");
  expect(result.stderr).not.toContain("安装完成");
}, 60_000);

unixTest("macOS 留下的 .DS_Store 不算外来条目：旧安装布局与只有 .DS_Store 的目录都可以安装", () => {
  expectAccepted(prefixWith({ ...legacyLayout, ".DS_Store": "x" }), true);
  expectAccepted(prefixWith({ ".DS_Store": "x" }), true);
}, 60_000);

// macOS 自带 bash 3.2 在 UTF-8 locale 下会把紧跟在 $name 后的中文字节当成变量名的一部分。
unixTest("UTF-8 locale 下缺多个依赖时非零退出并列出全部缺失项", () => {
  expectAccepted(prefixWith({}), true, process.platform === "darwin" ? "UTF-8" : "C.UTF-8");
}, 60_000);
