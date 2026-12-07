import { expect, test } from "bun:test";
import { convergenceLines } from "./convergence";
import type { SubagentJoin } from "./subagent-join-contracts";

const join = (unconfirmedIncomplete: boolean): SubagentJoin => ({ phase: "released", wakeupsStarted: 1, wakeupAttempts: 1,
  startRetriesUsed: 0, workEpoch: 1, deliveredEpoch: 1, reconciledEpoch: 1, deadlineAt: 0,
  resultCoverage: { epoch: 1, total: 1, available: 1, truncated: 0, unavailable: 0, omitted: 0, unconfirmed: 2, unconfirmedListed: 2, unconfirmedIncomplete } });

test("结果覆盖不完整时显示统计不完整，完整时不显示", () => {
  const line = (v: boolean) => convergenceLines({ subagentJoin: join(v) }).find((l) => l.startsWith("结果覆盖："));
  expect(line(true)).toContain("归属未确认 至少 2（列出 2）；统计不完整");
  expect(line(false)).toContain("归属未确认 2（列出 2）");
  expect(line(false)).not.toContain("统计不完整");
});
