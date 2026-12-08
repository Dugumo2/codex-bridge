import type { RunResult } from "./contracts";
import type { UnconfirmedIncompleteReason } from "./subagent-join-contracts";

/** 「统计不完整」的来源：broker 载荷里的运行级原因、批次覆盖与当前结论 coverageIncomplete。 */
export type CoverageSource = Pick<Partial<RunResult>, "subagentJoin" | "coverageIncomplete"> & { unconfirmedIncomplete?: UnconfirmedIncompleteReason | null;
  /** 最终输出前现取与落盘记录都拿不到时标未知：不宣称完整，也不宣称不完整。 */
  coverageUnknown?: true };
type Source = CoverageSource;

const reasons: Record<UnconfirmedIncompleteReason, string> = {
  coverageFull: "覆盖表满，后续轮未计入",
  suspectGapsFull: "疑似缺口表满，后续缺口未逐轮核实",
  unresolvedGaps: "定稿时仍有轮未绑定或登记",
};

const isReason = (value: unknown): value is UnconfirmedIncompleteReason =>
  typeof value === "string" && Object.prototype.hasOwnProperty.call(reasons, value);
/** 只校验决定结论的字段：原因只认已知字符串，结论只认 true，批次不完整位只认布尔；缺省都按「没有」处理（旧版记录没有这些字段）。不合法按拿不到处理。 */
export function coverageValid(source: unknown): boolean {
  if (!source || typeof source !== "object") return false;
  const s = source as Record<string, unknown>;
  if (s.unconfirmedIncomplete != null && !isReason(s.unconfirmedIncomplete)) return false;
  if (s.coverageIncomplete !== undefined && s.coverageIncomplete !== true) return false;
  const batch = (s.subagentJoin as { resultCoverage?: unknown } | null | undefined)?.resultCoverage;
  if (batch == null) return true;
  if (typeof batch !== "object") return false;
  const bit = (batch as Record<string, unknown>).unconfirmedIncomplete;
  return bit === undefined || typeof bit === "boolean";
}

/** 去掉覆盖证据（不属于本运行的已选结果用），其余字段原样。 */
export function withoutCoverage<T extends Source>(run: T): T {
  const { unconfirmedIncomplete: _reason, coverageIncomplete: _flag, coverageUnknown: _unknown, ...rest } = run;
  const batch = rest.subagentJoin?.resultCoverage;
  return (batch?.unconfirmedIncomplete
    ? { ...rest, subagentJoin: { ...rest.subagentJoin!, resultCoverage: { ...batch, unconfirmedIncomplete: false } } } : rest) as T;
}

/** 唯一取值：运行级原因、批次不完整位与 broker 结论取或；原因只认首个，未确定时缺省。 */
export function coverageVerdict(run: Source) {
  const batch = run.subagentJoin?.resultCoverage;
  const reason = isReason(run.unconfirmedIncomplete) ? run.unconfirmedIncomplete : undefined;
  const incomplete = reason !== undefined || batch?.unconfirmedIncomplete === true || run.coverageIncomplete === true;
  return { batch, reason, incomplete, unknown: !incomplete && run.coverageUnknown === true };
}

/** 文本唯一出口：有批次给批次行，无批次但已确定不完整给原因行，其余没有覆盖行。 */
export function coverageLine(run: Source): string | undefined {
  const { batch, reason, incomplete, unknown } = coverageVerdict(run);
  const why = reason ? `（${reasons[reason]}）` : "";
  if (!batch) return reason ? `结果覆盖：首次汇总前已确定统计不完整${why}` : incomplete ? "结果覆盖：统计不完整" : unknown ? "结果覆盖：统计未能确认" : undefined;
  const count = batch.unconfirmed ?? 0, listed = batch.unconfirmedListed ?? 0;
  // 没有归属未确认、也不是不完整时不加这一段，完整运行的覆盖行与旧版逐字相同。
  const unconfirmed = incomplete || count > 0 || listed > 0 ? `，归属未确认 ${incomplete ? `至少 ${count}` : count}（列出 ${listed}）` : "";
  return `结果覆盖：批次 ${batch.epoch}，共 ${batch.total} 项，可用 ${batch.available}，截断 ${batch.truncated}，不可用 ${batch.unavailable}，省略 ${batch.omitted}${unconfirmed}${incomplete ? "；统计不完整" : unknown ? "；统计未能确认" : ""}${why}`;
}

/** 不展示协调摘要的出口只在统计不完整或未能确认时给覆盖行，完整时输出不变。 */
export function incompleteLines(run: Source): string[] {
  const line = coverageLine(run);
  const { incomplete, unknown } = coverageVerdict(run);
  return line && (incomplete || unknown) ? [line] : [];
}

/** JSON 唯一出口：运行级原因原样带出，批次不完整位与结论一致；两者都没有时才带 coverageIncomplete。只复制，不改原记录。 */
export function coverageJson(run: Source) {
  const { batch, reason, incomplete, unknown } = coverageVerdict(run);
  const join = batch && incomplete && !batch.unconfirmedIncomplete
    ? { ...run.subagentJoin!, resultCoverage: { ...batch, unconfirmedIncomplete: true } } : run.subagentJoin;
  return {
    ...(join !== undefined ? { subagentJoin: join } : {}),
    ...(reason !== undefined ? { unconfirmedIncomplete: reason } : {}),
    ...(incomplete && !batch && !reason ? { coverageIncomplete: true as const } : {}),
    ...(unknown ? { coverageUnknown: true as const } : {}),
  };
}

/** 最终输出的覆盖：已选结果与现取到的 broker 当前值取或，原因只认首个；只补覆盖字段，不改正文。
 *  现取与记录都拿不到时，已选结果里已有的不完整照常显示；其余在有子代理协调时标未知。 */
export function mergeCoverage<T extends Source>(chosen: T, known: { reason?: UnconfirmedIncompleteReason; incomplete: boolean } | null): T {
  const own = coverageVerdict(chosen);
  if (!known) return own.incomplete || !chosen.subagentJoin ? chosen : { ...chosen, coverageUnknown: true };
  if (!own.incomplete && !known.incomplete) return chosen;
  const reason = own.reason ?? known.reason;
  return { ...chosen, ...(reason ? { unconfirmedIncomplete: reason } : {}), coverageIncomplete: true };
}
