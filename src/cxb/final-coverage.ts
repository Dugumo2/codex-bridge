import type { BrokerRpc, RunResult } from "./contracts";
import { coverageVerdict, mergeCoverage, type CoverageSource } from "./coverage";
import { readRunRecord } from "./ledger";
import { bounded } from "./wait-run";

const FETCH_LIMIT_MS = 5000;
/** 现取在期限前留出读记录与输出的余量，不让命令自身的期限先到而改变退出码。 */
const OUTPUT_MARGIN_MS = 50;

type Target = { threadId: string; runId: string; workspaceDir: string; timeoutMs?: number | null; signal?: AbortSignal };
const owns = (run: RunResult | null | undefined, t: Target): run is RunResult =>
  !!run && run.runId === t.runId && (run.threadId === t.threadId || run.reviewThreadId === t.threadId);

/** 现取这次运行的 broker 当前覆盖结论；断线、退出、已回收或超时退到落盘记录；都拿不到返回 null。 */
export async function fetchCoverage(rpc: BrokerRpc, t: Target) {
  const timeoutMs = Math.min(FETCH_LIMIT_MS, (t.timeoutMs ?? Infinity) - OUTPUT_MARGIN_MS);
  if (timeoutMs >= 1) {
    try {
      const view = await bounded(rpc.request<{ run?: RunResult | null } & CoverageSource>("broker/threads/watch",
        { threadId: t.threadId, runId: t.runId }, { timeoutMs }), timeoutMs, t.signal);
      if (owns(view?.run, t)) {
        // 快照顶层与其中的运行记录都是 broker 给本运行的当前值。
        const top = coverageVerdict(view), own = coverageVerdict(view.run);
        return { reason: own.reason ?? top.reason, incomplete: own.incomplete || top.incomplete };
      }
    } catch { /* 退到落盘记录。 */ }
  }
  try {
    const record = readRunRecord(t.workspaceDir, t.runId);
    if (owns(record, t)) { const { reason, incomplete } = coverageVerdict(record); return { reason, incomplete }; }
  } catch { /* 记录损坏：按拿不到处理。 */ }
  return null;
}

/** 最终输出前现取一次，与已选结果合并后再交 coverage.ts 渲染。 */
export async function finalCoverage<T extends CoverageSource>(rpc: BrokerRpc, t: Target, chosen: T): Promise<T> {
  return mergeCoverage(chosen, await fetchCoverage(rpc, t));
}
