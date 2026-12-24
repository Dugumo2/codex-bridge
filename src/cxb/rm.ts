import { tr } from "../i18n";
import { CxbError, EXIT, rpcData, rpcFailure, type ArchiveReply, type BrokerRpc, type LifecycleBlocker, type LifecycleInfo,
  type PurgeReply, type RunResult, type ThreadSummary } from "./contracts";
import { safeLine } from "./inbox";
import { readRunRecord } from "./ledger";
import { lifecycleHint } from "./lifecycle";
import type { CommandContext, CommandHandler } from "./main";
import { commandSession } from "./command-session";
import { redactParams } from "./server-requests";
import { stopThread } from "./stop-thread";
import { resolveThreadViaBroker } from "./thread-ref";

/** 客户端期限覆盖 broker 的整体预算加余量：归档 70 秒、purge（含服务器删除）100 秒。 */
const ARCHIVE_LIMIT_MS = 90_000;
const PURGE_LIMIT_MS = 120_000;

/** 重试等待可取消，定时器在取消或正常唤醒后都回收。 */
function pause(signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const abort = () => { clearTimeout(timer); signal.removeEventListener("abort", abort); reject(new CxbError("INTERRUPTED", tr("删除已取消", "The deletion was cancelled"))); };
    const timer = setTimeout(() => { signal.removeEventListener("abort", abort); resolve(); }, 500);
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
  });
}

const BLOCKER_REASONS: Record<string, string> = {
  running: tr("运行中", "running"), stopping: tr("停止中", "stopping"), lostUnconfirmed: tr("失联且未确认停下", "lost and not confirmed as stopped"), settling: tr("正在判定归属", "attribution being determined"), stopInProgress: tr("停止操作进行中", "a stop is in progress"),
  joined: tr("属于其他客户端", "belongs to another client"), reading: tr("正在补读结果", "the result is still being read"), purgePending: tr("永久删除进行中", "a permanent deletion is in progress"), guardianPending: tr("有未处理的 gd_ 事项", "has unhandled gd_ items"),
  externalTurn: tr("共享服务器上有别的客户端开始了新一轮", "another client started a new turn on the shared server"),
  // 子代理树的安全检查集合。
  hasSubtree: tr("有子代理子树（删除或归档会连带子树）", "has a sub-agent tree (deleting or archiving would include it)"), subagentInUse: tr("是子代理且正被运行使用", "is a sub-agent in use by a run"),
  discoveryIncomplete: tr("子代理发现不完整", "sub-agent discovery is incomplete"), treeStopUnconfirmed: tr("子代理树的停止尚未确认", "the sub-agent tree's stop is not confirmed"),
  childRequestsPending: tr("子代理有待答事项", "a sub-agent has pending items"), relationsChanged: tr("检查期间子代理关系变化", "sub-agent relations changed during the check"),
};

/** 阻塞项的下一步：失联或停止中的历史运行按 runId 核实，运行中的先停，gd_ 事项先处理。 */
function blockerHint(blocker: LifecycleBlocker): string {
  const thread = safeLine(blocker.threadId);
  if ((blocker.reason === "lostUnconfirmed" || blocker.reason === "stopping") && blocker.runId) return `cxb stop ${thread} --run ${safeLine(blocker.runId)}`;
  if (blocker.reason === "running") return `cxb stop ${thread}`;
  if (blocker.reason === "guardianPending") return tr("cxb inbox 处理 gd_ 事项", "handle the gd_ items with cxb inbox");
  if (blocker.reason === "hasSubtree") return tr(
    "子代理线程随父线程保留，不能单独删除父线程",
    "sub-agent threads are kept with their parent; the parent cannot be deleted on its own");
  if (blocker.reason === "subagentInUse" || blocker.reason === "treeStopUnconfirmed") return tr(
    `cxb wait ${thread} 或 cxb stop ${thread}`,
    `cxb wait ${thread} or cxb stop ${thread}`);
  if (blocker.reason === "childRequestsPending") return tr("cxb inbox 处理待答事项", "handle the pending items with cxb inbox");
  return tr("稍后重试", "try again later");
}

function blockersOf(error: unknown): LifecycleBlocker[] {
  const list = rpcData(error).blockers;
  return Array.isArray(list) ? list.filter((item): item is LifecycleBlocker => !!item && typeof item === "object"
    && typeof (item as LifecycleBlocker).threadId === "string" && typeof (item as LifecycleBlocker).reason === "string")
    .map((item) => ({ threadId: item.threadId, runId: typeof item.runId === "string" ? item.runId : null, reason: item.reason })) : [];
}

