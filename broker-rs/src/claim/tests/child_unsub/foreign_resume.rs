//! 别人发的恢复不代表关系层自己的挂回：没成就核实后自己挂回，成了也要看恢复的是哪个线程。
use super::*;

const STALE: &str = "cannot resume running thread 子线程 with stale path";

fn failed() -> Result<Value, Value> {
    Err(json!({"code":-32600,"message":STALE}))
}

fn resume_child(m: &mut Machine, conn: u64, id: u64) -> RequestContext {
    apply(m, Event::Connected { conn });
    let params = json!({"threadId":C});
    let a = apply(m, client(request(conn, id, "thread/resume", params)));
    rpc(&a, "thread/resume", C)
}

/// 父线程开工，父恢复先成功，只差子线程。
fn parent_waiting(m: &mut Machine, id: u64) -> Vec<Action> {
    let a = start_again(m, &format!("等子线程{id}"), id);
    let parent = rpc(&a, "thread/resume", P);
    let after = reply(m, &parent, Ok(json!({"thread":{"id":P}})));
    assert!(!has_rpc(&after, "turn/start", P), "还在等子线程");
    a
}

fn errors_to(actions: &[Action], conn: u64) -> usize {
    sends(actions)
        .iter()
        .filter(|(to, message)| *to == conn && message.get("error").is_some())
        .count()
}

fn timed_out(context: &RequestContext) -> Event {
    Event::TimedOut {
        context: context.clone(),
        tag: 900,
        deadline: std::time::Instant::now(),
        error: json!({"message":"超时"}),
    }
}

/// 核实到子线程仍加载后，由关系层自己挂回。
fn own_reattach(m: &mut Machine, actions: &[Action]) -> RequestContext {
    let a = loaded(m, actions);
    let own = rpc(&a, "thread/resume", C);
    assert!(matches!(own.operation, Operation::ChildSubscription { .. }));
    own
}

#[test]
fn 别的客户端恢复失败_父线程照常开工() {
    for before in ["已订阅", "前一次在途", "关系层挂回过", "没人恢复过"] {
        for lost in [false, true] {
            let (mut m, _) = released();
            let mut first = None;
            match before {
                "已订阅" => {
                    let resume = resume_child(&mut m, 2, 70);
                    resume_ok(&mut m, &resume);
                }
                "前一次在途" => first = Some(resume_child(&mut m, 2, 70)),
                "关系层挂回过" => {
                    let a = parent_waiting(&mut m, 60);
                    let own = own_reattach(&mut m, &a);
                    let start = rpc(&resume_ok(&mut m, &own), "turn/start", P);
                    reply(&mut m, &start, Ok(json!({"turn":{"id":"前一轮"}})));
                    let done = json!({"threadId":P,"turn":{"id":"前一轮","status":"completed"}});
                    apply(&mut m, notify("turn/completed", done));
                    assert!(!m.claims.contains_key(P));
                }
                _ => {}
            }
            let second = resume_child(&mut m, 3, 71);
            let start = start_again(&mut m, "等子线程", 72);
            if let Some(parent) = start.iter().find_map(|a| match a {
                Action::Request(c) if c.method == "thread/resume" => Some(c.clone()),
                _ => None,
            }) {
                reply(&mut m, &parent, Ok(json!({"thread":{"id":P}})));
            }
            if let Some(first) = first {
                resume_ok(&mut m, &first);
            }
            let a = if lost {
                apply(&mut m, timed_out(&second))
            } else {
                reply(&mut m, &second, failed())
            };
            assert_eq!(errors_to(&a, 1), 0, "{before} 超时={lost}");
            assert!(m.claims.contains_key(P), "{before} 超时={lost}");
            let own = own_reattach(&mut m, &a);
            let a = resume_ok(&mut m, &own);
            assert!(has_rpc(&a, "turn/start", P), "{before} 超时={lost}");
            assert!(m.relations.attachments[C].valid);
        }
    }
}

