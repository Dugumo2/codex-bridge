import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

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

function install(prefix: string) {
  if (process.platform === "win32") {
    const pwsh = Bun.which("pwsh");
    if (!pwsh) throw new Error("找不到 pwsh：install.ps1 需要 PowerShell 7");
    return spawnSync(pwsh, ["-NoProfile", "-File", join(repo, "install.ps1"), "-Prefix", prefix], { encoding: "utf8", timeout: 60_000 });
  }
  return spawnSync("bash", [join(repo, "install.sh"), "--prefix", prefix], { encoding: "utf8", timeout: 60_000 });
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
