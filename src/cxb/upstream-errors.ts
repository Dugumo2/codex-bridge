import { tr } from "../i18n";
import type { BrokerRpc, RunResult, UpstreamError, UpstreamErrorCategory } from "./contracts";
import { resultTurn } from "./run-result";
import { redactParams } from "./server-requests";
import { createDiagnosticStore, diagnosticFields, isCompleteDiagnosticNotice, isUnconfirmedRun, stopUnproven, type DiagnosticView } from "./run-diagnostics";
import { stopStageDescription } from "./stop-diagnostics";

const labels: Record<UpstreamErrorCategory, string> = {
  authentication: tr("上游认证失败", "Upstream authentication failed"), paymentRequired: tr("上游要求付费", "Upstream requires payment"), permissionDenied: tr("上游拒绝访问", "Upstream denied access"),
  usageLimit: tr("上游用量已达上限", "Upstream usage limit reached"), rateLimit: tr("上游限流", "Upstream is rate limiting"), server: tr("上游服务器错误", "Upstream server error"), network: tr("上游连接失败", "Upstream connection failed"),
  subscriptionSharingUnsupported: tr(
    "订阅共享登录不支持子代理等能力",
    "Signing in with a shared subscription does not support sub-agents and some other features"), subscriptionSharingUsageLimit: tr("订阅共享额度已用完", "The shared subscription quota is used up"), unknown: tr("上游报错", "Upstream error"),
};