/// 恢复到一半失败时，上游可能已建好运行时，却没订阅、也没登记状态，读出来仍是没加载。
#[test]
fn 恢复到一半失败后读出没加载_以运行时表为准() {
    for order in ["一直在等", "超时", "等待期间又退订", "失败后才开工"] {
        for running in [false, true] {
            let (mut m, _) = released();
            let resume = resume_child(&mut m, 2, 70);
            if order != "失败后才开工" {
                parent_waiting(&mut m, 71);
            }
            let mut a = if order == "超时" {
                apply(&mut m, timed_out(&resume))
            } else {
                reply(&mut m, &resume, failed())
            };
            if matches!(order, "等待期间又退订" | "失败后才开工") {
                let params = json!({"threadId":C});
                a = apply(&mut m, client(request(2, 72, "thread/unsubscribe", params)));
                let unsubscribe = rpc(&a, "thread/unsubscribe", C);
                a = reply(&mut m, &unsubscribe, Ok(json!({"status":"notSubscribed"})));
            }
            if order == "失败后才开工" {
                a = parent_waiting(&mut m, 73);
            }
            let a = reply(&mut m, &rpc(&a, "thread/read", C), not_loaded());
            assert!(!has_rpc(&a, "turn/start", P), "{order}");
            let listed: &[&str] = if running { &[P, C] } else { &[P] };
            let a = runtime_list(&mut m, &a, listed);
            if running {
                assert!(!has_rpc(&a, "turn/start", P), "{order}");
                let own = rpc(&a, "thread/resume", C);
                assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
            } else {
                assert!(has_rpc(&a, "turn/start", P), "{order}");
                assert!(!has_rpc(&a, "thread/resume", C), "不必重新加载");
                assert!(!m.relations.aux.released.contains_key(C));
            }
        }
    }
}

#[test]
fn 运行时表查不成或不完整_本次开工失败() {
    let partial = Ok(json!({"data":[P],"nextCursor":"还有"}));
    // 这句只有 thread/read 说了才作准。
    let read_only = Err(json!({"code":-32600,"message":format!("thread not loaded: {C}")}));
    for result in [failed(), Ok(json!({})), partial, read_only] {
        let (mut m, _) = released();
        let a = parent_waiting(&mut m, 71);
        let a = reply(&mut m, &rpc(&a, "thread/read", C), not_loaded());
        let a = reply(&mut m, &loaded_list(&a), result);
        assert_eq!(errors_to(&a, 1), 1);
        assert!(!has_rpc(&a, "turn/start", P));
        assert!(!m.claims.contains_key(P));
        assert!(m.relations.aux.released.contains_key(C), "没查清就保留责任");
    }
}

#[test]
fn 查运行时表期间子线程有动静或换了操作_旧结果作废() {
    for event in ["有动静", "又恢复"] {
        let (mut m, _) = released();
        let a = parent_waiting(&mut m, 71);
        let a = reply(&mut m, &rpc(&a, "thread/read", C), not_loaded());
        let resume = if event == "有动静" {
            let turn = json!({"threadId":C,"turn":{"id":"新轮","status":"inProgress"}});
            apply(&mut m, notify("turn/started", turn));
            None
        } else {
            Some(resume_child(&mut m, 2, 72))
        };
        let a = runtime_list(&mut m, &a, &[P]);
        assert!(!has_rpc(&a, "turn/start", P), "{event}");
        assert!(m.relations.aux.released.contains_key(C), "{event}");
        match resume {
            Some(resume) => assert!(has_rpc(&resume_ok(&mut m, &resume), "turn/start", P)),
            None => assert!(has_rpc(&a, "thread/read", C), "重新核实"),
        }
    }
}

#[test]
fn 别的客户端恢复失败后核实线程已不存在_父线程直接开工() {
    let (mut m, _) = released();
    let resume = resume_child(&mut m, 2, 70);
    parent_waiting(&mut m, 71);
    let a = reply(&mut m, &resume, failed());
    let gone = Err(json!({"code":-32600,"message":format!("thread not loaded: {C}")}));
    let a = reply(&mut m, &rpc(&a, "thread/read", C), gone);
    assert!(has_rpc(&a, "turn/start", P));
    assert!(!has_rpc(&a, "thread/resume", C));
}

