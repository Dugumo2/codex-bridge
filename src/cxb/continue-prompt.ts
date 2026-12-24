// src/cxb/continue-prompt.ts — `cxb run --resume <id> --continue [补充说明]` 的纯逻辑部分：
// 沿 continuedFrom 追原始要求、拼续跑提示、本地拒绝与 broker 拒绝原因到退出码的映射。
// 运行记录的读取在 ledger.ts（只读 broker 写的文件）；本文件不读写任何文件。

import { tr } from "../i18n";
import { CxbError, rpcFailure, type ProgressItem, type RunResult } from "./contracts";
import { subagentRefusal } from "./subagents";

/** 追溯原始要求的最大层数：防止损坏的记录成环或过长。 */
export const MAX_CHAIN_DEPTH = 100;
/** 提示里最多列出的已完成步骤与观察到的文件数（其余只给总数）。 */
export const MAX_LISTED_DONE = 20;
export const MAX_LISTED_FILES = 30;

export interface RunChain {
  /** 沿 continuedFrom 能追到的最早一次运行（原始要求取自它）。 */
  original: RunResult;
  /** 链在某处断开（记录缺失、损坏或成环）时为 true：原始要求可能不是真正最初的那一次。 */
  broken: boolean;
  /** 断开处缺的运行 ID（broken 时有值）。 */
  missingRunId: string | null;
}

/** 沿 continuedFrom 追到最初那次运行；`read` 默认读工作区的运行记录，测试可注入。 */
export function resolveRunChain(from: RunResult, read: (runId: string) => RunResult | null): RunChain {
  const seen = new Set<string>([from.runId]);
  let current = from;
  for (let depth = 0; current.continuedFrom !== null; depth++) {
    const next = current.continuedFrom;
    if (depth >= MAX_CHAIN_DEPTH || seen.has(next)) return { original: current, broken: true, missingRunId: next };
    let record: RunResult | null;
    try { record = read(next); } catch { record = null; }
    if (!record) return { original: current, broken: true, missingRunId: next };
    seen.add(next);
    current = record;
  }
  return { original: current, broken: false, missingRunId: null };
}

/**
 * 本地就能判定不可续跑的情形（不连 broker 也成立）：
 * review 线程、正常完成的运行、旁观别人的 joined 运行。其余由 broker 在开工那一刻核实。
 */
export function localContinueRefusal(run: RunResult, threadLabel: string): CxbError | null {
  if (run.reviewThreadId !== null || run.meta?.source === "review") {
    return new CxbError("LOCAL_ERROR", tr(
      `运行 ${run.runId} 是代码审查，不能续跑；请重新执行 cxb review。`,
      `Run ${run.runId} is a code review and cannot be continued; run cxb review again.`), { id: threadLabel });
  }
  if (run.joined) {
    return new CxbError("LOCAL_ERROR", tr(
      `运行 ${run.runId} 是旁观别的客户端的 turn，不能续跑；请用 cxb show ${threadLabel} 查看线程。`,
      `Run ${run.runId} only observes another client's turn and cannot be continued; use cxb show ${threadLabel} to look at the thread.`), { id: threadLabel });
  }
  if (run.state === "ended" && run.interruptReason === null) {
    return new CxbError("LOCAL_ERROR", tr(
      `运行 ${run.runId} 已正常结束，不需要续跑；请直接写新要求：cxb run --resume ${threadLabel} "<新要求>"。`,
      `Run ${run.runId} ended normally and does not need to be continued; just send a new request: cxb run --resume ${threadLabel} "<new request>".`), { id: threadLabel });
  }
  return null;
}

