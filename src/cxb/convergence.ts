import { tr } from "../i18n";
import type { BrokerRpc, RunResult } from "./contracts";
import type { ConvergenceSummary, JoinPhase, TerminalReason, UnconfirmedIncompleteReason } from "./subagent-join-contracts";
import { convergenceFields } from "./run-result";
import { coverageLine, coverageVerdict, incompleteLines } from "./coverage";

const phases: Record<JoinPhase, string> = { running: tr("运行中", "running"), waitingSubtree: tr("等待子代理", "waiting for sub-agents"), preparingReconcile: tr("准备汇总", "preparing the summary"),
  reconciling: tr("汇总中", "summarizing"), finalCheck: tr("最终核实", "final checks"), released: tr("已释放", "released"), stopping: tr("异常收尾", "ending abnormally"), abnormal: tr("异常收尾", "ending abnormally") };
const gates: Record<string, string> = {
  automaticControlRevoked: tr("自动汇总权限核实", "check of permission to summarize automatically"), parentNotSettled: tr("父轮落定", "parent turn to settle"),
  brokerClosingOrQuiescing: tr("broker 正在关闭或静默", "broker shutting down or going quiet"),
  conflicts: tr("归属冲突核实", "attribution conflict check"), reconcileOutcomeUnknown: tr("汇总提交结果核实", "check of the summary submission"), rootUnsettled: tr("根线程落定", "root thread to settle"),
  requestInFlight: tr("请求处理", "request handling"), stopChangeInFlight: tr("停止变更处理", "stop change handling"), discoveryInFlight: tr("子树发现回包", "sub-agent discovery reply"),
  resultReadInFlight: tr("结果读取回包", "result read reply"), retryScheduled: tr("重试调度", "retry scheduling"), reconcileSubmissionInFlight: tr("汇总提交回包", "summary submission reply"),
  discoveryEpochUncovered: tr("发现覆盖当前工作批次", "discovery to cover the current batch of work"), discoveryIncomplete: tr("子树发现核实", "sub-agent discovery check"), pendingOperations: tr("派生操作落定", "spawn operations to settle"),
  pendingRequests: tr("待答事项", "pending items"), unresolvedLookups: tr("关系查询落定", "relation lookup to settle"), unresolvedCandidates: tr("候选归属核实", "candidate attribution check"),
  activityUnverified: tr("活动核实", "activity check"), activityUnsettled: tr("活动落定", "activity to settle"), activityResultUnknown: tr("活动结果核实", "activity result check"),
  activityGoalActive: tr("活动目标结束", "activity goal to end"), activityGoalUnknown: tr("活动目标状态核实", "activity goal status check"), activityPendingRequests: tr("活动待答事项", "pending items of an activity"),
  rootGoalTurnInFlight: tr("根目标轮落定", "root goal turn to settle"), readyToRelease: tr("最终释放", "final release"), awaitingReconcile: tr("已投递汇总完成", "delivered summary to finish"),
  rootCapabilityUnknown: tr("根线程能力核实", "root thread capability check"), rootNoDirectInput: tr("根线程输入能力核实", "root thread input capability check"), budgetExhausted: tr("预算收尾", "budget wrap-up"),
  budgetVerification: tr("预算核实", "budget check"), budgetUnavailable: tr("预算证据核实", "budget evidence check"), preparingReconcile: tr("汇总准备", "summary preparation"),
  goalTerminal: tr("目标终态收尾", "wrap-up of the goal's final state"), budgetVerificationExpired: tr("预算核实期限收尾", "wrap-up at the budget check deadline"), convergenceDeadline: tr("收敛期限收尾", "wrap-up at the settling deadline"),
  wakeLimit: tr("汇总次数收尾", "wrap-up at the summary turn limit"), autoTurnLimit: tr("自动父轮次数收尾", "wrap-up at the automatic parent turn limit"),
};
const reasons: Record<TerminalReason, string> = {
  parentFailed: tr("父轮失败", "parent turn failed"), parentInterrupted: tr("父轮中断", "parent turn interrupted"), userStop: tr("用户停止", "stopped by the user"), ownerGone: tr("客户端断开", "client disconnected"),
  budgetExhausted: tr("原预算耗尽", "original budget used up"), budgetIncomplete: tr("预算证据不完整", "budget evidence incomplete"), convergeDeadline: tr("收敛期限已到", "settling deadline passed"),
  wakeLimit: tr("汇总次数用尽", "no summary turns left"), autoTurnLimit: tr("自动父轮次数用尽", "no automatic parent turns left"), noAction: tr("连续无动作", "repeated turns without action"),
  discoveryIncomplete: tr("子树发现不完整", "sub-agent discovery incomplete"), ownershipConflict: tr("轮次归属冲突", "turn attribution conflict"), wakeUnknown: tr("汇总启动结果不明", "unclear whether the summary turn started"),
  wakeFailed: tr("汇总启动失败", "summary turn failed to start"), goalPaused: tr("目标已暂停", "goal paused"), goalBlocked: tr("目标受阻", "goal blocked"), goalBudgetLimited: tr("目标预算受限", "goal limited by its budget"),
  goalUsageLimited: tr("目标用量受限", "goal limited by usage"), rootNoDirectInput: tr("根线程不能直接输入", "root thread does not accept direct input"), abandoned: tr("已放弃清理责任", "responsibility for cleanup given up"), brokerShutdown: tr("broker 关闭或失联", "broker shut down or lost"),
  stallTimeout: tr("无进展超时", "no progress within the time limit"), upstreamAccessError: tr("上游访问报错即停", "stopped on an upstream access error"),
};

