//! 归属未确认覆盖：登记、排除、升级、批次披露、证据缺口和补日志。
use super::causal_pairing::{base, delivery, interacted, raw, C};
use super::placeholder::{replies, replies_within};
use super::*;
use crate::claim::subagent_reconcile::evidence;
use crate::claim::subagent_reconcile::Pending;
use crate::runs::ReleaseKind;
use crate::store::StoreOp;

fn seed(m: &mut Machine, mock: &mut SubagentMock, turn: &str) {
    let actions = apply(m, mock.turn_started(C, turn));
    replies(m, mock, actions);
    let actions = complete(m, mock, C, turn, "completed");
    replies(m, mock, actions);
}

fn fixture() -> (Machine, SubagentMock) {
    let (mut m, mut mock) = base();
    complete(&mut m, &mut mock, C, "旧轮", "completed");
    (m, mock)
}

fn key(turn: &str) -> (String, String) {
    (C.into(), turn.into())
}
fn row_count(m: &Machine) -> usize {
    m.convergences.ledgers[R].unconfirmed.len()
}
fn incomplete(m: &Machine) -> bool {
    m.convergences.ledgers[R].unconfirmed_incomplete
}

fn insert_finished(m: &mut Machine, turn: &str, live: bool, seq_delta: u64) {
    let seq = m.relations.aux.observation_seq.saturating_add(seq_delta);
    if live {
        m.relations
            .aux
            .live_turn_starts
            .insert(key(turn), (m.relations.conn_epoch, seq));
    }
    m.relations
        .aux
        .observed
        .entry(C.into())
        .or_default()
        .push_back(TurnObservation {
            turn: turn.into(),
            started: true,
            completed: true,
            seen_ms: m.clock.mono_ms,
        });
    m.convergences.observations.insert(
        key(turn),
        crate::relations::convergence::ActivityObservation {
            activity: MemberActivity::Settled,
            result: Some(ActivityResultStatus::Completed),
            conn_epoch: m.relations.conn_epoch,
        },
    );
}

fn sync(m: &mut Machine) {
    m.convergence_sync_facts(R);
}

#[test]
fn 兄弟唤醒轮结束后进入未确认覆盖() {
    let (mut m, mut mock) = fixture();
    seed(&mut m, &mut mock, "兄弟一");
    seed(&mut m, &mut mock, "兄弟二");
    assert_eq!(row_count(&m), 2);
    let facts = m.convergence_facts(R).unwrap();
    assert_eq!(facts.unconfirmed.rows.len(), 2);
    assert!(!facts
        .activities
        .iter()
        .any(|a| matches!(a.key.turn_id.as_deref(), Some("兄弟一") | Some("兄弟二"))));
}

#[test]
fn 未归属轮运行中阻塞结束后不再阻塞() {
    let (mut m, mut mock) = fixture();
    let actions = apply(&mut m, mock.turn_started(C, "阻塞轮"));
    replies(&mut m, &mock, actions);
    assert!(m.convergences.ledgers[R]
        .activities
        .iter()
        .any(|a| a.key.turn_id.as_deref() == Some("阻塞轮")));
    complete(&mut m, &mut mock, C, "阻塞轮", "completed");
    assert!(!m.convergences.ledgers[R]
        .activities
        .iter()
        .any(|a| a.key.turn_id.as_deref() == Some("阻塞轮")));
    assert!(m.convergences.ledgers[R]
        .unconfirmed
        .contains_key(&key("阻塞轮")));
}

#[test]
fn 两次同步之间开始并结束的轮由同步扫描登记() {
    let (mut m, _) = fixture();
    insert_finished(&mut m, "同步间轮", true, 1);
    sync(&mut m);
    assert!(m.convergences.ledgers[R]
        .unconfirmed
        .contains_key(&key("同步间轮")));
}

#[test]
fn 入册后首次读到的历史轮不登记() {
    let (mut m, _) = fixture();
    insert_finished(&mut m, "历史轮", false, 1);
    sync(&mut m);
    assert!(!m.convergences.ledgers[R]
        .unconfirmed
        .contains_key(&key("历史轮")));
}

#[test]
fn 入册前开始入册后结束的轮不登记() {
    const PRE: &str = "入册前轮";
    let (mut m, mut mock) = fixture();
    let actions = apply(&mut m, mock.turn_started(C, PRE));
    replies(&mut m, &mock, actions);
    assert!(m.binding(C, PRE).is_none(), "前置：PRE 没有操作归属");
    let live = m.relations.aux.live_turn_starts[&(C.into(), PRE.into())].1;
    // 把入册序号挪到 PRE 真实开轮之后，等价于 PRE 在入册前就已开始。
    m.relations
        .contexts
        .get_mut(R)
        .unwrap()
        .members
        .get_mut(C)
        .unwrap()
        .joined_seq = live.saturating_add(1);
    sync(&mut m);
    assert!(
        m.convergences.ledgers[R]
            .activities
            .iter()
            .any(|a| a.key.thread_id == C && a.key.turn_id.as_deref() == Some(PRE)),
        "前置：入册后仍在跑的未归属轮经活动账本阻塞"
    );
    let actions = complete(&mut m, &mut mock, C, PRE, "completed");
    replies(&mut m, &mock, actions);
    assert!(
        !m.convergences.ledgers[R]
            .activities
            .iter()
            .any(|a| a.key.thread_id == C && a.key.turn_id.as_deref() == Some(PRE)),
        "前置：PRE 已经 ended_unbound 移出活动"
    );
    assert!(
        !m.convergences.ledgers[R]
            .unconfirmed
            .contains_key(&key(PRE)),
        "入册前真实开轮即使经 ended_unbound 结束也不登记"
    );
}

#[test]
fn 入册前开始的轮同步扫描也不登记() {
    let (mut m, _) = fixture();
    insert_finished(&mut m, "同步跨入册轮", true, 0);
    let member = m
        .relations
        .contexts
        .get_mut(R)
        .unwrap()
        .members
        .get_mut(C)
        .unwrap();
    member.joined_seq = m.relations.aux.observation_seq.saturating_add(10);
    sync(&mut m);
    assert!(!m.convergences.ledgers[R]
        .unconfirmed
        .contains_key(&key("同步跨入册轮")));
}
#[test]
fn 刷新成员保留入册序号() {
    let (mut m, _) = fixture();
    let before = m.relations.contexts[R].members[C].joined_seq;
    m.refresh_member(R, C, MemberChange::Discovery, &mut vec![]);
    assert_eq!(m.relations.contexts[R].members[C].joined_seq, before);
}

#[test]
fn 恢复读回的轮没有实时开轮证据不登记() {
    let (mut m, _) = fixture();
    insert_finished(&mut m, "恢复轮", false, 1);
    sync(&mut m);
    sync(&mut m);
    assert_eq!(row_count(&m), 0);
}

#[test]
fn 两个登记入口同一轮只保留一行() {
    let (mut m, mut mock) = fixture();
    seed(&mut m, &mut mock, "去重轮");
    sync(&mut m);
    sync(&mut m);
    assert_eq!(row_count(&m), 1);
}

#[test]
fn 迟到绑定使未确认行升级为正常活动() {
    let (mut m, _) = fixture();
    insert_finished(&mut m, "升级轮", true, 1);
    sync(&mut m);
    assert_eq!(row_count(&m), 1);
    m.relations
        .contexts
        .get_mut(R)
        .unwrap()
        .members
        .get_mut(C)
        .unwrap()
        .bindings
        .push("升级轮".into());
    sync(&mut m);
    assert_eq!(row_count(&m), 0);
}

#[test]
fn 覆盖表满后只标记不完整且腾空不补数() {
    let (mut m, _) = fixture();
    for i in 0..1024 {
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                (C.into(), format!("满{i}")),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
    }
    insert_finished(&mut m, "溢出轮", true, 1);
    sync(&mut m);
    assert!(incomplete(&m));
    assert_eq!(row_count(&m), 1024);
    m.convergences
        .ledgers
        .get_mut(R)
        .unwrap()
        .unconfirmed
        .remove(&(C.into(), "满0".into()));
    sync(&mut m);
    assert_eq!(row_count(&m), 1023);
}

#[test]
fn 活动表达到上限时未确认表仍可登记() {
    let (mut m, _) = fixture();
    insert_finished(&mut m, "上限后轮", true, 1);
    let template = m.convergences.ledgers[R].activities.first().cloned();
    if let Some(template) = template {
        m.convergences.ledgers.get_mut(R).unwrap().activities = (0..4096)
            .map(|i| {
                let mut row = template.clone();
                row.key.activity_seq = 10_000 + i;
                row
            })
            .collect();
    }
    sync(&mut m);
    assert!(m.convergences.ledgers[R]
        .unconfirmed
        .contains_key(&key("上限后轮")));
}

fn coverage(rows: usize) -> UnconfirmedCoverage {
    UnconfirmedCoverage {
        rows: (0..rows)
            .map(|i| {
                (
                    (C.into(), format!("u{i}")),
                    UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
                )
            })
            .collect(),
        incomplete: false,
    }
}

#[test]
fn 批次正文优先未确认列出数随余量收缩() {
    let batch = evidence::build_batch(
        1,
        0,
        [],
        &ResultLimits {
            total_bytes: 900,
            ..ResultLimits::default()
        },
        &coverage(20),
    )
    .unwrap();
    assert_eq!(batch.coverage.unconfirmed, 20);
    assert!(batch.coverage.unconfirmed_listed < 20);
    assert_eq!(batch.coverage.total, 0);
    assert_eq!(batch.coverage.omitted, 0);
}

