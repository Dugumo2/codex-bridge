import type { RunResult } from "./contracts";
import type { UnconfirmedIncompleteReason } from "./subagent-join-contracts";

/** 「统计不完整」的来源：broker 载荷里的运行级原因、批次覆盖与当前结论 coverageIncomplete。 */
type Source = Pick<Partial<RunResult>, "subagentJoin" | "coverageIncomplete"> & { unconfirmedIncomplete?: UnconfirmedIncompleteReason | null };

const reasons: Record<UnconfirmedIncompleteReason, string> = {
  coverageFull: "覆盖表满，后续轮未计入",
  suspectGapsFull: "疑似缺口表满，后续缺口未逐轮核实",
  unresolvedGaps: "定稿时仍有轮未绑定或登记",
};

/** 唯一取值：运行级原因、批次不完整位与 broker 结论取或；原因只认首个，未确定时缺省。 */
export function coverageVerdict(run: Source) {
  const batch = run.subagentJoin?.resultCoverage;
  const reason = run.unconfirmedIncomplete ?? undefined;
  return { batch, reason, incomplete: reason !== undefined || batch?.unconfirmedIncomplete === true || run.coverageIncomplete === true };
}

/** 文本唯一出口：有批次给批次行，无批次但已确定不完整给原因行，其余没有覆盖行。 */
export function coverageLine(run: Source): string | undefined {
  const { batch, reason, incomplete } = coverageVerdict(run);
  const why = reason ? `（${reasons[reason]}）` : "";
  if (!batch) return reason ? `结果覆盖：首次汇总前已确定统计不完整${why}` : incomplete ? "结果覆盖：统计不完整" : undefined;
  const count = batch.unconfirmed ?? 0;
  return `结果覆盖：批次 ${batch.epoch}，共 ${batch.total} 项，可用 ${batch.available}，截断 ${batch.truncated}，不可用 ${batch.unavailable}，省略 ${batch.omitted}，归属未确认 ${incomplete ? `至少 ${count}` : count}（列出 ${batch.unconfirmedListed ?? 0}）${incomplete ? "；统计不完整" : ""}${why}`;
}

/** 不展示协调摘要的出口只在统计不完整时给覆盖行，完整时输出不变。 */
export function incompleteLines(run: Source): string[] {
  const line = coverageLine(run);
  return line && coverageVerdict(run).incomplete ? [line] : [];
}

/** JSON 唯一出口：运行级原因原样带出，批次不完整位与结论一致；两者都没有时才带 coverageIncomplete。只复制，不改原记录。 */
export function coverageJson(run: Source) {
  const { batch, reason, incomplete } = coverageVerdict(run);
  const join = batch && incomplete && !batch.unconfirmedIncomplete
    ? { ...run.subagentJoin!, resultCoverage: { ...batch, unconfirmedIncomplete: true } } : run.subagentJoin;
  return {
    ...(join !== undefined ? { subagentJoin: join } : {}),
    ...(reason !== undefined ? { unconfirmedIncomplete: reason } : {}),
    ...(incomplete && !batch && !reason ? { coverageIncomplete: true as const } : {}),
  };
}

/** 有上限的表只淘汰最早的非保留项：目标运行不会被别的运行挤掉。 */
export function evictExcept<V>(map: Map<string, V>, limit: number, keep: string | null | undefined) {
  for (const key of map.keys()) {
    if (map.size <= limit) return;
    if (key !== keep) map.delete(key);
  }
}

/** 目标运行的覆盖结论：broker 每个载荷都带当前值且只升不降，这里只与已见值取或，原因只认首个。
 *  目标确定前按运行有界暂存，确定后只留目标；被挤掉的目标由 watch 回包里 broker 给的当前值补回。 */
export function createCoverageTracker(target: () => string | null | undefined) {
  const marks = new Map<string, { reason?: UnconfirmedIncompleteReason }>();
  return {
    /** 返回本次是否新得知不完整或首个原因。 */
    note(runId: string | null | undefined, seen: Source | null | undefined): boolean {
      const id = target();
      if (id) for (const key of marks.keys()) if (key !== id) marks.delete(key);
      if (!runId || !seen || (id && runId !== id)) return false;
      const { reason, incomplete } = coverageVerdict(seen);
      const mark = marks.get(runId);
      if (!incomplete || (mark && (mark.reason || !reason))) return false;
      marks.set(runId, reason ? { reason } : {});
      if (!id) evictExcept(marks, 16, null);
      return true;
    },
    apply<T extends Source>(run: T, runId: string | null | undefined): T {
      const mark = runId ? marks.get(runId) : undefined;
      if (!mark) return run;
      return { ...run, ...(mark.reason && !run.unconfirmedIncomplete ? { unconfirmedIncomplete: mark.reason } : {}), coverageIncomplete: true };
    },
    clear() { marks.clear(); },
  };
}
