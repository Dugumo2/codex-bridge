// 普通 run 的模型/强度解析；所有值表示开轮请求值，不声称是服务器最终推理参数。
import { tr } from "../i18n";
import { resolveModel, validateEffort } from "../config";
import { fetchModels, pickAutoEffort, pickBestModel } from "../models";
import type { Model } from "../types";
import { CxbError, type BrokerRpc, type RunModelSummary } from "./contracts";
import { latestModelRun, readModelRuns } from "./ledger";
import type { Output } from "./output";

/** 模型与强度的来源代号：JSON 原样输出，两种界面语言下一致；给人看时用 sourceLabel。 */
export type SelectionSource = "flag" | "thread" | "upstreamRecord" | "config" | "auto" | "serverDefault" | "upstreamCurrent";

function sourceLabel(source: SelectionSource, flag: "-m" | "-r"): string {
  switch (source) {
    case "flag": return tr(`${flag} 指定`, `given with ${flag}`);
    case "thread": return tr("沿用线程", "kept from the thread");
    case "upstreamRecord": return tr("沿用上游记录", "kept from the upstream record");
    case "config": return tr("config 默认", "config default");
    case "auto": return tr("自动选择", "picked automatically");
    case "serverDefault": return tr("服务器默认", "server default");
    case "upstreamCurrent": return tr("上游当前设置", "current upstream setting");
  }
}

export interface ThreadModel { model?: string | null; reasoningEffort?: string | null }
export interface InheritedModel { model: string; effort?: string | null; source: "thread" | "upstreamRecord" }
export interface ModelSelection { model?: string; reasoning?: string; modelSource: SelectionSource; reasoningSource: SelectionSource }

/** 纯决策表；目录未知时不以省略 effort 的方式把旧模型强度带给新模型。 */
export function selectRunModel(options: {
  model?: string; reasoning?: string; explicit: ReadonlySet<string>; resume: boolean;
  inherited?: InheritedModel; models?: Model[]; out: Pick<Output, "notice">;
}): ModelSelection {
  const { explicit, inherited, models, out, resume } = options;
  const configuredModel = resolveModel(options.model);
  let configuredEffort: string | undefined;
  try { configuredEffort = validateEffort(options.reasoning); } catch (cause) {
    throw new CxbError("USAGE", tr("推理强度无效", "Invalid reasoning effort"), { cause });
  }
  const model = (explicit.has("model") ? configuredModel : undefined) ?? inherited?.model ?? configuredModel ?? pickBestModel(models ?? []);
  const modelSource = explicit.has("model") ? "flag" : inherited ? inherited.source : configuredModel ? "config" : "auto";
  const entry = models?.find((item) => item.id === model);
  const supported = entry?.supportedReasoningEfforts;
  const known = !!supported?.length;
  const includes = (effort: string) => supported?.some((item) => item.reasoningEffort === effort);
  if (model && !entry) out.notice(tr(`无法从模型目录确认 ${model}，按原样提交`, `Cannot confirm ${model} in the model catalog; sent as is`));
  let reasoning: string | undefined;
  let reasoningSource: SelectionSource = "auto";
  if (explicit.has("reasoning")) {
    reasoning = configuredEffort;
    reasoningSource = "flag";
    if (reasoning && known && !includes(reasoning)) out.notice(tr(
      `${model} 目录未列出强度 ${reasoning}，按原样提交`,
      `The catalog entry of ${model} does not list effort ${reasoning}; sent as is`));
  } else {
    if (model === inherited?.model && inherited?.effort) {
      if (!known || includes(inherited.effort)) {
        reasoning = inherited.effort;
        reasoningSource = inherited.source;
        if (!known) out.notice(tr(
          `无法从目录核实强度，沿用 ${reasoning}`,
          `The effort cannot be verified in the catalog; keeping ${reasoning}`));
      } else out.notice(tr(
        `${model} 目录未列出原强度 ${inherited.effort}，不沿用，改按 config 或自动选择`,
        `The catalog entry of ${model} does not list the earlier effort ${inherited.effort}; using the config value or an automatic pick instead`));
    }
    if (!reasoning && configuredEffort) {
      if (!known || includes(configuredEffort)) {
        reasoning = configuredEffort;
        reasoningSource = "config";
        if (!known) out.notice(tr(
          `无法从目录核实强度，使用 config 默认 ${reasoning}`,
          `The effort cannot be verified in the catalog; using the config default ${reasoning}`));
      } else out.notice(tr(
        `${model} 目录未列出 config 强度 ${configuredEffort}，改为自动选择`,
        `The catalog entry of ${model} does not list the configured effort ${configuredEffort}; picking one automatically`));
    }
    if (!reasoning && known) {
      reasoning = pickAutoEffort(supported!);
      // 新目录可能只列出高于自动上限或尚不认识的值，不能误报为已经自动选定。
      if (!reasoning) out.notice(tr(
        `${model} 目录中没有可自动选择的推理强度（最高 xhigh）`,
        `The catalog entry of ${model} has no effort that can be picked automatically (up to xhigh)`));
    }
    if (!reasoning) {
      if (!resume) {
        reasoningSource = "serverDefault";
        out.notice(tr("推理强度由服务器默认决定", "The server default decides the reasoning effort"));
      } else if (model && inherited?.source === "thread" && model === inherited.model) {
        reasoningSource = "upstreamCurrent";
        out.notice(tr("推理强度沿用上游当前设置（未核实）", "The reasoning effort stays at the current upstream setting (not verified)"));
      } else throw new CxbError("LOCAL_ERROR", tr(
        `无法确定 ${model ?? "所选模型"} 支持的推理强度，请用 -r 指定`,
        `Cannot determine a reasoning effort supported by ${model ?? "the selected model"}; set one with -r`));
    }
  }
  return { model, reasoning, modelSource, reasoningSource };
}