#[test]
fn 批次不包含未确认轮输出正文() {
    let batch = evidence::build_batch(1, 0, [], &ResultLimits::default(), &coverage(1)).unwrap();
    assert!(batch.input.contains("\"status\":\"completed\""));
    assert!(!batch.input.contains("output"));
    assert_eq!(batch.coverage.total, 0);
    assert!(evidence::valid_batch(&batch, &ResultLimits::default()));
}

#[test]
fn 异步读取期间新增行不影响批次快照复核() {
    use crate::claim::subagent_reconcile::tests::{R as BR, T as BT};
    let (mut m, token) = crate::claim::subagent_reconcile::tests::fixture(1);
    m.runs
        .reconciliation
        .harness
        .as_mut()
        .unwrap()
        .facts
        .get_mut(BR)
        .unwrap()
        .result_refs[0]
        .available = false;
    m.runs
        .reconciliation
        .harness
        .as_mut()
        .unwrap()
        .facts
        .get_mut(BR)
        .unwrap()
        .unconfirmed
        .rows
        .insert(
            ("子0".into(), "读批开始轮".into()),
            UnconfirmedTurn::new(BT.into(), ActivityResultStatus::Completed),
        );
    let mut actions = vec![];
    let id = m.read_child_results(token.clone(), 1, ResultLimits::default(), &mut actions);
    assert_ne!(id, BatchReadId::DISABLED);
    m.runs
        .reconciliation
        .harness
        .as_mut()
        .unwrap()
        .facts
        .get_mut(BR)
        .unwrap()
        .unconfirmed
        .rows
        .insert(
            ("子0".into(), "读批期间轮".into()),
            UnconfirmedTurn::new(BT.into(), ActivityResultStatus::Completed),
        );
    m.drive_child_results(&mut actions);
    let batch = m.take_child_results(&token).unwrap();
    assert_eq!(batch.unconfirmed.rows.len(), 1);
    assert!(batch
        .unconfirmed
        .rows
        .contains_key(&("子0".into(), "读批开始轮".into())));
    assert!(!batch
        .unconfirmed
        .rows
        .contains_key(&("子0".into(), "读批期间轮".into())));
    assert_eq!(batch.coverage.unconfirmed, 1);
}
fn log_lines(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .flat_map(|a| match a {
            Action::Store(StoreOp::AppendLog { lines, .. }) => lines.clone(),
            _ => vec![],
        })
        .collect()
}

#[test]
fn 投递后登记的轮只写一行覆盖日志() {
    let (mut m, _) = fixture();
    m.runs
        .runs
        .get_mut(R)
        .unwrap()
        .subagent_join
        .as_mut()
        .unwrap()
        .delivered_epoch = 1;
    insert_finished(&mut m, "投递后轮", true, 1);
    sync(&mut m);
    let mut actions = vec![];
    m.flush_unconfirmed_logs(R, &mut actions);
    m.flush_unconfirmed_logs(R, &mut actions);
    assert_eq!(
        log_lines(&actions)
            .iter()
            .filter(|l| l.contains("汇总后出现、未计入"))
            .count(),
        1
    );
}

#[test]
fn 运行回收删除未确认覆盖表() {
    for remove_runtime in [false, true] {
        let (mut m, _) = fixture();
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                key("回收轮"),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
        if remove_runtime {
            m.convergences.runs.remove(R);
        }
        let mut actions = vec![];
        m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
        assert!(!m.convergences.ledgers.contains_key(R));
    }
}
#[test]
fn 原有未确认摘要和树形输出不新增记录缺口() {
    let actions = super::unbound_turn::unbound_turn_log_probe();
    assert!(log_lines(&actions).iter().all(|l| !l.contains("recordGap")));
}

#[test]
fn 请求先留下观察真实开轮后标记证据不完整() {
    let (mut m, mut mock) = fixture();
    m.relations
        .aux
        .observed
        .entry(C.into())
        .or_default()
        .push_back(TurnObservation {
            turn: "先观察轮".into(),
            started: true,
            completed: false,
            seen_ms: m.clock.mono_ms,
        });
    let actions = apply(&mut m, mock.turn_started(C, "先观察轮"));
    replies(&mut m, &mock, actions);
    assert!(!incomplete(&m), "触发当刻只记疑似缺口");
    assert!(
        final_incomplete(&m),
        "未绑定未登记的疑似缺口在汇总快照里定稿为不完整"
    );
}

#[test]
fn 成员线程容量淘汰实时未收尾轮标记证据不完整() {
    let (mut m, _) = fixture();
    let aux = &mut m.relations.aux;
    aux.observed.clear();
    aux.observed_order.clear();
    aux.live_turn_starts.clear();
    aux.live_turn_starts
        .insert(key("线程淘汰轮"), (m.relations.conn_epoch, 1));
    let mut actions = vec![];
    m.observe_turn(C, "线程淘汰轮", true, false, &mut actions);
    while m.relations.aux.observed.len() < crate::relations::MAX_OBSERVED_THREADS {
        let filler = format!("填充线程{}", m.relations.aux.observed.len());
        m.observe_turn(&filler, "填充轮", true, false, &mut actions);
    }
    m.observe_turn("压出线程", "压出轮", true, false, &mut actions);
    assert!(!m.relations.aux.observed.contains_key(C));
    assert!(!incomplete(&m), "触发当刻只记疑似缺口");
    assert!(
        final_incomplete(&m),
        "未绑定未登记的疑似缺口在汇总快照里定稿为不完整"
    );
}
#[test]
fn 线程内第十七轮淘汰未登记首轮标记证据不完整() {
    for protection in 0..3 {
        let (mut m, _) = fixture();
        {
            let aux = &mut m.relations.aux;
            aux.observed.insert(C.into(), Default::default());
            aux.live_turn_starts.retain(|(thread, _), _| thread != C);
            aux.live_turn_starts
                .insert(key("首轮"), (m.relations.conn_epoch, 1));
        }
        if protection == 1 {
            m.convergences
                .ledgers
                .get_mut(R)
                .unwrap()
                .unconfirmed
                .insert(
                    key("首轮"),
                    UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
                );
        }
        if protection == 2 {
            m.relations.bindings.insert(
                key("首轮"),
                ActivityBinding {
                    thread_id: C.into(),
                    turn_id: "首轮".into(),
                    run_id: R.into(),
                    parent_thread_id: P.into(),
                    evidence: BindingEvidence::V1Spawn,
                    operation: EvidenceKey {
                        parent_thread_id: P.into(),
                        parent_turn_id: T.into(),
                        item_id: "保护绑定".into(),
                    },
                    status: BindingStatus::Bound,
                },
            );
        }
        let mut actions = vec![];
        m.observe_turn(C, "首轮", true, false, &mut actions);
        if protection != 0 {
            m.observe_turn(C, "首轮", true, true, &mut actions);
        }
        for i in 1..=16 {
            m.observe_turn(C, &format!("后续{i}"), true, false, &mut actions);
        }
        assert!(!m.relations.aux.observed[C].iter().any(|o| o.turn == "首轮"));
        assert!(!incomplete(&m));
        assert_eq!(
            final_incomplete(&m),
            protection == 0,
            "protection={protection}"
        );
    }
}
#[test]
fn 连接换代时仍有未结束实时轮标记证据不完整() {
    let (mut m, _) = fixture();
    m.relations
        .aux
        .live_turn_starts
        .insert(key("换代轮"), (m.relations.conn_epoch, 1));
    m.relations
        .aux
        .observed
        .entry(C.into())
        .or_default()
        .push_back(TurnObservation {
            turn: "换代轮".into(),
            started: true,
            completed: false,
            seen_ms: 0,
        });
    m.relations.conn_epoch += 1;
    m.drive_convergences(&mut vec![]);
    assert!(!incomplete(&m), "触发当刻只记疑似缺口");
    assert!(
        final_incomplete(&m),
        "未绑定未登记的疑似缺口在汇总快照里定稿为不完整"
    );
}
fn pending_reconcile(op: &ReconcileOperation, batch: ReconcileBatch) -> Pending {
    Pending {
        operation: op.clone(),
        verify_token: op.token.clone(),
        batch,
        method: "turn/start".into(),
        known_turns: Default::default(),
        started: Default::default(),
        observed_starts: Default::default(),
        completions: Default::default(),
        reply_turn: None,
        reply_received: false,
        status_read: None,
        next_verify: 0,
        expired: false,
    }
}