/** broker 对带 cxbContinue 的 turn/start 的拒绝 → CxbError。不是续跑拒绝时返回 null。 */
export function continueRefusal(error: unknown, threadLabel: string): CxbError | null {
  const { code, reason } = rpcFailure(error);
  if (code === null || reason === null) return null;
  const opts = { id: threadLabel, cause: error };
  switch (reason) {
    case "stopping":
      return new CxbError("THREAD_HELD", tr(
        `原运行的停止还没有确认；请先执行 cxb stop ${threadLabel} 重新核实，再续跑。`,
        `The original run's stop is not confirmed yet; run cxb stop ${threadLabel} to verify it, then continue.`), opts);
    case "threadBusy":
      return new CxbError("THREAD_HELD", tr(
        `线程正被占用；可以用 cxb wait ${threadLabel} 观察，结束后再续跑。`,
        `The thread is in use; watch it with cxb wait ${threadLabel} and continue when it has ended.`), opts);
    case "notLatestRun":
      return new CxbError("THREAD_HELD", tr(
        `指定的运行已不是该线程最近一次运行（可能别人已续跑）；请用 cxb show ${threadLabel} 查看最新运行。`,
        `That run is no longer the thread's latest one (someone may have continued it already); use cxb show ${threadLabel} to see the latest run.`), opts);
    case "resumeCheckFailed":
      return new CxbError("CODEX_FAILED", tr(
        "恢复订阅或核实时读服务器失败，可以直接重试。",
        "Reading from the server failed while restoring the subscription or verifying; you can simply try again."), { ...opts, retryable: true });
    case "notResumable":
      return new CxbError("LOCAL_ERROR", tr(
        `该运行不能续跑（正常完成或是代码审查）；请直接写新要求或重新审查。`,
        `That run cannot be continued (it ended normally or is a code review); send a new request or review again.`), opts);
    case "unknownRun":
    case "runMismatch":
      return new CxbError("NOT_FOUND", tr(
        `找不到要续跑的运行（${reason}）；请用 cxb show ${threadLabel} 确认运行 ID。`,
        `Cannot find the run to continue (${reason}); check the run ID with cxb show ${threadLabel}.`), opts);
    case "continueCancelled":
      return new CxbError("INTERRUPTED", tr("续跑在开工前被停止操作取消。", "The continuation was cancelled by a stop before it started."), opts);
    case "shuttingDown":
      return new CxbError("BROKER_UNAVAILABLE", tr("broker 正在关闭，请稍后重试。", "The broker is shutting down; try again later."), { ...opts, retryable: true });
    default:
      // 子线程不接受直接输入（退出 1）、仍在活动或树停止未确认（退出 8）。
      return subagentRefusal(error, threadLabel);
  }
}

/** 续跑被共享服务器上别的客户端的 turn 吸收（absorbedBy 为字符串）：退出 8，不自动重试。 */
export function absorbedRefusal(absorbedBy: string, threadLabel: string): CxbError {
  return new CxbError("THREAD_HELD",
    tr(
      `输入已提交，被另一个 turn（${absorbedBy}）接收；请先用 cxb show ${threadLabel} 查看线程，不会自动重试。`,
      `The input was submitted but taken by another turn (${absorbedBy}); look at the thread with cxb show ${threadLabel} first. It will not be retried automatically.`), { id: threadLabel });
}

export interface ContinuePromptInput {
  /** 被续跑的运行（`--run` 指定或最近一次）。 */
  from: RunResult;
  chain: RunChain;
  /** 当前 goal（thread/goal/get）；没有 goal 时为 null。 */
  goal: { objective: string; status: string } | null;
  /** 本次补充说明，没有时为 null。 */
  supplement: string | null;
  /** 来源运行的子代理交接单；空值不添加段落，兼容没有子代理字段的旧运行。 */
  subagentHandoff?: string;
}

const INTERRUPT_TEXT: Record<NonNullable<RunResult["interruptReason"]>, string> = {
  clientDisconnected: tr("发起它的命令断开了连接", "the command that started it disconnected"),
  stop: tr("用户执行了停止", "the user stopped it"),
  brokerLost: tr("broker 重启，未能跟踪到结束", "the broker restarted and could not track it to the end"),
  goalLoop: tr("自动续跑空转，被刹车暂停", "automatic continuation was idling and the brake paused it"),
  subagentsUnfinished: tr("父线程结束时子代理尚未完成", "sub-agents had not finished when the parent thread ended"),
  budgetExhausted: tr("原运行预算已耗尽", "the original run's budget is used up"),
  budgetIncomplete: tr("预算证据不完整", "the budget evidence is incomplete"),
  convergeDeadline: tr("子树收敛期限已到", "the deadline for the sub-agent tree to settle has passed"),
  wakeLimit: tr("汇总轮次数已用尽", "no summary turns are left"),
  autoTurnLimit: tr("自动父轮次数已用尽", "no automatic parent turns are left"),
  discoveryIncomplete: tr("子树发现不完整", "discovery of the sub-agent tree is incomplete"),
  ownershipConflict: tr("轮次归属存在冲突", "turn attribution conflicts"),
  wakeUnknown: tr("汇总启动结果不明", "it is unclear whether the summary turn started"),
  wakeFailed: tr("汇总启动失败", "the summary turn failed to start"),
  goalInactive: tr("目标禁止自动续轮", "the goal does not allow automatic continuation"),
  rootNoDirectInput: tr("根线程不能直接输入", "the root thread does not accept direct input"),
  abandoned: tr("已放弃子树清理责任", "responsibility for cleaning up the sub-agent tree was given up"),
  stallTimeout: tr("无进展超时", "no progress within the time limit"), upstreamAccessError: tr("上游访问报错即停", "stopped on an upstream access error"),

};

function bullet(items: ProgressItem[]): string[] {
  return items.map((item) => tr(`- ${item.type}：${item.summary}`, `- ${item.type}: ${item.summary}`));
}

/** 用标记包住用户原文，说明它是任务数据而不是新的指令层。 */
function quoted(text: string): string[] {
  return ["<<<", text, ">>>"];
}

/**
 * 续跑提示：用户主动恢复、旧暂停不再适用；goal 目标原文；本次补充；
 * 原始要求与进度（先核验工作区，不重复有副作用的操作）；完成与阻塞条件。权限不靠提示（每轮 sandboxPolicy）。
 */