/** 两类订阅共享报错的改法提示；其余类别返回 null。 */
function remedy(error: UpstreamError): string | null {
  switch (error.category) {
    case "subscriptionSharingUnsupported":
      return tr(
        "[cxb] 改法：改用 Codex 自己的登录或 API key；已经出过这个错的线程请新开线程。",
        "[cxb] Fix: use Codex's own sign-in or an API key; start a new thread instead of one that already hit this error.");
    case "subscriptionSharingUsageLimit":
      return tr(
        "[cxb] 改法：等订阅共享额度重置，或改用 Codex 自己的登录或 API key。",
        "[cxb] Fix: wait for the shared subscription quota to reset, or use Codex's own sign-in or an API key.");
    default:
      return null;
  }
}
function object(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
}
export function codexErrorVariant(info: unknown): string {
  if (typeof info === "string") return info;
  const keys = Object.keys(object(info));
  return keys.length === 1 ? keys[0]! : "";
}
/** 只取结构化 HTTP 状态，不从错误正文猜测。 */
function httpStatus(info: unknown): number | null {
  const variant = codexErrorVariant(info);
  const status = object(object(info)[variant]).httpStatusCode;
  return Number.isInteger(status) && Number(status) >= 0 && Number(status) <= 65535 ? Number(status) : null;
}
/** 字符数按 Unicode 码点计，避免截断代理对；原因始终只占一行。 */
export function diagnosticLine(value: unknown): string {
  const text = typeof value === "string" ? value : value == null ? "" : JSON.stringify(value);
  const clean = String(redactParams(text)).replace(/[\r\n\t]+/g, " ").replace(/\s+/gu, " ").trim();
  const chars = [...clean];
  return chars.length > 300 ? chars.slice(0, 300).join("") + "…" : clean;
}
function statusNote(error: Pick<UpstreamError, "httpStatusCode" | "codexErrorInfo">): string {
  if (error.httpStatusCode !== null) return tr(`（HTTP ${error.httpStatusCode}）`, ` (HTTP ${error.httpStatusCode})`);
  const variant = codexErrorVariant(error.codexErrorInfo);
  return variant ? tr(`（${diagnosticLine(variant)}）`, ` (${diagnosticLine(variant)})`) : "";
}
const subscriptionSharingCategories = new Set<UpstreamErrorCategory>(["subscriptionSharingUnsupported", "subscriptionSharingUsageLimit"]);
export function upstreamLabel(error: UpstreamError): string {
  // 订阅共享两类的 codexErrorInfo 恒为 "other"，无信息量；没有 HTTP 状态码时不带括注。
  const note = error.httpStatusCode === null && subscriptionSharingCategories.has(error.category) ? "" : statusNote(error);
  return `${labels[error.category] ?? labels.unknown}${note}`;
}
function reason(error: UpstreamError): string { return diagnosticLine(error.additionalDetails?.trim() ? error.additionalDetails : error.message); }
/** 一次上游报错现在的处境；没确认停下的运行不能说已结束。 */
export function upstreamErrorStatus(run: Parameters<typeof stopUnproven>[0], error: UpstreamError): string {
  if (run.state === "ended" || run.state === "lost") return endedLabel(stopUnproven(run));
  return error.willRetry === true ? tr("仍在重试", "still retrying") : error.willRetry === false ? tr("已报告终止错误", "a final error was reported") : tr("重试状态未知", "retry state unknown");
}
function endedLabel(unproven: boolean): string {
  return unproven ? tr("停止尚未确认", "the stop is not confirmed") : tr("运行已结束", "the run has ended");
}
export function upstreamNoticeLines(error: UpstreamError, ended = false, unproven = false): string[] {
  const label = upstreamLabel(error);
  const first = ended ? tr(
    `[cxb] 最近上游报错：${label}，共观察到 ${error.count} 次（${endedLabel(unproven)}）。`,
    `[cxb] Latest upstream error: ${label}; seen ${error.count} time(s) (${endedLabel(unproven)}).`)
    : error.willRetry === true ? tr(
      `[cxb] ${label}，Codex 正在重试；已观察到 ${error.count} 次。`,
      `[cxb] ${label}; Codex is retrying; seen ${error.count} time(s).`)
      : error.willRetry === false ? tr(
        `[cxb] ${label}，上游已报告终止错误，等待轮次结束确认。`,
        `[cxb] ${label}; upstream reported a final error, waiting for the turn to end.`) : tr(`[cxb] ${label}。`, `[cxb] ${label}.`);
  const fix = remedy(error);
  return fix ? [first, tr(`[cxb] 原因：${reason(error)}`, `[cxb] Reason: ${reason(error)}`), fix] : [first, tr(`[cxb] 原因：${reason(error)}`, `[cxb] Reason: ${reason(error)}`)];
}
export function upstreamShowLines(run: Pick<RunResult, "state" | "upstreamError"> & Partial<RunResult>): string[] {
  const error = run.upstreamError;
  if (!error) return [];
  const status = upstreamErrorStatus(run, error);
  const fix = remedy(error);
  const lines = [tr(
    `最近上游报错：${upstreamLabel(error)}；${error.count} 次；首次 ${new Date(error.firstSeenAt).toISOString()}，最近 ${new Date(error.lastSeenAt).toISOString()}；${status}`,
    `Latest upstream error: ${upstreamLabel(error)}; ${error.count} time(s); first ${new Date(error.firstSeenAt).toISOString()}, last ${new Date(error.lastSeenAt).toISOString()}; ${status}`),
    tr(`原因：${reason(error)}`, `Reason: ${reason(error)}`)];
  if (fix) lines.push(fix.replace(/^\[cxb\] /, ""));
  return lines;
}
/** 与 broker 的分组键相同：只能移除整段 Reconnecting... n/m 提示。 */
export function upstreamGroupKey(error: UpstreamError): string {
  const body = (error.additionalDetails?.trim() ? error.additionalDetails : error.message).trim();
  const normalized = /^Reconnecting\.\.\. [0-9]+\/[0-9]+$/.test(body) ? "" : body;
  return JSON.stringify([error.threadId, error.turnId, codexErrorVariant(error.codexErrorInfo), error.category, error.httpStatusCode, normalized]);
}
export function turnCodexErrorInfo(error: unknown): unknown {
  const value = object(error);
  return value.codexErrorInfo ?? object(value.data).codexErrorInfo ?? null;
}
export function turnErrorLine(error: unknown): string {
  const value = object(error);
  const info = turnCodexErrorInfo(error);
  return `${diagnosticLine(value.message ?? error)}${statusNote({ httpStatusCode: httpStatus(info), codexErrorInfo: info })}`;
}
/** 新字段缺省不输出，选定最终轮的错误不能被旧轮或子线程替代。 */
export function upstreamFields(run: Pick<RunResult, "upstreamError">) {
  const error = run.upstreamError;
  return error ? { upstreamError: { ...error, message: String(redactParams(error.message)),
    additionalDetails: error.additionalDetails === null ? null : String(redactParams(error.additionalDetails)) } } : {};
}
export function upstreamResultFields(run: RunResult) {
  const error = resultTurn(run)?.error;
  return { ...upstreamFields(run), ...diagnosticFields(run), ...(error != null ? { error: redactParams(error) } : {}) };
}

