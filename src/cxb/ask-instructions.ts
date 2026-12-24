import { tr } from "../i18n";
import { ASK_FEATURE_KEY, type ResumeOverrides } from "./contracts";

/** 与默认协作模式共用；工具不可用时保留文字提问的降级通道。 */
export const ASK_RULES = tr(
  `能通过检查文件、运行验证或已有上下文自行确认的事情，请自行确认，不要询问用户。
遇到必须由用户决定的问题，request_user_input 工具可用时必须用它提问，并等待用户回答后再继续依赖该答案的工作。
如果调用 request_user_input 返回 unavailable（工具不可用），请用一句文字写出问题，然后结束本轮，等待用户回复。
在 goal 模式下，如果提问工具不可用，请先写出问题，再调用 update_goal 将目标状态设为 blocked，避免在缺少用户回答时反复自动续跑。
不要猜测用户尚未作出的决定，也不要把等待时间当作用户回答。`,
  `If you can confirm something yourself by checking files, running a verification or using the existing context, do so instead of asking the user.
When a question has to be decided by the user and the request_user_input tool is available, you must ask with it, and wait for the user's answer before continuing any work that depends on it.
If calling request_user_input returns unavailable, write the question in one sentence, then end this turn and wait for the user's reply.
In goal mode, if the question tool is unavailable, write the question first, then call update_goal to set the goal status to blocked, so that the run does not keep continuing automatically without the user's answer.
Do not guess decisions the user has not made, and do not treat time spent waiting as an answer.`);

/** 子代理规则的版本号；措辞变化时加一，恢复覆盖随之重新登记。 */
export const SUBAGENT_RULES_VERSION = 2;

/**
 * 条件式的子代理收尾规则。
 * broker 等受管子树收敛后自动开汇总轮，父线程不必在本轮轮询等待（轮询与自动汇总重复且每次轮询都耗额度）；
 * 仍需某个子代理的结果才能继续时允许等待它。
 * cxb 自有的根运行统一注入；已加载恢复仍提交并登记，不保证当轮实际重载开发者指令。
 * 不启用多代理、也不授权主动派生；正确性靠 broker 的自然结束门禁，不靠这段一定被加载。
 */
export const SUBAGENT_RULES = tr(
  `【cxb 子代理规则 v${SUBAGENT_RULES_VERSION}】
如果本次任务实际使用了子代理：派出后不必在本轮等待它们，不要反复调用等待工具轮询进度。你可以先结束本轮；cxb 会跟踪本次任务派生或重新启动的全部子任务，包括仍在执行的后代任务，等它们完成、失败或被明确取消后，把可用结果交回给你开一轮汇总。收到汇总时，核对结果并纳入最终答复；结果被标为截断、不可用或省略的，如实说明。
如果当前工作必须先拿到某个子代理的结果才能继续，可以等待它；一次等待返回、等待超时或部分代理完成，都不表示全部完成。
待答的审批和提问仍属于未完成的工作，须按上面的提问与授权规则处理，不得猜测答案。
不要仅因等待超时而重新派生相同的任务。收到用户停止、预算或执行期限限制时，遵守停止要求并说明未完成的部分。
本规则不要求你主动使用子代理。`,
  `[cxb sub-agent rules v${SUBAGENT_RULES_VERSION}]
If this task actually uses sub-agents: once they are dispatched you do not have to wait for them in this turn, and you should not keep calling wait tools to poll their progress. You may end this turn first; cxb tracks every sub-task this task spawned or restarted, including descendants that are still running, and once they have finished, failed or been explicitly cancelled it hands you the available results and starts a summary turn. When you get that summary, check the results and work them into your final answer; if a result is marked as truncated, unavailable or omitted, say so.
If the current work cannot continue without a particular sub-agent's result, you may wait for it; a wait that returns or times out, or some agents finishing, does not mean that all of them are done.
Pending approvals and questions are still unfinished work; handle them under the rules above on asking and authorization, and never guess the answers.
Do not spawn the same task again just because a wait timed out. When a user stop, a budget or a deadline applies, follow the stop request and say what is left unfinished.
These rules do not ask you to use sub-agents on your own initiative.`);

/** 传给 thread/start、thread/resume 并随恢复覆盖登记的完整开发者指令：原有提问规则在前，子代理规则追加在后。 */
export const ASK_INSTRUCTIONS = `${ASK_RULES}

${SUBAGENT_RULES}`;

export function askOverrides(): ResumeOverrides {
  return { config: { [ASK_FEATURE_KEY]: true }, developerInstructions: ASK_INSTRUCTIONS };
}
