import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { LateTurnStop } from "./contracts";
import { show } from "./show";
import { stopDiagnostics } from "./test-fixtures/diagnostic-records";
import { context, ledger } from "./test-fixtures/cli-unit";
import { removeTemp } from "./test-fixtures/main-test-support";
import { runResult } from "./test-fixtures/run-fakes";

let dir: string;
beforeEach(() => { dir = mkdtempSync(join(tmpdir(), "cxb-show-late-turns-")); });
afterEach(async () => { await removeTemp(dir); }, 10_000);

function lateTurn(threadId: string, turnId: string, outcome: LateTurnStop["outcome"], reason: string | null = null): LateTurnStop {
  return { threadId, turnId, rootTurnId: "root-turn", startedAt: 3000, outcome, reason, settledAt: outcome === "stopping" ? null : 4000 };
}

function stoppedRun(lateTurns: LateTurnStop[]) {
  return runResult({ state: "ended", status: "interrupted", interruptReason: "stop", stopOutcome: "confirmed",
    stopDiagnostics: stopDiagnostics({ lateTurns }) });
}

test("已确认停止的运行显示三种补停结果，超过五条只显示最后五条", async () => {
  const stops = [
    lateTurn("aa111111-thread", "tt111111-turn", "stopped"),
    lateTurn("bb222222-thread", "uu222222-turn", "stopping"),
    lateTurn("cc333333-thread", "vv333333-turn", "stopped"),
    lateTurn("dd444444-thread", "ww444444-turn", "unconfirmed", "中断失败：测试"),
    lateTurn("ee555555-thread", "xx555555-turn", "unconfirmed"),
    lateTurn("ff666666-thread", "yy666666-turn", "stopped"),
  ];
  ledger(dir, [stoppedRun(stops)]);
  const t = context(dir, ["show", "abcd"]);
  expect(await show(t.ctx)).toBe(0);
  const text = t.texts.join("");
  expect(text).not.toContain("aa111111");
  expect(text).not.toContain("tt111111");
  for (const line of [
    "确认停止后线程 bb222222 又自动开了一轮 uu222222，补停中",
    "确认停止后线程 cc333333 又自动开了一轮 vv333333，已补停",
    "确认停止后线程 dd444444 又自动开了一轮 ww444444，补停未确认（中断失败：测试）",
    "确认停止后线程 ee555555 又自动开了一轮 xx555555，补停未确认（原因未知）",
    "确认停止后线程 ff666666 又自动开了一轮 yy666666，已补停",
  ]) expect(text).toContain(line);
});

test("JSON 原样带出补停记录，没有补停时不出现该键", async () => {
  const stops = [lateTurn("bb222222-thread", "uu222222-turn", "unconfirmed", "15 秒后本轮仍在进行")];
  ledger(dir, [stoppedRun(stops)]);
  const withLate = context(dir, ["show", "abcd", "--json"]);
  expect(await show(withLate.ctx)).toBe(0);
  expect(withLate.json[0].stopDiagnostics.lateTurns).toEqual(stops);

  ledger(dir, [runResult({ state: "ended", status: "interrupted", interruptReason: "stop", stopOutcome: "confirmed", stopDiagnostics: stopDiagnostics() })]);
  const withoutLate = context(dir, ["show", "abcd", "--json"]);
  expect(await show(withoutLate.ctx)).toBe(0);
  expect(withoutLate.json[0].stopDiagnostics).toBeDefined();
  expect(withoutLate.json[0].stopDiagnostics).not.toHaveProperty("lateTurns");
});
