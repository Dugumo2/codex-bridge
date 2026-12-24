// src/cxb/args.ts — 参数解析与 13 个命令的选项表。
//
// 只做语法与取值校验：不读文件、标准输入或 broker，不写输出、不改退出状态；用法错误抛 CxbError("USAGE")，
// 消息不带 `cxb: error:` 前缀（由 output.ts 统一加）。被删命令与旧名报错并给替代命令，不接受为隐藏别名。

import { resolve } from "node:path";
import { tr } from "../i18n";
import { config, EFFORT_PATTERN, validateId, type ApprovalMode, type ReasoningEffort, type SandboxMode } from "../config";
import { CONFIG_SCHEMA, isConfigKey } from "./config-schema";
import { CxbError } from "./contracts";
import { parseMcpNames } from "./mcp-select";

export type CommandName = "run" | "review" | "show" | "ls" | "inbox" | "reply" | "wait" | "stop" | "rm" | "config" | "doctor" | "update" | "uninstall";
export type OptionValue = string | number | boolean;
type ValueParser = (value: string, label: string) => OptionValue;

export interface GlobalOptions {
  help: boolean;
  version: boolean;
  verbose: boolean;
  json: boolean;
  dir: string;
  timeout: number;
  model?: string;
  reasoning?: ReasoningEffort;
  sandbox: SandboxMode;
  approval: ApprovalMode;
}

/** 只含当前命令的选项；未指定且没有静态默认值的字段不出现。 */
export interface CommandOptions {
  "converge-timeout"?: number;
  "stall-timeout"?: number;
  "upstream-error-policy"?: "observe" | "stop-access";
  /** 本次打开 / 额外关闭的 MCP 服务（规范化逗号串）。 */
  mcp?: string;
  "no-mcp"?: string;
  /** 只来自持久配置（applyUserConfig），没有同名命令行参数。 */
  "mcp-disabled"?: string;
  "mcp-when-never"?: "keep" | "off";
  file?: string;
  resume?: string;
  continue?: boolean;
  run?: string;
  template?: string;
  goal?: string;
  budget?: number;
  memory?: boolean;
  detach?: boolean;
  mode?: "pr" | "uncommitted" | "commit" | "custom";
  ref?: string;
  base?: string;
  tail?: boolean;
  log?: boolean;
  follow?: boolean;
  server?: boolean;
  limit?: number;
  full?: boolean;
  tree?: boolean;
  all?: boolean;
  local?: boolean;
  kind?: "approval" | "question" | "mcp" | "guardian";
  clear?: boolean;
  abandon?: boolean;
  purge?: boolean;
  unset?: boolean;
  prepare?: boolean;
}

export interface ParseWarning {
  message: string;
  /** 覆盖告警只在 verbose 下展示；review 忽略选项的告警始终展示。 */
  verboseOnly: boolean;
}

export interface ParsedCommand {
  /** 总帮助与总版本没有命令名。 */
  command: CommandName | null;
  globals: GlobalOptions;
  options: CommandOptions;
  /** 原样保留位置参数；提示词/回复由命令层按一个空格连接。 */
  positional: string[];
  /** 规范化后的选项键，不含短横线；供命令层合并配置时区分显式值。 */
  explicit: ReadonlySet<string>;
  /** 解析器只收集告警，不写 stdout/stderr。 */
  warnings: ParseWarning[];
}

export interface OptionSpec {
  key: keyof GlobalOptions | keyof CommandOptions;
  flags: readonly string[];
  description: string;
  valueName?: string;
  parse?: ValueParser;
  defaultValue?: OptionValue;
  repeat?: "overwrite" | "idempotent";
}

export interface CommandSpec {
  description: string;
  usage: readonly string[];
  globals: readonly (keyof GlobalOptions)[];
  options: readonly OptionSpec[];
  rules: readonly string[];
  validate: (parsed: ParsedCommand) => void;
}

function usage(message: string): never {
  throw new CxbError("USAGE", message);
}

function nonempty(value: string, label: string): string {
  if (!value.trim() || value.includes("\0")) usage(tr(
    `${label} 需要非空且不含空字符的值。`,
    `${label} needs a non-empty value without null characters.`));
  return value;
}

function choice(values: readonly string[]): ValueParser {
  return (value, label) => {
    if (!values.includes(value)) usage(tr(`${label} 必须是：${values.join("、")}。`, `${label} must be one of: ${values.join(", ")}.`));
    return value;
  };
}

/** 逗号分隔的 MCP 服务名单，规范化为去重后的逗号串。 */
function mcpList(value: string, label: string): string {
  const names = parseMcpNames(value);
  if (!names) usage(tr(
    `${label} 需要逗号分隔的 MCP 服务名（字母、数字及 _ . -）。`,
    `${label} needs a comma-separated list of MCP server names (letters, digits and _ . -).`));
  return names!.join(",");
}

function integer(max = Number.MAX_SAFE_INTEGER): ValueParser {
  return (value, label) => {
    const number = Number(value);
    if (!/^[0-9]+$/.test(value) || !Number.isSafeInteger(number) || number < 1 || number > max) {
      usage(tr(`${label} 必须是 1 至 ${max} 的十进制整数。`, `${label} must be a decimal integer from 1 to ${max}.`));
    }
    return number;
  };
}

function model(value: string, label: string): string {
  if (!/^[a-zA-Z0-9._\-/:\[\]]+$/.test(value)) usage(tr(
    `${label} 含有非法模型名字符。`,
    `${label} contains characters that are not allowed in a model name.`));
  return value;
}

function effort(value: string, label: string): string {
  if (!EFFORT_PATTERN.test(value)) usage(tr(
    `${label} 含有非法强度字符（只允许字母、数字及 . _ -）。`,
    `${label} contains characters that are not allowed in an effort (letters, digits and . _ - only).`));
  return value;
}

function id(value: string, label: string): string {
  try {
    return validateId(value);
  } catch {
    usage(tr(`${label} 只允许字母、数字、下划线和短横线。`, `${label} may only contain letters, digits, underscores and hyphens.`));
  }
}

