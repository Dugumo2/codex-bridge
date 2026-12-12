//! 根轮只补充停止授权，不能改变兄弟派活的归属。
use super::*;
use crate::relations::HandoffKind;
use crate::stop::background::TERMINATE;
use crate::stop::tree::{FIRST_DELIVERY_MS, TREE_VERIFY_MS};

const C: &str = "乙";
const WAKE: &str = "兄弟唤醒轮";
const TURNS: &str = "thread/turns/list";

fn sibling(shared: bool) -> Sim {
    let mut s = Sim::with_server(shared);
    s.spawn(C, "派乙", "乙首轮", "v2");
    assert!(s.bound(C, "乙首轮"));
    s.turn_completed(C, "乙首轮", "completed");
    s.spawn("甲", "派甲", "甲首轮", "v2");
    let (a, b) = SubagentMock::v2_activity("interacted", "甲", "甲首轮", "派活", C);
    s.apply(a);
    s.apply(b);
    s.turn_roots.insert(WAKE.into(), json!(T));
    s.turn_started(C, WAKE);
    assert!(s.m.binding(C, WAKE).is_none());
    s
}

fn binding(s: &mut Sim, turn: &str, run: &str, status: BindingStatus) {
    let mut b = s.m.binding(C, "乙首轮").unwrap();
    b.turn_id = turn.into();
    b.run_id = run.into();
    b.status = status;
    s.m.relations.bindings.insert((C.into(), turn.into()), b);
}

fn stop(s: &mut Sim, narrow: bool) -> u64 {
    let mut params = json!({"threadId":P});
    if narrow {
        params["runId"] = json!(R);
    }
    s.call(OWNER, "broker/threads/stop", params).0
}

