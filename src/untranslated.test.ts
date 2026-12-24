import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { untranslatedRust, untranslatedTypeScript } from "./test-support/untranslated";

const repo = join(import.meta.dir, "..");
const sources = (root: string, wanted: (path: string) => boolean) => readdirSync(join(repo, root), { recursive: true, encoding: "utf8" })
  .map((path) => path.replaceAll("\\", "/")).filter(wanted).map((path) => ({ path, text: readFileSync(join(repo, root, path), "utf8") }));

test("命令行里给人看的中文都配了英文", () => {
  // log-events.ts 用一张中英对照表，读旧日志也要按中文名查。
  const files = sources("src", (path) => path.endsWith(".ts") && !path.endsWith(".test.ts") && !/test-(support|fixtures)\//.test(path)
    && path !== "cxb/log-events.ts");
  expect(files.length).toBeGreaterThan(50);
  expect(files.flatMap(({ path, text }) => untranslatedTypeScript(path, text))).toEqual([]);
});

test("broker 里给人看的中文都配了英文", () => {
  const files = sources("broker-rs/src", (path) => path.endsWith(".rs") && !/(^|\/)(tests|tree_tests|test_support)(\/|\.rs)|_tests\.rs$/.test(path));
  expect(files.length).toBeGreaterThan(50);
  // 编号、测试数据和只进内部日志的文件名，不给用户看。
  const internal = /"(停止临时-|预算\{|\\n\\"|测试注入|填满发送缓冲|threads\.json)/;
  expect(files.flatMap(({ path, text }) => untranslatedRust(path, text)).filter((line) => !internal.test(line))).toEqual([]);
});

test("检查本身认得出漏掉的译文", () => {
  expect(untranslatedTypeScript("a.ts", 'f(tr("好", "ok")); g(`${x}，坏`); h(tr("好", "没翻"));')).toEqual(["a.ts:1 ，坏", "a.ts:1 没翻"]);
  expect(untranslatedRust("a.rs", 'f(tr("好", "ok")); // 注释\ntracing::warn!("内部"); g(trf!("好 {}", "没翻 {}", x));\nh("坏");'))
    .toEqual(['a.rs:2 "没翻 {}"', 'a.rs:3 "坏"']);
});
