import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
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

test("技能里的模板表与内置模板一致", () => {
  const prompts = join(repo, "src/prompts");
  const rows = readdirSync(prompts).sort().map((file) => {
    const { meta } = loadTemplateWithMeta(file.replace(/\.md$/, ""), prompts);
    return `| \`${meta.name}\` | ${meta.description} | ${meta.sandbox ?? "（按参数）"} |`;
  });
  const skill = readFileSync(join(repo, "plugin/skills/cxb/SKILL.md"), "utf8").replace(/\r\n/g, "\n");
  expect(skill).toContain(["| 模板 | 用途 | 建议沙箱 |", "|---|---|---|", ...rows, ""].join("\n"));
});
