import { expect, test } from "bun:test";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import pkg from "../package.json";
import { loadTemplateWithMeta } from "./config";

const repo = join(import.meta.dir, "..");
const json = (path: string) => JSON.parse(readFileSync(join(repo, path), "utf8"));

test("插件版本与 cxb 一致，市场清单指向插件目录", () => {
  const manifest = json("plugin/.claude-plugin/plugin.json");
  expect(manifest.version).toBe(pkg.version);
  expect(json(".claude-plugin/marketplace.json").plugins).toEqual([expect.objectContaining({ name: manifest.name, source: "./plugin" })]);
});

const prompts = join(repo, "src/prompts");
const chinese = join(prompts, "zh-CN");

test.each([
  ["英文", "plugin/skills/cxb/SKILL.md", ["| Template | Purpose | Suggested sandbox |", "(from options)"], () => prompts],
  ["中文", "plugin/SKILL.zh-CN.md", ["| 模板 | 用途 | 建议沙箱 |", "（按参数）"], (file: string) => existsSync(join(chinese, file)) ? chinese : prompts],
] as const)("%s技能里的模板表与内置模板一致", (_name, path, [header, none], directory) => {
  const rows = readdirSync(prompts).filter((file) => file.endsWith(".md")).sort().map((file) => {
    const { meta } = loadTemplateWithMeta(file.replace(/\.md$/, ""), directory(file));
    return `| \`${meta.name}\` | ${meta.description} | ${meta.sandbox ?? none} |`;
  });
  const skill = readFileSync(join(repo, path), "utf8").replace(/\r\n/g, "\n");
  expect(skill).toContain([header, "|---|---|---|", ...rows, ""].join("\n"));
});

test("中文版模板和技能与英文版结构对得上", () => {
  const files = readdirSync(prompts);
  expect(readdirSync(chinese).filter((file) => !files.includes(file))).toEqual([]);
  const outline = (path: string) => readFileSync(join(repo, path), "utf8").split(/\r?\n/)
    .flatMap((line) => /^(#+|\s*-|\||```)/.exec(line)?.[1] ?? []);
  expect(outline("plugin/skills/cxb/SKILL.md")).toEqual(outline("plugin/SKILL.zh-CN.md"));
});
