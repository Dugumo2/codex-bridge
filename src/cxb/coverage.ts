import type { RunResult } from "./contracts";
import type { UnconfirmedIncompleteReason } from "./subagent-join-contracts";

/** 「统计不完整」的来源：运行记录（或已并入通知与诊断缓存的结果）里的运行级原因，以及批次覆盖。 */
type Source = Pick<Partial<RunResult>, "subagentJoin" | "unconfirmedIncomplete">;

const reasons: Record<UnconfirmedIncompleteReason, string> = {
  coverageFull: "覆盖表满，后续轮未计入",
  suspectGapsFull: "疑似缺口表满，后续缺口未逐轮核实",
  unresolvedGaps: "定稿时仍有轮未绑定或登记",
};

/** 唯一取值：运行级原因与批次不完整位取或；原因只认首个，未确定时缺省。 */
export function coverageVerdict(run: Source) {
  const batch = run.subagentJoin?.resultCoverage;
  const reason = run.unconfirmedIncomplete ?? undefined;
  return { batch, reason, incomplete: reason !== undefined || batch?.unconfirmedIncomplete === true };
}

/** 文本唯一出口：有批次给批次行，无批次但已确定不完整给原因行，其余没有覆盖行。 */
export function coverageLine(run: Source): string | undefined {
  const { batch, reason, incomplete } = coverageVerdict(run);
  const why = reason ? `（${reasons[reason]}）` : "";
  if (!batch) return reason ? `结果覆盖：首次汇总前已确定统计不完整${why}` : undefined;
  const count = batch.unconfirmed ?? 0;
  return `结果覆盖：批次 ${batch.epoch}，共 ${batch.total} 项，可用 ${batch.available}，截断 ${batch.truncated}，不可用 ${batch.unavailable}，省略 ${batch.omitted}，归属未确认 ${incomplete ? `至少 ${count}` : count}（列出 ${batch.unconfirmedListed ?? 0}）${incomplete ? "；统计不完整" : ""}${why}`;
}

/** 不展示协调摘要的出口只在统计不完整时给覆盖行，完整时输出不变。 */
export function incompleteLines(run: Source): string[] {
  const line = coverageLine(run);
  return line && coverageVerdict(run).incomplete ? [line] : [];
}

/** JSON 唯一出口：运行级原因原样带出，批次不完整位与结论一致；只复制，不改原记录。 */
export function coverageJson(run: Source) {
  const { batch, incomplete } = coverageVerdict(run);
  const join = batch && incomplete && !batch.unconfirmedIncomplete
    ? { ...run.subagentJoin!, resultCoverage: { ...batch, unconfirmedIncomplete: true } } : run.subagentJoin;
  return {
    ...(join !== undefined ? { subagentJoin: join } : {}),
    ...(run.unconfirmedIncomplete !== undefined ? { unconfirmedIncomplete: run.unconfirmedIncomplete } : {}),
  };
}

type Seen = { unconfirmedIncomplete?: UnconfirmedIncompleteReason | null; subagentJoin?: { resultCoverage?: { unconfirmedIncomplete?: boolean } | null } | null };

/** 有上限的表只淘汰最早的非保留项：目标运行不会被别的运行挤掉。 */
export function evictExcept<V>(map: Map<string, V>, limit: number, keep: string | null | undefined) {
  for (const key of map.keys()) {
    if (map.size <= limit) return;
    if (key !== keep) map.delete(key);
  }
}

/** 运行一旦从任一来源得知不完整即粘住：原因只认首个，批次位只升不降，不受 revision 门控；超出上限不淘汰 keep() 指向的运行。 */
export function createIncompleteMemo(limit = Number.POSITIVE_INFINITY, keep: () => string | null | undefined = () => undefined) {
  const memo = new Map<string, { reason?: UnconfirmedIncompleteReason; batch?: true }>();
  return {
    /** 返回本次是否新得知不完整。 */
    note(runId: string | null | undefined, seen: Seen | null | undefined): boolean {
      if (!runId || !seen) return false;
      const mark = memo.get(runId);
      const reason = mark?.reason ?? seen.unconfirmedIncomplete ?? undefined;
      const batch = mark?.batch || seen.subagentJoin?.resultCoverage?.unconfirmedIncomplete === true;
      if (reason === mark?.reason && batch === (mark?.batch ?? false)) return false;
      memo.set(runId, { ...(reason ? { reason } : {}), ...(batch ? { batch: true as const } : {}) });
      evictExcept(memo, limit, keep());
      return true;
    },
    apply<T extends Seen>(run: T, runId: string | null | undefined): T {
      const mark = runId ? memo.get(runId) : undefined;
      if (!mark) return run;
      const coverage = run.subagentJoin?.resultCoverage;
      return { ...run,
        ...(mark.reason && !run.unconfirmedIncomplete ? { unconfirmedIncomplete: mark.reason } : {}),
        ...(mark.batch && coverage && !coverage.unconfirmedIncomplete
          ? { subagentJoin: { ...run.subagentJoin, resultCoverage: { ...coverage, unconfirmedIncomplete: true } } } : {}) };
    },
    clear() { memo.clear(); },
  };
}