#[test]
fn 投递窗口新增行与投递后新增共用去重限额() {
    let (mut m, _) = staged();
    let snapshot_batch = batch(&m);
    let mut op = operation(&m, ReconcileSubmission::ConfirmedOwnTurn);
    op.outcome_unknown = false;
    m.convergence_operation_changed(op.clone());
    m.runs
        .reconciliation
        .operations
        .insert(op.op_id.0, pending_reconcile(&op, snapshot_batch));
    m.remember_owned_turn(P, "汇总轮");
    insert_finished(&mut m, "窗口轮", true, 1);
    sync(&mut m);

    let mut actions = vec![];
    assert!(m.convergence_delivered(
        &op.token.clone(),
        op.op_id,
        "汇总轮",
        op.work_epoch,
        &mut actions
    ));
    assert_eq!(
        log_lines(&actions)
            .iter()
            .filter(|l| l.contains("窗口轮") && l.contains("汇总后出现、未计入"))
            .count(),
        1
    );

    let _ = m.convergence_delivered(
        &op.token.clone(),
        op.op_id,
        "汇总轮",
        op.work_epoch,
        &mut actions,
    );
    insert_finished(&mut m, "投递后轮", true, 2);
    sync(&mut m);
    m.flush_unconfirmed_logs(R, &mut actions);
    let _ = m.convergence_delivered(
        &op.token.clone(),
        op.op_id,
        "汇总轮",
        op.work_epoch,
        &mut actions,
    );
    let lines = log_lines(&actions);
    for turn in ["窗口轮", "投递后轮"] {
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains(turn) && l.contains("汇总后出现、未计入"))
                .count(),
            1,
            "{turn} 跨重复投递不重复写"
        );
    }
}
#[test]
fn 超过三十二行回收时写一次汇总结算() {
    for remove_runtime in [false, true] {
        let (mut m, _) = fixture();
        for i in 0..40 {
            let k = (C.into(), format!("超限行{i}"));
            m.convergences
                .ledgers
                .get_mut(R)
                .unwrap()
                .unconfirmed
                .insert(
                    k.clone(),
                    UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
                );
            m.convergences
                .ledgers
                .get_mut(R)
                .unwrap()
                .queue_unconfirmed_log(&k);
        }
        if remove_runtime {
            m.convergences.runs.remove(R);
        }
        let mut actions = vec![];
        m.flush_unconfirmed_logs(R, &mut actions);
        m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
        m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
        let lines = log_lines(&actions);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("汇总后出现、未计入"))
                .count(),
            32
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("另有 8 条归属未确认的轮未单独记录"))
                .count(),
            1,
            "remove_runtime={remove_runtime}"
        );
    }
}

#[test]
fn 树回收留存账本时回收结算只写一次() {
    let (mut m, _) = fixture();
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
    for i in 0..33 {
        let k = (C.into(), format!("树回收行{i}"));
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                k.clone(),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .queue_unconfirmed_log(&k);
    }
    let mut actions = vec![];
    m.flush_unconfirmed_logs(R, &mut actions);
    m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
    let count_after_first = log_lines(&actions)
        .iter()
        .filter(|l| l.contains("另有 1 条归属未确认的轮未单独记录"))
        .count();
    assert_eq!(count_after_first, 1, "第一次回收结算就必须写汇总行");
    m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
    assert_eq!(
        log_lines(&actions)
            .iter()
            .filter(|l| l.contains("另有 1 条归属未确认的轮未单独记录"))
            .count(),
        1
    );
}

fn joined(m: &Machine) -> u64 {
    m.relations.contexts[R].members[C].joined_seq
}

#[test]
fn 父派子轮请求先于开轮到达且已绑定不标不完整() {
    let (mut m, mut mock) = fixture();
    mock.register("新子", Some(P), "v1", false, true);
    let (a, b) = SubagentMock::v1_spawn(P, T, "请求先到派生", "新子", false);
    apply(&mut m, a);
    apply(&mut m, b);
    let (_, request) = mock.request(
        "新子",
        Some("新子首轮"),
        None,
        "item/commandExecution/requestApproval",
    );
    let actions = apply(&mut m, request);
    replies(&mut m, &mock, actions);
    let actions = apply(&mut m, mock.turn_started("新子", "新子首轮"));
    replies(&mut m, &mock, actions);
    assert!(
        m.relations
            .bindings
            .get(&("新子".to_owned(), "新子首轮".to_owned()))
            .is_some_and(|b| b.run_id == R && b.status == BindingStatus::Bound),
        "前置：请求先到的派生轮已绑定"
    );
    assert!(
        m.relations.contexts[R].members.contains_key("新子"),
        "前置：派生子线程已入册"
    );
    assert!(!final_incomplete(&m), "正常成功路径不得置不完整");
}

#[test]
fn 入册前已结束的未绑定轮被线程内挤出不标不完整() {
    let (mut m, _) = fixture();
    let pre = joined(&m);
    {
        let aux = &mut m.relations.aux;
        aux.observed.insert(C.into(), Default::default());
        aux.live_turn_starts.retain(|(thread, _), _| thread != C);
        aux.live_turn_starts
            .insert(key("入册前轮"), (m.relations.conn_epoch, pre));
    }
    let mut actions = vec![];
    m.observe_turn(C, "入册前轮", true, true, &mut actions);
    for i in 1..=16 {
        m.observe_turn(C, &format!("后续{i}"), true, false, &mut actions);
    }
    assert!(!m.relations.aux.observed[C]
        .iter()
        .any(|o| o.turn == "入册前轮"));
    assert!(!final_incomplete(&m), "入册前的轮不属于覆盖范围");
}

#[test]
fn 入册前已结束的未绑定轮随线程淘汰不标不完整() {
    let (mut m, _) = fixture();
    let pre = joined(&m);
    let aux = &mut m.relations.aux;
    aux.observed.clear();
    aux.observed_order.clear();
    aux.live_turn_starts.clear();
    aux.live_turn_starts
        .insert(key("入册前淘汰轮"), (m.relations.conn_epoch, pre));
    let mut actions = vec![];
    m.observe_turn(C, "入册前淘汰轮", true, true, &mut actions);
    while m.relations.aux.observed.len() < crate::relations::MAX_OBSERVED_THREADS {
        let filler = format!("填充线程{}", m.relations.aux.observed.len());
        m.observe_turn(&filler, "填充轮", true, false, &mut actions);
    }
    m.observe_turn("压出线程", "压出轮", true, false, &mut actions);
    assert!(!m.relations.aux.observed.contains_key(C));
    assert!(!final_incomplete(&m), "入册前的轮不属于覆盖范围");
}

#[test]
fn 换代后才入册的成员不因旧代未结束轮标不完整() {
    let (mut m, _) = fixture();
    let old_seq = joined(&m);
    m.relations
        .aux
        .live_turn_starts
        .insert(key("换代前轮"), (m.relations.conn_epoch, old_seq));
    m.relations
        .aux
        .observed
        .entry(C.into())
        .or_default()
        .push_back(TurnObservation {
            turn: "换代前轮".into(),
            started: true,
            completed: false,
            seen_ms: 0,
        });
    m.relations.conn_epoch += 1;
    m.relations.aux.observation_seq += 1;
    let after = m.relations.aux.observation_seq;
    m.relations
        .contexts
        .get_mut(R)
        .unwrap()
        .members
        .get_mut(C)
        .unwrap()
        .joined_seq = after;
    m.drive_convergences(&mut vec![]);
    assert!(!final_incomplete(&m), "换代后入册的成员不承担旧代证据缺口");
}

#[test]
fn 开轮乱序且回读终态排在保留队首前时由结束入口登记() {
    let (mut m, mut mock) = fixture();
    let actions = apply(&mut m, mock.turn_started(C, "乙轮"));
    replies(&mut m, &mock, actions);
    let actions = apply(&mut m, mock.turn_started(C, "甲轮"));
    replies(&mut m, &mock, actions);
    let front = m.relations.aux.observed[C].front().unwrap().turn.clone();
    assert_ne!(front, "甲轮", "前置：甲轮不是保留队首");
    let mut turns = vec![json!({"id":"甲轮","status":"completed"})];
    for t in mock.threads[C]["turns"].as_array().unwrap().clone() {
        if t["id"] != "甲轮" {
            turns.push(t);
        }
    }
    mock.threads.get_mut(C).unwrap()["turns"] = json!(turns);
    let actions = complete(&mut m, &mut mock, P, T, "completed");
    // 乙轮仍在运行，发现会反复重发；只推进有限几轮回包。
    replies_within(&mut m, &mock, actions, 64);
    let jia = m.relations.aux.observed[C]
        .iter()
        .find(|o| o.turn == "甲轮")
        .cloned()
        .expect("前置：甲轮仍在保留窗口");
    assert!(
        !jia.completed,
        "前置：回读跳过 observe_turn，本地轮表缺 completed"
    );
    assert!(
        m.convergences
            .observations
            .get(&key("甲轮"))
            .is_some_and(|o| o.result.is_some()),
        "前置：回读已写终态观察"
    );
    assert!(
        m.convergences.ledgers[R]
            .unconfirmed
            .contains_key(&key("甲轮")),
        "只有结束入口能登记这一轮"
    );
}

/// 定稿口径：汇总快照会给出的不完整标记。
fn final_incomplete(m: &Machine) -> bool {
    m.convergences
        .ledgers
        .get(R)
        .is_some_and(|l| l.unconfirmed_snapshot(R, &m.relations.bindings).incomplete)
}

