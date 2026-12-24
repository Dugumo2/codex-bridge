import { expect, test } from "bun:test";
import { resolveLanguage } from "./i18n";

test.each([
  ["设置优先于环境变量", "en", { LC_ALL: "zh_CN.UTF-8" }, "zh-CN", "en"],
  ["设置优先于系统语言", "zh", {}, "en-US", "zh"],
  ["不认识的设置当作没设", "fr", {}, "zh-CN", "zh"],
  ["LC_ALL 优先于 LC_MESSAGES 和 LANG", undefined, { LC_ALL: "en_US.UTF-8", LC_MESSAGES: "zh_CN.UTF-8", LANG: "zh_CN.UTF-8" }, "zh-CN", "en"],
  ["LC_MESSAGES 优先于 LANG", undefined, { LC_MESSAGES: "zh_CN.UTF-8", LANG: "en_US.UTF-8" }, "en-US", "zh"],
  ["空值当作没设", undefined, { LC_ALL: "", LANG: "zh_TW.UTF-8" }, "en-US", "zh"],
  ["C 不表示语言，看系统", undefined, { LANG: "C.UTF-8" }, "zh-CN", "zh"],
  ["POSIX 不表示语言，看系统", undefined, { LC_ALL: "POSIX" }, "en-US", "en"],
  ["系统是中文", undefined, {}, "zh-Hans-CN", "zh"],
  ["其他语言用英文", undefined, { LANG: "ja_JP.UTF-8" }, "zh-CN", "en"],
] as const)("%s", (_name, configured, env, system, expected) => {
  expect(resolveLanguage(configured, env, system)).toBe(expected);
});