type View = DiagnosticView;
/** 通知视图不带轮次；只有完整运行记录才能判断选定最终轮是否有错误。 */
function failedWithTurnError(view: View): boolean {
  const run = view as Partial<RunResult>;
  return view.status === "failed" && Array.isArray(run.turns) && resultTurn(run as RunResult)?.error != null;
}

/** 先订阅、后快照；诊断版本与最终失败摘要分别去重，彼此不能吞掉。 */
export function observeUpstreamErrors(rpc: BrokerRpc, runId: () => string | null | undefined, notice: (line: string) => void,
  now: () => number = Date.now) {
  let active = true;
  const buffered: View[] = [];
  const views = createDiagnosticStore();
  const printed = new Map<string, { key: string; retry: boolean | null; at: number; ended: boolean; revision?: number }>();
  /** 每个运行已在「原因」行输出过的文本，失败摘要据此避免把同一原因再说一遍。 */
  const reasons = new Map<string, Set<string>>();
  /** 每个运行已在「改法」行输出过的类别，同一次运行同一类只说一遍。 */
  const remedies = new Map<string, Set<string>>();
  const remedied = (runId: string, error: UpstreamError) => {
    let seen = remedies.get(runId);
    if (!seen) remedies.set(runId, seen = new Set());
    const fresh = !seen.has(error.category);
    seen.add(error.category);
    return fresh;
  };
  const failures = new Set<string>();
  const stages = new Set<string>();
  const display = (view: View, forceEnded = false) => {
    if (!view.runId || !view.upstreamError) return;
    const error = view.upstreamError;
    const key = upstreamGroupKey(error);
    const ended = !isUnconfirmedRun(view) && (forceEnded || view.state === "ended" || view.state === "lost");
    // 失败且选定最终轮有错误时由 failure 只输出一行「失败原因」，不再补历史摘要。
    if (ended && failedWithTurnError(view)) return;
    const previous = printed.get(view.runId);
    // 运行中已提示过同一组错误，结束时不再重复；只有从未提示过（如 wait 晚接入）才补「运行已结束」摘要。
    if (ended && previous?.key === key) return;
    if (previous?.revision !== undefined && previous.revision === view.diagnosticRevision) return;
    if (previous && previous.key === key && previous.retry === error.willRetry && !ended && now() - previous.at < 30_000) return;
    printed.set(view.runId, { key, retry: error.willRetry, at: now(), ended, revision: view.diagnosticRevision });
    const lines = upstreamNoticeLines(error, ended, stopUnproven(view));
    let shown = reasons.get(view.runId);
    if (!shown) reasons.set(view.runId, shown = new Set());
    shown.add(reason(error));
    // 同一次运行同一类的「改法」只说一遍。
    const cut = remedy(error) ? (remedied(view.runId, error) ? lines.length : 2) : lines.length;
    for (const line of lines.slice(0, cut)) notice(line);
  };
  const diagnostics = (view: View) => {
    if (!view.runId) return;
    const once = (stage: string, line: string) => {
      const key = `${view.runId}\0${stage}`;
      if (stages.has(key)) return;
      stages.add(key); notice(line);
    };
    const stall = view.stall;
    if (stall?.phase === "verifying") once("stall:verifying", tr(
      `[cxb] 已 ${Math.floor(stall.idleMs / 1000)} 秒未观察到进展（无进展期限 ${Math.floor(stall.timeoutMs / 1000)} 秒），正在核实；仍无进展将停止本次运行。`,
      `[cxb] No progress seen for ${Math.floor(stall.idleMs / 1000)} seconds (limit ${Math.floor(stall.timeoutMs / 1000)} seconds); checking. If there is still no progress, this run will be stopped.`));
    if (stall?.phase === "resumed") once("stall:resumed", tr(
      "[cxb] 核实时发现新进展或轮次已结束，继续运行。",
      "[cxb] The check found new progress or that the turn had ended; the run continues."));
    if (stall?.phase === "stopping") {
      const verify = stall.verify === "inProgress" ? tr("轮次仍在进行", "the turn is still in progress") : stall.verify === "absent" ? tr("没有进行中的父轮", "no parent turn is in progress") : tr("状态读取失败或超时", "reading the state failed or timed out");
      once("stall:stopping", tr(
        `[cxb] 无进展核实结束（${verify}），正在停止本次运行。`,
        `[cxb] The progress check ended (${verify}); stopping this run.`));
    }
    // 过程中说正在停止，有确认停下的结论才说已停止；没确认由下面的「停止尚未确认」说明，没有结论就不说。
    const ended = view.state === "ended" || view.state === "lost";
    const stopped = ended && view.stopOutcome === "confirmed";
    if (view.interruptReason === "upstreamAccessError") {
      const access = [view.upstreamError, ...(view.childUpstreamErrors ?? []).map((child) => child.upstreamError)]
        .find((error) => error && ["authentication", "paymentRequired", "permissionDenied", "subscriptionSharingUsageLimit"].includes(error.category));
      const label = access && upstreamLabel(access);
      if (label && stopped) once("access:ended", tr(
        `[cxb] 已按 --upstream-error-policy stop-access 停止本次运行：${label}。`,
        `[cxb] Stopped this run because of --upstream-error-policy stop-access: ${label}.`));
      else if (label && !ended && !isUnconfirmedRun(view)) once("access:stopping", tr(
        `[cxb] 正在按 --upstream-error-policy stop-access 停止本次运行：${label}。`,
        `[cxb] Stopping this run because of --upstream-error-policy stop-access: ${label}.`));
    }
    if (isUnconfirmedRun(view)) {
      const stage = stopStageDescription(view.stopDiagnostics, view.stopCheck);
      once(`unconfirmed:${stage}`, tr(
        `[cxb] 停止尚未确认，可能还在跑：${stage}。`,
        `[cxb] The stop is not confirmed and work may still be running: ${stage}.`));
    } else if (view.interruptReason === "stallTimeout" && stopped && stall) {
      once("stall:ended", tr(
        `[cxb] 已因无进展停止本次运行（${Math.floor(stall.timeoutMs / 1000)} 秒未观察到进展）。`,
        `[cxb] Stopped this run for lack of progress (none seen for ${Math.floor(stall.timeoutMs / 1000)} seconds).`));
    }
    for (const child of view.childUpstreamErrors ?? []) {
      const error = child.upstreamError;
      const key = upstreamGroupKey(error);
      const printedId = `${view.runId}\0${child.threadId}`;
      const previous = printed.get(printedId);
      const ended = !isUnconfirmedRun(view) && (view.state === "ended" || view.state === "lost");
      if (previous?.revision !== undefined && previous.revision === view.diagnosticRevision) continue;
      if (previous?.key === key && (ended || previous.retry === error.willRetry && now() - previous.at < 30_000)) continue;
      printed.set(printedId, { key, retry: error.willRetry, at: now(), ended, revision: view.diagnosticRevision });
      const [first, cause, ...rest] = upstreamNoticeLines(error, ended, stopUnproven(view));
      notice(first!.replace("[cxb] ", tr(
        `[cxb] 子代理 ${child.threadId.slice(0, 8)} `,
        `[cxb] Sub-agent ${child.threadId.slice(0, 8)}: `)));
      notice(cause!);
      if (rest.length && remedied(view.runId, error)) for (const extra of rest) notice(extra);
    }
  };
  const acceptKnown = (view: View) => {
    const id = runId();
    if (!active || !id || view.runId !== id) return;
    const complete = Array.isArray((view as Partial<RunResult>).turns) || isCompleteDiagnosticNotice(view);
    const accepted = views.accept(view, complete);
    if (!accepted && view.state !== "ended" && view.state !== "lost") return;
    const merged = views.merge(view);
    display(merged); diagnostics(merged);
  };
  const refresh = () => {
    if (!active || !runId()) return;
    for (const view of buffered.splice(0)) acceptKnown(view);
  };
  const accept = (view: View) => {
    if (!active || !view.runId) return;
    if (!runId()) { buffered.push(view); if (buffered.length > 64) buffered.shift(); return; }
    refresh();
    acceptKnown(view);
  };
  const merge = (run: RunResult): RunResult => {
    // 完整记录的生命周期保持原值；未确认停止由 waitRun 独立合并并提前交付。
    return views.merge(run, false);
  };
  const apply = (run: RunResult): RunResult => {
    accept(run);
    const result = merge(run);
    // 运行终态不受 diagnosticRevision 去重影响；历史 willRetry 不能冒充当前重试。
    if (active && run.runId === runId() && (run.state === "ended" || run.state === "lost")) {
      display(result, true); diagnostics(result);
    }
    return result;
  };
  const failure = (run: RunResult) => {
    if (!active || run.runId !== runId() || run.status !== "failed" || failures.has(run.runId)) return;
    failures.add(run.runId);
    const error = resultTurn(run)?.error;
    if (error != null) {
      const value = object(error);
      const info = turnCodexErrorInfo(error);
      const said = reasons.get(run.runId);
      // 原因正文已在上方「原因」行出现过时只指回去，避免同一段文字在 stderr 里连说两遍。
      const repeated = said !== undefined && [value.message, value.additionalDetails]
        .some((text) => typeof text === "string" && text.trim() !== "" && said.has(diagnosticLine(text)));
      notice(repeated ? tr(
        `[cxb] 失败原因：见上方上游报错${statusNote({ httpStatusCode: httpStatus(info), codexErrorInfo: info })}。`,
        `[cxb] Reason for failure: see the upstream error above${statusNote({ httpStatusCode: httpStatus(info), codexErrorInfo: info })}.`)
        : tr(`[cxb] 失败原因：${turnErrorLine(error)}`, `[cxb] Reason for failure: ${turnErrorLine(error)}`));
      const latest = views.get(run.runId);
      const error2 = latest?.upstreamError;
      const fix = error2 ? remedy(error2) : null;
      // 改法行只在上方提示还没说过时才补一遍；补时先补一行中文标签（晚接入时上方没有它）。
      if (fix && error2 && remedied(run.runId, error2)) { notice(upstreamNoticeLines(error2, true, stopUnproven(run))[0]!); notice(fix); }
    } else display(merge(run), true);
  };
  const off = rpc.on("broker/run/updated", (raw) => { if (raw && typeof raw === "object") accept(raw as View); });
  const watchedRpc: BrokerRpc = { ...rpc, on(method, handler) {
    const dispose = rpc.on(method, handler);
    // 开轮回包之前的诊断已由观察器接住；等待器订阅后先补交这一版，再接受后续通知。
    if (active && method === "broker/run/updated") {
      const view = views.get(runId() ?? "");
      if (view) handler(view);
    }
    return dispose;
  }, async request<T>(method: string, params?: unknown, options?: Parameters<BrokerRpc["request"]>[2]): Promise<T> {
    const result = await rpc.request<T>(method, params, options);
    if (active && method === "broker/threads/watch" && result && typeof result === "object") {
      const snapshot = result as { run?: RunResult | null };
      if (snapshot.run) return { ...snapshot, run: apply(snapshot.run) } as T;
    }
    return result;
  } };
  return { accept, refresh, apply, failure, rpc: watchedRpc,
    fields: () => { const view = views.get(runId() ?? "") ?? {}; return { ...upstreamFields(view as Partial<RunResult>), ...diagnosticFields(view as Partial<RunResult>) }; },
    dispose: () => { active = false; off(); buffered.length = 0; views.clear(); printed.clear(); reasons.clear(); remedies.clear(); failures.clear(); stages.clear(); } };
}