#[test]
fn 已入册子轮请求开轮与消费记录任意先后都不标不完整() {
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Request,
        Start,
        Evidence,
    }
    use Step::*;
    let orders = [
        [Request, Start, Evidence],
        [Request, Evidence, Start],
        [Start, Request, Evidence],
        [Start, Evidence, Request],
        [Evidence, Request, Start],
        [Evidence, Start, Request],
    ];
    let mut wrong = vec![];
    for order in orders {
        let (mut m, mut mock) = fixture();
        for step in order {
            match step {
                Request => {
                    let (_, request) = mock.request(
                        C,
                        Some("跟进轮"),
                        None,
                        "item/commandExecution/requestApproval",
                    );
                    let actions = apply(&mut m, request);
                    replies(&mut m, &mock, actions);
                }
                Start => {
                    let actions = apply(&mut m, mock.turn_started(C, "跟进轮"));
                    replies(&mut m, &mock, actions);
                }
                Evidence => {
                    delivery(&mut m, "跟进轮", "入站", "跟进正文", false);
                    raw(&mut m, "跟进", "跟进正文");
                    interacted(&mut m, "跟进");
                }
            }
        }
        let actions = complete(&mut m, &mut mock, C, "跟进轮", "completed");
        replies(&mut m, &mock, actions);
        assert!(
            m.relations
                .bindings
                .get(&key("跟进轮"))
                .is_some_and(|b| b.run_id == R && b.status == BindingStatus::Bound),
            "前置：{order:?} 跟进轮凭消费记录绑定"
        );
        if final_incomplete(&m) {
            wrong.push(format!("{order:?}"));
        }
    }
    assert!(wrong.is_empty(), "正常成功路径不得置不完整：{wrong:?}");
}

/// C 上一条入册后实时开始、本地轮表仍未见 completed 的轮：已登记进覆盖表，或已绑定。
fn accounted_running(m: &mut Machine, turn: &str, bound: bool) {
    let seq = joined(m) + 1;
    let epoch = m.relations.conn_epoch;
    let aux = &mut m.relations.aux;
    aux.observed.insert(C.into(), Default::default());
    aux.live_turn_starts.retain(|(thread, _), _| thread != C);
    aux.live_turn_starts.insert(key(turn), (epoch, seq));
    aux.observed.get_mut(C).unwrap().push_back(TurnObservation {
        turn: turn.into(),
        started: true,
        completed: false,
        seen_ms: m.clock.mono_ms,
    });
    if bound {
        m.relations.bindings.insert(
            key(turn),
            ActivityBinding {
                thread_id: C.into(),
                turn_id: turn.into(),
                run_id: R.into(),
                parent_thread_id: P.into(),
                evidence: BindingEvidence::V1Spawn,
                operation: EvidenceKey {
                    parent_thread_id: P.into(),
                    parent_turn_id: T.into(),
                    item_id: "已绑定".into(),
                },
                status: BindingStatus::Bound,
            },
        );
    } else {
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                key(turn),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
    }
}

#[test]
fn 已登记或已绑定的轮之后被淘汰或换代都不标不完整() {
    let mut wrong = vec![];
    for bound in [false, true] {
        for loss in ["线程内挤出", "整线程淘汰", "连接换代"] {
            let (mut m, _) = fixture();
            accounted_running(&mut m, "着落轮", bound);
            let mut actions = vec![];
            match loss {
                "线程内挤出" => {
                    for i in 1..=crate::relations::MAX_OBSERVED_TURNS {
                        m.observe_turn(C, &format!("后续{i}"), false, false, &mut actions);
                    }
                    assert!(!m.relations.aux.observed[C]
                        .iter()
                        .any(|o| o.turn == "着落轮"));
                }
                "整线程淘汰" => {
                    m.relations.aux.observed_order.retain(|t| t != C);
                    m.relations.aux.observed_order.push_front(C.into());
                    while m.relations.aux.observed.len() < crate::relations::MAX_OBSERVED_THREADS {
                        let filler = format!("填充线程{}", m.relations.aux.observed.len());
                        m.observe_turn(&filler, "填充轮", true, false, &mut actions);
                    }
                    m.observe_turn("压出线程", "压出轮", true, false, &mut actions);
                    assert!(!m.relations.aux.observed.contains_key(C));
                }
                _ => {
                    m.relations.conn_epoch += 1;
                    m.drive_convergences(&mut actions);
                }
            }
            if final_incomplete(&m) {
                wrong.push(format!("bound={bound} {loss}"));
            }
        }
    }
    assert!(wrong.is_empty(), "已有着落的轮不是证据缺口：{wrong:?}");
}

#[test]
fn 恢复的整棵树跟进孙代理的正常路径不标不完整() {
    use super::rollout_pairing::{
        bind_child, followup_child_then_call_grandchild, grandchild_turn, resumed_tree, wrap_up,
    };
    let (mut m, mut mock) = resumed_tree(true);
    followup_child_then_call_grandchild(&mut m, &mock, "followup_task", "跟进孙", "孙任务");
    assert!(!final_incomplete(&m));
    bind_child(&mut m, &mut mock);
    assert!(!final_incomplete(&m));
    grandchild_turn(&mut m, &mut mock);
    assert!(
        !final_incomplete(&m),
        "重启恢复后 --resume 的正常路径不得置不完整"
    );
    wrap_up(&mut m, &mut mock, true);
}

#[test]
fn 无raw父线程宽松配对和成员刷新的正常路径不标不完整() {
    let (mut m, mut mock) = fixture();
    interacted(&mut m, "无raw跟进");
    let actions = apply(&mut m, mock.turn_started(C, "宽松轮"));
    replies(&mut m, &mock, actions);
    m.refresh_member(R, C, MemberChange::Discovery, &mut vec![]);
    let actions = complete(&mut m, &mut mock, C, "宽松轮", "completed");
    replies(&mut m, &mock, actions);
    m.refresh_member(R, C, MemberChange::Discovery, &mut vec![]);
    assert!(
        m.relations
            .bindings
            .get(&key("宽松轮"))
            .is_some_and(|b| b.status == BindingStatus::Bound),
        "前置：宽松配对绑定新轮"
    );
    assert!(!final_incomplete(&m));
}

fn suspects(m: &Machine) -> &std::collections::BTreeSet<(String, String)> {
    &m.convergences.ledgers[R].suspect_gaps
}

fn bind_to_run(m: &mut Machine, turn: &str) {
    m.relations.bindings.insert(
        key(turn),
        ActivityBinding {
            thread_id: C.into(),
            turn_id: turn.into(),
            run_id: R.into(),
            parent_thread_id: P.into(),
            evidence: BindingEvidence::V1Spawn,
            operation: EvidenceKey {
                parent_thread_id: P.into(),
                parent_turn_id: T.into(),
                item_id: format!("迟到绑定{turn}"),
            },
            status: BindingStatus::Bound,
        },
    );
}

/// C 上一条入册后实时开始的未绑定轮被线程内第十七轮挤出。
fn evict_unaccounted(m: &mut Machine, turn: &str) {
    let seq = joined(m) + 1;
    let epoch = m.relations.conn_epoch;
    let aux = &mut m.relations.aux;
    aux.observed.insert(C.into(), Default::default());
    aux.live_turn_starts.retain(|(thread, _), _| thread != C);
    aux.live_turn_starts.insert(key(turn), (epoch, seq));
    let mut actions = vec![];
    m.observe_turn(C, turn, true, false, &mut actions);
    for i in 1..=crate::relations::MAX_OBSERVED_TURNS {
        m.observe_turn(C, &format!("挤出{i}"), false, false, &mut actions);
    }
    assert!(!m.relations.aux.observed[C].iter().any(|o| o.turn == turn));
}

#[test]
fn 疑似缺口之后绑定即撤销() {
    let (mut m, _) = fixture();
    evict_unaccounted(&mut m, "迟绑轮");
    assert!(suspects(&m).contains(&key("迟绑轮")));
    assert!(final_incomplete(&m));
    bind_to_run(&mut m, "迟绑轮");
    assert!(!final_incomplete(&m));
    sync(&mut m);
    assert!(suspects(&m).is_empty(), "有着落的疑似缺口在同步时撤销");
    assert!(!final_incomplete(&m));
}

#[test]
fn 绑定到其他运行不算本运行的着落() {
    let (mut m, _) = fixture();
    evict_unaccounted(&mut m, "他运行轮");
    bind_to_run(&mut m, "他运行轮");
    m.relations
        .bindings
        .get_mut(&key("他运行轮"))
        .unwrap()
        .run_id = "别的运行".into();
    sync(&mut m);
    assert!(suspects(&m).contains(&key("他运行轮")));
    assert!(final_incomplete(&m));
}

#[test]
fn 疑似缺口回收定稿时未着落才标不完整() {
    for resolve in [false, true] {
        let (mut m, _) = fixture();
        notify(
            &mut m,
            "thread/goal/updated",
            json!({"threadId":P,"goal":{"status":"paused"}}),
        );
        assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
        evict_unaccounted(&mut m, "回收定稿轮");
        assert!(!incomplete(&m));
        if resolve {
            bind_to_run(&mut m, "回收定稿轮");
        }
        let mut actions = vec![];
        m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
        assert!(!incomplete(&m), "留树时暂不定稿，resolve={resolve}");
        m.finalize_unconfirmed_ledger(R);
        assert_eq!(incomplete(&m), !resolve, "resolve={resolve}");
        assert!(suspects(&m).is_empty(), "回收定稿后清空疑似缺口表");
    }
}

#[test]
fn 运行回收删除疑似缺口表() {
    for remove_runtime in [false, true] {
        let (mut m, _) = fixture();
        evict_unaccounted(&mut m, "回收轮");
        assert_eq!(suspects(&m).len(), 1);
        if remove_runtime {
            m.convergences.runs.remove(R);
        }
        let mut actions = vec![];
        m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
        assert!(!m.convergences.ledgers.contains_key(R));
    }
}

