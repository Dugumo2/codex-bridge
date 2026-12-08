import type { BrokerRpc, RunResult } from "./contracts";
import { coverageValid, coverageVerdict, mergeCoverage, withoutCoverage, type CoverageSource } from "./coverage";
import { readRunRecord } from "./ledger";
import { bounded } from "./wait-run";

const FETCH_LIMIT_MS = 5000;
/** 现取在期限前留出读记录与输出的余量，不让命令自身的期限先到而改变退出码。 */
const OUTPUT_MARGIN_MS = 50;
/** 剩余期限极小（含已到）时仍给 broker 一次立即回包的机会；选定出口后命令期限已撤销。 */
const FETCH_FLOOR_MS = 200;

type Target = { threadId: string; runId: string; workspaceDir: string; timeoutMs?: number | null; signal?: AbortSignal };
type Owner = Partial<Pick<RunResult, "runId" | "threadId" | "reviewThreadId">>;
const owns = (run: unknown, t: Target): run is RunResult => {
  const r = run as Owner | null | undefined;
  return !!r && typeof r === "object" && r.runId === t.runId && (r.threadId === t.threadId || r.reviewThreadId === t.threadId);
};
/** 已选结果只在属于本运行、本线程（或其 review 线程）时才保留它的覆盖证据。 */
const adoptable = (chosen: Owner, t: Target) => (chosen.runId === undefined || chosen.runId === t.runId)
  && (chosen.threadId === undefined || chosen.threadId === t.threadId || chosen.reviewThreadId === t.threadId);

/** 现取这次运行的 broker 当前覆盖结论；断线、退出、已回收、超时或类型不合法退到落盘记录；都拿不到返回 null。 */
export async function fetchCoverage(rpc: BrokerRpc, t: Target) {
  const timeoutMs = Math.min(FETCH_LIMIT_MS, Math.max(FETCH_FLOOR_MS, (t.timeoutMs ?? Infinity) - OUTPUT_MARGIN_MS));
  try {
    const view = await bounded(rpc.request<{ run?: RunResult | null } & CoverageSource>("broker/threads/watch",
      { threadId: t.threadId, runId: t.runId }, { timeoutMs }), timeoutMs, t.signal);
    // 快照顶层与其中的运行记录都是 broker 给本运行的当前值。
    if (owns(view?.run, t) && coverageValid(view) && coverageValid(view.run)) {
      const top = coverageVerdict(view), own = coverageVerdict(view.run);
      return { reason: own.reason ?? top.reason, incomplete: own.incomplete || top.incomplete };
    }
  } catch { /* 退到落盘记录。 */ }
  try {
    const record = readRunRecord(t.workspaceDir, t.runId);
    if (owns(record, t) && coverageValid(record)) { const { reason, incomplete } = coverageVerdict(record); return { reason, incomplete }; }
  } catch { /* 记录损坏：按拿不到处理。 */ }
  return null;
}

/** 最终输出前现取一次，与已选结果合并后再交 coverage.ts 渲染。 */
export async function finalCoverage<T extends CoverageSource>(rpc: BrokerRpc, t: Target, chosen: T): Promise<T> {
  return mergeCoverage(adoptable(chosen as Owner, t) ? chosen : withoutCoverage(chosen), await fetchCoverage(rpc, t));
}
