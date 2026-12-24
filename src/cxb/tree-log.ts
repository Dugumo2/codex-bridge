import { tr } from "../i18n";
import { CxbError, type RunResult } from "./contracts";
import { compareRunCreation, readAllRuns, readRunLogSnapshot, readThreadIndex, type LogLine, type ThreadIndexEntry } from "./ledger";
import type { CommandContext } from "./main";
import { threadLabel } from "./subagents";
import { sanitizeForTerminal } from "./terminal-text";
import type { ThreadRef } from "./thread-ref";
import type { LogCoverage, LogCoverageIssue, TreeLogEvent } from "./tree-log-types";

const clean = (text: string) => sanitizeForTerminal(text).replace(/[\r\n\u2028\u2029]/g, " ");
const itemKinds = new Set(["itemStarted", "itemCompleted"]);

/** 仅使用事件自身的根身份，绝不按当前血缘把独立运行的日志并进来。 */
export function treeTimeline(rootThreadId: string, lines: LogLine[], records: RunResult[],
  readIssues: LogCoverageIssue[] = []): { items: TreeLogEvent[]; coverage: LogCoverage } {
  const issues: LogCoverageIssue[] = [];
  const keys = new Set<string>();
  const add = (issue: LogCoverageIssue) => {
    const key = `${issue.code}\0${issue.runId ?? ""}\0${issue.threadId ?? ""}`;
    if (!keys.has(key)) { keys.add(key); issues.push(issue); }
  };
  readIssues.forEach(add);
  const runIds = new Set(records.map((run) => run.runId));
  const seen = new Set<string>();
  const items: TreeLogEvent[] = [];
  const summaryIds: Array<string | undefined> = [];
  for (const line of lines) {
    const source = line.source;
    if (source && source.rootThreadId !== rootThreadId) continue;
    if (source && seen.has(source.eventId)) continue;
    if (source) seen.add(source.eventId);
    const scope = { ...(line.runId ? { runId: line.runId } : {}), ...(source ? { threadId: source.threadId } : {}) };
    if (line.event === "droppedLines") add({ code: "droppedLines", ...scope });
    if (!source && line.runId !== null) add({ code: "legacySourceUnknown", ...scope });
    if (line.runId && !runIds.has(line.runId)) add({ code: "metadataUnavailable", runId: line.runId });
    if (source?.coverageIssue) add({ code: source.coverageIssue, ...scope });
    items.push({ eventId: source?.eventId ?? null, ts: line.ts, runId: line.runId,
      rootThreadId: source?.rootThreadId ?? null, threadId: source?.threadId ?? null,
      parentThreadId: source?.parentThreadId ?? null, shortId: source?.shortId ?? null,
      sourceRole: source?.sourceRole ?? (line.runId === null ? "log" : "legacy"),
      turnId: source?.turnId ?? null, itemId: source?.itemId ?? null,
      kind: line.event, text: line.text, summary: line.content, truncated: source?.truncated ?? false,
      ...(source?.attribution === "unconfirmed" ? { attribution: source.attribution } : {}),
      ...(source?.late !== undefined ? { late: source.late } : {}) });
    summaryIds.push(source?.summaryId);
  }
  // 同一运行内同一暂存摘要的迟到确认版取代未确认版：有确认版只留第一条确认版，全是未确认版留第一条；
  // 不同运行的副本互不影响，没有 summaryId 的行不参与合并。summaryId 只在读取端内部使用，不进入输出。
  const settled = new Map<string, number>();
  const drop = new Set<number>();
  for (let i = 0; i < items.length; i++) {
    const sid = summaryIds[i];
    if (sid === undefined || items[i]!.runId === null) continue;
    const key = `${items[i]!.runId}\0${sid}`;
    const kept = settled.get(key);
    if (kept === undefined) { settled.set(key, i); continue; }
    if (!items[kept]!.attribution || items[i]!.attribution !== undefined) { drop.add(i); continue; }
    drop.add(kept);
    settled.set(key, i);
  }
  const merged = drop.size ? items.filter((_, i) => !drop.has(i)) : items;
  for (const run of records) {
    const stop = run.childrenStop;
    // 停止核验中的报告也是暂态；只有运行或清理责任定案才能补出覆盖问题。
    const decided = run.state === "ended" || run.state === "lost" || (stop != null && stop.phase !== "pending")
      || stop?.cleanupState === "released" || stop?.cleanupState === "abandoned";
    if (decided && (stop?.discovery.complete === false || stop?.conflicts.length
      || run.interruptReason === "discoveryIncomplete" || run.interruptReason === "ownershipConflict")) {
      add({ code: "discoveryIncomplete", runId: run.runId });
    }
  }
  // 稳定排序保留同毫秒的落盘追加顺序；eventId 只用于去重，不用它重新排序。
  merged.sort((a, b) => a.ts.localeCompare(b.ts));
  return { items: merged, coverage: { scope: "retained", issues } };
}