export async function resolveRunModel(options: {
  request: BrokerRpc["request"]; workspaceDir: string; threadId?: string; shared: boolean;
  model?: string; reasoning?: string; explicit: ReadonlySet<string>; out: Pick<Output, "notice" | "progress">;
  readThread: () => Promise<ThreadModel | undefined>;
  rethrow: (error: unknown) => void;
}): Promise<ModelSelection> {
  const { request, threadId, out } = options;
  let inherited: InheritedModel | undefined;
  if (threadId) {
    const disk = readModelRuns(options.workspaceDir, (message) => out.notice(message));
    // 摘要查询不订阅线程；不存在的线程返回空集合，连接失败仍须上抛。
    const { runs: online } = await request<{ runs: RunModelSummary[] }>("broker/runs/modelSummaries", { threadIds: [threadId] });
    const unresolved = disk.unreadable.some((bad) => (!bad.threadId || bad.threadId === threadId)
      && !online.some((run) => run.runId === bad.runId));
    if (unresolved && !(options.explicit.has("model") && options.explicit.has("reasoning"))) {
      throw new CxbError("LOCAL_ERROR", tr(
        "存在可能属于目标线程的损坏运行记录，无法可靠确定沿用值，请用 -m 和 -r 显式指定",
        "There are corrupt run records that may belong to the target thread, so the values to keep cannot be determined reliably; set them with -m and -r"));
    }
    const run = latestModelRun(threadId, disk.runs, online);
    if (run) inherited = { model: run.meta!.model!, effort: run.meta!.effort, source: "thread" };
    if (!inherited) {
      let upstream: ThreadModel | undefined;
      try { upstream = await options.readThread(); } catch (error) { options.rethrow(error); }
      if (upstream?.model) {
        inherited = { model: upstream.model, effort: upstream.reasoningEffort, source: "upstreamRecord" };
        out.notice(tr("没有合格的 cxb 模型记录，沿用上游记录", "There is no usable cxb model record; keeping the upstream record"));
      } else out.notice(tr(
        "无法确定线程原模型，退回显式参数、config 默认或自动选择",
        "The thread's original model cannot be determined; using explicit options, config defaults or an automatic pick"));
    }
  }
  let models: Model[] | undefined;
  try { models = await fetchModels({ request }); } catch (error) {
    options.rethrow(error);
    out.notice(tr("无法读取模型目录，无法核实模型与推理强度", "Cannot read the model catalog, so the model and reasoning effort cannot be verified"));
  }
  const selection = selectRunModel({ ...options, resume: !!threadId, inherited, models });
  // 只有本次确实沿用 cxb 值才核对；显式换模型不能提示成「沿用」旧模型。
  if (options.shared && inherited?.source === "thread"
    && (selection.modelSource === "thread" || selection.reasoningSource === "thread")) {
    let upstream: ThreadModel | undefined;
    try { upstream = await options.readThread(); } catch (error) { options.rethrow(error); }
    if (!upstream?.model) out.notice(tr(
      "未能与上游核对线程当前模型与强度",
      "The thread's current model and effort could not be checked against upstream"));
    else if (inherited.model !== upstream.model || (inherited.effort ?? null) !== (upstream.reasoningEffort ?? null)) {
      out.notice(tr(
        `沿用 cxb 最近记录 ${inherited.model}/${inherited.effort ?? "未登记"}，上游当前配置为 ${upstream.model}/${upstream.reasoningEffort ?? "未登记"}`,
        `Keeping cxb's latest record ${inherited.model}/${inherited.effort ?? "not recorded"}; the current upstream setting is ${upstream.model}/${upstream.reasoningEffort ?? "not recorded"}`));
    }
  }
  out.progress(tr(
    `模型：${selection.model ?? "服务器自动选择"}（${sourceLabel(selection.modelSource, "-m")}）；推理强度：${selection.reasoning ?? "未发送"}（${sourceLabel(selection.reasoningSource, "-r")}）`,
    `Model: ${selection.model ?? "chosen by the server"} (${sourceLabel(selection.modelSource, "-m")}); reasoning effort: ${selection.reasoning ?? "not sent"} (${sourceLabel(selection.reasoningSource, "-r")})`));
  return selection;
}
