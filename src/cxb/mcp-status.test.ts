import { expect, test } from "bun:test";
import { CxbError, type BrokerRpc } from "./contracts";
import { mcpStatusLine, readMcpStatus } from "./mcp-status";

function fakeRpc(handler: (method: string, params: Record<string, unknown>) => unknown): { rpc: BrokerRpc; calls: Array<Record<string, unknown>> } {
  const calls: Array<Record<string, unknown>> = [];
  const rpc = {
    request: async (method: string, params: Record<string, unknown>) => { calls.push({ method, ...params }); return handler(method, params); },
    on: () => () => {},
  } as unknown as BrokerRpc;
  return { rpc, calls };
}

test("按线程查询只读连接状态，带 threadId 与 toolsAndAuthOnly，翻页合并", async () => {
  const { rpc, calls } = fakeRpc((_, params) => params.cursor
    ? { data: [{ name: "serena", runtimeStatus: "disabled" }], nextCursor: null }
    : { data: [{ name: "context7", runtimeStatus: "connected" }, { name: "backlog", runtimeStatus: "disabled" }], nextCursor: "c1" });
  const status = await readMcpStatus(rpc, "t1", 3000);
  expect(status).toEqual({ servers: [{ name: "context7", status: "connected" }, { name: "backlog", status: "disabled" }, { name: "serena", status: "disabled" }] });
  expect(calls[0]).toMatchObject({ method: "mcpServerStatus/list", threadId: "t1", detail: "toolsAndAuthOnly" });
  expect(calls[1]).toMatchObject({ cursor: "c1" });
  expect(mcpStatusLine(status)).toBe("MCP 实际连接：已连接 context7；已关闭 backlog、serena");
});

test("线程未加载时报未加载，不当作失败", async () => {
  const { rpc } = fakeRpc(() => { throw new CxbError("BROKER_UNAVAILABLE", "broker 请求 mcpServerStatus/list 失败：远端错误 -32600", { cause: new Error("thread not found: t1") }); });
  const status = await readMcpStatus(rpc, "t1", 3000);
  expect(status).toEqual({ unavailable: "notLoaded" });
  expect(mcpStatusLine(status)).toContain("线程未加载");
});

test("旧服务器没有该方法时报不支持；其他错误报查询失败", async () => {
  const unsupported = fakeRpc(() => { throw new CxbError("BROKER_UNAVAILABLE", "broker 请求 mcpServerStatus/list 失败：远端错误 -32601"); });
  expect(await readMcpStatus(unsupported.rpc, "t1", 3000)).toEqual({ unavailable: "unsupported" });
  const failed = fakeRpc(() => { throw new Error("连接断开或请求超时"); });
  expect(await readMcpStatus(failed.rpc, "t1", 3000)).toEqual({ unavailable: "failed" });
});

test("回包缺 data 数组按查询失败处理，不当作 0 个服务", async () => {
  const { rpc } = fakeRpc(() => ({}));
  expect(await readMcpStatus(rpc, "t1", 3000)).toEqual({ unavailable: "failed" });
});

test("取消照样上抛", async () => {
  const { rpc } = fakeRpc(() => { throw new CxbError("INTERRUPTED", "已取消"); });
  await expect(readMcpStatus(rpc, "t1", 3000)).rejects.toMatchObject({ code: "INTERRUPTED" });
});

test("未知状态与缺状态原样显示，不报错", () => {
  expect(mcpStatusLine({ servers: [{ name: "a", status: "newState" }, { name: "b", status: "unknown" }] })).toBe("MCP 实际连接：newState a；unknown b");
  expect(mcpStatusLine({ servers: [] })).toBe("MCP 实际连接：无");
});