/// 旧运行时的关闭通知晚到，新的恢复又失败在半途；读出来没加载，但没人在等。
#[test]
fn 没人等待时读出没加载_运行时表里没有才清除责任() {
    for answer in ["没有", "有", "查不成"] {
        let (mut m, _) = released();
        let resume = resume_child(&mut m, 2, 70);
        let a = apply(&mut m, notify("thread/closed", json!({"threadId":C})));
        let read = rpc(&a, "thread/read", C);
        reply(&mut m, &resume, failed());
        let a = reply(&mut m, &read, not_loaded());
        let list = loaded_list(&a);
        let result = match answer {
            "没有" => Ok(json!({"data":[P],"nextCursor":null})),
            "有" => Ok(json!({"data":[P, C],"nextCursor":null})),
            _ => failed(),
        };
        let a = reply(&mut m, &list, result);
        assert!(!has_rpc(&a, "thread/resume", C), "没人等就不挂回");
        let kept = m.relations.aux.released.contains_key(C);
        assert_eq!(kept, answer != "没有", "{answer}");
        if kept {
            let a = parent_waiting(&mut m, 71);
            let own = own_reattach(&mut m, &a);
            assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
        }
    }
}

#[test]
fn 核实途中等待到期_之后开工仍要核实() {
    let (mut m, _) = released();
    let resume = resume_child(&mut m, 2, 70);
    parent_waiting(&mut m, 71);
    let a = reply(&mut m, &resume, failed());
    let read = rpc(&a, "thread/read", C);
    let (token, kind) = (Machine::relation_token(), barrier_timer(&m));
    apply(&mut m, Event::Timer { token, kind });
    assert!(!m.claims.contains_key(P));
    let a = reply(&mut m, &read, not_loaded());
    runtime_list(&mut m, &a, &[P, C]);
    let a = start_again(&mut m, "再次开工", 72);
    assert!(!has_rpc(&a, "turn/start", P));
    let own = own_reattach(&mut m, &a);
    assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
}

#[test]
fn 已挂好的子线程归档后没定论_恢复归档后先恢复再开工() {
    for list in ["查不成", "还没回"] {
        let (mut m, _) = released();
        let resume = resume_child(&mut m, 2, 70);
        resume_ok(&mut m, &resume);
        assert!(m.records[C].subscribed && m.relations.attachments[C].valid);
        let a = apply(&mut m, notify("thread/archived", json!({"threadId":C})));
        let a = reply(&mut m, &rpc(&a, "thread/read", C), not_loaded());
        let query = loaded_list(&a);
        if list == "查不成" {
            reply(&mut m, &query, failed());
        }
        // 记录还留着，但订阅不再作准；客户端仍算在使用。
        let result = m.relations.aux.released[C].result;
        assert_eq!(format!("{result:?}"), "Unknown");
        assert!(!m.records[C].subscribed && !m.relations.attachments[C].valid);
        assert!(m.records[C].clients.contains(&2));
        apply(&mut m, notify("thread/unarchived", json!({"threadId":C})));
        let own = start_child(&mut m, 71);
        let a = resume_ok(&mut m, &own);
        assert!(has_rpc(&a, "turn/start", C), "{list}");
        assert!(m.relations.aux.child_barriers.is_empty());
    }
}

#[test]
fn 审批恢复失败不连累等待的父线程() {
    let (mut m, _) = released();
    let a = parent_waiting(&mut m, 71);
    let mut context = own_reattach(&mut m, &a);
    // 审批恢复排在关系层挂回之后，成为最后一次操作。
    context.operation = Operation::Inbox(crate::inbox::InboxRpc::GuardianResumeFor {
        op: 9,
        thread_id: C.into(),
    });
    m.child_register_subscription(&context, &mut Vec::new());
    let a = reply(&mut m, &context, failed());
    assert_eq!(errors_to(&a, 1), 0);
    let own = own_reattach(&mut m, &a);
    assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
}

#[test]
fn 客户端反复恢复失败_到期仍会结束等待() {
    let (mut m, _) = released();
    let mut resume = resume_child(&mut m, 2, 70);
    parent_waiting(&mut m, 71);
    for id in 80..90 {
        let a = reply(&mut m, &resume, failed());
        let read = rpc(&a, "thread/read", C);
        // 核实还没回来，客户端又恢复一次。
        resume = resume_child(&mut m, 2, id);
        let a = reply(
            &mut m,
            &read,
            Ok(json!({"thread":{"id":C,"status":{"type":"idle"}}})),
        );
        assert!(!has_rpc(&a, "thread/resume", C), "旧核实已作废");
    }
    let kind = barrier_timer(&m);
    let a = apply(
        &mut m,
        Event::Timer {
            token: Machine::relation_token(),
            kind,
        },
    );
    assert_eq!(errors_to(&a, 1), 1);
    assert!(!has_rpc(&a, "turn/start", P));
    assert!(!m.claims.contains_key(P));
    assert!(m.stream_slots.is_empty());
}