#[test]
fn 疑似缺口表满时直接标不完整() {
    use crate::relations::convergence::SUSPECT_GAP_LIMIT;
    let (mut m, _) = fixture();
    for i in 0..SUSPECT_GAP_LIMIT {
        m.convergence_evidence_lost(C, &format!("缺口{i}"), None);
    }
    assert_eq!(suspects(&m).len(), SUSPECT_GAP_LIMIT);
    assert!(!incomplete(&m), "未满不直接置标");
    m.convergence_evidence_lost(C, "缺口0", None);
    assert!(!incomplete(&m), "同一轮重复记不占名额");
    m.convergence_evidence_lost(C, "溢出缺口", None);
    assert!(incomplete(&m), "满了直接置不完整");
    assert_eq!(suspects(&m).len(), SUSPECT_GAP_LIMIT);
}

#[test]
fn 已有着落的轮不占疑似缺口名额() {
    let (mut m, _) = fixture();
    bind_to_run(&mut m, "已绑轮");
    m.convergences
        .ledgers
        .get_mut(R)
        .unwrap()
        .unconfirmed
        .insert(
            key("已登记轮"),
            UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
        );
    m.convergence_evidence_lost(C, "已绑轮", None);
    m.convergence_evidence_lost(C, "已登记轮", None);
    assert!(suspects(&m).is_empty());
}

#[test]
fn 疑似缺口随运行回收删除且不带进同线程的新运行() {
    use super::causal_pairing::{finish, start_run};
    const R2: &str = "第二运行";
    const T2: &str = "第二父轮";
    let (mut m, mut mock) = fixture();
    let actions = apply(&mut m, mock.turn_started(C, "旧运行缺口轮"));
    replies(&mut m, &mock, actions);
    for i in 1..=crate::relations::MAX_OBSERVED_TURNS {
        seed(&mut m, &mut mock, &format!("挤出{i}"));
    }
    assert!(!m.relations.aux.observed[C]
        .iter()
        .any(|o| o.turn == "旧运行缺口轮"));
    let actions = complete(&mut m, &mut mock, C, "旧运行缺口轮", "completed");
    replies(&mut m, &mock, actions);
    m.convergence_sync_facts(R);
    assert!(
        suspects(&m).contains(&key("旧运行缺口轮")),
        "前置：开轮证据被挤出又未绑定未登记，留下未着落的疑似缺口"
    );
    finish(&mut m, &mut mock);
    assert!(
        !m.convergences.ledgers.contains_key(R),
        "运行回收删除账本和疑似缺口表"
    );
    assert!(m
        .convergences
        .ledgers
        .values()
        .all(|l| l.suspect_gaps.is_empty()));
    start_run(&mut m, R2, T2, 2);
    notify(
        &mut m,
        "rawResponseItem/completed",
        json!({"threadId":P,"turnId":T2,"item":{
        "type":"function_call","name":"followup_task","call_id":"新运行跟进",
        "arguments":json!({"target":C,"message":"继续"}).to_string()}}),
    );
    let (a, b) = SubagentMock::v2_activity("interacted", P, T2, "新运行跟进", C);
    apply(&mut m, a);
    apply(&mut m, b);
    let actions = apply(&mut m, mock.turn_started(C, "新运行轮"));
    replies(&mut m, &mock, actions);
    assert!(
        m.relations
            .bindings
            .get(&key("新运行轮"))
            .is_some_and(|b| b.run_id == R2 && b.status == BindingStatus::Bound),
        "前置：C 的新轮归新运行"
    );
    let actions = complete(&mut m, &mut mock, C, "新运行轮", "completed");
    replies(&mut m, &mock, actions);
    m.convergence_sync_facts(R2);
    let ledger = &m.convergences.ledgers[R2];
    assert!(
        ledger.suspect_gaps.is_empty(),
        "新运行不继承旧运行的疑似缺口"
    );
    assert!(
        !ledger
            .unconfirmed_snapshot(R2, &m.relations.bindings)
            .incomplete
    );
}

#[derive(Clone, Copy, Debug)]
enum Exit {
    Summary,
    Deadline,
    Abnormal,
    Stop,
    Reclaim,
}

/// 最后一次汇总快照：覆盖完整、无未确认。
fn last_snapshot(m: &mut Machine) {
    m.runs
        .runs
        .get_mut(R)
        .unwrap()
        .subagent_join
        .as_mut()
        .unwrap()
        .result_coverage = Some(crate::subagent_join::ResultCoverage {
        epoch: 1,
        total: 1,
        available: 1,
        ..Default::default()
    });
}

/// 从真实收尾出口走到运行定案；`snapshot` 时先有完整快照，`gap` 时快照之后才出现真缺口。
fn run_exit(exit: Exit, snapshot: bool, gap: bool) -> (Machine, Vec<Action>) {
    let (mut m, mut mock) = fixture();
    let mut all = vec![];
    let lost = |m: &mut Machine| {
        if gap {
            m.convergence_evidence_lost(C, "快照后缺口", None);
        }
    };
    if !matches!(exit, Exit::Reclaim) {
        let a = complete(&mut m, &mut mock, P, T, "completed");
        all.extend(replies(&mut m, &mock, a));
    }
    if snapshot {
        last_snapshot(&mut m);
    }
    match exit {
        Exit::Summary => {
            for _ in 0..8 {
                let p = &m.convergences.progress[R];
                if p.reading.is_some() || p.retry_at.is_none() {
                    break;
                }
                let a = retry(&mut m);
                all.extend(replies(&mut m, &mock, a));
            }
            assert!(
                m.convergences.progress[R].reading.is_some(),
                "前置：进入汇总"
            );
            lost(&mut m);
            confirm_parent_with_actions(&mut m, &mut all);
            let a = complete(&mut m, &mut mock, P, "汇总轮", "completed");
            all.extend(replies(&mut m, &mock, a));
            assert_eq!(m.runs.runs[R].status, Some(RunStatus::Completed));
        }
        Exit::Deadline => {
            lost(&mut m);
            let token = m.convergences.runs[R].token.clone();
            m.clock.mono_ms = m.convergences.runs[R].deadline_mono_ms;
            m.convergence_timer(TimerKind::ConvergeDeadline { token }, &mut all);
            let a = std::mem::take(&mut all);
            all.extend(replies(&mut m, &mock, a));
            assert!(m.runs.runs[R]
                .subagent_join
                .as_ref()
                .unwrap()
                .terminal_reason
                .is_some());
            // 整树停止确认后由认领释放进入运行回收；账本留到树回收再定稿。
            m.run_released(R, ReleaseKind::StopConfirmed, &mut all);
            all.extend(finish_tree(&mut m));
        }
        Exit::Abnormal => {
            lost(&mut m);
            m.convergence_fail(R, TerminalReason::ParentFailed, &mut all);
            let a = std::mem::take(&mut all);
            all.extend(replies(&mut m, &mock, a));
            assert_eq!(
                m.runs.runs[R]
                    .subagent_join
                    .as_ref()
                    .unwrap()
                    .terminal_reason,
                Some(TerminalReason::ParentFailed)
            );
            m.run_released(R, ReleaseKind::StopConfirmed, &mut all);
            all.extend(finish_tree(&mut m));
        }
        Exit::Stop => {
            lost(&mut m);
            m.convergence_cancel_for_thread(P, ReconcileCancel::Stop, &mut all);
            m.release_with_kind(P, ReleaseKind::StopConfirmed, &mut all);
        }
        Exit::Reclaim => {
            lost(&mut m);
            m.convergences.runs.remove(R);
            m.release_with_kind(P, ReleaseKind::Natural, &mut all);
        }
    }
    assert_eq!(
        m.runs.runs[R].state,
        RunState::Ended,
        "{exit:?}：前置：运行已定案"
    );
    (m, all)
}

/// 用户可见：最后落盘的运行记录 resultCoverage（cxb show/wait --json 读它）和带来源的日志行。
fn visible(actions: &[Action]) -> (Option<bool>, Vec<String>) {
    let coverage = actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::Store(StoreOp::PutRun(r)) if r.run_id == R => Some(
                r.subagent_join
                    .as_ref()
                    .and_then(|j| j.result_coverage.as_ref())
                    .map(|c| c.unconfirmed_incomplete),
            ),
            _ => None,
        })
        .expect("运行记录已落盘");
    let logs = log_lines(actions)
        .into_iter()
        .filter(|l| l.contains("统计不完整"))
        .collect();
    (coverage, logs)
}

fn assert_exit_visible(exit: Exit) {
    for snapshot in [false, true] {
        for gap in [false, true] {
            let ctx = format!("{exit:?} 快照={snapshot} 缺口={gap}");
            let (_, actions) = run_exit(exit, snapshot, gap);
            let (coverage, logs) = visible(&actions);
            assert_eq!(
                coverage,
                snapshot.then_some(gap),
                "{ctx}：终态 resultCoverage.unconfirmedIncomplete"
            );
            assert_eq!(
                logs.len(),
                usize::from(gap),
                "{ctx}：统计不完整日志 {logs:?}"
            );
            for line in &logs {
                assert!(
                    line.contains("attributionUnconfirmed"),
                    "{ctx}：日志类别 {line}"
                );
                assert!(
                    line.contains("\"sourceRole\":\"run\""),
                    "{ctx}：日志来源 {line}"
                );
                assert!(
                    line.contains("\"attribution\":\"unconfirmed\""),
                    "{ctx}：覆盖日志标注 {line}"
                );
            }
        }
    }
}

