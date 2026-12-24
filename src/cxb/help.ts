// src/cxb/help.ts — 由 args.ts 的选项表生成帮助，保证帮助与解析规则一致；每行不超过 100 显示列。

import { tr } from "../i18n";
import { COMMANDS, GLOBAL_OPTIONS, type CommandName, type OptionSpec } from "./args";
import { CxbError } from "./contracts";

/** 中文按两列计、可在任意字间折行；英文单词整个移到下一行。每行不超过 100 列。 */
function wrap(line: string): string[] {
  const lines: string[] = [];
  let current = "";
  let columns = 0;
  for (const char of line) {
    const width = char.codePointAt(0)! > 0xff ? 2 : 1;
    if (columns + width > 100) {
      const word = /[!-~]/.test(char) ? /[!-~]+$/.exec(current)?.[0] ?? "" : "";
      const head = current.slice(0, current.length - word.length).trimEnd();
      lines.push(head || current);
      current = head ? `    ${word}` : "    ";
      columns = current.length;
      if (char === " ") continue;
    }
    current += char;
    columns += width;
  }
  lines.push(current);
  return lines;
}

function optionLines(options: readonly OptionSpec[]): string[] {
  return options.flatMap((option) => [
    `  ${option.flags.join(", ")}${option.valueName ? ` <${option.valueName}>` : ""}`,
    `    ${option.description}`,
  ]);
}

/** 返回文本，由入口决定写出；不连接 broker，也不改变进程退出状态。 */
export function renderHelp(command: CommandName | null = null): string {
  const lines: string[] = [];
  if (command === null) {
    lines.push(tr("cxb：Codex 协作命令行", "cxb: command line for working with Codex"), "", tr(
      "用法：cxb <命令> [选项] [--] [位置参数 ...]",
      "Usage: cxb <command> [options] [--] [arguments ...]"), "", tr("命令：", "Commands:"));
    for (const [name, spec] of Object.entries(COMMANDS)) lines.push(`  ${name}  ${spec.description}`);
    lines.push("", tr("全局选项（适用命令见各命令帮助）：", "Global options (see each command's help for the ones that apply):"), ...optionLines(GLOBAL_OPTIONS));
  } else {
    if (!Object.hasOwn(COMMANDS, command)) throw new CxbError("USAGE", tr(
      "未知命令；请用 cxb --help 查看可用命令。",
      "Unknown command; run cxb --help to see the available ones."));
    const spec = COMMANDS[command];
    lines.push(tr(`cxb ${command}：${spec.description}`, `cxb ${command}: ${spec.description}`), "", tr("用法：", "Usage:"), ...spec.usage.map((line) => `  ${line}`));
    lines.push("", tr("通用选项：", "Common options:"), ...optionLines(GLOBAL_OPTIONS.filter((o) => spec.globals.some((key) => key === o.key))));
    if (spec.options.length) lines.push("", tr("命令选项：", "Command options:"), ...optionLines(spec.options));
    lines.push("", tr("规则：", "Rules:"), ...spec.rules.map((line) => `  ${line}`));
  }
  lines.push("", tr(
    "全局选项可放在命令前或后；命令专属选项放在命令后。",
    "Global options may come before or after the command; command options come after it."),
    tr(
      "--名称=值 与 --名称 值 等价；-- 后的所有内容作为位置参数。",
      "--name=value and --name value are equivalent; everything after -- is a positional argument."),
    tr(
      "--timeout 不可重复；model/reasoning/sandbox/approval 后值覆盖，并在 -v 下告警。",
      "--timeout cannot be repeated; for model/reasoning/sandbox/approval the last value wins, with a warning under -v."),
    tr("其余带值选项和命令开关不可重复；通用布尔开关可重复。", "Other options with values and command switches cannot be repeated; common switches can."),
    tr(
      "默认结果写标准输出；过程与告警写标准错误。-v 表示详细输出，不表示版本。",
      "Results go to stdout; progress and warnings go to stderr. -v means verbose, not version."),
    tr(
      "--help 与 --version 跳过执行参数的必填与组合校验；未知选项或非法值仍报错。",
      "--help and --version skip the checks for required arguments and combinations; unknown options and invalid values are still errors."),
    tr("使用 cxb <命令> --help 查看详细帮助。", "Run cxb <command> --help for details."));
  return lines.flatMap(wrap).join("\n") + "\n";
}