fn child_overrides(m: &mut Machine) {
    m.runs.ensure_thread(C, 1, 1);
    let overrides = json!({"config":{"bad.key":true,"keep.key":7}});
    let params = json!({"threadId":C,"overrides":overrides});
    let set = request(1, 50, "broker/threads/resumeOverrides", params);
    let a = apply(m, client(set));
    assert_eq!(errors_to(&a, 1), 0, "{a:?}");
}

#[test]
fn 子线程自己开工时恢复报未知配置项_去掉该项重试后开工() {
    let (mut m, _) = released();
    child_overrides(&mut m);
    let barrier = start_child(&mut m, 51);
    assert_eq!(barrier.params.as_ref().unwrap()["config"]["bad.key"], true);
    let unknown = "failed to load configuration: unknown configuration field `bad.key` in -c/--config override";
    let error = Err(json!({"code":-32600,"message":unknown}));
    let a = reply(&mut m, &barrier, error);
    assert_eq!(errors_to(&a, 1), 0);
    let retry = rpc(&a, "thread/resume", C);
    assert_eq!(
        retry.params.as_ref().unwrap()["config"],
        json!({"keep.key":7})
    );
    let a = resume_ok(&mut m, &retry);
    let turns = a
        .iter()
        .filter(|a| matches!(a, Action::Request(c) if c.method == "turn/start"));
    assert_eq!(turns.count(), 1);
}

fn start_child(m: &mut Machine, id: u64) -> RequestContext {
    let params = json!({"threadId":C,"input":[]});
    let a = apply(m, client(request(1, id, "turn/start", params)));
    rpc(&a, "thread/resume", C)
}

/// 上游可能已建好运行时却没订阅，这时核实也说没加载，不能凭核实放行。
#[test]
fn 子线程自己开工时恢复最终失败_报错并让出名额() {
    for retried in [false, true] {
        let (mut m, _) = released();
        child_overrides(&mut m);
        let mut barrier = start_child(&mut m, 51);
        if retried {
            let unknown = "failed to load configuration: unknown configuration field `bad.key` in -c/--config override";
            let error = Err(json!({"code":-32600,"message":unknown}));
            let a = reply(&mut m, &barrier, error);
            barrier = rpc(&a, "thread/resume", C);
        }
        let a = reply(&mut m, &barrier, failed());
        assert_eq!(errors_to(&a, 1), 1, "重试过={retried}");
        assert!(!has_rpc(&a, "turn/start", C));
        assert!(!m.claims.contains_key(C));
        assert!(m.stream_slots.is_empty());
        assert!(m.relations.aux.child_barriers.is_empty());
        let gone = Ok(json!({"thread":{"id":C,"status":{"type":"notLoaded"}}}));
        let a = reply(&mut m, &rpc(&a, "thread/read", C), gone);
        assert!(!has_rpc(&a, "turn/start", C), "核实回来也不再开工");
    }
}

#[test]
fn 子线程自己开工时恢复失败_不连累等同一子线程的父线程() {
    let (mut m, _) = released();
    let barrier = start_child(&mut m, 51);
    parent_waiting(&mut m, 71);
    let a = reply(&mut m, &barrier, failed());
    assert_eq!(errors_to(&a, 1), 1, "只有子线程自己的开工报错");
    assert!(!m.claims.contains_key(C));
    let own = own_reattach(&mut m, &a);
    assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
}

const G: &str = "另一个子线程";

/// 两个子线程都已退订。
fn two_released() -> Machine {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生1", CT);
    spawn(&mut m, &mut mock, P, T, G, "派生2", "另一轮");
    apply(&mut m, mock.turn_completed(C, CT, "completed"));
    apply(&mut m, mock.turn_completed(G, "另一轮", "completed"));
    let a = release_root(&mut m);
    for thread in [P, C, G] {
        let context = rpc(&a, "thread/unsubscribe", thread);
        reply(&mut m, &context, Ok(json!({"status":"unsubscribed"})));
    }
    m
}

