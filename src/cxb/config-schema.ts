// src/cxb/config-schema.ts — cxb 持久配置键表：命令行字符串与存储值分别校验；
// 参数解析（args.ts）与 config 命令共用这一份。

import { config, EFFORT_PATTERN } from "../config";
import { LANGUAGES, tr } from "../i18n";
import { CxbError } from "./contracts";
import { parseMcpNames } from "./mcp-select";

export type ConfigValue = string | number | boolean;

/** `server`：auto 在共享服务器可达时接入、shared 只用共享服务器、private 总用私有服务器（broker 读取）。 */
export const SERVER_PREFERENCES = ["auto", "shared", "private"] as const;

export interface ConfigKeySpec {
  /** 校验命令行字符串；不隐式接受空白、指数或小数。 */
  validate(value: string): boolean;
  /** 校验配置文件中已经转换过的存储值。 */
  isValid(value: unknown): value is ConfigValue;
  /** 转换命令行字符串；非法值抛出 USAGE，且不回显原值。 */
  parse(value: string): ConfigValue;
  hint: string;
}

function spec(
  hint: string,
  isValid: (value: unknown) => boolean,
  convert: (value: string) => ConfigValue = (value) => value,
  syntax: (value: string) => boolean = () => true,
): ConfigKeySpec {
  const validate = (value: string) => syntax(value) && isValid(convert(value));
  return Object.freeze({
    hint,
    validate,
    isValid: (value: unknown): value is ConfigValue => isValid(value),
    parse(value: string): ConfigValue {
      if (!validate(value)) throw new CxbError("USAGE", tr(`配置值不合法；应为${hint}。`, `Invalid value; expected ${hint}.`));
      return convert(value);
    },
  });
}

function enumeration(values: readonly string[]): ConfigKeySpec {
  return spec(tr(`以下值之一：${values.join("、")}`, `one of: ${values.join(", ")}`), (value) => typeof value === "string" && values.includes(value));
}

function seconds(max: number): ConfigKeySpec {
  return spec(tr(`1–${max} 秒整数`, `a whole number of seconds, 1–${max}`),
    (value) => typeof value === "number" && Number.isSafeInteger(value) && value >= 1 && value <= max,
    Number, (value) => /^\d+$/.test(value));
}

function secondsOrZero(max: number): ConfigKeySpec {
  return spec(tr(`0–${max} 秒整数（0 关闭）`, `a whole number of seconds, 0–${max} (0 turns it off)`),
    (value) => typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= max,
    Number, (value) => /^\d+$/.test(value));
}

/** cxb 的持久配置白名单；参数解析与 config 命令共用。秒数在存储时不转为毫秒。 */
export const CONFIG_SCHEMA = Object.freeze({
  model: spec(tr("非空模型名（字母、数字及 . _ - / : [ ]）", "a non-empty model name (letters, digits and . _ - / : [ ])"),
    (value) => typeof value === "string" && /^[a-zA-Z0-9._\-/:\[\]]+$/.test(value)),
  reasoning: spec(tr(
    "非空强度名（字母、数字及 . _ -），以模型目录为准",
    "a non-empty effort name (letters, digits and . _ -); the model catalog decides"),
    (value) => typeof value === "string" && EFFORT_PATTERN.test(value)),
  sandbox: enumeration(config.sandboxModes),
  approval: enumeration(config.approvalModes),
  timeout: seconds(config.maxTimeoutSeconds),
  "converge-timeout": seconds(Math.floor(Number.MAX_SAFE_INTEGER / 1000)),
  "stall-timeout": secondsOrZero(Math.floor(Number.MAX_SAFE_INTEGER / 1000)),
  "upstream-error-policy": enumeration(["observe", "stop-access"]),
  memory: spec(tr("true 或 false", "true or false"), (value) => typeof value === "boolean",
    (value) => value === "true", (value) => value === "true" || value === "false"),
  server: enumeration(SERVER_PREFERENCES),
  // 秒转毫秒后也必须能精确表示，不能把大整数静默舍入后传给 broker。
  "broker-idle-timeout": seconds(Math.floor(Number.MAX_SAFE_INTEGER / 1000)),
  // 存储为去重后的逗号分隔串；只影响 cxb 开的线程，不改 Codex 的 config.toml。
  "mcp-disabled": spec(tr(
    "逗号分隔的 MCP 服务名（字母、数字及 _ . -），cxb 开线程时关闭",
    "a comma-separated list of MCP server names (letters, digits and _ . -) to turn off for threads cxb opens"),
    (value) => typeof value === "string" && parseMcpNames(value)?.join(",") === value,
    (value) => parseMcpNames(value)?.join(",") ?? value, (value) => parseMcpNames(value) !== null),
  "mcp-when-never": spec(tr(
    "以下值之一：keep、off（审批为 never 时 off 关闭全部 MCP）",
    "one of: keep, off (off turns off every MCP server when approval is never)"),
    (value) => value === "keep" || value === "off"),
  notify: enumeration(["on", "off"]),
  // cxb 自己的线程记录也只留 30 天，更短会归档掉还列在 cxb ls 里的对话。
  "auto-archive": spec(tr("off 或 30–3650 天整数", "off or a whole number of days, 30–3650"),
    (value) => value === "off" || typeof value === "number" && Number.isSafeInteger(value) && value >= 30 && value <= 3650,
    (value) => value === "off" ? value : Number(value), (value) => /^(off|\d+)$/.test(value)),
  // 由 i18n.ts 在启动时读取；没设时看环境变量与系统语言。
  language: enumeration(LANGUAGES),
});

export type ConfigKey = keyof typeof CONFIG_SCHEMA;
export const CONFIG_KEYS = Object.freeze(Object.keys(CONFIG_SCHEMA) as ConfigKey[]);

export function isConfigKey(key: string): key is ConfigKey {
  return Object.hasOwn(CONFIG_SCHEMA, key);
}
