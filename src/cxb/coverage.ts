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

/** 只由 broker/run/updated 送达的运行级原因：按运行记首个、不撤回，并入时记录里已有的原因优先。 */
export function createIncompleteMemo(limit = Number.POSITIVE_INFINITY) {
  const memo = new Map<string, UnconfirmedIncompleteReason>();
  return {
    note(runId: string | undefined, reason: UnconfirmedIncompleteReason | null | undefined) {
      if (!runId || !reason || memo.has(runId)) return;
      memo.set(runId, reason);
      if (memo.size > limit) memo.delete(memo.keys().next().value!);
    },
    apply<T extends { unconfirmedIncomplete?: UnconfirmedIncompleteReason | null }>(run: T, runId: string | null | undefined): T {
      const reason = runId ? memo.get(runId) : undefined;
      return reason && !run.unconfirmedIncomplete ? { ...run, unconfirmedIncomplete: reason } : run;
    },
    clear() { memo.clear(); },
  };
}