/** 有阻塞项时如实列出并退出 8；不自动停止任何运行（忙则拒绝）。 */
function reportBlockers(ctx: CommandContext, id: string, threadId: string, mode: "archive" | "purge", blockers: LifecycleBlocker[]) {
  ctx.out.notice(tr(
    `线程仍有未结束的运行，未${mode === "archive" ? "归档" : "删除"}：`,
    `The thread still has unfinished runs and was not ${mode === "archive" ? "archived" : "deleted"}:`));
  for (const blocker of blockers) {
    ctx.out.notice(tr(
      `  线程 ${safeLine(blocker.threadId)}${blocker.runId ? ` 运行 ${safeLine(blocker.runId)}` : ""}：${BLOCKER_REASONS[blocker.reason] ?? safeLine(blocker.reason)}；${blockerHint(blocker)}`,
      `  Thread ${safeLine(blocker.threadId)}${blocker.runId ? ` run ${safeLine(blocker.runId)}` : ""}: ${BLOCKER_REASONS[blocker.reason] ?? safeLine(blocker.reason)}; ${blockerHint(blocker)}`));
  }
  ctx.out.resultJson({ ok: false, command: "rm", id, threadId, mode, blockers });
  return EXIT.THREAD_HELD;
}

/** 生命周期操作的线上错误统一归类；阻塞项由调用方单独展示。 */
function lifecycleFailure(error: unknown, kind: LifecycleInfo["kind"], id: string): CxbError {
  if (error instanceof CxbError && error.code === "INTERRUPTED") return error;
  const { reason } = rpcFailure(error);
  const cause = error instanceof CxbError ? error.cause : error;
  if (reason === "outcomeUnknown") return new CxbError("BROKER_UNAVAILABLE", tr(
    `Codex 未按期回复，${lifecycleHint(kind, "outcomeUnknown", id)}`,
    `Codex did not reply in time. ${lifecycleHint(kind, "outcomeUnknown", id)}`), { cause, retryable: true, id });
  if (reason === "upstreamRejected") {
    const upstream = rpcData(error).upstream as { code?: unknown; message?: unknown } | undefined;
    return new CxbError("CODEX_FAILED", tr(
      `Codex 拒绝${kind === "delete" ? "删除" : "归档"}（错误码 ${String(upstream?.code ?? "未知")}）：`,
      `Codex refused ${kind === "delete" ? "the deletion" : "the archiving"} (error code ${String(upstream?.code ?? "unknown")}): `)
      + `${String(redactParams(typeof upstream?.message === "string" ? upstream.message : "")).slice(0, 400)}`, { cause, id });
  }
  if (reason === "storageError" || reason === "storageTimeout") {
    const done = rpcData(error).upstreamDone === true;
    return new CxbError("BROKER_UNAVAILABLE", done ? tr(
      "服务器已完成，本地索引尚未提交，重试同一命令即可",
      "The server is done but the local index is not committed yet; run the same command again")
      : tr(
        "broker 存储操作失败或超过期限，未完成；稍后重试",
        "The broker's storage operation failed or timed out and did not finish; try again later"), { cause, retryable: true, id });
  }
  return error instanceof CxbError ? error : new CxbError("BROKER_UNAVAILABLE", tr("broker 请求失败", "The broker request failed"), { cause, retryable: true, id });
}

async function purgeOnce(rpc: BrokerRpc, threadId: string, signal: AbortSignal): Promise<PurgeReply> {
  const deadline = Date.now() + 10_000;
  for (;;) {
    try { return await rpc.request<PurgeReply>("broker/threads/purge", { threadId, serverDelete: true }, { timeoutMs: PURGE_LIMIT_MS }); }
    catch (error) {
      const { reason } = rpcFailure(error);
      if (reason === "settling" && Date.now() + 500 < deadline) { await pause(signal); continue; }
      if (reason === "settling") throw new CxbError("THREAD_HELD", tr(
        "线程仍在判定归属，请稍后重试",
        "The thread's attribution is still being determined; try again later"), { retryable: true });
      if (reason === "stopping") throw new CxbError("THREAD_HELD", tr(
        `线程仍在停止中，请先 cxb stop ${threadId}`,
        `The thread is still stopping; run cxb stop ${threadId} first`));
      if (reason === "purgePending") throw new CxbError("THREAD_HELD", tr(
        "请先处理 cxb inbox 中该线程的 gd_ 事项，或稍后重试",
        "Handle this thread's gd_ items in cxb inbox first, or try again later"), { retryable: true });
      throw error;
    }
  }
}

