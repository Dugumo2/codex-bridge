/** 跨平台测试夹具共用的小工具；只包含不依赖被测 broker 的纯本地逻辑。 */
import { writeFileSync } from "node:fs";
import { join } from "node:path";

/** 夹具查找 broker 时使用的平台文件名。 */
export function brokerExeName(): string {
  return process.platform === "win32" ? "cxb-broker.exe" : "cxb-broker";
}

/** 同时提供 Windows 与 Unix 风格的主目录变量，让被测代码和第三方程序都留在隔离目录里。 */
export function homeEnv(dir: string): NodeJS.ProcessEnv {
  return { USERPROFILE: dir, HOME: dir };
}

const PS_MONTHS: Record<string, number> = { Jan: 0, Feb: 1, Mar: 2, Apr: 3, May: 4, Jun: 5, Jul: 6, Aug: 7, Sep: 8, Oct: 9, Nov: 10, Dec: 11 };

/** 解析固定用 UTC 与 C locale 查询得到的 ps lstart 文本；不能被调用进程的时区设置影响。 */
export function parsePsUtcDate(text: string): number | undefined {
  const match = /^\w+\s+(\w+)\s+(\d+)\s+(\d+):(\d+):(\d+)\s+(\d+)$/.exec(text.trim());
  if (!match || PS_MONTHS[match[1]] === undefined) return undefined;
  return Date.UTC(Number(match[6]), PS_MONTHS[match[1]], Number(match[2]), Number(match[3]), Number(match[4]), Number(match[5]));
}

/** 让 ps 的 lstart 输出固定成 UTC 与英文月份，供 parsePsUtcDate 解析。 */
export function psUtcEnv(): NodeJS.ProcessEnv {
  return { ...process.env, TZ: "UTC", LC_ALL: "C" };
}

function shellQuote(value: string): string {
  return `'${value.replaceAll("'", "'\\''")}'`;
}

function batchQuote(value: string): string {
  return `"${value}"`;
}

/**
 * 在 PATH 目录中写入名为 codex 的转发入口。
 * Windows 保持 .cmd 形状；Unix 用 shell exec 直接替换成本进程，避免包装层继续持有标准输入输出。
 */
export function writeCodexShim(dir: string, command: string[]): string {
  if (!command.length) throw new Error("codex 转发入口缺少目标命令");
  if (process.platform === "win32") {
    const file = join(dir, "codex.cmd");
    writeFileSync(file, ["@echo off", `${command.map(batchQuote).join(" ")} %*`, "exit /b %errorlevel%", ""].join("\r\n"));
    return file;
  }
  const file = join(dir, "codex");
  writeFileSync(file, `#!/bin/sh\nexec ${command.map(shellQuote).join(" ")} "$@"\n`, { mode: 0o755 });
  return file;
}

export { shellQuote };