/// 核实仍加载并挂回。
fn reattach(m: &mut Machine, actions: &[Action], thread: &str) -> Vec<Action> {
    let idle = Ok(json!({"thread":{"id":thread,"status":{"type":"idle"}}}));
    let a = reply(m, &rpc(actions, "thread/read", thread), idle.clone());
    reply(m, &rpc(&a, "thread/resume", thread), idle)
}

/// 连接 2 退订子线程并得到确认。
fn unsubscribe_child(m: &mut Machine, id: u64) -> Vec<Action> {
    apply(m, Event::Connected { conn: 2 });
    let params = json!({"threadId":C});
    let a = apply(m, client(request(2, id, "thread/unsubscribe", params)));
    let context = rpc(&a, "thread/unsubscribe", C);
    reply(m, &context, Ok(json!({"status":"unsubscribed"})))
}

fn barrier_timers(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter(|a| {
            matches!(
                a,
                Action::Schedule {
                    kind: TimerKind::ChildBarrier { .. },
                    ..
                }
            )
        })
        .count()
}

#[test]
fn 等别的子线程期间已挂回的又被退订_重新挂回才开工() {
    let mut m = two_released();
    let start = start_again(&mut m, "等两个", 60);
    let parent = rpc(&start, "thread/resume", P);
    reply(&mut m, &parent, Ok(json!({"thread":{"id":P}})));
    reattach(&mut m, &start, C);
    let a = unsubscribe_child(&mut m, 61);
    assert!(!has_rpc(&a, "turn/start", P));
    let a = reattach(&mut m, &start, G);
    assert!(!has_rpc(&a, "turn/start", P), "已挂回的又没了");
    assert_eq!(barrier_timers(&a), 0, "期限不重新起算");
    let a = reattach(&mut m, &a, C);
    assert!(has_rpc(&a, "turn/start", P));
    assert!(m.relations.aux.child_barriers.is_empty());
}

#[test]
fn 子线程都挂回后等父线程恢复期间又被退订_重新挂回才开工() {
    let (mut m, _) = released();
    let start = start_again(&mut m, "等父线程", 60);
    reattach(&mut m, &start, C);
    assert!(m.relations.aux.child_barriers.is_empty());
    unsubscribe_child(&mut m, 61);
    let parent = rpc(&start, "thread/resume", P);
    let a = reply(&mut m, &parent, Ok(json!({"thread":{"id":P}})));
    assert!(!has_rpc(&a, "turn/start", P));
    let a = reattach(&mut m, &a, C);
    assert!(has_rpc(&a, "turn/start", P));
}

#[test]
fn 开工线程自己的退订还没回包_等结果出来再开工() {
    let (mut m, _) = released();
    let barrier = start_child(&mut m, 60);
    apply(&mut m, Event::Connected { conn: 2 });
    let later = resume_child(&mut m, 2, 61);
    let a = resume_ok(&mut m, &barrier);
    assert!(!has_rpc(&a, "turn/start", C), "还在等后发的恢复");
    let a = apply(
        &mut m,
        client(request(2, 62, "thread/unsubscribe", json!({"threadId":C}))),
    );
    let dropped = rpc(&a, "thread/unsubscribe", C);
    let a = resume_ok(&mut m, &later);
    assert!(!has_rpc(&a, "turn/start", C));
    let a = reply(&mut m, &dropped, Ok(json!({"status":"unsubscribed"})));
    assert!(!has_rpc(&a, "turn/start", C));
    let a = loaded(&mut m, &a);
    let a = resume_ok(&mut m, &rpc(&a, "thread/resume", C));
    assert!(!has_rpc(&a, "turn/start", C), "普通订阅也要补回来");
    let a = resume_ok(&mut m, &rpc(&a, "thread/resume", C));
    assert!(has_rpc(&a, "turn/start", C));
}

#[test]
fn 等待期间反复被退订_到期仍会结束() {
    let mut m = two_released();
    let start = start_again(&mut m, "等两个", 60);
    let parent = rpc(&start, "thread/resume", P);
    reply(&mut m, &parent, Ok(json!({"thread":{"id":P}})));
    reattach(&mut m, &start, C);
    unsubscribe_child(&mut m, 61);
    reattach(&mut m, &start, G);
    let kind = barrier_timer(&m);
    let a = apply(
        &mut m,
        Event::Timer {
            token: Machine::relation_token(),
            kind,
        },
    );
    assert_eq!(errors_to(&a, 1), 1);
    assert!(!m.claims.contains_key(P));
    assert!(m.stream_slots.is_empty());
}