async function purge(ctx: CommandContext, rpc: BrokerRpc, id: string, threadId: string, signal: AbortSignal) {
  let reply: PurgeReply;
  try { reply = await purgeOnce(rpc, threadId, signal); }
  catch (error) {
    if (rpcFailure(error).reason === "threadBusy") return reportBlockers(ctx, id, threadId, "purge", blockersOf(error));
    if (error instanceof CxbError && error.code === "THREAD_HELD") throw error;
    throw lifecycleFailure(error, "delete", id);
  }
  const failed = reply.failed.map((failure) => ({ path: String(redactParams(failure.path)), reason: String(redactParams(failure.reason)) }));
  ctx.out.resultJson({ ok: !failed.length, command: "rm", id, threadId, mode: "purge", deleted: reply.deleted,
    alreadyDeleted: reply.alreadyDeleted, failed, operationId: reply.operationId ?? null, recoverable: false });
  if (failed.length) {
    for (const failure of failed) {
      ctx.out.notice(failure.reason === "outcomeUnknown"
        ? tr(
          `删除失败：${failure.path}（Codex 未按期回复，${lifecycleHint("delete", "outcomeUnknown", id)}）`,
          `Deletion failed: ${failure.path} (Codex did not reply in time. ${lifecycleHint("delete", "outcomeUnknown", id)})`)
        : tr(`删除失败：${failure.path}（${failure.reason}）`, `Deletion failed: ${failure.path} (${failure.reason})`));
    }
    return EXIT.USAGE_OR_LOCAL_ERROR;
  }
  ctx.out.result(tr(`已永久删除线程 ${id}。\n`, `Permanently deleted thread ${id}.\n`));
  return EXIT.OK;
}

export const rm: CommandHandler = async (ctx) => {
  const session = commandSession(ctx);
  try {
    const rpc = await session.connect();
    const id = ctx.parsed.positional[0]!;
    const ref = await resolveThreadViaBroker(rpc, id, { passThrough: true });
    if (ctx.parsed.options.purge) return await purge(ctx, rpc, id, ref.threadId, session.signal);
    let snapshot: { thread: ThreadSummary; run: RunResult | null; lifecycle?: LifecycleInfo } | null = null;
    try { snapshot = await rpc.request("broker/threads/watch", { threadId: ref.threadId }); }
    catch (error) {
      // 无本地摘要且 broker 明确不认识时，交给 broker 的归档操作判定；其他错误不能绕过检查。
      if (ref.summary !== null || rpcFailure(error).reason !== "unknownThread") throw error;
    }
    const lifecycle = snapshot?.lifecycle ?? snapshot?.thread.lifecycle ?? ref.summary?.lifecycle;
    if (lifecycle?.kind === "delete") throw new CxbError("THREAD_HELD", lifecycleHint("delete", lifecycle.phase, id), { retryable: true, id });
    let stopped = false;
    // 有待核实的归档时不做便利停止：门禁会拒绝停止，直接进入归档完成核实。
    if (!lifecycle) {
      const run = snapshot?.run ?? (snapshot?.thread.lastRunId ? readRunRecord(ctx.workspace.workspaceDir, snapshot.thread.lastRunId) : null);
      if (snapshot && (snapshot.thread.state !== "idle" || run?.state === "running" || run?.state === "stopping"
        || (run?.state === "lost" && run.stopOutcome !== "confirmed"))) {
        const stop = await stopThread(rpc, { threadId: ref.threadId }, { signal: session.signal });
        if (stop.stopOutcome !== "confirmed") {
          ctx.out.notice(tr(
            `停止中（未确认），未归档；请先 cxb stop ${id} 核实`,
            `Stopping (not confirmed), so not archived; run cxb stop ${id} to verify it first`));
          return EXIT.TIMEOUT;
        }
        stopped = true;
      }
    }
    let reply: ArchiveReply;
    try { reply = await rpc.request<ArchiveReply>("broker/threads/archive", { threadId: ref.threadId }, { timeoutMs: ARCHIVE_LIMIT_MS }); }
    catch (error) {
      if (rpcFailure(error).reason === "threadBusy") return reportBlockers(ctx, id, ref.threadId, "archive", blockersOf(error));
      if (error instanceof CxbError && error.code === "THREAD_HELD") throw error;
      throw lifecycleFailure(error, "archive", id);
    }
    if (reply.archived === "alreadyDone") ctx.out.notice(tr(
      "服务器上已不存在或已归档，本地索引已清理",
      "The thread no longer exists on the server or is already archived; the local index was cleaned up"));
    ctx.out.result(tr(`已归档线程 ${ref.shortId ?? ref.threadId}。\n`, `Archived thread ${ref.shortId ?? ref.threadId}.\n`));
    ctx.out.resultJson({ ok: true, command: "rm", id, threadId: ref.threadId, mode: "archive", stopped, archived: reply.archived,
      localIndex: reply.localIndex, operationId: reply.operationId, recoverable: true });
    return EXIT.OK;
  } finally { session.dispose(); }
};