#[test]
fn 正常汇总后才出现的缺口在终态记录可见() {
    assert_exit_visible(Exit::Summary);
}

#[test]
fn 期限收尾时快照后缺口在终态记录可见() {
    assert_exit_visible(Exit::Deadline);
}

#[test]
fn 异常收尾时快照后缺口在终态记录可见() {
    assert_exit_visible(Exit::Abnormal);
}

#[test]
fn 停止收尾时快照后缺口在终态记录可见() {
    assert_exit_visible(Exit::Stop);
}

#[test]
fn 无收敛运行时的回收缺口在终态记录可见() {
    assert_exit_visible(Exit::Reclaim);
}

#[test]
fn 树回收留存账本时统计不完整只写一次() {
    let (mut m, _) = fixture();
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
    m.convergence_evidence_lost(C, "留存缺口", None);
    let mut actions = vec![];
    m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
    m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
    assert_eq!(
        log_lines(&actions)
            .iter()
            .filter(|l| l.contains("统计不完整"))
            .count(),
        1
    );
}

#[test]
fn 快照已报不完整时回收不重复写日志() {
    let (mut m, _) = fixture();
    last_snapshot(&mut m);
    m.runs
        .runs
        .get_mut(R)
        .unwrap()
        .subagent_join
        .as_mut()
        .unwrap()
        .result_coverage
        .as_mut()
        .unwrap()
        .unconfirmed_incomplete = true;
    m.convergences
        .ledgers
        .get_mut(R)
        .unwrap()
        .mark_incomplete(crate::subagent_join::IncompleteReason::UnresolvedGaps);
    let mut actions = vec![];
    m.on_run_finishing(R, ReleaseKind::Natural, &mut actions);
    assert!(log_lines(&actions)
        .iter()
        .all(|l| !l.contains("统计不完整")));
    assert_eq!(
        m.runs.runs[R].unconfirmed_incomplete,
        Some(crate::subagent_join::IncompleteReason::UnresolvedGaps),
        "旧批次已报时只补记原因"
    );
}

// ─── 关机、树清理期、两表满 ───

/// 用户可见：最后落盘的运行记录里，运行级不完整标记或 resultCoverage 的不完整位。
fn record_incomplete(actions: &[Action]) -> Option<bool> {
    actions.iter().rev().find_map(|a| match a {
        Action::Store(StoreOp::PutRun(r)) if r.run_id == R => {
            let v = serde_json::to_value(r.as_ref()).unwrap();
            let run_level = v
                .get("unconfirmedIncomplete")
                .is_some_and(|f| !f.is_null() && f != &json!(false));
            let coverage = v
                .pointer("/subagentJoin/resultCoverage/unconfirmedIncomplete")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Some(run_level || coverage)
        }
        _ => None,
    })
}

fn incomplete_logs(actions: &[Action]) -> Vec<String> {
    log_lines(actions)
        .into_iter()
        .filter(|l| l.contains("统计不完整"))
        .collect()
}

fn shutdown_exit(snapshot: bool, gap: bool, bound: bool) -> Vec<Action> {
    let (mut m, _) = fixture();
    if snapshot {
        last_snapshot(&mut m);
    }
    if gap {
        m.convergence_evidence_lost(C, "关机缺口", None);
    }
    if bound {
        bind_to_run(&mut m, "关机缺口");
    }
    apply(&mut m, Event::Shutdown)
}

#[test]
fn 首次汇总前关机时缺口在运行记录可见() {
    let actions = shutdown_exit(false, true, false);
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(
        incomplete_logs(&actions).len(),
        1,
        "关闭第一步仍在 Open 阶段，日志写得出"
    );
}

#[test]
fn 有快照后关机时缺口在运行记录可见() {
    let actions = shutdown_exit(true, true, false);
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(
        incomplete_logs(&actions).len(),
        1,
        "关闭第一步仍在 Open 阶段，日志写得出"
    );
}

#[test]
fn 关机时无缺口或缺口已绑定不标不完整() {
    for (snapshot, gap, bound) in [
        (false, false, false),
        (true, false, false),
        (false, true, true),
        (true, true, true),
    ] {
        let actions = shutdown_exit(snapshot, gap, bound);
        assert_ne!(
            record_incomplete(&actions),
            Some(true),
            "快照={snapshot} 缺口={gap} 绑定={bound}"
        );
        assert!(incomplete_logs(&actions).is_empty());
    }
}

/// 树停止已定案、账本留待树回收；清理期间才丢证据，`bound` 时清理期内迟到绑定消疑。
fn tree_cleanup_exit(bound: bool, early: bool) -> Vec<Action> {
    let (mut m, _) = fixture();
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
    if early {
        m.convergence_evidence_lost(C, "清理期缺口", None);
    }
    let mut actions = vec![];
    m.run_released(R, ReleaseKind::StopConfirmed, &mut actions);
    assert_eq!(m.runs.runs[R].state, RunState::Ended, "前置：运行已定案");
    assert!(m.convergences.ledgers.contains_key(R), "前置：账本留存");
    if !early {
        m.convergence_evidence_lost(C, "清理期缺口", None);
    }
    if bound {
        bind_to_run(&mut m, "清理期缺口");
    }
    actions.extend(finish_tree(&mut m));
    actions
}

/// 树回收：撤树操作与留存保护，撤销上下文，下一步末尾回收上下文和账本。
fn finish_tree(m: &mut Machine) -> Vec<Action> {
    m.trees.operations.clear();
    m.trees.aux.work.clear();
    m.trees.aux.lifecycle.clear();
    m.runs.tree_retained.remove(R);
    m.claims.retain(|_, c| c.run_id.as_deref() != Some(R));
    let context = m.relations.contexts.get_mut(R).unwrap();
    context.authority = crate::relations::Authority::Revoked;
    context.cleanup = None;
    let more = notify(
        m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(!m.relations.contexts.contains_key(R), "前置：上下文已回收");
    assert!(!m.convergences.ledgers.contains_key(R), "前置：账本已回收");
    more
}

#[test]
fn 树清理期才丢的证据在树回收时可见() {
    let actions = tree_cleanup_exit(false, false);
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(
        incomplete_logs(&actions).len(),
        1,
        "{:?}",
        log_lines(&actions)
    );
}

#[test]
fn 树清理期迟到绑定消疑不标不完整() {
    let actions = tree_cleanup_exit(true, false);
    assert_ne!(record_incomplete(&actions), Some(true));
    assert!(incomplete_logs(&actions).is_empty());
}

fn reclaim(m: &mut Machine) -> Vec<Action> {
    let mut all = vec![];
    m.convergences.runs.remove(R);
    m.release_with_kind(P, ReleaseKind::Natural, &mut all);
    all
}

#[test]
fn 覆盖表满按原因提示且不误称汇总之后() {
    let (mut m, _) = fixture();
    for i in 0..UNCONFIRMED_LIMIT_FOR_TEST {
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                (C.into(), format!("满{i}")),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
    }
    insert_finished(&mut m, "溢出轮", true, 1);
    sync(&mut m);
    let actions = reclaim(&mut m);
    let logs = incomplete_logs(&actions);
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(logs[0].contains("覆盖表满"), "{logs:?}");
    assert!(logs[0].contains("首次汇总前"), "{logs:?}");
    assert!(!logs[0].contains("最后一次汇总之后"), "{logs:?}");
    assert_eq!(record_incomplete(&actions), Some(true));
}

#[test]
fn 疑似缺口表满按原因提示() {
    use crate::relations::convergence::SUSPECT_GAP_LIMIT;
    let (mut m, _) = fixture();
    for i in 0..=SUSPECT_GAP_LIMIT {
        m.convergence_evidence_lost(C, &format!("缺口{i}"), None);
    }
    let actions = reclaim(&mut m);
    let logs = incomplete_logs(&actions);
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(logs[0].contains("疑似缺口表满"), "{logs:?}");
    assert!(!logs[0].contains("最后一次汇总之后"), "{logs:?}");
}

#[test]
fn 定稿未着落按原因提示() {
    for snapshot in [false, true] {
        let (mut m, _) = fixture();
        if snapshot {
            last_snapshot(&mut m);
        }
        m.convergence_evidence_lost(C, "未着落", None);
        let actions = reclaim(&mut m);
        let logs = incomplete_logs(&actions);
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].contains("定稿时仍有轮未绑定或登记"), "{logs:?}");
        assert_eq!(logs[0].contains("首次汇总前"), !snapshot, "{logs:?}");
        assert_eq!(record_incomplete(&actions), Some(true));
    }
}

const UNCONFIRMED_LIMIT_FOR_TEST: usize = 1024;

// ─── 确定即记运行 ───

