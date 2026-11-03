import { expect, test } from "bun:test";
import { createSubagentJoinMock, type RpcMessage } from "../test-support/subagent-join-mock";

test("模拟上游 raw 默认关闭、start打开、子继承、热恢复保留、冷恢复关闭", () => {
  const sent: RpcMessage[] = [];
  const mock = createSubagentJoinMock(m => sent.push(m));
  let serial = 0;
  const call = (method: string, params: any = {}) => {
    const id = ++serial; mock.handle({ id, method, params });
    const response = sent.find(m => m.id === id);
    expect(response, `同步模拟回包缺失:${method}`).toBeDefined();
    expect(response?.error).toBeUndefined(); return response?.result;
  };
  const raw = () => sent.filter(m => m.method === "rawResponseItem/completed");
  call("thread/start", {});
  const t = call("turn/start", { threadId: "root", input: [] }).turn.id;
  call("fixture/subagent-join/spawn", { parentThreadId: "root", parentTurnId: t, childThreadId: "cold", version: "v2" });
  call("fixture/subagent-join/reuse", { parentThreadId: "root", parentTurnId: t, childThreadId: "cold" });
  expect(raw()).toHaveLength(0);
  call("thread/start", { experimentalRawEvents: true });
  call("thread/start", { experimentalRawEvents: false });
  call("thread/resume", { threadId: "root" });
  expect(call("fixture/subagent-join/state").threads.root.experimentalRawEvents).toBe(true);
  call("fixture/subagent-join/spawn", { parentThreadId: "root", parentTurnId: t, childThreadId: "child", version: "v2" });
  call("fixture/subagent-join/reuse", { parentThreadId: "root", parentTurnId: t, childThreadId: "child", open: false, message: "并入旧轮" });
  expect(raw()).toHaveLength(2);
  expect(raw()[0]?.params.item.type).toBe("function_call");
  expect(raw()[1]?.params.item.type).toBe("agent_message");
  call("fixture/subagent-join/unload", { threadId: "root" });
  call("thread/resume", { threadId: "root" });
  expect(call("fixture/subagent-join/state").threads.root.experimentalRawEvents).toBe(false);
  call("fixture/subagent-join/spawn", { parentThreadId: "root", parentTurnId: t, childThreadId: "next", version: "v2" });
  const n = raw().length;
  call("fixture/subagent-join/reuse", { parentThreadId: "root", parentTurnId: t, childThreadId: "next" });
  expect(raw(), "冷恢复关闭 raw，不能由 mock 始终发送掩盖缺证据").toHaveLength(n);
});
