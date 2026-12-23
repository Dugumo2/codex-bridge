import { afterEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { codexCommand } from "./upstream-isolation";

const created: string[] = [];
const linuxTest = test.skipIf(process.platform !== "linux");
const packageName = process.arch === "arm64" ? "codex-linux-arm64" : "codex-linux-x64";
const triple = process.arch === "arm64" ? "aarch64-unknown-linux-musl" : "x86_64-unknown-linux-musl";

function tempDir(): string {
  const root = mkdtempSync(join(tmpdir(), "cxb-upstream-layout-"));
  created.push(root);
  return root;
}

function writeFiles(root: string, files: Record<string, string>): void {
  for (const [name, body] of Object.entries(files)) {
    const file = join(root, name);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, body);
  }
}

afterEach(() => {
  for (const root of created.splice(0)) {
    if (!resolve(root).startsWith(resolve(tmpdir()) + sep)) throw new Error("拒绝删除越界目录");
    rmSync(root, { recursive: true, force: true });
  }
});

function npmLayout(files: Record<string, string>) {
  const root = tempDir();
  writeFiles(root, {
    "node_modules/@openai/codex/bin/codex.js": "",
    ...files,
  });
  const script = join(root, "node_modules", "@openai", "codex", "bin", "codex.js");
  const entry = join(root, "bin", "codex");
  mkdirSync(dirname(entry), { recursive: true });
  symlinkSync(script, entry);
  return { root, entry, at: (name: string) => join(root, name) };
}

linuxTest("Linux 的 npm 入口优先解析平台包原生程序", () => {
  const layout = npmLayout({
    [`node_modules/@openai/${packageName}/package.json`]: "{}",
    [`node_modules/@openai/${packageName}/vendor/${triple}/bin/codex`]: "",
  });
  const native = layout.at(`node_modules/@openai/${packageName}/vendor/${triple}/bin/codex`);
  expect(codexCommand(["--version"], layout.entry)).toEqual([native, "--version"]);
});

linuxTest("平台包缺席时退回包内 vendor", () => {
  const layout = npmLayout({
    [`node_modules/@openai/codex/vendor/${triple}/bin/codex`]: "",
  });
  const native = layout.at(`node_modules/@openai/codex/vendor/${triple}/bin/codex`);
  expect(codexCommand(["--version"], layout.entry)).toEqual([native, "--version"]);
});

linuxTest("解析不到原生程序时保留原入口", () => {
  const layout = npmLayout({});
  expect(codexCommand(["--version"], layout.entry)).toEqual([layout.entry, "--version"]);
});

linuxTest("非 codex.js 入口保留原样", () => {
  const root = tempDir();
  const entry = join(root, "bin", "codex");
  writeFiles(root, { "bin/codex": "" });
  expect(codexCommand(["--version"], entry)).toEqual([entry, "--version"]);
});
