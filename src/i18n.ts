// src/i18n.ts — 界面语言：只有中文和英文，译文写在原文旁边，如 tr("中文", "English")。
//
// 语言在第一次用到时定下，整个进程不变：cxb 设置 language → LC_ALL／LC_MESSAGES／LANG → 系统语言；
// 是中文就用中文，其余一律英文。模块顶层的常量（帮助、选项表）也会用到译文，所以不等命令入口读配置。

import { readFileSync } from "node:fs";
import { join } from "node:path";

export const LANGUAGES = ["zh", "en"] as const;
export type Language = (typeof LANGUAGES)[number];

/** 纯判定：C、POSIX 不表示语言偏好，改看系统语言。 */
export function resolveLanguage(configured: unknown, env: NodeJS.ProcessEnv, systemLocale: string): Language {
  if (configured === "zh" || configured === "en") return configured;
  const declared = env.LC_ALL || env.LC_MESSAGES || env.LANG || "";
  const locale = declared && !/^(C|POSIX)($|\.)/i.test(declared) ? declared : systemLocale;
  return /^zh($|[-_.])/i.test(locale) ? "zh" : "en";
}

/** 配置读不到或损坏时按未设置处理；报错由命令入口统一给出。 */
function configuredLanguage(env: NodeJS.ProcessEnv): unknown {
  const home = env[process.platform === "win32" ? "USERPROFILE" : "HOME"];
  const root = env.CXB_HOME || (home ? join(home, ".codex-bridge") : "");
  if (!root) return undefined;
  // 直接拼接：join 会先按字面折叠 `..`，数据根里有符号链接时会指到别的目录。
  try { return (JSON.parse(readFileSync(`${root}/config.json`, "utf8")) as { language?: unknown } | null)?.language; }
  catch { return undefined; }
}

let current: Language | undefined;

export function language(): Language {
  return current ??= resolveLanguage(configuredLanguage(process.env), process.env,
    Intl.DateTimeFormat().resolvedOptions().locale);
}

/** 按界面语言二选一；两种写法必须同时给出。 */
export function tr<T>(zh: T, en: T): T {
  return language() === "zh" ? zh : en;
}