/// 关系层连续三次挂回失败，进入退避。
fn backing_off() -> Machine {
    let (mut m, _) = released();
    m.record(P).subscribed = true;
    for id in 60..63 {
        let a = start_again(&mut m, &format!("开工{id}"), id);
        let own = own_reattach(&mut m, &a);
        let a = reply(&mut m, &own, failed());
        assert!(!m.claims.contains_key(P));
        if id < 62 {
            let unsubscribe = rpc(&a, "thread/unsubscribe", C);
            reply(&mut m, &unsubscribe, Ok(json!({"status":"unsubscribed"})));
        }
    }
    assert!(m.relations.aux.released[C].retry_at > m.clock.mono_ms);
    m
}

/// 连接 2 按路径恢复，请求里写的是另一个没加载的线程号。
fn resume_by_path(m: &mut Machine, id: u64) -> RequestContext {
    const OTHER: &str = "没加载的线程";
    apply(m, Event::Connected { conn: 2 });
    let params = json!({"threadId":OTHER,"path":"子线程.jsonl"});
    let a = apply(m, client(request(2, id, "thread/resume", params)));
    rpc(&a, "thread/resume", OTHER)
}

#[test]
fn 按路径恢复的正是退避中的子线程_不必等退避但仍先核实() {
    let mut m = backing_off();
    let resume = resume_by_path(&mut m, 70);
    resume_ok(&mut m, &resume);
    let a = start_again(&mut m, "接着开工", 71);
    assert_eq!(errors_to(&a, 1), 0);
    assert!(!has_rpc(&a, "turn/start", P));
    let own = own_reattach(&mut m, &a);
    assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
}

/// 上游按请求里的线程号排队，按路径恢复与退订不在一条队列，先发的退订可能后执行。
#[test]
fn 按路径恢复与退订交错_开工前仍自己挂回() {
    for unsubscribed_first in [false, true] {
        let (mut m, _) = released();
        apply(&mut m, Event::Connected { conn: 2 });
        let params = json!({"threadId":C});
        let a = apply(&mut m, client(request(2, 69, "thread/unsubscribe", params)));
        let unsubscribe = rpc(&a, "thread/unsubscribe", C);
        let resume = resume_by_path(&mut m, 70);
        let done = Ok(json!({"status":"unsubscribed"}));
        if unsubscribed_first {
            reply(&mut m, &unsubscribe, done);
            resume_ok(&mut m, &resume);
        } else {
            resume_ok(&mut m, &resume);
            reply(&mut m, &unsubscribe, done);
        }
        let params = json!({"threadId":C,"input":[]});
        let a = apply(&mut m, client(request(1, 71, "turn/start", params)));
        assert!(
            !has_rpc(&a, "turn/start", C),
            "退订先回={unsubscribed_first}"
        );
        assert!(has_rpc(&a, "thread/read", C), "先核实");
    }
}

#[test]
fn 挂回成功但回包没带线程号_仍算挂回() {
    let (mut m, _) = released();
    let a = parent_waiting(&mut m, 71);
    let own = own_reattach(&mut m, &a);
    let a = reply(&mut m, &own, Ok(json!({})));
    assert!(has_rpc(&a, "turn/start", P));
    assert!(m.relations.attachments[C].valid);
}

#[test]
fn 同一次挂回先超时后报错_只记一次失败() {
    let (mut m, _) = released();
    let a = parent_waiting(&mut m, 71);
    let own = own_reattach(&mut m, &a);
    apply(&mut m, timed_out(&own));
    assert_eq!(m.relations.aux.released[C].failures, 1);
    let late = Event::LateReply {
        context: own,
        result: failed(),
    };
    let a = apply(&mut m, late);
    assert_eq!(m.relations.aux.released[C].failures, 1);
    assert_eq!(errors_to(&a, 1), 1, "自己的挂回明确失败，本次开工失败");
}

#[test]
fn 客户端连续恢复失败不让父线程进入退避() {
    let (mut m, _) = released();
    for id in 70..74 {
        let resume = resume_child(&mut m, 2, id);
        reply(&mut m, &resume, failed());
    }
    assert_eq!(m.relations.aux.released[C].failures, 0);
    let a = start_again(&mut m, "接着开工", 80);
    assert_eq!(errors_to(&a, 1), 0);
    let parent = rpc(&a, "thread/resume", P);
    reply(&mut m, &parent, Ok(json!({"thread":{"id":P}})));
    let own = own_reattach(&mut m, &a);
    assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
}