fn sent(s: &Sim) -> Vec<String> {
    s.requests(&s.log, "turn/interrupt", C)
        .iter()
        .map(|c| {
            c.params.as_ref().unwrap()["turnId"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn result(s: &Sim, id: u64) -> Value {
    s.response(&s.log, id).expect("停止应有回包")["result"].clone()
}

fn confirmed(s: &Sim, id: u64) {
    let r = result(s, id);
    assert_eq!(r["stopOutcome"], "confirmed", "{r}");
    assert_eq!(r["childrenStop"]["conflicts"], json!([]));
    let check = &r["childrenStop"]["members"][C]["check"];
    assert_eq!(check["ownership"], true);
    assert_eq!(check["verifyDone"], true);
}

fn rejected(s: &mut Sim, id: u64) {
    s.advance(FIRST_DELIVERY_MS);
    assert!(sent(s).is_empty());
    let r = result(s, id);
    assert_eq!(r["stopOutcome"], "unconfirmed");
    assert_eq!(r["childrenStop"]["members"][C]["check"]["ownership"], false);
    assert!(r["childrenStop"]["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["thread"] == C));
}

fn sibling_stop(shared: bool) {
    let mut s = sibling(shared);
    s.hold.push(("turn/interrupt".into(), P.into()));
    let id = stop(&mut s, false);
    assert_eq!(sent(&s), [WAKE]);
    assert!(s.log.iter().any(|a| matches!(a, Action::Debug(msg) if msg.contains(WAKE) && msg.contains(T) && msg.contains("中断"))));
    // 根轮结束后会回收运行账本，先在子轮已结束、根仍受屏障保护时检查。
    s.m.convergence_sync_facts(R);
    let ledger = &s.m.convergences.ledgers[R];
    assert!(ledger.unconfirmed.contains_key(&(C.into(), WAKE.into())));
    assert!(!ledger
        .activities
        .iter()
        .any(|a| a.key.turn_id.as_deref() == Some(WAKE)));
    s.release("turn/interrupt", P);
    s.advance(TREE_VERIFY_MS);
    confirmed(&s, id);
    assert!(s.m.binding(C, WAKE).is_none());
    assert!(!s
        .record()
        .children
        .iter()
        .find(|c| c.thread_id == C)
        .unwrap()
        .turn_ids
        .iter()
        .any(|t| t == WAKE));
}

#[test]
fn 私有兄弟唤醒_停止不改变归属() {
    sibling_stop(false);
}

#[test]
fn 共享兄弟唤醒_停止不改变归属() {
    sibling_stop(true);
}

#[test]
fn 显式未绑定也可按根轮中断() {
    for shared in [false, true] {
        let mut s = sibling(shared);
        binding(&mut s, WAKE, R, BindingStatus::Unbound);
        let id = stop(&mut s, true);
        assert_eq!(sent(&s), [WAKE]);
        s.advance(TREE_VERIFY_MS);
        confirmed(&s, id);
        assert!(!s.bound(C, WAKE));
    }
}

#[test]
fn 根轮缺失空值畸形或属于其他运行均拒绝() {
    for shared in [false, true] {
        for root in [
            None,
            Some(json!("")),
            Some(json!("  ")),
            Some(json!(42)),
            Some(json!("旧根轮")),
        ] {
            let mut s = sibling(shared);
            s.turn_roots.clear();
            if let Some(root) = root {
                s.turn_roots.insert(WAKE.into(), root);
            }
            let id = stop(&mut s, false);
            rejected(&mut s, id);
            assert!(result(&s, id)["childrenStop"]["conflicts"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("未绑定"));
        }
    }
}

#[test]
fn 匹配根轮不能覆盖独立认领外部绑定或冲突() {
    for shared in [false, true] {
        for case in [
            "独立认领",
            "外部绑定",
            "同轮外部绑定",
            "显式冲突",
            "他轮显式冲突",
            "成员冲突",
        ] {
            let mut s = sibling(shared);
            s.hold.push((TURNS.into(), C.into()));
            let id = stop(&mut s, true);
            match case {
                "独立认领" => {
                    let mut claim = s.m.claims[P].clone();
                    claim.run_id = Some("外部运行".into());
                    claim.claim_id = 99;
                    s.m.claims.insert(C.into(), claim);
                }
                "外部绑定" => binding(&mut s, "另一轮", "外部运行", BindingStatus::Bound),
                "同轮外部绑定" => binding(&mut s, WAKE, "外部运行", BindingStatus::Bound),
                "显式冲突" => binding(&mut s, WAKE, R, BindingStatus::Conflict("冲突".into())),
                "他轮显式冲突" => {
                    binding(&mut s, "另一轮", R, BindingStatus::Conflict("冲突".into()))
                }
                _ => {
                    s.m.relations
                        .contexts
                        .get_mut(R)
                        .unwrap()
                        .members
                        .get_mut(C)
                        .unwrap()
                        .conflict = Some("冲突".into())
                }
            }
            s.release(TURNS, C);
            rejected(&mut s, id);
        }
    }
}

#[test]
fn 仅有历史血缘不能按根轮中断() {
    let mut s = Sim::new();
    s.spawn_v1("甲", "派甲", "甲首轮");
    s.mock.register(C, Some(P), "v2", false, true);
    s.children.entry(P.into()).or_default().push(C.into());
    s.learn_thread(C);
    s.turn_roots.insert(WAKE.into(), json!(T));
    s.turn_started(C, WAKE);
    assert!(!s.m.current_management_evidence(R, C));
    let id = stop(&mut s, false);
    rejected(&mut s, id);
}

#[test]
fn 自动续跑后仍可识别早期根轮() {
    let mut s = sibling(false);
    s.goals.insert(P.into(), goal(P, "active"));
    s.notify(
        json!({"method":"thread/goal/updated","params":{"threadId":P,"goal":goal(P,"active")}}),
    );
    s.turn_completed(P, T, "completed");
    s.turn_started(P, "自动续跑轮");
    assert_eq!(s.m.claims[P].turn_id(), Some("自动续跑轮"));
    let id = stop(&mut s, true);
    assert_eq!(sent(&s), [WAKE]);
    s.advance(TREE_VERIFY_MS);
    confirmed(&s, id);
}

#[test]
fn 分页期间活动变化丢弃旧根轮并重读() {
    let mut s = sibling(true);
    s.hold.push((TURNS.into(), C.into()));
    let id = stop(&mut s, false);
    s.reply_status_read(TURNS, C, Ok(json!({"data":[{"id":WAKE,"status":"inProgress","rootTurnId":T}],"nextCursor":"下一页"})));
    // 同一轮仍在跑，但重读时已不带根轮：上一份快照里的根轮不能沿用。
    s.turn_roots.remove(WAKE);
    s.turn_started(C, "插队轮");
    s.turn_completed(C, "插队轮", "completed");
    s.release(TURNS, C);
    rejected(&mut s, id);
}

#[test]
fn 读取期间撤权不发补充中断() {
    let mut s = sibling(true);
    s.hold.push((TURNS.into(), C.into()));
    stop(&mut s, false);
    let mut actions = Vec::new();
    s.m.on_handoff(R, HandoffKind::External, &mut actions);
    s.absorb(actions);
    s.release(TURNS, C);
    s.advance(FIRST_DELIVERY_MS);
    assert!(sent(&s).is_empty());
}

#[test]
fn 中断回包不代表已停_新同根轮继续中断() {
    let mut s = sibling(false);
    s.never.insert(C.into());
    let id = stop(&mut s, false);
    // 甲的结束通知可能触发对仍活动的乙再次核实和中断。
    let before = sent(&s);
    assert!(!before.is_empty() && before.iter().all(|t| t == WAKE));
    assert!(s.response(&s.log, id).is_none());
    let member = &s.record().children_stop.as_ref().unwrap().members[C];
    assert!(member.check.ownership && !member.check.turn_ended);
    s.turn_roots.insert("再唤醒".into(), json!(T));
    s.turn_started(C, "再唤醒");
    s.never.clear();
    s.turn_completed(C, WAKE, "interrupted");
    s.advance(TREE_VERIFY_MS);
    assert_eq!(&sent(&s)[before.len()..], ["再唤醒"]);
    confirmed(&s, id);
}

#[test]
fn 线程范围可覆盖同根另一运行_管理证据必须与根轮同属一个运行() {
    for (narrow, managed) in [(false, true), (true, true), (false, false)] {
        let mut s = sibling(true);
        let other = "同根另一运行";
        let mut context = s.m.manage_context(R).unwrap().clone();
        context.identity.run_id = other.into();
        context.members.clear();
        s.m.relations.contexts.insert(other.into(), context);
        let mut record = s.record().clone();
        record.run_id = other.into();
        record.start_confirmation.turn_id = Some("另一根轮".into());
        assert!(record.start_confirmation.confirmed);
        s.m.runs.runs.insert(other.into(), record);
        if managed {
            binding(&mut s, "另一首轮", other, BindingStatus::Bound);
        }
        s.turn_roots.insert(WAKE.into(), json!("另一根轮"));
        let id = stop(&mut s, narrow);
        if !narrow && managed {
            assert_eq!(sent(&s), [WAKE]);
            s.advance(TREE_VERIFY_MS);
            confirmed(&s, id);
        } else {
            rejected(&mut s, id);
        }
    }
}

#[test]
fn 分页按每个活动轮独立核对根轮() {
    let mut s = sibling(false);
    s.hold.push((TURNS.into(), C.into()));
    s.hold.push(("turn/interrupt".into(), C.into()));
    stop(&mut s, true);
    s.reply_status_read(TURNS, C, Ok(json!({"data":[{"id":WAKE,"status":"inProgress","rootTurnId":T}],"nextCursor":"下一页"})));
    s.reply_status_read(
        TURNS,
        C,
        Ok(json!({"data":[
            {"id":"旧轮","status":"completed","rootTurnId":T},
            {"id":"无关轮","status":"inProgress","rootTurnId":"其他根轮"},
            {"id":"另一个同根轮","status":"inProgress","rootTurnId":T}
        ],"nextCursor":null})),
    );
    assert_eq!(sent(&s), ["另一个同根轮", WAKE]);
    let report = s.record().children_stop.as_ref().unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].reason, "无关轮：未绑定");
}

#[test]
fn 停止开始后才确认的自有根轮也能授权() {
    let mut s = sibling(false);
    s.hold.push((TURNS.into(), C.into()));
    s.turn_roots.insert(WAKE.into(), json!("迟到根轮"));
    let id = stop(&mut s, true);
    s.m.remember_owned_turn(P, "迟到根轮");
    s.release(TURNS, C);
    assert_eq!(sent(&s), [WAKE]);
    s.advance(TREE_VERIFY_MS);
    confirmed(&s, id);
}

#[test]
fn 首次超时释放根认领_重复停止仍有原操作的根轮证据() {
    let mut s = sibling(true);
    s.turn_roots.clear();
    let first = stop(&mut s, true);
    let tree = s.tree_op().unwrap();
    rejected(&mut s, first);
    assert!(!s.m.claims.contains_key(P));
    assert_eq!(s.tree_op(), Some(tree));
    s.turn_roots.insert(WAKE.into(), json!(T));
    s.hold.push(("turn/interrupt".into(), C.into()));
    let second = stop(&mut s, true);
    assert_eq!(sent(&s), [WAKE]);
    assert_eq!(s.tree_op(), Some(tree));
    s.release("turn/interrupt", C);
    s.advance(TREE_VERIFY_MS);
    confirmed(&s, second);
    assert!(!s.m.trees.aux.work.contains_key(&tree));
}

#[test]
fn 弃管后新运行不接纳旧核实回包() {
    let mut s = sibling(false);
    s.hold.push((TURNS.into(), C.into()));
    stop(&mut s, true);
    let tree = s.tree_op().unwrap();
    let (id, _) = s.call(
        OWNER,
        "broker/threads/stop",
        json!({"threadId":P,"runId":R,"abandon":true}),
    );
    assert_eq!(result(&s, id)["actionApplied"], true);
    assert!(!s.m.trees.aux.work.contains_key(&tree));
    s.client(
        OWNER,
        "turn/start",
        json!({"threadId":P,"input":[]}),
        Some("新运行"),
    );
    assert_eq!(s.m.claims[P].run_id.as_deref(), Some("新运行"));
    s.reply_status_read(
        TURNS,
        C,
        Ok(json!({"data":[{"id":WAKE,"status":"inProgress","rootTurnId":T}],"nextCursor":null})),
    );
    s.advance(TREE_VERIFY_MS);
    assert!(sent(&s).is_empty());
    assert!(s.tree_op().is_none());
}

#[test]
fn 重新核实时不能用后台命令证据再次中断() {
    let mut s = sibling(true);
    s.never.insert(C.into());
    let id = stop(&mut s, true);
    let before = sent(&s);
    assert!(!before.is_empty());
    s.turn_roots.clear();
    s.advance(FIRST_DELIVERY_MS);
    assert_eq!(sent(&s), before);
    let r = result(&s, id);
    assert_eq!(r["stopOutcome"], "unconfirmed");
    assert_eq!(r["childrenStop"]["members"][C]["check"]["ownership"], false);
}

#[test]
fn 指定运行只清理根轮授权的后台命令() {
    for (mixed, unbound) in [(false, false), (false, true), (true, true)] {
        let mut s = sibling(true);
        if unbound {
            binding(&mut s, WAKE, R, BindingStatus::Unbound);
        }
        s.notify(
            json!({"method":"item/started","params":{"threadId":C,"turnId":WAKE,
            "item":{"id":"已知","type":"commandExecution","command":"测试"}}}),
        );
        let page = s.background.entry(C.into()).or_default();
        page.push(json!({"itemId":"已知","processId":"1"}));
        if mixed {
            page.push(json!({"itemId":"未知","processId":"2"}));
        }
        let id = stop(&mut s, true);
        s.advance(FIRST_DELIVERY_MS);
        assert_eq!(sent(&s), [WAKE]);
        let requests = s.requests(&s.log, TERMINATE, C);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].params.as_ref().unwrap()["processId"], "1");
        if mixed {
            let r = result(&s, id);
            assert_eq!(r["stopOutcome"], "unconfirmed");
            assert_eq!(
                r["childrenStop"]["members"][C]["backgroundCleanup"]["state"],
                "conflict"
            );
            assert_eq!(s.background[C], [json!({"itemId":"未知","processId":"2"})]);
        } else {
            confirmed(&s, id);
        }
    }
}

/// 后置核实期间又读到未授权的活动轮：之前的后台清理结论作废，不能残留与「子轮未结束」矛盾的状态。
#[test]
fn 后置核实读到活动轮时作废旧后台清理结论() {
    let mut s = sibling(false);
    s.turn_completed(C, WAKE, "completed");
    s.hold.push(("turn/interrupt".into(), P.into()));
    s.hold
        .push(("thread/backgroundTerminals/list".into(), C.into()));
    stop(&mut s, false);
    let key = (s.tree_op().expect("树停止存在"), C.to_owned());
    s.hold.push(("thread/read".into(), C.into()));
    s.hold.push((TURNS.into(), C.into()));
    s.release("thread/backgroundTerminals/list", C);
    assert!(
        s.m.trees.aux.derived[&key].background.verifying,
        "空列表后应进入后置核实"
    );
    // 不发 turn/started：核实读取到达前服务器已开出外部轮；同时撤掉成员的后台清理授权。
    s.turns
        .entry(C.into())
        .or_default()
        .push(("外部轮".into(), "inProgress".into()));
    s.m.relations
        .contexts
        .get_mut(R)
        .unwrap()
        .members
        .get_mut(C)
        .unwrap()
        .conflict = Some("冲突".into());
    s.release("thread/read", C);
    s.release(TURNS, C);
    assert!(sent(&s).is_empty());
    let op = &s.m.trees.aux.derived[&key];
    assert!(!op.turn_ended);
    assert!(op.conflicts.iter().any(|c| c.starts_with("外部轮")));
    assert_eq!(op.background.report.state, "pending");
    assert!(op.background.report.failure_reason.is_none());
}
