import { tr } from "../i18n";
import { EXIT, type RunResult } from "./contracts";
import { safeLine } from "./inbox";
import { commandSession } from "./command-session";
import type { CommandHandler } from "./main";
import { stopThread } from "./stop-thread";
import { backgroundLines, stopReportLines } from "./subagents";
import { resolveThreadViaBroker } from "./thread-ref";
import { convergenceFields } from "./run-result";
import { convergenceLines } from "./convergence";
import { stopStageDescription } from "./stop-diagnostics";
import { diagnosticFields } from "./run-diagnostics";
import { finalCoverage } from "./final-coverage";

export const stop: CommandHandler = async (ctx) => {
  const scope = commandSession(ctx);
  try {
    const rpc = await scope.connect();
    const ref = await resolveThreadViaBroker(rpc, ctx.parsed.positional[0]!, { passThrough: true });
    const runId = ctx.parsed.options.run;
    const result = await stopThread(rpc, { threadId: ref.threadId, clear: ctx.parsed.options.clear, abandon: ctx.parsed.options.abandon, ...(runId ? { runId } : {}) },
      { signal: scope.signal });
    // 最终输出前按本运行现取一次 broker 当前覆盖结论；回包没带运行记录时同样按 runId 现取或读记录。
    const target = result.run?.runId ?? result.runId;
    const run = target ? await finalCoverage(rpc, { threadId: ref.threadId, runId: target,
      workspaceDir: ctx.workspace.workspaceDir, signal: scope.signal }, (result.run ?? {}) as Partial<RunResult>) : result.run;
    const ok = result.stopOutcome === "confirmed";
    const label = safeLine(ref.shortId ?? ref.threadId);
    const tree = result.childrenStop;
    if (tree) {
      // 整树停止：父线程与子代理分别报告，冲突与能力限制另列；未确认时不说「已停止」。
      const [summary, ...details] = stopReportLines(tree);
      if (ok) ctx.out.result(tr(`${summary}。`, `${summary}.`));
      // --abandon 的回包一律是未确认；树其实已经确认停下时照实说。
      else if (tree.phase === "confirmed") ctx.out.notice(tr(`${summary}。`, `${summary}.`));
      else ctx.out.notice(tr(
        `停止尚未确认，可能还在跑：${summary}；请先查看下列诊断`,
        `The stop is not confirmed and work may still be running: ${summary}; check the diagnostics below first`));
      for (const line of details) ctx.out.notice(line);
    } else if (ok) ctx.out.result(result.alreadyStopped ? tr(`线程 ${label} 没有运行中的运行。`, `Thread ${label} has no active run.`) : tr(`已停止线程 ${label}。`, `Stopped thread ${label}.`));
    else if (result.cleanupState === "released") ctx.out.notice(tr(
      "本次历史停止未确认，可能还在跑；核验已结束，不占用线程，不作周期重试。",
      "This past stop is not confirmed and work may still be running. The verification has ended; it does not hold the thread and is not retried periodically."));
    // --abandon 不发停止，只在下面说明有没有放弃。
    else if (!ctx.parsed.options.abandon) ctx.out.notice(tr(
      "停止尚未确认，可能还在跑；请先查看清理报告，临时故障可等待后台核实",
      "The stop is not confirmed and work may still be running; check the cleanup report first. Temporary failures are verified again in the background"));
    const diagnostics = result.stopDiagnostics ?? result.run?.stopDiagnostics;
    if (!ok && diagnostics) ctx.out.notice(tr(
      `停止诊断：${stopStageDescription(diagnostics, result.childrenStop?.root.check ?? result.run?.stopCheck)}`,
      `Stop diagnostics: ${stopStageDescription(diagnostics, result.childrenStop?.root.check ?? result.run?.stopCheck)}`));
    if (result.backgroundCleanup) for (const line of backgroundLines(label, result.backgroundCleanup)) ctx.out.notice(line);
    if (run) for (const line of convergenceLines(run)) ctx.out.notice(line);
    if (ctx.parsed.options.abandon) ctx.out.notice(result.actionApplied ? tr(
      "已放弃本次树清理责任；可能仍有子代理或命令在运行。请换新线程，必要时换隔离工作目录。",
      "Responsibility for cleaning up this tree was given up; sub-agents or commands may still be running. Use a new thread, and a separate working directory if needed.")
      : result.reason === "alreadyAbandoned" ? tr(
        "本次树清理此前已放弃，未重新启动清理。",
        "Responsibility for cleaning up this tree was given up earlier; the cleanup was not restarted.")
      : result.reason === "alreadyConfirmed" ? tr(
        "该运行的树停止已经确认，无需放弃清理。",
        "The run's tree stop is already confirmed; there is no need to give up the cleanup.") : tr(
        "不存在该运行的活动树停止，未应用放弃操作。",
        "The run has no active tree stop, so nothing was given up."));
    ctx.out.resultJson({ ok, command: "stop", threadId: ref.threadId, shortId: ref.shortId, runId: result.runId,
      interruptSent: result.interruptSent, stopOutcome: result.stopOutcome, goal: result.goal, alreadyStopped: result.alreadyStopped,
      ...(run ? convergenceFields(run) : {}),
      ...diagnosticFields({ stopDiagnostics: diagnostics }),
      ...(result.cleanupState ? { cleanupState: result.cleanupState } : {}),
      ...(result.backgroundCleanup ? { backgroundCleanup: result.backgroundCleanup } : {}),
      ...(result.actionApplied !== undefined ? { actionApplied: result.actionApplied, reason: result.reason } : {}),
      ...(tree ? { childrenStop: tree } : {}) });
    return ok ? EXIT.OK : EXIT.TIMEOUT;
  } finally { scope.dispose(); }
};