#[test]
fn 运行中覆盖表满即写运行记录且整运行只提示一次() {
    let (mut m, _) = fixture();
    for i in 0..UNCONFIRMED_LIMIT_FOR_TEST {
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                (C.into(), format!("满{i}")),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
    }
    insert_finished(&mut m, "溢出轮", true, 1);
    sync(&mut m);
    let mut actions = notify(
        &mut m,
        "thread/tokenUsage/updated",
        json!({"threadId":P,"turnId":T,"tokenUsage":{}}),
    );
    assert_eq!(
        m.runs.runs[R].unconfirmed_incomplete,
        Some(crate::subagent_join::IncompleteReason::CoverageFull),
        "运行中确定即记"
    );
    assert_eq!(m.runs.runs[R].state, RunState::Running, "前置：运行未定案");
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(incomplete_logs(&actions).len(), 1);
    m.convergence_evidence_lost(C, "之后的缺口", None);
    actions.extend(reclaim(&mut m));
    assert_eq!(incomplete_logs(&actions).len(), 1, "后续原因不再提示");
    assert_eq!(
        m.runs.runs[R].unconfirmed_incomplete,
        Some(crate::subagent_join::IncompleteReason::CoverageFull),
        "首次原因不被覆盖"
    );
}

#[test]
fn 新批次合并运行级确定位() {
    use crate::claim::subagent_reconcile::tests::R as BR;
    let (mut m, token) = crate::claim::subagent_reconcile::tests::fixture(1);
    m.runs
        .reconciliation
        .harness
        .as_mut()
        .unwrap()
        .facts
        .get_mut(BR)
        .unwrap()
        .result_refs[0]
        .available = false;
    m.runs.runs.get_mut(BR).unwrap().unconfirmed_incomplete =
        Some(crate::subagent_join::IncompleteReason::SuspectGapsFull);
    let mut actions = vec![];
    let id = m.read_child_results(token.clone(), 1, ResultLimits::default(), &mut actions);
    assert_ne!(id, BatchReadId::DISABLED);
    m.drive_child_results(&mut actions);
    let batch = m.take_child_results(&token).unwrap();
    m.child_results_done(token.clone(), id, batch, &mut actions);
    let coverage = m.runs.runs[BR]
        .subagent_join
        .as_ref()
        .and_then(|j| j.result_coverage.clone())
        .expect("前置：批次已写覆盖");
    assert!(coverage.unconfirmed_incomplete, "确定位不被新批次清掉");
}

#[test]
fn 无运行级标记时新批次照旧() {
    use crate::claim::subagent_reconcile::tests::R as BR;
    let (mut m, token) = crate::claim::subagent_reconcile::tests::fixture(1);
    m.runs
        .reconciliation
        .harness
        .as_mut()
        .unwrap()
        .facts
        .get_mut(BR)
        .unwrap()
        .result_refs[0]
        .available = false;
    let mut actions = vec![];
    let id = m.read_child_results(token.clone(), 1, ResultLimits::default(), &mut actions);
    m.drive_child_results(&mut actions);
    let batch = m.take_child_results(&token).unwrap();
    m.child_results_done(token.clone(), id, batch, &mut actions);
    let coverage = m.runs.runs[BR]
        .subagent_join
        .as_ref()
        .and_then(|j| j.result_coverage.clone())
        .expect("前置：批次已写覆盖");
    assert!(!coverage.unconfirmed_incomplete);
}

#[test]
fn 旧运行记录缺省兼容() {
    let (m, _) = fixture();
    let mut v = serde_json::to_value(&m.runs.runs[R]).unwrap();
    assert!(v.get("unconfirmedIncomplete").is_none(), "缺省不写字段");
    v.as_object_mut().unwrap().remove("unconfirmedIncomplete");
    let back: crate::runs::RunRecord = serde_json::from_value(v).unwrap();
    assert_eq!(back.unconfirmed_incomplete, None);
}

#[test]
fn 定案前缺口留到树回收再判_迟绑不误报() {
    let actions = tree_cleanup_exit(true, true);
    assert_ne!(record_incomplete(&actions), Some(true));
    assert!(incomplete_logs(&actions).is_empty());
    let actions = tree_cleanup_exit(false, true);
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(incomplete_logs(&actions).len(), 1);
}

#[test]
fn 树留存期间关机时缺口在运行记录可见() {
    let (mut m, _) = fixture();
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
    m.convergence_evidence_lost(C, "留树关机缺口", None);
    let actions = apply(&mut m, Event::Shutdown);
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(
        m.runs.runs[R].unconfirmed_incomplete,
        Some(crate::subagent_join::IncompleteReason::UnresolvedGaps)
    );
}

/// 在线观察者（cxb wait 的连接）：收到 broker/run/ended 即返回结果。
fn watch_root(m: &mut Machine) {
    apply(m, Event::Connected { conn: 2 });
    apply(m, Event::Initialized { conn: 2, cxb: true });
    apply(
        m,
        Event::ClientRequest {
            request: ClientRequest {
                conn: 2,
                id: json!(90),
                method: "broker/threads/watch".into(),
                params: Some(json!({"threadId":P})),
            },
            run_id: None,
            notify: None,
        },
    );
}

fn online(actions: &[Action], method: &str) -> Vec<serde_json::Value> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send { conn: 2, message } if message["method"] == method => {
                Some(message["params"].clone())
            }
            _ => None,
        })
        .collect()
}

/// 在线结束通知所带运行的运行级不完整原因（缺省为 null）。
fn ended_incomplete(actions: &[Action]) -> serde_json::Value {
    let ended: Vec<_> = online(actions, "broker/run/ended")
        .into_iter()
        .filter(|p| p["run"]["runId"] == R)
        .collect();
    assert_eq!(ended.len(), 1, "前置：结束通知发给在线观察者一次");
    ended[0]["run"]["unconfirmedIncomplete"].clone()
}

/// 定案与树回收同一步：结束通知与上下文回收在同一步末尾。`bound` 时缺口已着落。
fn same_step_tree_exit(bound: bool) -> Vec<Action> {
    let (mut m, _) = fixture();
    watch_root(&mut m);
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
    m.convergence_evidence_lost(C, "同步缺口", None);
    if bound {
        bind_to_run(&mut m, "同步缺口");
    }
    let mut actions = vec![];
    m.run_released(R, ReleaseKind::StopConfirmed, &mut actions);
    actions.extend(finish_tree(&mut m));
    actions
}

#[test]
fn 定案与树回收同一步时在线结束通知带不完整() {
    let actions = same_step_tree_exit(false);
    assert_eq!(record_incomplete(&actions), Some(true), "前置：记录侧已关");
    assert_eq!(ended_incomplete(&actions), json!("unresolvedGaps"));
}

#[test]
fn 定案与树回收同一步时缺口已着落结束通知不带不完整() {
    let actions = same_step_tree_exit(true);
    assert_eq!(ended_incomplete(&actions), serde_json::Value::Null);
    assert!(incomplete_logs(&actions).is_empty());
}

#[test]
fn 运行中覆盖表满时在线运行更新带原因() {
    let (mut m, _) = fixture();
    watch_root(&mut m);
    for i in 0..UNCONFIRMED_LIMIT_FOR_TEST {
        m.convergences
            .ledgers
            .get_mut(R)
            .unwrap()
            .unconfirmed
            .insert(
                (C.into(), format!("满{i}")),
                UnconfirmedTurn::new(P.into(), ActivityResultStatus::Completed),
            );
    }
    insert_finished(&mut m, "溢出轮", true, 1);
    sync(&mut m);
    let actions = notify(
        &mut m,
        "thread/tokenUsage/updated",
        json!({"threadId":P,"turnId":T,"tokenUsage":{}}),
    );
    let updates: Vec<_> = online(&actions, "broker/run/updated")
        .into_iter()
        .filter(|p| p["runId"] == R)
        .collect();
    assert!(
        updates
            .iter()
            .any(|p| p["unconfirmedIncomplete"] == json!("coverageFull")),
        "{updates:?}"
    );
}

// ─── 证据到期中途回收 ───

/// 证据到期处理中途调 `prune_contexts` 回收上下文，此时仍有轮未着落。`bound` 时缺口已着落。
fn expire_reclaim_exit(bound: bool) -> Vec<Action> {
    let (mut m, _) = fixture();
    watch_root(&mut m);
    notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    );
    assert!(m.tree_for_run(R).is_some(), "前置：账本留待树回收");
    m.convergence_evidence_lost(C, "到期缺口", None);
    if bound {
        bind_to_run(&mut m, "到期缺口");
    }
    let mut actions = vec![];
    m.run_released(R, ReleaseKind::StopConfirmed, &mut actions);
    m.trees.operations.clear();
    m.trees.aux.work.clear();
    m.trees.aux.lifecycle.clear();
    m.runs.tree_retained.remove(R);
    m.claims.retain(|_, c| c.run_id.as_deref() != Some(R));
    let context = m.relations.contexts.get_mut(R).unwrap();
    context.authority = crate::relations::Authority::Revoked;
    context.cleanup = None;
    m.facts_expire(&mut actions);
    assert!(
        !m.relations.contexts.contains_key(R),
        "前置：上下文在证据到期处理中回收"
    );
    actions.extend(notify(
        &mut m,
        "thread/goal/updated",
        json!({"threadId":P,"goal":{"status":"paused"}}),
    ));
    actions
}

#[test]
fn 证据到期中途回收时仍有未着落轮在线结果与记录带不完整() {
    let actions = expire_reclaim_exit(false);
    assert_eq!(record_incomplete(&actions), Some(true));
    assert_eq!(ended_incomplete(&actions), json!("unresolvedGaps"));
}

