// 主动推送目标解析：全仓只有这里读取 Claude Code 交给 Bash 的两个信箱变量值。
import { tr } from "../i18n";
import type { NotifyDetachParam, NotifyStatus } from "./contracts";

export const NOTIFY_REASONS = Object.freeze({
  off: tr("开关关闭", "turned off"),
  missingSocket: tr("缺少 CLAUDE_CODE_MESSAGING_SOCKET", "CLAUDE_CODE_MESSAGING_SOCKET is missing"),
  missingToken: tr("缺少 CLAUDE_CODE_MESSAGING_TOKEN", "CLAUDE_CODE_MESSAGING_TOKEN is missing"),
  badEndpoint: tr("地址格式不符", "the address format is not valid"),
  badToken: tr("令牌格式不符", "the token format is not valid"),
  brokerUnsupported: tr("broker 不支持推送", "the broker does not support notifications"),
});

export interface NotifyTarget { endpoint: string; token: string }
export interface NotifySkip { state: "off" | "unavailable"; reason: string }
export type NotifyResolution = NotifyTarget | NotifySkip;
export interface NotifyOutputFields { notify?: NotifyStatus; notifyReason?: string }

const CONTROL = /[\u0000-\u001f\u007f-\u009f]/;

export function validNotifyEndpoint(endpoint: string, platform: NodeJS.Platform = process.platform): boolean {
  if (endpoint.includes("\u0000") || /[\r\n]/.test(endpoint)) return false;
  if (platform === "win32") return endpoint.startsWith("\\\\.\\pipe\\") && endpoint.length <= 256;
  // Unix 套接字路径的系统上限：macOS 104 字节、Linux 108 字节，末位留给 NUL。
  return endpoint.startsWith("/") && Buffer.byteLength(endpoint, "utf8") < (platform === "darwin" ? 104 : 108);
}

export function validNotifyToken(token: string): boolean {
  return token.length >= 1 && token.length <= 4096 && !CONTROL.test(token);
}

/** 开关与两个环境变量共同决定是否登记；缺任一个不报错，只返回固定原因。 */
export function resolveNotify(values: Record<string, unknown>, env: NodeJS.ProcessEnv = process.env): NotifyResolution {
  if ((values.notify ?? "off") !== "on") return { state: "off", reason: NOTIFY_REASONS.off };
  const endpoint = env.CLAUDE_CODE_MESSAGING_SOCKET;
  if (typeof endpoint !== "string" || endpoint.length === 0) return { state: "unavailable", reason: NOTIFY_REASONS.missingSocket };
  const token = env.CLAUDE_CODE_MESSAGING_TOKEN;
  if (typeof token !== "string" || token.length === 0) return { state: "unavailable", reason: NOTIFY_REASONS.missingToken };
  if (!validNotifyEndpoint(endpoint)) return { state: "unavailable", reason: NOTIFY_REASONS.badEndpoint };
  if (!validNotifyToken(token)) return { state: "unavailable", reason: NOTIFY_REASONS.badToken };
  return { endpoint, token };
}

export function notifyParam(resolution: NotifyResolution): NotifyDetachParam {
  return "endpoint" in resolution ? { endpoint: resolution.endpoint, token: resolution.token } : { state: resolution.state, reason: resolution.reason };
}

export function skippedNotifyFields(resolution: NotifySkip): NotifyOutputFields {
  return resolution.state === "off" ? { notify: "off" } : { notify: "unavailable", notifyReason: resolution.reason };
}

/** 目标有效时以 broker 回显为准；旧 broker 不回显，按不支持处理。 */
export function handoverNotifyFields(resolution: NotifyResolution, echo: "registered" | "off" | "unavailable" | "ended" | undefined): NotifyOutputFields {
  if (!("endpoint" in resolution)) return skippedNotifyFields(resolution);
  if (echo === "registered") return { notify: "registered" };
  if (echo === "off") return { notify: "off" };
  if (echo === "ended") return { notify: "ended" };
  return { notify: "unavailable", notifyReason: NOTIFY_REASONS.brokerUnsupported };
}

/** run 的文本提醒：off 保持基线输出不加行。 */
export function handoverNotifyNotice(fields: NotifyOutputFields): string | null {
  if (fields.notify === "registered") return tr("推送：已登记", "Notification: registered");
  if (fields.notify === "unavailable") return tr(
    `推送：不可用（${fields.notifyReason ?? NOTIFY_REASONS.brokerUnsupported}）`,
    `Notification: unavailable (${fields.notifyReason ?? NOTIFY_REASONS.brokerUnsupported})`);
  return null;
}
