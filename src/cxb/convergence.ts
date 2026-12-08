import type { BrokerRpc, RunResult } from "./contracts";
import type { ConvergenceSummary, JoinPhase, TerminalReason, UnconfirmedIncompleteReason } from "./subagent-join-contracts";
import { convergenceFields } from "./run-result";
import { coverageLine, coverageVerdict, incompleteLines } from "./coverage";

const phases: Record<JoinPhase, string> = { running: "运行中", waitingSubtree: "等待子代理", preparingReconcile: "准备汇总",
  reconciling: "汇总中", finalCheck: "最终核实", released: "已释放", stopping: "异常收尾", abnormal: "异常收尾" };
const gates: Record<string, string> = {
  automaticControlRevoked: "自动汇总权限核实", parentNotSettled: "父轮落定",
  brokerClosingOrQuiescing: "broker 正在关闭或静默",
  conflicts: "归属冲突核实", reconcileOutcomeUnknown: "汇总提交结果核实", rootUnsettled: "根线程落定",
  requestInFlight: "请求处理", stopChangeInFlight: "停止变更处理", discoveryInFlight: "子树发现回包",
  resultReadInFlight: "结果读取回包", retryScheduled: "重试调度", reconcileSubmissionInFlight: "汇总提交回包",
  discoveryEpochUncovered: "发现覆盖当前工作批次", discoveryIncomplete: "子树发现核实", pendingOperations: "派生操作落定",
  pendingRequests: "待答事项", unresolvedLookups: "关系查询落定", unresolvedCandidates: "候选归属核实",
  activityUnverified: "活动核实", activityUnsettled: "活动落定", activityResultUnknown: "活动结果核实",
  activityGoalActive: "活动目标结束", activityGoalUnknown: "活动目标状态核实", activityPendingRequests: "活动待答事项",
  rootGoalTurnInFlight: "根目标轮落定", readyToRelease: "最终释放", awaitingReconcile: "已投递汇总完成",
  rootCapabilityUnknown: "根线程能力核实", rootNoDirectInput: "根线程输入能力核实", budgetExhausted: "预算收尾",
  budgetVerification: "预算核实", budgetUnavailable: "预算证据核实", preparingReconcile: "汇总准备",
  goalTerminal: "目标终态收尾", budgetVerificationExpired: "预算核实期限收尾", convergenceDeadline: "收敛期限收尾",
  wakeLimit: "汇总次数收尾", autoTurnLimit: "自动父轮次数收尾",
};
const reasons: Record<TerminalReason, string> = {
  parentFailed: "父轮失败", parentInterrupted: "父轮中断", userStop: "用户停止", ownerGone: "客户端断开",
  budgetExhausted: "原预算耗尽", budgetIncomplete: "预算证据不完整", convergeDeadline: "收敛期限已到",
  wakeLimit: "汇总次数用尽", autoTurnLimit: "自动父轮次数用尽", noAction: "连续无动作",
  discoveryIncomplete: "子树发现不完整", ownershipConflict: "轮次归属冲突", wakeUnknown: "汇总启动结果不明",
  wakeFailed: "汇总启动失败", goalPaused: "目标已暂停", goalBlocked: "目标受阻", goalBudgetLimited: "目标预算受限",
  goalUsageLimited: "目标用量受限", rootNoDirectInput: "根线程不能直接输入", abandoned: "已放弃清理责任", brokerShutdown: "broker 关闭或失联",
  stallTimeout: "无进展超时", upstreamAccessError: "上游访问报错即停",
};

/** 协调状态是运行的附加说明，不另造生命周期或停止成功结论。 */
export function convergenceLines(run: ConvergenceSummary & Pick<Partial<RunResult>, "convergenceConfig" | "children">, pending = 0): string[] {
  const lines: string[] = [];
  // broker 只在本运行确有子代理派生／跟进时按需启用协调并写 subagentJoin；没有时普通运行输出保持原样。
  const join = run.subagentJoin;
  if (!join) return incompleteLines(run);
  lines.push(`运行协调：${phases[join.phase]}${pending > 0 ? `；等待回答（${pending} 项）` : ""}；唤醒 ${join.wakeupsStarted}/${run.convergenceConfig?.maxWakeups ?? 5} 次，提交 ${join.wakeupAttempts} 次，重试 ${join.startRetriesUsed} 次`);
  if (join.phase === "waitingSubtree" && run.convergenceDiagnostic) {
    lines.push(`正在等待：${gates[run.convergenceDiagnostic.gate] ?? "收敛条件核实"}`);
  }
  lines.push(`收敛期限：${join.deadlineAt === 0 ? "尚未开始收敛计时" : new Date(join.deadlineAt).toISOString()}；工作批次 ${join.workEpoch}，已投递 ${join.deliveredEpoch}，已汇总 ${join.reconciledEpoch}`);
  const coverage = coverageLine(run);
  if (coverage) lines.push(coverage);
  if (join.terminalReason) lines.push(`终态原因：${reasons[join.terminalReason]}（${join.terminalReason}）`);
  if (join.automaticControlRevoked) lines.push("自动汇总权限已撤销");
  if (run.autoTurnsStarted !== undefined) lines.push(`自动父轮：${run.autoTurnsStarted}/${run.convergenceConfig?.maxAutoTurns ?? 50}`);
  if (run.runBudget) {
    const b = run.runBudget;
    const coverage = { complete: "完整", incomplete: "不完整", unknown: "未知" };
    lines.push(`预算：原额度 ${b.tokenBudget}，起始已用 ${b.usedAtStart}，本运行新增 ${b.tokensCharged}；证据${coverage[b.coverage]}（${b.coverage}），来源 ${b.source}${b.exhausted ? "；已耗尽" : ""}`);
  }
  return lines;
}

