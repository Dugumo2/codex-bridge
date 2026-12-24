// src/cxb/log-events.ts — 运行日志的事件代号与显示名。
//
// broker 写盘的是代号，两种界面语言下一致；0.8.2 及更早的 broker 写的是中文名，读取时换成代号，旧日志照常可读。

import { tr } from "../i18n";

const EVENTS: Readonly<Record<string, readonly [zh: string, en: string]>> = {
  runStarted: ["运行开始", "Run started"],
  runEnded: ["运行结束", "Run ended"],
  turnStarted: ["轮次开始", "Turn started"],
  turnCompleted: ["轮次完成", "Turn completed"],
  itemStarted: ["条目开始", "Item started"],
  itemCompleted: ["条目完成", "Item completed"],
  startFailed: ["启动失败", "Start failed"],
  stopRequested: ["停止发起", "Stop requested"],
  stopConfirmed: ["停止确认", "Stop confirmed"],
  lateTurnStop: ["停止后补停", "Late-turn stop"],
  loopGuard: ["空转刹车", "Idle-loop brake"],
  loopGuardPausedGoal: ["空转刹车暂停目标", "Idle-loop goal pause"],
  handoverRevoked: ["交接撤销", "Handover revoked"],
  notifyRegistered: ["推送已登记", "Notification registered"],
  notifySkipped: ["推送未发", "Notification skipped"],
  notifySent: ["推送已投出", "Notification sent"],
  notifyFailed: ["推送失败", "Notification failed"],
  notifyDropped: ["推送丢弃", "Notification dropped"],
  memberChanged: ["成员状态变化", "Member state changed"],
  childError: ["子线程错误", "Child thread error"],
  followupAttribution: ["跟进归属", "Follow-up attribution"],
  attributionUnconfirmed: ["归属未确认", "Attribution unconfirmed"],
  candidateClassified: ["候选分类", "Candidate classified"],
  attributionConflict: ["归属冲突", "Attribution conflict"],
  addedToRun: ["纳入运行", "Added to the run"],
  recordGap: ["记录缺口", "Record gap"],
  droppedLines: ["丢行", "Lines dropped"],
};

const LEGACY = new Map(Object.entries(EVENTS).map(([code, [zh]]) => [zh, code]));

/** 磁盘上的事件名 → 代号；不认识的原样返回。 */
export function eventCode(raw: string): string {
  return LEGACY.get(raw) ?? raw;
}

/** 代号 → 当前界面语言的显示名；不认识的原样显示。 */
export function eventLabel(code: string): string {
  const names = Object.hasOwn(EVENTS, code) ? EVENTS[code] : undefined;
  return names ? tr(names[0], names[1]) : code;
}