#[test]
fn 证据到期中途回收时缺口已着落不带不完整() {
    let actions = expire_reclaim_exit(true);
    assert_eq!(ended_incomplete(&actions), serde_json::Value::Null);
    assert!(incomplete_logs(&actions).is_empty());
}

// ─── broker 作唯一权威来源：结论单调且随每种运行载荷送达 ─────────────

fn read_batch(m: &mut Machine, token: &ConvergeToken, open_gap: bool) -> ReconcileBatch {
    use crate::claim::subagent_reconcile::tests::R as BR;
    let facts = m
        .runs
        .reconciliation
        .harness
        .as_mut()
        .unwrap()
        .facts
        .get_mut(BR)
        .unwrap();
    facts.result_refs[0].available = false;
    facts.unconfirmed.incomplete = open_gap;
    let mut actions = vec![];
    let id = m.read_child_results(token.clone(), 1, ResultLimits::default(), &mut actions);
    assert_ne!(id, BatchReadId::DISABLED);
    m.drive_child_results(&mut actions);
    let batch = m.take_child_results(token).unwrap();
    m.child_results_done(token.clone(), id, batch.clone(), &mut vec![]);
    batch
}

fn stored_bit(m: &Machine, run: &str) -> Option<bool> {
    m.runs.runs[run]
        .subagent_join
        .as_ref()
        .and_then(|j| j.result_coverage.as_ref())
        .map(|c| c.unconfirmed_incomplete)
}

#[test]
fn 批次不完整位一经置上之后的批次不回落() {
    use crate::claim::subagent_reconcile::tests::R as BR;
    for first in [true, false] {
        let (mut m, token) = crate::claim::subagent_reconcile::tests::fixture(1);
        let batch = read_batch(&mut m, &token, first);
        assert_eq!(
            batch.coverage.unconfirmed_incomplete, first,
            "first={first}：首批"
        );
        assert_eq!(stored_bit(&m, BR), Some(first), "first={first}：首批记录");
        // 缺口着落后的下一批：交给父轮汇总的批次与运行记录同值，不回落。
        let batch = read_batch(&mut m, &token, false);
        assert_eq!(
            (
                batch.coverage.unconfirmed_incomplete,
                batch.unconfirmed.incomplete
            ),
            (first, first),
            "first={first}：下一批"
        );
        assert_eq!(
            batch.input.contains("\"unconfirmedIncomplete\":true"),
            first,
            "first={first}：父轮汇总文本"
        );
        assert!(
            evidence::valid_batch(&batch, &ResultLimits::default()),
            "first={first}：批次自洽"
        );
        assert_eq!(
            stored_bit(&m, BR),
            Some(first),
            "first={first}：缺口着落后的下一批"
        );
    }
}

/// 收敛变更、成员变更、运行更新、watch 快照四种载荷（发给扩展连接 1）。
fn payloads(m: &mut Machine) -> Vec<(String, serde_json::Value)> {
    let mut actions = vec![];
    m.notify_convergence_changed(R, &mut actions);
    m.notify_child_changed(R, C, &mut actions);
    m.notify_run_diagnostic_snapshot(R, &[1], None, &mut actions);
    let mut sent: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Send { conn: 1, message } => Some((
                message["method"].as_str().unwrap_or_default().to_owned(),
                message["params"].clone(),
            )),
            _ => None,
        })
        .collect();
    sent.push((
        "watch".into(),
        m.child_watch_snapshot(P, Some(R), json!({})),
    ));
    sent
}

#[test]
fn 每种运行载荷都带当前不完整结论且完整时不加字段() {
    for source in ["运行级原因", "仅批次位", "完整"] {
        let (mut m, _) = fixture();
        last_snapshot(&mut m);
        match source {
            "运行级原因" => {
                m.convergences
                    .ledgers
                    .get_mut(R)
                    .unwrap()
                    .mark_incomplete(crate::subagent_join::IncompleteReason::CoverageFull);
                m.publish_unconfirmed_incomplete(R, &mut vec![]);
            }
            "仅批次位" => {
                m.runs
                    .runs
                    .get_mut(R)
                    .unwrap()
                    .subagent_join
                    .as_mut()
                    .unwrap()
                    .result_coverage
                    .as_mut()
                    .unwrap()
                    .unconfirmed_incomplete = true;
            }
            _ => {}
        }
        let sent = payloads(&mut m);
        let methods: Vec<_> = sent.iter().map(|(method, _)| method.as_str()).collect();
        assert_eq!(
            methods,
            [
                "broker/run/convergenceChanged",
                "broker/run/childChanged",
                "broker/run/updated",
                "watch"
            ],
            "{source}：前置"
        );
        for (method, params) in &sent {
            let ctx = format!("{source} {method}");
            let reason = params
                .get("unconfirmedIncomplete")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            if source == "完整" {
                assert!(params.get("coverageIncomplete").is_none(), "{ctx}");
                if method != "broker/run/updated" {
                    assert!(params.get("unconfirmedIncomplete").is_none(), "{ctx}");
                }
                assert_eq!(reason, serde_json::Value::Null, "{ctx}");
            } else {
                assert_eq!(params["coverageIncomplete"], json!(true), "{ctx}");
                let want = if source == "运行级原因" {
                    json!("coverageFull")
                } else {
                    serde_json::Value::Null
                };
                assert_eq!(reason, want, "{ctx}");
            }
        }
    }
}

#[test]
fn watch_快照只取本线程的运行_跨线程_run_id_不带别的运行的结论() {
    for incomplete in [true, false] {
        let (mut m, _) = fixture();
        last_snapshot(&mut m);
        if incomplete {
            m.convergences
                .ledgers
                .get_mut(R)
                .unwrap()
                .mark_incomplete(crate::subagent_join::IncompleteReason::CoverageFull);
            m.publish_unconfirmed_incomplete(R, &mut vec![]);
        }
        let own = m.child_watch_snapshot(P, Some(R), json!({}));
        assert_eq!(
            own.get("coverageIncomplete").is_some(),
            incomplete,
            "{incomplete}：前置，本线程"
        );
        let other = m.child_watch_snapshot("别的线程", Some(R), json!({"run": null}));
        assert!(other.get("coverageIncomplete").is_none(), "{incomplete}");
        assert!(other.get("unconfirmedIncomplete").is_none(), "{incomplete}");
        assert_eq!(
            other["children"]["runId"],
            serde_json::Value::Null,
            "{incomplete}"
        );
    }
}

#[test]
fn 在线运行摘要带当前结论且完整时不加字段() {
    for source in ["运行级原因", "仅批次位", "完整"] {
        let (mut m, _) = fixture();
        last_snapshot(&mut m);
        let record = m.runs.runs.get_mut(R).unwrap();
        match source {
            "运行级原因" => {
                record.unconfirmed_incomplete =
                    Some(crate::subagent_join::IncompleteReason::CoverageFull)
            }
            "仅批次位" => {
                record
                    .subagent_join
                    .as_mut()
                    .unwrap()
                    .result_coverage
                    .as_mut()
                    .unwrap()
                    .unconfirmed_incomplete = true
            }
            _ => {}
        }
        let summary = serde_json::to_value(m.runs.runs[R].model_summary()).unwrap();
        let want = match source {
            "运行级原因" => (Some(json!("coverageFull")), Some(json!(true))),
            "仅批次位" => (None, Some(json!(true))),
            _ => (None, None),
        };
        assert_eq!(
            (
                summary.get("unconfirmedIncomplete").cloned(),
                summary.get("coverageIncomplete").cloned()
            ),
            want,
            "{source}"
        );
    }
}

#[test]
fn 同一运行跨多批不回退且不串到同线程的别的运行() {
    use crate::claim::subagent_reconcile::tests::R as BR;
    let (mut m, token) = crate::claim::subagent_reconcile::tests::fixture(1);
    assert!(
        read_batch(&mut m, &token, true)
            .coverage
            .unconfirmed_incomplete,
        "前置：首批"
    );
    for round in 1..=3 {
        let batch = read_batch(&mut m, &token, false);
        assert!(
            batch.coverage.unconfirmed_incomplete && batch.unconfirmed.incomplete,
            "第 {round} 批"
        );
        assert_eq!(stored_bit(&m, BR), Some(true), "第 {round} 批：记录");
        assert_eq!(
            m.coverage_fields(BR).get("coverageIncomplete"),
            Some(&json!(true)),
            "第 {round} 批：载荷"
        );
    }
    let mut other = m.runs.runs[BR].clone();
    other.run_id = "run-other".into();
    other.unconfirmed_incomplete = None;
    if let Some(c) = other
        .subagent_join
        .as_mut()
        .and_then(|j| j.result_coverage.as_mut())
    {
        c.unconfirmed_incomplete = false;
    }
    let thread = other.thread_id.clone();
    m.runs.runs.insert("run-other".into(), other);
    assert!(m.coverage_fields("run-other").is_empty(), "别的运行：载荷");
    let snapshot = m.child_watch_snapshot(&thread, Some("run-other"), json!({}));
    assert!(
        snapshot.get("coverageIncomplete").is_none(),
        "别的运行：快照"
    );
    assert!(
        snapshot.get("unconfirmedIncomplete").is_none(),
        "别的运行：快照原因"
    );
    assert!(
        !m.runs.runs["run-other"].model_summary().coverage_incomplete,
        "别的运行：在线摘要"
    );
}