/** 沿用旧模板加载器的基名规则，并排除 Windows 非法字符和设备保留名。 */
function templateName(value: string, label: string): string {
  nonempty(value, label);
  if (value.includes("..") || /[<>:"/\\|?*\x00-\x1f]/.test(value)) {
    usage(tr(
      `${label} 不能包含路径分隔符、连续两个点或 Windows 非法文件名字符。`,
      `${label} must not contain path separators, two consecutive dots or characters Windows does not allow in file names.`));
  }
  if (/^(?:con|prn|aux|nul|com[1-9¹²³]|lpt[1-9¹²³]|conin\$|conout\$)(?: *\.| *$)/i.test(value)) {
    usage(tr(`${label} 不能使用 Windows 设备保留名。`, `${label} must not be a name reserved for a Windows device.`));
  }
  return value;
}

function gitRef(value: string, label: string): string {
  if (!value || value.startsWith("-") || /[;|&`$()<>\\'"\s\x00-\x1f\x7f]/.test(value)) {
    usage(tr(
      `${label} 不能以短横线开头，也不能包含空白、控制字符或 shell 元字符。`,
      `${label} must not start with a hyphen or contain whitespace, control characters or shell metacharacters.`));
  }
  return value;
}

function flag(key: OptionSpec["key"], flags: string[], description: string): OptionSpec {
  return { key, flags, description, defaultValue: false };
}

function value(key: OptionSpec["key"], flags: string[], valueName: string, description: string,
  parse: ValueParser = nonempty, defaultValue?: OptionValue): OptionSpec {
  return { key, flags, valueName, description, parse, defaultValue };
}

export const GLOBAL_OPTIONS: readonly OptionSpec[] = [
  { ...flag("help", ["-h", "--help"], tr("显示总帮助或当前命令帮助。", "Show general help, or help for the given command.")), repeat: "idempotent" },
  { ...flag("version", ["--version"], tr("显示 cxb 版本。", "Show the cxb version.")), repeat: "idempotent" },
  { ...flag("verbose", ["-v", "--verbose"], tr("将过程和覆盖告警写入标准错误。", "Write progress and override warnings to stderr.")), repeat: "idempotent" },
  { ...flag("json", ["--json"], tr("输出机器可读 JSON；可与 verbose 同用。", "Print machine-readable JSON; can be combined with --verbose.")), repeat: "idempotent" },
  value("dir", ["-d", "--dir"], tr("目录", "dir"), tr("工作区目录，默认当前目录。", "Workspace directory; defaults to the current directory."), (v, l) => resolve(nonempty(v, l))),
  value("timeout", ["--timeout"], tr("秒", "seconds"), tr(
    `等待期限，默认 ${config.defaultTimeout} 秒；最大 ${config.maxTimeoutSeconds} 秒。`,
    `How long to wait; default ${config.defaultTimeout} seconds, at most ${config.maxTimeoutSeconds}.`), integer(config.maxTimeoutSeconds), config.defaultTimeout),
  { ...value("model", ["-m", "--model"], tr("名称", "name"), tr(
    "模型名；run 续跑默认沿用线程原模型，新开按 config 或自动选择；允许字母、数字及 . _ - / : [ ]。",
    "Model name. A resumed run keeps the thread's model by default; a new thread uses the config value or picks one. Letters, digits and . _ - / : [ ] are allowed."), model), repeat: "overwrite" },
  { ...value("reasoning", ["-r", "--reasoning"], tr("级别", "effort"), tr(
    `推理级别，常见值 ${config.reasoningEfforts.join("|")}；以模型目录为准（cxb doctor -v 列出），目录未列出的值照样提交、由服务器判断；run 续跑默认沿用原强度；换模型不带 -r 时按 config 或自动选择（最高 xhigh），无法确定时要求 -r。`,
    `Reasoning effort, commonly ${config.reasoningEfforts.join("|")}. The model catalog decides (cxb doctor -v lists it); values it does not list are still sent for the server to judge. A resumed run keeps its effort by default; if you change the model without -r, the config value or an automatic pick (up to xhigh) is used, and -r is required when neither can be determined.`), effort), repeat: "overwrite" },
  { ...value("sandbox", ["-s", "--sandbox"], tr("模式", "mode"), tr(
    `沙箱：${config.sandboxModes.join("|")}；默认 workspace-write。`,
    `Sandbox: ${config.sandboxModes.join("|")}; default workspace-write.`), choice(config.sandboxModes), config.defaultSandbox), repeat: "overwrite" },
  { ...value("approval", ["--approval"], tr("策略", "policy"), tr(
    `审批：${config.approvalModes.join("|")}；默认 never。`,
    `Approval policy: ${config.approvalModes.join("|")}; default never.`), choice(config.approvalModes), config.defaultApprovalPolicy), repeat: "overwrite" },
];

const COMMON: readonly (keyof GlobalOptions)[] = ["help", "version", "verbose", "json", "dir"];
const EXECUTION: readonly (keyof GlobalOptions)[] = [...COMMON, "timeout", "model", "reasoning", "sandbox", "approval"];
const resume = value("resume", ["--resume"], tr("线程ID", "thread-id"), tr("恢复已有线程。", "Resume an existing thread."), id);
const convergeTimeout = value("converge-timeout", ["--converge-timeout"], tr("秒", "seconds"),
  tr(
    "子代理收敛总期限，默认 3600 秒；首次收敛起算，跨汇总、detach、待答不重置，独立于 --timeout。",
    "Overall deadline for sub-agents to settle; default 3600 seconds. It starts when settling first begins, is not reset by summary turns, detaching or pending answers, and is separate from --timeout."),
  (value) => CONFIG_SCHEMA["converge-timeout"].parse(value), 3600);
const stallTimeout = value("stall-timeout", ["--stall-timeout"], tr("秒", "seconds"),
  tr(
    "默认 600 秒内未观察到进展（输出、命令输出、token 增长等；重复的上游报错不算）会核实后停止本次运行，退出 3；等你回答／审批时不计时；静默命令、MCP 工具、深度推理等也可能长时间无可见事件，请调大或设 0。",
    "If no progress is seen for this long (output, command output, token growth and so on; repeated upstream errors do not count), cxb checks once and then stops this run with exit code 3; default 600 seconds. Time spent waiting for your answer or approval does not count. Silent commands, MCP tools and deep reasoning can also go a long time without visible events: raise the value or set it to 0 to turn this off."),
  (value) => CONFIG_SCHEMA["stall-timeout"].parse(value), 600);
const upstreamErrorPolicy = value("upstream-error-policy", ["--upstream-error-policy"], tr("策略", "policy"),
  tr(
    "observe（默认）只提示；stop-access 只对认证、付费、权限、订阅共享额度四类结构化错误停止本次运行，不登出、不改账户，退出 4。",
    "observe (default) only reports; stop-access stops this run with exit code 4 on four kinds of structured errors (authentication, payment, permission, shared subscription quota). It does not log out or change the account."),
  (value) => CONFIG_SCHEMA["upstream-error-policy"].parse(value), "observe");
const mcpOn = value("mcp", ["--mcp"], tr("名单", "names"),
  tr(
    "豁免本次 cxb 关闭策略的 MCP 服务（逗号分隔）；仍按 Codex 有效配置，不会启用 Codex 里已停用的服务。",
    "MCP servers (comma-separated) to leave out of cxb's own turn-off policy for this run. Codex's configuration still applies: a server disabled there is not enabled."), mcpList);
const mcpOff = value("no-mcp", ["--no-mcp"], tr("名单", "names"),
  tr(
    "本次额外关闭的 MCP 服务（逗号分隔）；只影响 cxb 开的线程与其子代理，不改 Codex 配置。",
    "Extra MCP servers (comma-separated) to turn off for this run. Only affects threads cxb opens and their sub-agents; Codex's configuration is not changed."), mcpList);
const mcpRules = [tr(
  "--mcp 与 --no-mcp 不能列出同一服务；名单只对 Codex 配置里启用的服务生效，其余名字只提示。恢复已有线程时，线程若仍在使用中，本次开关可能不生效。",
  "--mcp and --no-mcp must not list the same server. Names only apply to servers enabled in Codex's configuration; others are just reported. When resuming a thread that is still in use, this run's switches may not take effect.")];

/** --mcp 与 --no-mcp 互相矛盾时报用法错误。 */
function validateMcp(p: ParsedCommand): void {
  const on = p.options.mcp?.split(",") ?? [];
  const both = (p.options["no-mcp"]?.split(",") ?? []).filter((name) => on.includes(name));
  if (both.length) usage(tr(`--mcp 与 --no-mcp 不能同时列出：${both.join("、")}。`, `--mcp and --no-mcp both list: ${both.join(", ")}.`));
}
const convergenceRules = [tr(
  "子代理运行会等待受管后代收敛，再自动汇总到同一运行；期间上一轮输出只是阶段结果。",
  "A run with sub-agents waits for the sub-agents it manages to settle, then summarizes automatically in the same run; until then, the previous turn's output is only an interim result."),
  tr(
    "最多新开 5 次汇总轮、50 个自动父轮；连续 3 轮无动作会刹车。达到最后一次额度仍允许当前轮完成核实。",
    "At most 5 summary turns and 50 automatic parent turns are started; 3 consecutive turns without any action trigger the brake. The turn that uses up the last allowance may still finish its checks."),
  tr(
    "期限、预算、次数或归属核实异常会停止已确认自有范围并报告原因；未确认停止不等于已清理。",
    "If the deadline passes, the budget or the turns run out, or the attribution check fails, the part of the run confirmed as its own is stopped and the reason is reported. An unconfirmed stop does not mean everything is cleaned up."),
  tr(
    "--timeout 沿用命令等待期限；wait 超时只结束等待，未 detach 的前台 run 断开可能触发停止。",
    "--timeout is only how long the command waits: when wait times out it just stops waiting, but if a foreground run that was not detached disconnects, the task may be stopped.")];
const REVIEW_MODES = ["pr", "uncommitted", "commit", "custom"] as const;

export const COMMANDS: Readonly<Record<CommandName, CommandSpec>> = {
  run: {
    description: tr("发送提示词并等待结果", "Send a prompt and wait for the result"),
    usage: [tr("cxb run [提示词 ...] [选项]", "cxb run [prompt ...] [options]"), tr("cxb run - | --file <文件> [选项]", "cxb run - | --file <file> [options]"), tr(
      "cxb run --resume <线程ID> --continue [补充说明 ...] [选项]",
      "cxb run --resume <thread-id> --continue [extra instructions ...] [options]")],
    globals: EXECUTION,
    options: [
      convergeTimeout, stallTimeout, upstreamErrorPolicy, mcpOn, mcpOff,
      value("file", ["-f", "--file"], tr("文件", "file"), tr("从 UTF-8 文件读取提示词。", "Read the prompt from a UTF-8 file.")), resume,
      flag("continue", ["--continue"], tr(
        "按原运行续跑，位置参数作为本次补充。",
        "Continue an earlier run; positional arguments are extra instructions for this time.")),
      value("run", ["--run"], tr("运行ID", "run-id"), tr("指定续跑来源，默认最近一次运行。", "Run to continue; defaults to the latest one."), id),
      value("template", ["--template"], tr("名称", "name"), tr(
        "套用模板；名称支持中文、空格和单点，禁止路径、连续双点及 Windows 非法名。",
        "Apply a template. The name may contain Chinese, spaces and single dots; paths, two consecutive dots and names Windows does not allow are rejected."), templateName),
      value("goal", ["--goal"], tr("目标", "goal"), tr("创建或替换目标。", "Create or replace the goal.")),
      value("budget", ["--budget"], tr("令牌数", "tokens"), tr("目标令牌预算，必须是正的安全整数。", "Token budget for the goal; a positive safe integer."), integer()),
      flag("memory", ["--memory"], tr("允许 Codex 记忆新线程，默认关闭。", "Let Codex remember the new thread; off by default.")),
      flag("detach", ["--detach"], tr("交给 broker 托管后返回运行句柄。", "Hand the run to the broker and return its ID.")),
    ],
    rules: [tr(
      "提示词按空格连接；位置提示词、单独的 -（标准输入）、--file 三选一。",
      "Prompt words are joined with spaces. Use exactly one of: a positional prompt, a lone - (stdin), or --file."),
      tr(
        "--resume 需要新提示词或 --continue；--continue 必须配合 --resume。",
        "--resume needs a new prompt or --continue; --continue needs --resume."),
      tr(
        "--continue 仅接受位置补充，不接受标准输入或文件；补充不替换原始要求；不能与 --goal、--template 同用。",
        "--continue only takes positional extra instructions, not stdin or a file; they add to the original request instead of replacing it. It cannot be combined with --goal or --template."),
      tr("--run 必须配合 --continue；--budget 必须配合 --goal。", "--run needs --continue; --budget needs --goal."),
      tr(
        "空白提示词无效；文件与标准输入的内容由执行层读取并校验。",
        "A blank prompt is invalid; file and stdin content is read and checked when the command runs."), ...mcpRules, ...convergenceRules],
    validate: (p) => { validateRun(p); validateMcp(p); },
  },
  review: {
    description: tr("执行一次只读代码审查", "Run a read-only code review"),
    usage: [tr("cxb review [审查说明 ...] [选项]", "cxb review [instructions ...] [options]"), tr(
      "cxb review --mode <模式> [--ref <引用>] [--base <分支>]",
      "cxb review --mode <mode> [--ref <ref>] [--base <branch>]"), tr(
      "cxb review --resume <线程ID> [审查说明 ...] [选项]",
      "cxb review --resume <thread-id> [instructions ...] [options]")],
    globals: EXECUTION,
    options: [convergeTimeout, stallTimeout, upstreamErrorPolicy, mcpOn, mcpOff, value("mode", ["--mode"], tr("模式", "mode"), tr(
      `审查模式：${REVIEW_MODES.join("|")}；默认 pr。`,
      `Review mode: ${REVIEW_MODES.join("|")}; default pr.`), choice(REVIEW_MODES), "pr"),
      value("ref", ["--ref"], tr("引用", "ref"), tr("仅 commit 模式可用，默认 HEAD。", "Only for commit mode; default HEAD."), gitRef),
      value("base", ["--base"], tr("分支", "branch"), tr(
        "仅 pr 模式可用，默认自动检测，失败回退 main。",
        "Only for pr mode; detected automatically, or main if detection fails."), gitRef), resume],
    rules: [tr(
      "未显式设置模式时，提供审查说明会选择 custom；custom 必须有说明。",
      "If no mode is given, passing instructions selects custom; custom requires instructions."),
      tr(
        "显式 pr、uncommitted、commit 均不接受位置说明。",
        "pr, uncommitted and commit do not take positional instructions when given explicitly."),
      tr(
        "显式 sandbox 或 approval 先校验，再始终告警并忽略；固定 read-only 和 never。",
        "An explicit sandbox or approval value is validated, then ignored with a warning; reviews always use read-only and never."),
      tr(
        "不接受 --goal 或 --budget；引用不能包含 shell 元字符。",
        "--goal and --budget are not accepted; refs must not contain shell metacharacters."), ...mcpRules, ...convergenceRules],
    validate: (p) => { validateReview(p); validateMcp(p); },
  },
  show: {
    description: tr("查看最近结果、日志或进展", "Show the latest result, log or progress"),
    usage: [tr("cxb show <线程ID> [--tail|--log|--follow] [选项]", "cxb show <thread-id> [--tail|--log|--follow] [options]")], globals: COMMON,
    options: [flag("tail", ["--tail"], tr("显示最近进展，默认 50 行。", "Show recent progress; 50 lines by default.")), flag("log", ["--log"], tr("显示完整本地日志。", "Show the full local log.")),
      flag("follow", ["--follow"], tr("跟随至结束，隐含 --tail。", "Follow until the run ends; implies --tail.")), flag("server", ["--server"], tr("强制从服务器读取。", "Always read from the server.")),
      value("limit", ["--limit"], tr("数量", "count"), tr("最近进展行数，必须是正的安全整数。", "Number of recent progress lines; a positive safe integer."), integer(), 50),
      flag("full", ["--full"], tr("日志包含请求/响应元数据和所有事件类型。", "Include request/response metadata and every event type in the log.")),
      flag("tree", ["--tree"], tr(
        "日志或最近进展包含本线程各次运行纳管的子代理事件，合成一条时间线；须与 --log 或 --tail 同用。",
        "Merge events of the sub-agents managed by this thread's runs into one timeline; use with --log or --tail."))],
    rules: [tr("必须提供一个线程 ID；默认显示最近一轮结果。", "A thread ID is required; the latest turn's result is shown by default."), tr(
      "--log 与 --tail、--follow 互斥；--tail 与 --follow 可以同用。",
      "--log cannot be combined with --tail or --follow; --tail and --follow can be combined."),
      tr(
        "--follow --json 输出逐行 JSON（NDJSON），最后一行是终态。",
        "--follow --json prints one JSON object per line (NDJSON); the last line is the final state."),
      tr(
        "--tree 须与 --log 或 --tail 同用，不能与 --follow、--server 同用；只读本地日志。",
        "--tree needs --log or --tail and cannot be combined with --follow or --server; it only reads the local log.")],
    validate: (p) => {
      positionCount(p, 1, 1);
      if (p.options.log && (p.options.tail || p.options.follow)) usage(tr(
        "--log 不能与 --tail 或 --follow 同用。",
        "--log cannot be combined with --tail or --follow."));
      if (p.options.tree) {
        if (p.options.follow) usage(tr("--tree 不能与 --follow 同用。", "--tree cannot be combined with --follow."));
        if (p.options.server) usage(tr("--tree 不能与 --server 同用。", "--tree cannot be combined with --server."));
        if (!p.options.log && !p.options.tail) usage(tr("--tree 须与 --log 或 --tail 同用。", "--tree needs --log or --tail."));
      }
      if (p.options.follow) p.options.tail = true;
    },
  },
  ls: {
    description: tr("列出当前工作区线程", "List threads in this workspace"), usage: [tr(
      "cxb ls [--all] [--limit <数量>] [--local] [选项]",
      "cxb ls [--all] [--limit <count>] [--local] [options]")], globals: COMMON,
    options: [flag("all", ["--all"], tr("列出全部线程，不限制数量。", "List every thread, without a limit.")),
      value("limit", ["--limit"], tr("数量", "count"), tr("线程数，1 至 10000，默认 20。", "Number of threads, 1 to 10000; default 20."), integer(10000), 20), flag("local", ["--local"], tr("只读取本地账本。", "Only read local records."))],
    rules: [tr(
      "默认从服务器合并线程；--local 可与 --all 同用。",
      "Threads from the server are merged in by default; --local can be combined with --all."), tr(
      "--all 与显式 --limit 互斥；infinity 请写成 --all。",
      "--all cannot be combined with an explicit --limit; for no limit, use --all.")],
    validate: (p) => {
      positionCount(p, 0, 0);
      if (p.options.all && p.explicit.has("limit")) usage(tr("--all 不能与 --limit 同用。", "--all cannot be combined with --limit."));
      if (p.options.all) p.options.limit = Infinity;
    },
  },
  inbox: {
    description: tr("列出待回应事项", "List items waiting for an answer"), usage: [tr(
      "cxb inbox [--kind <类型>] [--all] [--limit <数量>] [选项]",
      "cxb inbox [--kind <kind>] [--all] [--limit <count>] [options]")], globals: COMMON,
    options: [value("kind", ["--kind"], tr("类型", "kind"), tr("筛选：approval|question|mcp|guardian。", "Filter: approval|question|mcp|guardian."), choice(["approval", "question", "mcp", "guardian"])),
      flag("all", ["--all"], tr("扫描所有工作区，需要 broker 支持。", "Scan every workspace; needs broker support.")),
      value("limit", ["--limit"], tr("数量", "count"), tr(
        "最多显示的事项数，正的安全整数；默认不限制。",
        "Maximum number of items to show, a positive safe integer; no limit by default."), integer())],
    rules: [tr("默认列出本工作区所有未完成事项，最早创建的在前。", "Lists every open item in this workspace, oldest first."), tr(
      "--all 只扩大工作区范围，可与 --limit 同用。",
      "--all only widens the search to every workspace; it can be combined with --limit.")],
    validate: (p) => positionCount(p, 0, 0),
  },
  reply: {
    description: tr("回答提问、审批或 MCP 表单", "Answer a question, approval or MCP form"), usage: [tr("cxb reply <事项ID> <回复内容 ...> [选项]", "cxb reply <item-id> <answer ...> [options]"), tr("cxb reply <事项ID> - [选项]", "cxb reply <item-id> - [options]")], globals: COMMON, options: [],
    rules: [tr(
      "内容按空格连接；单独的 - 从标准输入读取，与位置内容互斥。",
      "Words are joined with spaces; a lone - reads from stdin and cannot be combined with other words."),
      tr(
        "接受：yes/y/approve/accept；拒绝：no/n/decline/reject；不区分大小写。",
        "To accept: yes/y/approve/accept; to decline: no/n/decline/reject; case does not matter."),
      tr(
        "ap_ 和 gd_ 只接受同意/拒绝；qu_ 的 JSON 值须为字符串或字符串数组。",
        "ap_ and gd_ items only take accept or decline; JSON values for qu_ items must be strings or arrays of strings."),
      tr(
        "以 { 开头的内容须是 JSON 对象；MCP 字段与无前缀 ID 留给 broker 校验。",
        "An answer starting with { must be a JSON object; MCP fields and IDs without a prefix are checked by the broker.")],
    validate: validateReply,
  },
  wait: {
    description: tr("等待待答事项或整次运行结束", "Wait for a pending item or for a whole run to end"), usage: [tr(
      "cxb wait [线程ID|事项ID] [--tree] [--timeout <秒>] [选项]",
      "cxb wait [thread-id|item-id] [--tree] [--timeout <seconds>] [options]")], globals: [...COMMON, "timeout"],
    options: [flag("tree", ["--tree"], tr(
      "等待整次运行时显示子代理树的进度，结束时附每个子代理的结果摘要；须带线程 ID。",
      "While waiting for a whole run, show the progress of the sub-agent tree, and each sub-agent's result summary at the end; needs a thread ID."))],
    rules: [tr(
      "不带 ID 等待本工作区新事项；带线程 ID 等待整次运行结束；带事项 ID 等待它被回答、过期或撤销。",
      "Without an ID, waits for a new item in this workspace; with a thread ID, for the whole run to end; with an item ID, until it is answered, expires or is withdrawn."), tr(
      "默认等待 3600 秒，不允许 --timeout 0。",
      "Waits 3600 seconds by default; --timeout 0 is not allowed."),
      tr(
        "--tree 只能用于等待线程，不能不带 ID 或等待事项 ID。",
        "--tree only works when waiting for a thread, not without an ID or with an item ID.")],
    validate: (p) => {
      positionCount(p, 0, 1);
      if (p.globals.timeout === 0 && p.explicit.has("timeout")) usage(tr("wait 不允许 --timeout 0。", "wait does not allow --timeout 0."));
      const target = p.positional[0];
      if (p.options.tree && (!target || /^(ap_|qu_|mc_|gd_)/.test(target))) usage(tr(
        "--tree 须带线程 ID，不能用于等待事项。",
        "--tree needs a thread ID and does not work for items."));
    },
  },
  stop: {
    description: tr("停止运行并暂停或清除目标", "Stop a run and pause or clear its goal"), usage: [tr(
      "cxb stop <线程ID> [--clear] [--run <运行ID>] [--abandon] [选项]",
      "cxb stop <thread-id> [--clear] [--run <run-id>] [--abandon] [options]")], globals: COMMON,
    options: [flag("abandon", ["--abandon"], tr(
      "放弃指定运行的树清理责任，必须带 --run；不表示已经停止。",
      "Give up responsibility for cleaning up the given run's sub-agent tree; needs --run. It does not mean anything has stopped.")), flag("clear", ["--clear"], tr(
      "同时放弃目标；默认仅暂停目标。",
      "Also drop the goal; by default it is only paused.")),
      value("run", ["--run"], tr("运行ID", "run-id"), tr(
        "停止或核实指定运行（含已失联、未确认停下的历史运行）；默认只看最近一次运行。",
        "Stop or verify the given run, including past runs that were lost or never confirmed as stopped; by default only the latest run is considered."), id)],
    rules: [tr("必须提供一个线程 ID；停止确认由 broker 处理。", "A thread ID is required; the broker confirms the stop."),
      tr(
        "归档被历史运行挡住时，按 cxb rm 列出的运行 ID 用 --run 核实。",
        "If a past run blocks archiving, verify it with --run and the run ID listed by cxb rm.")], validate: (p) => {
      positionCount(p, 1, 1);
      if (p.options.abandon && !p.options.run) usage(tr("--abandon 必须带 --run <运行ID>。", "--abandon needs --run <run-id>."));
      if (p.options.abandon && p.options.clear) usage(tr(
        "--abandon 不能与 --clear 同时使用。",
        "--abandon cannot be combined with --clear."));
    },
  },
  rm: {
    description: tr("归档或永久删除线程", "Archive or permanently delete a thread"), usage: [tr("cxb rm <线程ID> [--purge] [选项]", "cxb rm <thread-id> [--purge] [options]")], globals: COMMON,
    options: [flag("purge", ["--purge"], tr("永久删除；默认只归档。", "Delete permanently; by default the thread is only archived."))],
    rules: [tr(
      "必须提供一个线程 ID；运行中不能直接永久删除，由 broker 检查。",
      "A thread ID is required; a running thread cannot be deleted permanently (the broker checks).")], validate: (p) => positionCount(p, 1, 1),
  },
  config: {
    description: tr("查看或修改配置，列出模板", "Show or change settings, list templates"), usage: [tr("cxb config [选项]", "cxb config [options]"), tr(
      "cxb config <键> [值] [--unset] [选项]",
      "cxb config <key> [value] [--unset] [options]"), tr("cxb config templates [选项]", "cxb config templates [options]")], globals: COMMON,
    options: [flag("unset", ["--unset"], tr("删除指定键；无键时清空全部配置。", "Remove the given key; without a key, clear all settings."))],
    rules: [tr(
      "无参数显示配置；仅给键显示有效值；键和值用于设置。",
      "Without arguments, shows all settings; with a key, its effective value; with a key and a value, sets it."), tr(
      "--unset 与值互斥；templates 不接受值或 --unset，只读列出模板。",
      "--unset cannot be combined with a value; templates takes neither a value nor --unset and only lists templates."),
      ...Object.entries(CONFIG_SCHEMA).map(([key, spec]) => tr(`${key}：${spec.hint}。`, `${key}: ${spec.hint}.`))], validate: validateConfig,
  },
  doctor: {
    description: tr("诊断环境、broker、模型与 MCP", "Diagnose the environment, broker, models and MCP"), usage: [tr("cxb doctor [选项]", "cxb doctor [options]")], globals: COMMON, options: [],
    rules: [tr(
      "不接受位置参数；检查版本、连接、模型、目录权限及 MCP 审批风险。",
      "Takes no positional arguments; checks versions, connections, models, directory permissions and MCP approval risks.")], validate: (p) => positionCount(p, 0, 0),
  },
  update: {
    description: tr("更新到最新发布版", "Update to the latest release"), usage: [tr("cxb update [选项]", "cxb update [options]")], globals: COMMON,
    options: [flag("prepare", ["--prepare"], tr(
      "只请空闲的 broker 退出，不更新；供安装脚本在替换文件前使用。",
      "Only ask idle brokers to exit, without updating; used by the installer before it replaces files."))],
    rules: [tr(
      "从 GitHub 查最新版本；有新版就下载、核对校验和并安装到原来的目录，注册过的技能一起更新。",
      "Looks up the latest version on GitHub; if there is a newer one, downloads it, verifies checksums and installs it to the same directory, along with the skill if it was registered."),
      tr("从源码编译安装的，更新后换成发布的安装包。", "An install built from source is replaced by the release package."), tr(
        "任一工作区有任务在运行或等待回应时不更新（退出 8）。",
        "Does not update while a task in any workspace is running or waiting for an answer (exit code 8)."), tr(
        "只在运行本命令时更新，不会自动检查。",
        "Updates only when you run this command; it never checks by itself.")],
    validate: (p) => positionCount(p, 0, 0),
  },
  uninstall: {
    description: tr("卸载 cxb", "Uninstall cxb"), usage: [tr("cxb uninstall [--purge] [选项]", "cxb uninstall [--purge] [options]")], globals: COMMON,
    options: [flag("purge", ["--purge"], tr(
      "同时删除设置、用户模板和本地记录，不可恢复；默认保留。",
      "Also delete settings, user templates and local records; this cannot be undone. They are kept by default."))],
    rules: [tr(
      "删除安装目录里 cxb 的文件和安装时注册的技能；PATH 需要自己去掉。",
      "Removes cxb's files from the install directory and the skill registered by the installer; remove the directory from PATH yourself."), tr(
      "任一工作区有任务在运行或等待回应时不卸载（退出 8）。",
      "Does not uninstall while a task in any workspace is running or waiting for an answer (exit code 8).")],
    validate: (p) => positionCount(p, 0, 0),
  },
};

function positionCount(p: ParsedCommand, min: number, max: number): void {
  if (p.positional.length < min || p.positional.length > max) usage(tr(
    `${p.command} 需要 ${min === max ? min : `${min} 至 ${max}`} 个位置参数。`,
    `${p.command} takes ${min === max ? min : `${min} to ${max}`} positional argument(s).`));
  if (max === 1 && p.positional[0] !== undefined) id(p.positional[0], tr("线程 ID", "thread ID"));
}

function inputKind(tokens: string[], label: string): "empty" | "stdin" | "text" {
  if (tokens.includes("-")) {
    if (tokens.length !== 1) usage(tr(
      `${label} 的标准输入标记 - 不能与其他内容同用。`,
      `${label}: the stdin marker - cannot be combined with other content.`));
    return "stdin";
  }
  if (!tokens.length) return "empty";
  nonempty(tokens.join(" "), label);
  return "text";
}

function validateRun(p: ParsedCommand): void {
  const o = p.options;
  const input = inputKind(p.positional, tr("提示词", "prompt"));
  if (o.file && input !== "empty") usage(tr(
    "--file 不能与位置提示词或标准输入同用。",
    "--file cannot be combined with a positional prompt or stdin."));
  if (o.continue && !o.resume) usage(tr("--continue 必须与 --resume 同用。", "--continue needs --resume."));
  if (o.continue && (o.file || input === "stdin")) usage(tr(
    "--continue 仅接受位置补充说明，不能与 --file 或标准输入同用。",
    "--continue only takes positional extra instructions and cannot be combined with --file or stdin."));
  if (o.run && !o.continue) usage(tr("--run 必须与 --continue 同用。", "--run needs --continue."));
  // 续跑沿用原运行的要求与目标：开工前设 goal 会让 broker 按「goal 仍 active」拒绝。
  if (o.continue && (o.goal !== undefined || o.template !== undefined)) usage(tr(
    "--continue 不能与 --goal 或 --template 同用：续跑沿用原运行的要求与目标。",
    "--continue cannot be combined with --goal or --template: it keeps the original run's request and goal."));
  if (o.budget !== undefined && !o.goal) usage(tr("--budget 必须与 --goal 同用。", "--budget needs --goal."));
  if (input === "empty" && !o.file && !o.continue) usage(tr(
    "run 需要提示词、标准输入或文件；续跑请加 --resume 和 --continue。",
    "run needs a prompt, stdin or a file; to continue an earlier run, use --resume and --continue."));
}

function validateReview(p: ParsedCommand): void {
  const o = p.options;
  if (p.positional.length) {
    nonempty(p.positional.join(" "), tr("审查说明", "instructions"));
    if (p.explicit.has("mode") && o.mode !== "custom") usage(tr(
      "显式 pr、uncommitted、commit 模式不接受位置说明。",
      "The explicit modes pr, uncommitted and commit do not take positional instructions."));
    o.mode = "custom";
  }
  if (o.mode === "custom" && !p.positional.length) usage(tr("custom 模式需要审查说明。", "custom mode needs review instructions."));
  if (o.ref !== undefined && o.mode !== "commit") usage(tr("--ref 仅适用于 commit 模式。", "--ref only applies to commit mode."));
  if (o.base !== undefined && o.mode !== "pr") usage(tr("--base 仅适用于 pr 模式。", "--base only applies to pr mode."));
  if (o.mode === "commit" && o.ref === undefined) o.ref = "HEAD";
}

const ACCEPT = ["yes", "y", "approve", "accept"];
const DECLINE = ["no", "n", "decline", "reject"];

function validateReply(p: ParsedCommand): void {
  if (p.positional.length < 2) usage(tr("reply 需要事项 ID 和回复内容。", "reply needs an item ID and an answer."));
  const requestId = id(p.positional[0], tr("事项 ID", "item ID"));
  if (inputKind(p.positional.slice(1), tr("回复", "answer")) === "stdin") return;
  const content = p.positional.slice(1).join(" ");
  const decision = [...ACCEPT, ...DECLINE].includes(content.toLowerCase());
  if (/^(ap_|gd_)/.test(requestId) && !decision) usage(tr(
    "审批和 Guardian 事项只接受同意或拒绝。",
    "Approval and Guardian items only take accept or decline."));
  if (!content.startsWith("{")) return;
  let answer: unknown;
  try {
    answer = JSON.parse(content);
  } catch {
    usage(tr("回复内容不是合法的 JSON 对象。", "The answer is not a valid JSON object."));
  }
  if (answer === null || typeof answer !== "object" || Array.isArray(answer)) usage(tr("回复内容必须是 JSON 对象。", "The answer must be a JSON object."));
  if (requestId.startsWith("qu_") && Object.values(answer).some((v) =>
    typeof v !== "string" && !(Array.isArray(v) && v.every((item) => typeof item === "string")))) {
    usage(tr("提问回复的 JSON 值必须是字符串或字符串数组。", "JSON values answering a question must be strings or arrays of strings."));
  }
}

function validateConfig(p: ParsedCommand): void {
  positionCount(p, 0, 2);
  const [key, raw] = p.positional;
  if (key === "templates") {
    if (raw !== undefined || p.options.unset) usage(tr(
      "config templates 只允许列出模板，不接受值或 --unset。",
      "config templates only lists templates; it takes neither a value nor --unset."));
    return;
  }
  if (key === undefined) return;
  if (!isConfigKey(key)) usage(tr(
    "不支持的配置键；请用 cxb config --help 查看可用键。",
    "Unknown setting; run cxb config --help to see the available ones."));
  if (raw !== undefined) {
    if (p.options.unset) usage(tr("--unset 不能与配置值同用。", "--unset cannot be combined with a value."));
    CONFIG_SCHEMA[key].parse(raw);
  }
}

function defaults(specs: readonly OptionSpec[]): Record<string, OptionValue> {
  return Object.fromEntries(specs.filter((s) => s.defaultValue !== undefined).map((s) => [s.key, s.defaultValue!]));
}

/**
 * 参数报错时恢复输出模式与命令上下文；不校验值、不抛用法错误。
 * 选项值不能成为命令名；首个位置词未知时保持 null，避免把后续内容猜成命令。
 * 遇到 -- 就停止。缺值后的另一选项仍可识别，与 parseArgv 的缺值边界一致。
 */
export function prescanArgv(argv: string[]): { json: boolean; verbose: boolean; command: string | null } {
  let json = false;
  let verbose = false;
  let command: string | null = null;
  let sawCommandPosition = false;
  for (let i = 0; i < argv.length; i++) {
    const token = argv[i];
    if (token === "--") break;
    if (token !== "-" && token.startsWith("-")) {
      const eq = token.startsWith("--") ? token.indexOf("=") : -1;
      const name = eq < 0 ? token : token.slice(0, eq);
      const spec = GLOBAL_OPTIONS.find((s) => s.flags.includes(name))
        ?? (command && Object.hasOwn(COMMANDS, command)
          ? COMMANDS[command as CommandName].options.find((s) => s.flags.includes(name))
          : undefined);
      if (spec?.parse) {
        const next = argv[i + 1];
        if (eq < 0 && next !== undefined && (!next.startsWith("-") || next === "-")) i++;
      } else if (eq < 0) {
        if (spec?.key === "json") json = true;
        if (spec?.key === "verbose") verbose = true;
      }
      continue;
    }
    if (!sawCommandPosition) {
      sawCommandPosition = true;
      if (Object.hasOwn(COMMANDS, token)) command = token;
    }
  }
  return { json, verbose, command };
}

/** argv 不含运行时与脚本名；不读文件、标准输入或 broker，不改变进程退出状态。 */
export function parseArgv(argv: string[]): ParsedCommand {
  const globals: Record<string, OptionValue> = { ...defaults(GLOBAL_OPTIONS), dir: resolve(".") };
  const options: Record<string, OptionValue> = {};
  const explicit = new Set<string>();
  const warnings: ParseWarning[] = [];
  const positional: string[] = [];
  let command: CommandName | null = null;
  let terminated = false;
  for (let i = 0; i < argv.length; i++) {
    const token = argv[i];
    if (!terminated && token === "--") {
      terminated = true;
      continue;
    }
    if (!terminated && token !== "-" && token.startsWith("-")) {
      const eq = token.startsWith("--") ? token.indexOf("=") : -1;
      const name = eq < 0 ? token : token.slice(0, eq);
      const global = GLOBAL_OPTIONS.find((s) => s.flags.includes(name));
      const spec = global ?? (command ? COMMANDS[command].options.find((s) => s.flags.includes(name)) : undefined);
      if (!spec) usage(tr(
        "未知选项；请用 cxb --help 或 cxb <命令> --help 查看用法。",
        "Unknown option; run cxb --help or cxb <command> --help for usage."));
      let parsed: OptionValue = true;
      if (spec.parse) {
        const raw = eq < 0 ? argv[++i] : token.slice(eq + 1);
        if (raw === undefined || (eq < 0 && raw.startsWith("-") && raw !== "-")) usage(tr(
          `${spec.flags.at(-1)} 缺少值。`,
          `${spec.flags.at(-1)} is missing a value.`));
        parsed = spec.parse(raw, spec.flags.at(-1)!);
      } else if (eq >= 0) {
        usage(tr(`${spec.flags.at(-1)} 是开关，不接受值。`, `${spec.flags.at(-1)} is a switch and takes no value.`));
      }
      if (explicit.has(spec.key)) {
        if (!spec.repeat) usage(tr(`${spec.flags.at(-1)} 不能重复指定。`, `${spec.flags.at(-1)} cannot be given more than once.`));
        if (spec.repeat === "overwrite") warnings.push({ message: tr(
          `${spec.flags.at(-1)} 重复指定，后者覆盖前者。`,
          `${spec.flags.at(-1)} was given more than once; the last value wins.`), verboseOnly: true });
      }
      explicit.add(spec.key);
      (global ? globals : options)[spec.key] = parsed;
      continue;
    }
    if (!command) {
      if (!Object.hasOwn(COMMANDS, token)) usage(tr(
        "未知命令；请用 cxb --help 查看可用命令。",
        "Unknown command; run cxb --help to see the available ones."));
      command = token as CommandName;
      Object.assign(options, defaults(COMMANDS[command].options));
    } else {
      positional.push(token);
    }
  }
  // 无参调用显示总帮助；其余缺命令的调用必须明确要求帮助或版本。
  if (!argv.length) globals.help = true;
  if (!command && !globals.help && !globals.version) usage(tr(
    "缺少命令；请用 cxb --help 查看用法。",
    "Missing command; run cxb --help for usage."));
  const parsed: ParsedCommand = { command, globals: globals as unknown as GlobalOptions, options, positional, explicit, warnings };
  if (command) {
    const spec = COMMANDS[command];
    for (const global of GLOBAL_OPTIONS) {
      if (explicit.has(global.key) && !spec.globals.includes(global.key as keyof GlobalOptions)) usage(tr(
        `${command} 不支持 ${global.flags.at(-1)}。`,
        `${command} does not support ${global.flags.at(-1)}.`));
    }
    if (command === "review") {
      for (const key of ["sandbox", "approval"] as const) {
        if (explicit.has(key)) warnings.push({ message: tr(
          `review 忽略显式 --${key}；审查固定使用 read-only 沙箱和 never 审批。`,
          `review ignores the explicit --${key}; reviews always use the read-only sandbox and never approval.`), verboseOnly: false });
      }
      parsed.globals.sandbox = "read-only";
      parsed.globals.approval = "never";
    }
    // 帮助和版本不要求完整的执行参数，但选项名称、值与适用命令仍须合法。
    if (!parsed.globals.help && !parsed.globals.version) spec.validate(parsed);
  }
  return parsed;
}