// 跟进归属和覆盖日志（归属未确认）各自是一条完整说明，折叠会丢掉原文里的轮号或条数。
const foldable = (item: TreeLogEvent) =>
  item.attribution === "unconfirmed" && item.kind !== "followupAttribution" && item.kind !== "attributionUnconfirmed";

export function treeLogLine(item: TreeLogEvent, labels: ReadonlyMap<string, string>, count?: number): string {
  const label = (id: string, shortId?: string | null) => threadLabel(id, shortId ?? labels.get(id));
  const source = item.sourceRole === "run" ? tr(
    `根 ${label(item.threadId!, item.shortId)}`,
    `root ${label(item.threadId!, item.shortId)}`)
    : item.sourceRole === "execution" ? tr(
      `执行 ${label(item.threadId!, item.shortId)}`,
      `execution ${label(item.threadId!, item.shortId)}`)
    : item.sourceRole === "subagent" ? tr(
      `子 ${label(item.threadId!, item.shortId)}${item.parentThreadId ? ` ← ${label(item.parentThreadId)}` : ""}`,
      `sub ${label(item.threadId!, item.shortId)}${item.parentThreadId ? ` ← ${label(item.parentThreadId)}` : ""}`)
    : item.sourceRole === "log" ? tr("日志", "log") : tr("旧执行源未记录", "execution source not recorded (old format)");
  const text = count !== undefined
    ? tr(
      `轮 ${clean(item.turnId ?? "未知")} 观察到子代理活动，${count} 条摘要归属未确认，未计入本运行`,
      `Turn ${clean(item.turnId ?? "unknown")}: sub-agent activity was observed; the attribution of ${count} summaries is unconfirmed and they are not counted in this run`)
    : item.attribution === "unconfirmed" ? tr(`[归属未确认] ${item.text}`, `[attribution unconfirmed] ${item.text}`) : item.text;
  return `${item.ts} [${clean(item.runId ?? tr("文件", "file"))}][${clean(source)}] ${clean(text)}\n`;
}

/** 沿直接父链逐级上溯，遇缺链或环即止；返回已走过的祖先，近者在前。 */
function ancestors(entry: ThreadIndexEntry, index: ThreadIndexEntry[]): ThreadIndexEntry[] {
  const byThread = new Map(index.map((item) => [item.threadId, item]));
  const chain: ThreadIndexEntry[] = [];
  const seen = new Set([entry.threadId]);
  for (let parentId = entry.parentThreadId; parentId && !seen.has(parentId); parentId = byThread.get(parentId)?.parentThreadId) {
    seen.add(parentId);
    const parent = byThread.get(parentId);
    if (!parent) break;
    chain.push(parent);
  }
  return chain;
}

/**
 * 线程是否有自己的 cxb 运行。运行记录是强证据；元数据被清理后索引里悬空的 lastRunId 只是弱证据：
 * broker 会把父运行编号写进 review 执行线程，所以 reviewExecution 线程、或与更上层祖先共用同一编号的线程都不算。
 */
function ownsRun(thread: ThreadIndexEntry, above: ThreadIndexEntry[], runs: RunResult[]): boolean {
  if (runs.some((run) => run.threadId === thread.threadId)) return true;
  return !!thread.lastRunId && !runs.some((run) => run.runId === thread.lastRunId) && thread.relationKind !== "reviewExecution"
    && !above.some((parent) => parent.lastRunId === thread.lastRunId);
}