/** 先订阅再取快照；同运行 revision 只前进，防止快照与迟到通知倒退阶段。
 *  实时文本尽力而为、以最终结果为准：只照目标运行最新一份载荷里 broker 给的值显示，不跨消息记覆盖。 */
export function observeConvergence(rpc: BrokerRpc, runId: () => string | null | undefined, notice: (line: string) => void) {
  type Fields = ConvergenceSummary & Pick<Partial<RunResult>, "convergenceConfig" | "executionConfig">;
  // 动态摘要按运行缓存（有上限）：协调通知可先于首个快照到达。覆盖结论不跨消息记。
  const views = new Map<string, { revision: number; fields: Fields }>();
  let printed = "";
  let active = true;
  const current = (): Fields => views.get(runId() ?? "")?.fields ?? {};
  const print = (fields: Fields) => {
    const text = convergenceLines(fields).join("\n");
    if (text && text !== printed) { printed = text; for (const line of text.split("\n")) notice(line); }
  };
  const display = () => { if (views.has(runId() ?? "")) print(current()); };
  const accept = (raw: { runId?: string; revision?: number; run?: RunResult | null } & Fields, quiet = false) => {
    if (!active || !raw.runId) return;
    // revision 只排定动态摘要的先后：无 revision 的快照只在还没有视图时作底，带 revision 的更新总能覆盖它。
    const revision = Number.isSafeInteger(raw.revision) ? raw.revision! : -1;
    const previous = views.get(raw.runId);
    if (!previous || revision > previous.revision) {
      // childChanged 可不带协调摘要，缺省字段沿用同运行的动态摘要；覆盖结论只取本条载荷。
      const { unconfirmedIncomplete: _r, coverageIncomplete: _c, ...kept } = previous?.fields ?? {};
      views.set(raw.runId, { revision, fields: { ...kept, ...convergenceFields(raw),
        convergenceConfig: previous?.fields.convergenceConfig ?? raw.convergenceConfig,
        executionConfig: previous?.fields.executionConfig ?? raw.executionConfig } });
      if (views.size > 16) views.delete(views.keys().next().value!);
    } else {
      // 配置在同一运行内不可变；迟到／同 revision 快照可补齐配置，但不能倒退动态摘要。
      previous.fields.convergenceConfig ??= raw.convergenceConfig;
      previous.fields.executionConfig ??= raw.executionConfig;
    }
    if (!quiet) display();
  };
  const offs = ["broker/run/convergenceChanged", "broker/run/childChanged"].map((method) => rpc.on(method, (raw) => {
    if (raw && typeof raw === "object") accept(raw as Parameters<typeof accept>[0]);
  }));
  const watchedRpc: BrokerRpc = { ...rpc, async request<T>(method: string, params?: unknown, options?: Parameters<BrokerRpc["request"]>[2]): Promise<T> {
    const result = await rpc.request<T>(method, params, options);
    if (method === "broker/threads/watch" && result && typeof result === "object") {
      const snapshot = result as { run?: RunResult; revision?: number } & ConvergenceSummary;
      if (snapshot.run) accept({ ...snapshot.run, ...snapshot, runId: snapshot.run.runId });
    }
    return result;
  } };
  const freeze = () => { active = false; for (const off of offs.splice(0)) off(); };
  return { accept, rpc: watchedRpc, display,
    /** 目标运行最新视图的原始字段，交给最终出口现取后合成。 */
    view: current,
    fields: () => convergenceFields(current()),
    /** 最终出口：不完整或未能确认时补打一次（与已打出的相同则不重复）。 */
    settle: (fields: Fields) => { const { incomplete, unknown } = coverageVerdict(fields); if (incomplete || unknown) print(fields); },
    freeze, dispose: () => { freeze(); views.clear(); } };
}
