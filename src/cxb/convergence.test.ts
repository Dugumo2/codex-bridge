import { expect, test } from "bun:test";
import { convergenceLines } from "./convergence";
import { convergenceFields } from "./run-result";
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

test("运行级不完整原因：有批次时附原因，首次汇总前单独成行", () => {
  const coverageLine = (run: Parameters<typeof convergenceLines>[0]) => convergenceLines(run).find((l) => l.startsWith("结果覆盖："));
  expect(coverageLine({ subagentJoin: join(false), unconfirmedIncomplete: "coverageFull" }))
    .toContain("归属未确认 至少 2（列出 2）；统计不完整（覆盖表满，后续轮未计入）");
  const { resultCoverage: _, ...bare } = join(false);
  expect(coverageLine({ subagentJoin: bare, unconfirmedIncomplete: "unresolvedGaps" }))
    .toBe("结果覆盖：首次汇总前已确定统计不完整（定稿时仍有轮未绑定或登记）");
  expect(coverageLine({ subagentJoin: bare })).toBeUndefined();
});

test("运行级不完整原因随 JSON 透传，缺省不补", () => {
  expect(convergenceFields({ subagentJoin: join(false), unconfirmedIncomplete: "suspectGapsFull" })).toHaveProperty("unconfirmedIncomplete", "suspectGapsFull");
  expect(convergenceFields({ subagentJoin: join(false) })).not.toHaveProperty("unconfirmedIncomplete");
});

test("无 subagentJoin 时运行级不完整原因仍随 JSON 透传，缺省不补", () => {
  expect(convergenceFields({ unconfirmedIncomplete: "coverageFull" })).toHaveProperty("unconfirmedIncomplete", "coverageFull");
  expect(convergenceFields({})).not.toHaveProperty("unconfirmedIncomplete");
});

test("无 subagentJoin 时运行级不完整原因单独成行，普通运行不加行", () => {
  expect(convergenceLines({ unconfirmedIncomplete: "coverageFull" }))
    .toEqual(["结果覆盖：首次汇总前已确定统计不完整（覆盖表满，后续轮未计入）"]);
  expect(convergenceLines({})).toEqual([]);
});