/** 协调状态是运行的附加说明，不另造生命周期或停止成功结论。 */
export function convergenceLines(run: ConvergenceSummary & Pick<Partial<RunResult>, "convergenceConfig" | "children">, pending = 0): string[] {
  const lines: string[] = [];
  // broker 只在本运行确有子代理派生／跟进时按需启用协调并写 subagentJoin；没有时普通运行输出保持原样。
  const join = run.subagentJoin;
  if (!join) return incompleteLines(run);
  lines.push(tr(
    `运行协调：${phases[join.phase]}${pending > 0 ? `；等待回答（${pending} 项）` : ""}；唤醒 ${join.wakeupsStarted}/${run.convergenceConfig?.maxWakeups ?? 5} 次，提交 ${join.wakeupAttempts} 次，重试 ${join.startRetriesUsed} 次`,
    `Coordination: ${phases[join.phase]}${pending > 0 ? `; waiting for answers (${pending})` : ""}; woken ${join.wakeupsStarted}/${run.convergenceConfig?.maxWakeups ?? 5} times, submitted ${join.wakeupAttempts} times, retried ${join.startRetriesUsed} times`));
  if (join.phase === "waitingSubtree" && run.convergenceDiagnostic) {
    lines.push(tr(
      `正在等待：${gates[run.convergenceDiagnostic.gate] ?? "收敛条件核实"}`,
      `Waiting for: ${gates[run.convergenceDiagnostic.gate] ?? "check of the settling conditions"}`));
  }
  lines.push(tr(
    `收敛期限：${join.deadlineAt === 0 ? "尚未开始收敛计时" : new Date(join.deadlineAt).toISOString()}；工作批次 ${join.workEpoch}，已投递 ${join.deliveredEpoch}，已汇总 ${join.reconciledEpoch}`,
    `Settling deadline: ${join.deadlineAt === 0 ? "the settling clock has not started" : new Date(join.deadlineAt).toISOString()}; work batch ${join.workEpoch}, delivered ${join.deliveredEpoch}, summarized ${join.reconciledEpoch}`));
  const coverage = coverageLine(run);
  if (coverage) lines.push(coverage);
  if (join.terminalReason) lines.push(tr(
    `终态原因：${reasons[join.terminalReason]}（${join.terminalReason}）`,
    `Reason it ended: ${reasons[join.terminalReason]} (${join.terminalReason})`));
  if (join.automaticControlRevoked) lines.push(tr("自动汇总权限已撤销", "Permission to summarize automatically was revoked"));
  if (run.autoTurnsStarted !== undefined) lines.push(tr(
    `自动父轮：${run.autoTurnsStarted}/${run.convergenceConfig?.maxAutoTurns ?? 50}`,
    `Automatic parent turns: ${run.autoTurnsStarted}/${run.convergenceConfig?.maxAutoTurns ?? 50}`));
  if (run.runBudget) {
    const b = run.runBudget;
    const coverage = { complete: tr("完整", "complete"), incomplete: tr("不完整", "incomplete"), unknown: tr("未知", "unknown") };
    lines.push(tr(
      `预算：原额度 ${b.tokenBudget}，起始已用 ${b.usedAtStart}，本运行新增 ${b.tokensCharged}；证据${coverage[b.coverage]}（${b.coverage}），来源 ${b.source}${b.exhausted ? "；已耗尽" : ""}`,
      `Budget: original allowance ${b.tokenBudget}, already used at the start ${b.usedAtStart}, added by this run ${b.tokensCharged}; evidence ${coverage[b.coverage]} (${b.coverage}), source ${b.source}${b.exhausted ? "; used up" : ""}`));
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
