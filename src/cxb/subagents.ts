import type { RunResult } from "./contracts";
import type { CommandContext } from "./main";

/** 子代理展示（空实现：不输出额外内容，不改变已有 JSON）。 */
export function showSubagents(_ctx: CommandContext, _run: RunResult): void {}