#[test]
fn 恢复成功但恢复的是别的线程_不当作已挂回() {
    const D: &str = "别的线程";
    let (mut m, _) = released();
    apply(&mut m, Event::Connected { conn: 2 });
    let params = json!({"threadId":C,"path":"别的线程.jsonl"});
    let a = apply(&mut m, client(request(2, 70, "thread/resume", params)));
    let resume = rpc(&a, "thread/resume", C);
    reply(&mut m, &resume, Ok(json!({"thread":{"id":D}})));
    assert!(!m.relations.attachments[C].valid);
    assert!(m.records[D].subscribed, "实际恢复的线程照常记订阅");
    let a = parent_waiting(&mut m, 71);
    let own = own_reattach(&mut m, &a);
    assert!(has_rpc(&resume_ok(&mut m, &own), "turn/start", P));
    // 别的线程仍由客户端占用，断开后才退。
    let a = apply(&mut m, Event::Disconnected { conn: 2 });
    assert_eq!(unsubscribed(&fire(&mut m, &scheduled(&a, D))), [D]);
}

#[test]
fn 停止途中恢复才失败_由停止流程结束运行() {
    let (mut m, _) = released();
    let params = json!({"threadId":C,"input":[]});
    let start = Event::ClientRequest {
        request: request(1, 51, "turn/start", params),
        run_id: Some("子独立运行".into()),
        notify: None,
    };
    let context = rpc(&apply(&mut m, start), "thread/resume", C);
    let (m, _) = step(m, Event::Disconnected { conn: 1 });
    assert!(m.claims.contains_key(C), "停止还没走完");
    let result = failed();
    let (m, _) = step(m, Event::Reply { context, result });
    assert!(m.claims.contains_key(C), "认领留给停止流程");
    let run = &m.runs.runs["子独立运行"];
    assert_ne!(run.state, crate::runs::RunState::Ended);
}

#[test]
fn 恢复超时后已经提交_迟到的失败不撤销开工() {
    let (mut m, mut mock) = setup();
    spawn(&mut m, &mut mock, P, T, C, "派生1", CT);
    apply(&mut m, mock.turn_completed(C, CT, "completed"));
    parent_completed(&mut m);
    let barrier = start_child(&mut m, 51);
    let a = apply(&mut m, timed_out(&barrier));
    assert!(has_rpc(&a, "turn/start", C), "没退订过的照旧继续开工");
    unsubscribe_child(&mut m, 61);
    let late = Event::LateReply {
        context: barrier,
        result: failed(),
    };
    apply(&mut m, late);
    assert!(m.claims.contains_key(C));
}

#[test]
fn 前一道等待的到期消息不结束后一道() {
    let (mut m, _) = released();
    let start = start_again(&mut m, "等父线程", 60);
    let old = barrier_timer(&m);
    reattach(&mut m, &start, C);
    unsubscribe_child(&mut m, 61);
    let parent = rpc(&start, "thread/resume", P);
    let waiting = reply(&mut m, &parent, Ok(json!({"thread":{"id":P}})));
    let token = Machine::relation_token();
    let a = apply(&mut m, Event::Timer { token, kind: old });
    assert_eq!(errors_to(&a, 1), 0);
    let a = reattach(&mut m, &waiting, C);
    assert!(has_rpc(&a, "turn/start", P));
}

#[test]
fn 开工的客户端已断开_子线程又被退订也照常收尾() {
    let (mut m, _) = released();
    let start = start_again(&mut m, "等父线程", 60);
    reattach(&mut m, &start, C);
    unsubscribe_child(&mut m, 61);
    // 停止流程还没走完，认领还在。
    let (next, _) = step(m, Event::Disconnected { conn: 1 });
    assert!(next.claims.contains_key(P));
    let result = Ok(json!({"thread":{"id":P}}));
    let context = rpc(&start, "thread/resume", P);
    let (m, a) = step(next, Event::Reply { context, result });
    assert!(!has_rpc(&a, "turn/start", P));
    assert!(m.stream_slots.is_empty(), "开工名额要让出来");
    assert!(m.relations.aux.child_barriers.is_empty());
}
