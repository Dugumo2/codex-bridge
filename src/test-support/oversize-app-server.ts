// 超大消息黑盒夹具（D3-4 用例 21、22）：stdio 上按行收发 JSON；私有接入由 broker 拉起，
// 共享接入由 serveMockOverSocket 每连接起一个。模式与登记目录由入口脚本经环境变量给出。
import { appendFileSync } from "node:fs";
import { join } from "node:path";

const mode = process.env.MOCK_OVERSIZE_MODE ?? "normal";
const dir = process.env.MOCK_OVERSIZE_DIR ?? ".";
appendFileSync(join(dir, "attempts.log"), `${process.pid}\n`);

/** 业务上限（与 broker 的 10 MiB 一致）；超限消息多出 1 MiB，「略小于」差 4 KiB。 */
export const LIMIT = 10 * 1024 * 1024;
const send = (message: unknown) => process.stdout.write(JSON.stringify(message) + "\n");
/** 整行（不含换行）恰好 `bytes` 字节：`pad` 只用 ASCII，按差值补齐。 */
function sized(build: (pad: string) => unknown, bytes: number) {
  const base = Buffer.byteLength(JSON.stringify(build("")));
  return build("x".repeat(bytes - base));
}

const calls: Array<{ method: string; params: any }> = [];
const turns = new Map<string, any[]>();
let turnNumber = 0;
let oversized = 0;
let near: { note: number; reply: number } | null = null;
let holds: Array<{ id: unknown; before: number }> = [];
/** 超大消息发出之后再答复此前挂起的请求：证明它当时在途、之后照常结算。 */
function oversizeSent() {
  oversized++;
  for (const hold of holds) send({ id: hold.id, result: { heldBefore: hold.before, oversized } });
  holds = [];
}

const answer = (text: string, id: string) => ({ id, type: "agentMessage", phase: "final_answer", text });
function itemsFor(): any[] {
  if (mode === "huge-item") {
    return [{ id: "超大条目", type: "agentMessage", phase: "commentary", text: "x".repeat(LIMIT + 1024 * 1024) }, answer("分页二 中文", "答二")];
  }
  if (mode === "heavy-page") {
    // 单条约 200 KiB、64 条约 12.5 MiB：整页超限，32 条一页不超限。
    return [answer("分页一 中文", "答一"),
      ...Array.from({ length: 64 }, (_, i) => ({ id: `命令-${i}`, type: "commandExecution", command: "只读检查", status: "completed", aggregatedOutput: "x".repeat(200 * 1024) })),
      answer("分页二 中文", "答二")];
  }
  return [answer("分页一 中文", "答一"),
    ...Array.from({ length: 128 }, (_, i) => ({ id: `命令-${i}`, type: "commandExecution", command: "只读检查", status: "completed" })),
    answer("分页二 中文", "答二")];
}

let pending = "";
const decoder = new TextDecoder();
for await (const chunk of process.stdin) {
  pending += decoder.decode(chunk, { stream: true });
  let newline: number;
  while ((newline = pending.indexOf("\n")) >= 0) {
    const line = pending.slice(0, newline).trim();
    pending = pending.slice(newline + 1);
    if (!line) continue;
    const message = JSON.parse(line);
    if (!message.method) continue;
    if (!message.method.startsWith("fixture/")) calls.push({ method: message.method, params: message.params });
    switch (message.method) {
      case "initialize":
        send({ id: message.id, result: { userAgent: "fake-app-server" } });
        break;
      case "fixture/state":
        send({ id: message.id, result: { calls, pid: process.pid, oversized, near } });
        break;
      case "fixture/hold":
        // 超大消息已发过才到的挂起请求当场答复，用例据 heldBefore 判定它不算在途。
        if (oversized > 0) send({ id: message.id, result: { heldBefore: oversized, oversized } });
        else holds.push({ id: message.id, before: oversized });
        break;
      case "fixture/near": {
        // 略小于上限的通知和回包：broker 必须原样送达。
        const threadId = message.params.threadId;
        const note = sized((pad) => ({ method: "item/agentMessage/delta", params: { threadId, turnId: "近限轮", itemId: "近限条目", delta: pad } }), LIMIT - 4096) as any;
        const reply = sized((pad) => ({ id: message.id, result: { pad } }), LIMIT - 4096) as any;
        near = { note: note.params.delta.length, reply: reply.result.pad.length };
        send(note);
        send(reply);
        break;
      }
      case "thread/start":
      case "thread/resume":
        send({ id: message.id, result: { thread: { id: message.params?.threadId ?? "分页线程", turns: [] }, model: "mock" } });
        break;
      case "thread/goal/get":
        send({ id: message.id, result: { goal: null } });
        break;
      case "thread/list":
      case "thread/loaded/list":
        send({ id: message.id, result: { data: [], nextCursor: null } });
        break;
      case "thread/unsubscribe":
        send({ id: message.id, result: {} });
        break;
      case "turn/start": {
        const turnId = `分页轮-${++turnNumber}`;
        const threadId = message.params.threadId;
        const items = itemsFor();
        turns.set(turnId, items);
        send({ id: message.id, result: { turn: { id: turnId, status: "inProgress", items: [] } } });
        send({ method: "turn/started", params: { threadId, turn: { id: turnId, status: "inProgress", items: [] } } });
        if (mode === "raw-notify") {
          send({ method: "rawResponseItem/completed", params: { threadId, turnId, item: { type: "message", role: "assistant", content: [{ type: "output_text", text: "x".repeat(LIMIT + 1024 * 1024) }] } } });
          oversizeSent();
        }
        send({ method: "turn/completed", params: { threadId, turn: { id: turnId, status: "completed", error: null, itemsView: "summary", items: [items.at(-1)] } } });
        break;
      }
      case "thread/items/list": {
        const { turnId, cursor, limit = 100 } = message.params;
        const offset = Number(String(cursor ?? "0").replace("条目游标:", ""));
        const items = turns.get(turnId);
        if (!items || !Number.isSafeInteger(offset) || offset < 0) {
          send({ id: message.id, error: { code: -32600, message: "轮次或分页游标无效" } });
          break;
        }
        const end = Math.min(offset + Math.min(limit, 64), items.length);
        const page = {
          data: items.slice(offset, end).map((item) => ({ turnId, item, startedAtMs: null, completedAtMs: null })),
          nextCursor: end < items.length ? `条目游标:${end}` : null,
          backwardsCursor: end > offset ? `反向游标:${offset}` : null,
        };
        const text = JSON.stringify({ id: message.id, result: page });
        process.stdout.write(text + "\n");
        if (Buffer.byteLength(text) > LIMIT) oversizeSent();
        break;
      }
      case "thread/read":
        if (mode === "thread-read" && message.params?.includeTurns) {
          send({ id: message.id, result: { thread: { id: message.params.threadId, turns: [{ id: "超大轮", status: "completed", error: null, itemsView: "full", items: [answer("x".repeat(LIMIT + 1024 * 1024), "超大")] }] } } });
          oversizeSent();
        } else {
          send({ id: message.id, result: { thread: { id: message.params.threadId, turns: [] } } });
        }
        break;
      default:
        if (message.id !== undefined) send({ id: message.id, error: { code: -32601, message: `夹具未实现 ${message.method}` } });
    }
  }
}
process.exit(0);