/** 只用于提示：沿直接父链寻找最近具有独立运行的祖先，缺链或环不猜测根线程。 */
function rootLogHint(chain: ThreadIndexEntry[], runs: RunResult[]): string {
  const root = chain.find((parent, depth) => ownsRun(parent, chain.slice(depth + 1), runs));
  if (root) return tr(
    `请使用根线程 ${threadLabel(root.threadId, root.shortId)} 查看树日志`,
    `use root thread ${threadLabel(root.threadId, root.shortId)} to see the tree log`);
  return tr(
    "请使用具有独立 cxb 运行的根线程查看树日志（本地血缘缺失或成环，无法定位根线程）",
    "use a root thread that has its own cxb run to see the tree log (local lineage is missing or circular, so the root thread cannot be located)");
}

/** 静态树日志全程读本地文件；不查模型在线摘要，不订阅或恢复子线程。 */
export function showTreeLog(ctx: CommandContext, ref: ThreadRef): 0 {
  const index = readThreadIndex(ctx.workspace.workspaceDir);
  const allRuns = readAllRuns(ctx.workspace.workspaceDir);
  const records = allRuns.filter((run) => run.threadId === ref.threadId).sort(compareRunCreation);
  const entry = index.find((item) => item.threadId === ref.threadId);
  // 派生线程（含借用父运行编号的 review 执行线程）的事件写在根线程日志里，读自身日志只会得到空结果。
  if (entry?.parentThreadId && records.length === 0) {
    const chain = ancestors(entry, index);
    if (!ownsRun(entry, chain, allRuns)) throw new CxbError("USAGE", tr(
      `该线程是派生子线程，${rootLogHint(chain, allRuns)}`,
      `This thread is a derived sub-thread; ${rootLogHint(chain, allRuns)}`));
  }
  const snapshot = ref.shortId ? readRunLogSnapshot(ctx.workspace.workspaceDir, ref.shortId)
    : { lines: null, issues: [{ code: "missingLog" as const }] };
  const timeline = treeTimeline(ref.threadId, snapshot.lines ?? [], records, snapshot.issues);
  const tail = !!ctx.parsed.options.tail;
  const items = tail ? timeline.items.slice(-Number(ctx.parsed.options.limit))
    : timeline.items.filter((item) => item.attribution === "unconfirmed" || ctx.parsed.options.full || !itemKinds.has(item.kind));
  const labels = new Map(index.map((item) => [item.threadId, item.shortId]));
  // 历史事件身份优先；索引只给直接父线程提供展示标签，不影响事件归属。
  for (const item of timeline.items) if (item.threadId && item.shortId) labels.set(item.threadId, item.shortId);
  const group = (item: TreeLogEvent) => JSON.stringify([item.runId, item.threadId, item.turnId]);
  const counts = new Map<string, number>();
  const fold = !tail && !ctx.parsed.options.full;
  if (fold) {
    for (const item of items) if (foldable(item)) {
      const key = group(item);
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
  }
  for (const item of items) {
    if (fold && foldable(item)) {
      const key = group(item);
      const count = counts.get(key);
      if (count === undefined) continue;
      counts.delete(key);
      ctx.out.result(treeLogLine(item, labels, count));
    } else {
      ctx.out.result(treeLogLine(item, labels));
    }
  }
  if (timeline.coverage.issues.length) ctx.out.notice(tr(
    `日志仅覆盖保留窗口：${[...new Set(timeline.coverage.issues.map((issue) => issue.code))].join("、")}`,
    `The log only covers the retained window: ${[...new Set(timeline.coverage.issues.map((issue) => issue.code))].join(", ")}`));
  ctx.out.resultJson({ ok: true, command: "show", ...ref, tree: true, mode: tail ? "tail" : "log", order: "timestamp",
    items, coverage: timeline.coverage,
    runs: records.map((run) => ({ runId: run.runId, state: run.state, status: run.status, startedAt: run.startedAt })),
    ...(tail ? { next: null } : {}) });
  return 0;
}
