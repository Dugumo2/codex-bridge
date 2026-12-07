//! 归属未确认覆盖：登记、排除、升级、批次披露、证据缺口和补日志。
use super::causal_pairing::{base, C};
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
    assert!(log_lines(&actions).iter().all(|l| !l.contains("记录缺口")));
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
    assert!(incomplete(&m));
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
    assert!(incomplete(&m));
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
        assert_eq!(incomplete(&m), protection == 0, "protection={protection}");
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
    assert!(incomplete(&m));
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
    assert!(!incomplete(&m), "正常成功路径不得置不完整");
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
    assert!(!incomplete(&m), "入册前的轮不属于覆盖范围");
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
    assert!(!incomplete(&m), "入册前的轮不属于覆盖范围");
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
    assert!(!incomplete(&m), "换代后入册的成员不承担旧代证据缺口");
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
