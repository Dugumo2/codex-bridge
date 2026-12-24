// 线程的 MCP 实际连接状态（上游 mcpServerStatus/list 带 threadId）。只读：复用线程已有连接，不拉起新服务；
// 线程未加载时上游返回 thread not found，按「未加载」显示，不替线程恢复。
import { tr } from "../i18n";
import { CxbError, type BrokerRpc } from "./contracts";

export type McpServerState = { name: string; status: string };
export type McpStatus = { servers: McpServerState[] } | { unavailable: "notLoaded" | "unsupported" | "failed" };

const LABELS: Record<string, string> = {
  connected: tr("已连接", "connected"), disabled: tr("已关闭", "turned off"), starting: tr("启动中", "starting"), notStarted: tr("未启动", "not started"),
  authenticationRequired: tr("需要认证", "needs authentication"), failed: tr("启动失败", "failed to start"), cancelled: tr("已取消", "cancelled"),
};
const PAGE_LIMIT = 100;
const MAX_PAGES = 5;

/** 读线程的 MCP 实际连接状态；读不到时只给出原因，不影响调用方结果。 */
export async function readMcpStatus(rpc: BrokerRpc, threadId: string, timeoutMs: number): Promise<McpStatus> {
  const servers: McpServerState[] = [];
  let cursor: string | null = null;
  try {
    for (let page = 0; page < MAX_PAGES; page++) {
      const reply: { data?: Array<{ name?: unknown; runtimeStatus?: unknown }>; nextCursor?: string | null } = await rpc.request("mcpServerStatus/list",
        { threadId, detail: "toolsAndAuthOnly", limit: PAGE_LIMIT, ...(cursor ? { cursor } : {}) }, { timeoutMs });
      if (!Array.isArray(reply.data)) return { unavailable: "failed" };
      for (const server of reply.data) {
        if (typeof server.name !== "string") continue;
        servers.push({ name: server.name, status: typeof server.runtimeStatus === "string" ? server.runtimeStatus : "unknown" });
      }
      cursor = typeof reply.nextCursor === "string" ? reply.nextCursor : null;
      if (!cursor) break;
    }
  } catch (error) {
    if (error instanceof CxbError && error.code === "INTERRUPTED") throw error;
    const text = error instanceof Error ? `${error.message} ${String((error as { cause?: unknown }).cause ?? "")}` : String(error);
    if (/thread not found/i.test(text)) return { unavailable: "notLoaded" };
    if (/method not found|unknown variant|-32601/i.test(text)) return { unavailable: "unsupported" };
    return { unavailable: "failed" };
  }
  return { servers };
}

/** 文本行：按状态分组列服务名，未知状态原样显示。 */
export function mcpStatusLine(status: McpStatus): string {
  if ("unavailable" in status) {
    return tr(
      `MCP 实际连接：${{ notLoaded: "线程未加载，无法查（运行中或刚结束的线程才能查）", unsupported: "服务器不支持查询", failed: "查询失败" }[status.unavailable]}`,
      `MCP connections: ${{ notLoaded: "the thread is not loaded, so they cannot be checked (only for running or recently ended threads)", unsupported: "the server does not support this query", failed: "the query failed" }[status.unavailable]}`);
  }
  if (!status.servers.length) return tr("MCP 实际连接：无", "MCP connections: none");
  const groups = new Map<string, string[]>();
  for (const server of status.servers) {
    const label = LABELS[server.status] ?? server.status;
    groups.set(label, [...(groups.get(label) ?? []), server.name]);
  }
  return tr(
    `MCP 实际连接：${[...groups].map(([label, names]) => `${label} ${names.join("、")}`).join("；")}`,
    `MCP connections: ${[...groups].map(([label, names]) => `${label} ${names.join(", ")}`).join("; ")}`);
}