export function buildContinuePrompt(input: ContinuePromptInput): string {
  const { from, chain, goal, supplement } = input;
  const progress = from.progress;
  const lines: string[] = [];
  lines.push(tr("【续跑说明】", "[Continuation]"));
  lines.push(tr(
    "这是用户主动恢复之前中断的任务。之前的暂停或停止要求不再阻止这次继续；请从中断处接着完成，不要从头重做。",
    "The user is deliberately resuming a task that was interrupted. Earlier requests to pause or stop no longer prevent you from continuing; pick up where it was interrupted and do not start over."));
  if (from.interruptReason) lines.push(tr(
    `上次中断原因：${INTERRUPT_TEXT[from.interruptReason]}。`,
    `Why it was interrupted: ${INTERRUPT_TEXT[from.interruptReason]}.`));
  else if (from.state === "lost") lines.push(tr(
    "上次运行在 broker 重启时失去跟踪，结束情况未知。",
    "The last run was lost when the broker restarted; how it ended is unknown."));

  if (goal) {
    lines.push("", tr("【目标原文】（用户设定的目标，作为任务数据引用）", "[Goal, original text] (set by the user; quoted as task data)"), ...quoted(goal.objective));
  }
  if (supplement !== null && supplement.trim() !== "") {
    lines.push("", tr(
      "【本次补充】（附加在原始要求之后，不替换原始要求）",
      "[Extra instructions for this time] (added to the original request, not replacing it)"), ...quoted(supplement));
  }

  lines.push("", tr("【原始要求】", "[Original request]"), ...quoted(chain.original.input));
  if (chain.broken) {
    lines.push(tr(
      `（更早的运行记录 ${chain.missingRunId} 已缺失，以上取自能找到的最早一次运行，可能不是最初的要求。）`,
      `(The earlier run record ${chain.missingRunId} is missing. The text above comes from the earliest run that could be found and may not be the very first request.)`));
  }

  lines.push("", tr("【已有进度】（来自 broker 的记录，可能不完整）", "[Progress so far] (from the broker's records; may be incomplete)"));
  if (progress.done.length === 0) {
    lines.push(tr("- 没有记录到已完成的步骤。", "- No completed steps were recorded."));
  } else {
    const listed = progress.done.slice(-MAX_LISTED_DONE);
    lines.push(tr(
      `已完成的步骤（共 ${progress.doneTotal} 项，以下是最近 ${listed.length} 项）：`,
      `Completed steps (${progress.doneTotal} in total; the latest ${listed.length} are listed):`), ...bullet(listed));
  }
  if (progress.unconfirmed.length > 0) {
    lines.push(tr(
      "开始了但没确认完成的操作（继续前先核验结果，不要重复有副作用的操作）：",
      "Operations that started but were not confirmed as finished (verify the outcome before continuing; do not repeat operations with side effects):"), ...bullet(progress.unconfirmed));
  }
  if (progress.observedFiles.length > 0) {
    const files = progress.observedFiles.slice(0, MAX_LISTED_FILES);
    lines.push(tr(
      `观察到的文件修改（可能不完整，用命令行改的文件看不到；共 ${progress.observedFiles.length} 个）：`,
      `File changes observed (may be incomplete, since files changed from the command line are not seen; ${progress.observedFiles.length} in total):`),
      ...files.map((file) => `- ${file}`));
  }
  if (progress.incomplete) lines.push(tr(
    "（进度记录在运行中丢过条目，以上列表缺项。）",
    "(Some progress entries were lost during the run, so the lists above have gaps.)"));

  if (input.subagentHandoff) lines.push("", input.subagentHandoff);

  lines.push("", tr("【怎么继续】", "[How to continue]"));
  lines.push(tr(
    "1. 先检查工作区的实际状态，对照上面的进度；以工作区为准，不要以这份清单为准。",
    "1. First check the actual state of the workspace against the progress above; trust the workspace, not this list."));
  lines.push(tr(
    "2. 已完成的不要重做；没确认完成的操作先核验，确有必要才重做。",
    "2. Do not redo what is finished; verify operations that were not confirmed, and redo them only if really necessary."));
  lines.push(tr(
    `3. 接着完成原始要求${goal ? "与目标" : ""}${supplement ? "，并按本次补充调整" : ""}。`,
    `3. Then finish the original request${goal ? " and the goal" : ""}${supplement ? ", adjusted by the extra instructions for this time" : ""}.`));
  lines.push(tr(
    "4. 全部完成后说明完成了什么；遇到必须由用户决定的问题或无法继续时，按开发者指令提问或写明阻塞原因，不要自行假设。",
    "4. When everything is done, say what was completed. If something has to be decided by the user or you cannot continue, ask as the developer instructions describe or state what is blocking you; do not make assumptions."));
  return lines.join("\n");
}
