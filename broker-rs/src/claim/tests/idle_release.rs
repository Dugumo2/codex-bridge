//! 没人用的订阅要退掉，有人用的不能退。主要核对发给上游的请求，必要时再核对线程记录和认领。
use super::*;

const T: &str = "线程";

/// 收集退订唤醒，由用例决定何时到点。
struct Sim {
    m: Machine,
    wakes: Vec<(ClaimToken, TimerKind, u64)>,
    next_id: u64,
}

impl Sim {
    fn new(m: Machine) -> Self {
        Self {
            m,
            wakes: Vec::new(),
            next_id: 100,
        }
    }
    /// 运行中的线程，由连接 1 开工。
    fn running() -> Self {
        Self::new(running().0)
    }
    fn send(&mut self, event: Event) -> Vec<Action> {
        let due = matches!(event, Event::Timer { .. });
        let actions = apply(&mut self.m, event);
        let own = actions
            .iter()
            .any(|a| matches!(a, Action::Request(c) if c.operation == Operation::Unsubscribe));
        assert!(due || !own, "broker 自己的退订只能在唤醒到点时发出");
        for action in &actions {
            if let Action::Schedule {
                token,
                kind: kind @ TimerKind::Unsubscribe,
                delay_ms,
            } = action
            {
                self.wakes.push((token.clone(), kind.clone(), *delay_ms));
            }
        }
        actions
    }
    /// 让已排的退订唤醒全部到点，返回期间的动作。
    fn elapse(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        for _ in 0..10 {
            let wakes = std::mem::take(&mut self.wakes);
            if wakes.is_empty() {
                return out;
            }
            for (token, kind, _) in wakes {
                out.extend(self.send(Event::Timer { token, kind }));
            }
        }
        panic!("没有新事件时退订唤醒不应反复重排");
    }
    fn reply(&mut self, context: &RequestContext, result: Result<Value, Value>) -> Vec<Action> {
        self.send(Event::Reply {
            context: context.clone(),
            result,
        })
    }
    fn finish(&mut self) {
        self.send(turn("turn/completed", "本轮"));
        assert!(!self.m.claims.contains_key(T), "轮次完成应释放认领");
    }
    fn goal(&mut self, status: Option<&str>) {
        let event = match status {
            Some(status) => notify(
                "thread/goal/updated",
                json!({"threadId":T,"goal":{"threadId":T,"objective":"目标","status":status}}),
            ),
            None => notify("thread/goal/cleared", json!({"threadId":T})),
        };
        self.send(event);
    }
    /// 客户端对本线程发一个请求，编号不重复。
    fn ask(&mut self, conn: u64, method: &str) -> Vec<Action> {
        self.next_id += 1;
        let params = json!({"threadId":T,"input":[]});
        self.send(client(request(conn, self.next_id, method, params)))
    }
    fn client_resume(&mut self, conn: u64) -> RequestContext {
        self.send(Event::Connected { conn });
        let actions = self.ask(conn, "thread/resume");
        sent(&actions, "thread/resume").expect("客户端恢复应转发")
    }
    fn client_unsubscribe(&mut self, conn: u64) -> RequestContext {
        let actions = self.ask(conn, "thread/unsubscribe");
        sent(&actions, "thread/unsubscribe").expect("客户端退订应转发")
    }
}

fn sent(actions: &[Action], method: &str) -> Option<RequestContext> {
    actions.iter().find_map(|a| match a {
        Action::Request(c) if c.method == method => Some(c.clone()),
        _ => None,
    })
}

fn count(actions: &[Action], method: &str) -> usize {
    actions
        .iter()
        .filter(|a| matches!(a, Action::Request(c) if c.method == method))
        .count()
}

fn resumed() -> Result<Value, Value> {
    Ok(json!({"thread":{"id":T}}))
}

fn dropped() -> Result<Value, Value> {
    Ok(json!({"status":"unsubscribed"}))
}

fn timed_out(context: &RequestContext) -> Event {
    Event::TimedOut {
        tag: 900,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
        context: context.clone(),
        error: json!({"code":-32000,"message":"timeout"}),
    }
}

#[test]
fn 目标进行中不退订_目标结束后退订一次() {
    let mut s = Sim::running();
    s.finish();
    s.goal(Some("active"));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "目标仍在进行");
    s.goal(None);
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
}

#[test]
fn 待退订的线程不会因历史过多而漏退() {
    let mut s = Sim::running();
    s.finish();
    s.goal(Some("active"));
    s.elapse();
    for i in 0..MAX_HISTORY + 5 {
        s.m.record(&format!("旧线程{i}"));
    }
    s.send(notify("thread/name/updated", json!({"threadId":"旁观"})));
    s.goal(None);
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
}

#[test]
fn 客户端接手后旧的退订作废_断开后才退() {
    for finish_resume_first in [false, true] {
        let mut s = Sim::running();
        s.finish();
        let resume = s.client_resume(2);
        if finish_resume_first {
            s.reply(&resume, resumed());
        }
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "客户端正在用");
        if !finish_resume_first {
            s.reply(&resume, resumed());
        }
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "客户端正在用");
        s.send(Event::Disconnected { conn: 2 });
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
    }
}

#[test]
fn 客户端恢复后没开工就断开_最后一个离开才退订() {
    let mut s = Sim::new(Machine::new(false));
    for conn in [1, 2] {
        let resume = s.client_resume(conn);
        s.reply(&resume, resumed());
    }
    s.send(Event::Disconnected { conn: 1 });
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "连接 2 仍在用");
    s.send(Event::Disconnected { conn: 2 });
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
}

#[test]
fn 客户端新建线程后没开工就断开_会退订() {
    for early in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        s.send(Event::Connected { conn: 1 });
        let actions = s.send(client(request(1, 7, "thread/start", json!({}))));
        let start = sent(&actions, "thread/start").unwrap();
        if early {
            s.send(Event::Disconnected { conn: 1 });
        }
        s.reply(&start, resumed());
        if !early {
            assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
            s.send(Event::Disconnected { conn: 1 });
        }
        assert_eq!(
            count(&s.elapse(), "thread/unsubscribe"),
            1,
            "先断开={early}"
        );
    }
}

#[test]
fn 客户端开工后只由运行占用_运行结束即退订() {
    let mut s = Sim::new(Machine::new(false));
    let resume = s.client_resume(1);
    s.reply(&resume, resumed());
    let actions = s.send(client(request(
        1,
        8,
        "turn/start",
        json!({"threadId":T,"input":[]}),
    )));
    let start = sent(&actions, "turn/start").expect("已订阅，直接开工");
    s.reply(&start, Ok(json!({"turn":{"id":"本轮"}})));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "运行中");
    s.finish();
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
}

#[test]
fn 客户端退订在途时开工先恢复订阅() {
    let mut s = Sim::running();
    s.finish();
    let actions = s.send(client(request(
        2,
        9,
        "thread/unsubscribe",
        json!({"threadId":T}),
    )));
    assert_eq!(count(&actions, "thread/unsubscribe"), 1);
    let actions = s.send(client(request(
        3,
        10,
        "turn/start",
        json!({"threadId":T,"input":[]}),
    )));
    assert_eq!(count(&actions, "thread/resume"), 1, "退订已发出，须先恢复");
    assert_eq!(count(&actions, "turn/start"), 0);
}

#[test]
fn 客户端退订失败由_broker_接着退() {
    let mut s = Sim::running();
    s.finish();
    // 发退订的客户端自己恢复过线程；它退订即表示不再使用。
    let resume = s.client_resume(2);
    s.reply(&resume, resumed());
    let actions = s.send(client(request(
        2,
        9,
        "thread/unsubscribe",
        json!({"threadId":T}),
    )));
    let context = sent(&actions, "thread/unsubscribe").unwrap();
    assert_eq!(
        count(&s.elapse(), "thread/unsubscribe"),
        0,
        "同一次退订在途"
    );
    s.reply(&context, Err(json!({"code":-32001,"message":"overloaded"})));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
}

#[test]
fn 退订失败后按间隔重试并有上限() {
    for lost in [false, true] {
        let mut s = Sim::running();
        s.finish();
        let mut delays = Vec::new();
        let mut total = 0;
        while let Some((token, kind, delay)) = s.wakes.pop() {
            delays.push(delay);
            let actions = s.send(Event::Timer { token, kind });
            total += count(&actions, "thread/unsubscribe");
            if let Some(context) = sent(&actions, "thread/unsubscribe") {
                if lost {
                    s.send(timed_out(&context));
                } else {
                    s.reply(&context, Err(json!({"code":-32001,"message":"overloaded"})));
                }
            }
            assert!(delays.len() < 10, "重试必须有上限");
        }
        assert_eq!(total, 4, "结果未知={lost}");
        assert_eq!(delays, [2_000, 5_000, 10_000, 20_000], "结果未知={lost}");
    }
}

#[test]
fn 恢复还没回包就开工的客户端_运行结束即退订() {
    let mut s = Sim::new(Machine::new(false));
    s.send(Event::Connected { conn: 1 });
    let resume = s.client_resume(1);
    let params = json!({"threadId":T,"input":[]});
    let actions = s.send(client(request(1, 8, "turn/start", params)));
    let barrier = sent(&actions, "thread/resume").expect("尚未订阅，先恢复");
    s.reply(&resume, resumed());
    let actions = s.reply(&barrier, resumed());
    let start = sent(&actions, "turn/start").unwrap();
    s.reply(&start, Ok(json!({"turn":{"id":"本轮"}})));
    s.finish();
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
}

#[test]
fn 旧退订的迟到失败不影响新排的退订() {
    let mut s = Sim::running();
    s.finish();
    let old = sent(&s.elapse(), "thread/unsubscribe").unwrap();
    s.send(timed_out(&old));
    let resume = s.client_resume(2);
    s.send(Event::LateReply {
        context: old,
        result: Err(json!({"code":-32001,"message":"overloaded"})),
    });
    s.reply(&resume, resumed());
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "客户端正在用");
    s.send(Event::Disconnected { conn: 2 });
    let (token, kind, delay) = s.wakes.pop().expect("重新排退订");
    assert_eq!(delay, 2_000, "不沿用旧退订的失败次数");
    let actions = s.send(Event::Timer { token, kind });
    assert_eq!(count(&actions, "thread/unsubscribe"), 1);
}

#[test]
fn 退订在途时更早的恢复迟到失败_不再多退一次() {
    let mut s = Sim::new(Machine::new(false));
    let resume = s.client_resume(1);
    s.send(timed_out(&resume));
    s.send(Event::Disconnected { conn: 1 });
    let unsubscribe = sent(&s.elapse(), "thread/unsubscribe").unwrap();
    s.send(Event::LateReply {
        context: resume,
        result: Err(json!({"code":-32603,"message":"failed"})),
    });
    s.reply(&unsubscribe, Ok(json!({"status":"notLoaded"})));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
}

#[test]
fn 恢复在途的客户端不会因历史过多而丢失() {
    let mut s = Sim::new(Machine::new(false));
    s.send(Event::Connected { conn: 2 });
    let resume = s.client_resume(2);
    for i in 0..MAX_HISTORY + 5 {
        s.m.record(&format!("旧线程{i}"));
    }
    s.send(Event::Connected { conn: 9 });
    s.reply(&resume, resumed());
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "客户端仍在用");
}

#[test]
fn 待退订的记录另有上限() {
    let mut s = Sim::new(Machine::new(false));
    let track = |s: &mut Sim, from: usize| {
        for i in from..from + MAX_HISTORY + 5 {
            let record = s.m.record(&format!("目标线程{i}"));
            record.subscribed = true;
            record.goal_active = true;
        }
    };
    track(&mut s, 0);
    // 待退订的再多，也不挤掉客户端正在用的。
    s.client_resume(2);
    track(&mut s, MAX_HISTORY + 5);
    s.send(Event::Connected { conn: 9 });
    assert_eq!(s.m.records.len(), MAX_HISTORY + 1);
    assert!(s.m.records.contains_key(T));
}

#[test]
fn 在用的记录有上限_未满时别人恢复失败再多也不误退() {
    let mut s = Sim::new(Machine::new(false));
    let resume = s.client_resume(1);
    s.reply(&resume, resumed());
    let fail = |s: &mut Sim, i: usize| {
        let params = json!({"threadId":format!("无效线程{i}")});
        let ask = client(request(2, 1_000 + i as u64, "thread/resume", params));
        let failed = sent(&s.send(ask), "thread/resume").unwrap();
        s.reply(&failed, Err(json!({"code":-32603,"message":"failed"})));
    };
    for i in 1..MAX_HISTORY {
        fail(&mut s, i);
    }
    assert!(s.m.records[T].subscribed, "刚好用满");
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
    // 再多一个就淘汰最早的，这是既定上限。
    fail(&mut s, MAX_HISTORY);
    assert!(!s.m.records.contains_key(T));
}

#[test]
fn 恢复没等到结果_最后没人用时仍退一次() {
    for lost in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        let resume = s.client_resume(1);
        if lost {
            s.send(timed_out(&resume));
        } else {
            s.reply(&resume, Err(json!({"code":-32603,"message":"failed"})));
        }
        let actions = s.elapse();
        assert_eq!(count(&actions, "thread/unsubscribe"), 0, "可能马上重试");
        s.send(Event::Disconnected { conn: 1 });
        let actions = s.elapse();
        assert_eq!(count(&actions, "thread/unsubscribe"), 1, "结果未知={lost}");
        let context = sent(&actions, "thread/unsubscribe").unwrap();
        s.reply(&context, Ok(json!({"status":"notSubscribed"})));
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "已销账");
    }
}

#[test]
fn 客户端恢复成功后再次恢复失败_仍算在用() {
    for lost in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        let first = s.client_resume(1);
        s.reply(&first, resumed());
        let again = s.client_resume(1);
        if lost {
            s.send(timed_out(&again));
        } else {
            s.reply(&again, Err(json!({"code":-32001,"message":"overloaded"})));
        }
        assert_eq!(
            count(&s.elapse(), "thread/unsubscribe"),
            0,
            "结果未知={lost}"
        );
        s.send(Event::Disconnected { conn: 1 });
        assert_eq!(
            count(&s.elapse(), "thread/unsubscribe"),
            1,
            "结果未知={lost}"
        );
    }
}

#[test]
fn 同一客户端连续恢复_先失败的不撤掉后成功的() {
    for lost in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        let first = s.client_resume(1);
        let second = s.client_resume(1);
        if lost {
            s.send(timed_out(&first));
        } else {
            s.reply(&first, Err(json!({"code":-32602,"message":"invalid"})));
        }
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "第二次还在途");
        s.reply(&second, resumed());
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "第二次已成功");
        s.send(Event::Disconnected { conn: 1 });
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
    }
}

#[test]
fn 恢复超时后自己退订_迟到成功不再算在用() {
    let mut s = Sim::new(Machine::new(false));
    s.send(Event::Connected { conn: 1 });
    s.send(Event::Connected { conn: 2 });
    let resume = s.client_resume(1);
    s.send(timed_out(&resume));
    let params = json!({"threadId":T});
    let actions = s.send(client(request(1, 9, "thread/unsubscribe", params)));
    s.send(Event::LateReply {
        context: resume,
        result: resumed(),
    });
    let dropped = sent(&actions, "thread/unsubscribe").unwrap();
    s.reply(&dropped, Ok(json!({"status":"unsubscribed"})));
    let other = s.client_resume(2);
    s.reply(&other, resumed());
    s.send(Event::Disconnected { conn: 2 });
    assert_eq!(
        count(&s.elapse(), "thread/unsubscribe"),
        1,
        "连接 1 已经主动退订"
    );
}

#[test]
fn 恢复_退订_再恢复交错_以最后发出的恢复为准() {
    for last_ok in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        let first = s.client_resume(1);
        s.send(timed_out(&first));
        let unsubscribe = s.client_unsubscribe(1);
        let second = s.client_resume(1);
        s.send(Event::LateReply {
            context: first,
            result: resumed(),
        });
        s.reply(&unsubscribe, dropped());
        let failed = Err(json!({"code":-32603,"message":"failed"}));
        s.reply(&second, if last_ok { resumed() } else { failed });
        assert_eq!(s.m.records[T].subscribed, last_ok);
        let other = s.client_resume(2);
        s.reply(&other, resumed());
        s.send(Event::Disconnected { conn: 2 });
        let actions = s.elapse();
        assert_eq!(count(&actions, "thread/unsubscribe"), 0, "连接 1 还要用");
        // 不论最后一次恢复成败，客户端离开后都能退掉。
        s.send(Event::Disconnected { conn: 1 });
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
    }
}

/// 回包过大时读不到正文，但能确认恢复成功。
fn resumed_as(barrier: &mut RequestContext, oversize: bool) -> Result<Value, Value> {
    if !oversize {
        return resumed();
    }
    barrier.oversize = Some(proto::UpstreamReply::Result);
    Err(oversize::oversize_result("thread/resume", false))
}

#[test]
fn 开工前的恢复被别人退订_重新恢复后才开工() {
    for oversize in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        let mut barrier = sent(&s.ask(1, "turn/start"), "thread/resume").unwrap();
        let unsubscribe = s.client_unsubscribe(2);
        let result = resumed_as(&mut barrier, oversize);
        let actions = s.reply(&barrier, result);
        assert_eq!(count(&actions, "turn/start"), 0, "上游随后执行了退订");
        let again = sent(&actions, "thread/resume").expect("重新恢复");
        s.reply(&unsubscribe, dropped());
        let actions = s.reply(&again, resumed());
        assert_eq!(count(&actions, "turn/start"), 1);
        assert_eq!(count(&actions, "thread/resume"), 0);
    }
}

#[test]
fn 开工前的恢复连续两次被退订_报错并释放() {
    for oversize in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        let mut barrier = sent(&s.ask(1, "turn/start"), "thread/resume").unwrap();
        let mut unsubscribe = s.client_unsubscribe(2);
        let result = resumed_as(&mut barrier, oversize);
        let actions = s.reply(&barrier, result);
        let mut again = sent(&actions, "thread/resume").expect("补恢复一次");
        s.reply(&unsubscribe, dropped());
        unsubscribe = s.client_unsubscribe(2);
        let result = resumed_as(&mut again, oversize);
        let actions = s.reply(&again, result);
        assert_eq!(count(&actions, "thread/resume"), 0, "只补恢复一次");
        assert_eq!(count(&actions, "turn/start"), 0);
        let errors: Vec<_> = sends(&actions)
            .into_iter()
            .filter(|(conn, message)| *conn == 1 && message.get("error").is_some())
            .collect();
        assert_eq!(errors.len(), 1, "开工请求收到一次错误");
        assert!(!s.m.claims.contains_key(T), "认领已释放");
        assert!(s.m.stream_slots.is_empty(), "开工名额已释放");
        s.reply(&unsubscribe, dropped());
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
        // 之后仍可重新开工，次数从头算。
        let mut barrier = sent(&s.ask(1, "turn/start"), "thread/resume").unwrap();
        s.client_unsubscribe(2);
        let result = resumed_as(&mut barrier, oversize);
        let actions = s.reply(&barrier, result);
        assert_eq!(count(&actions, "thread/resume"), 1);
    }
}

#[test]
fn 开工请求已取消_被退订的恢复不再重发() {
    for stopped in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        s.send(Event::Connected { conn: 1 });
        let barrier = sent(&s.ask(1, "turn/start"), "thread/resume").unwrap();
        s.client_unsubscribe(2);
        let cancel = if stopped {
            client(request(3, 9, "broker/threads/stop", json!({"threadId":T})))
        } else {
            Event::Disconnected { conn: 1 }
        };
        // 不走公共夹具：它会替停止自动回包，停止当步就结束。
        let (m, _) = step(s.m, cancel);
        let held = m.claims.get(T).expect("停止确认前认领仍在");
        assert!(held.pending_start.is_none());
        let resumed = Event::Reply {
            context: barrier,
            result: resumed(),
        };
        let (_, actions) = step(m, resumed);
        assert_eq!(count(&actions, "thread/resume"), 0, "停止={stopped}");
        assert_eq!(count(&actions, "turn/start"), 0, "停止={stopped}");
    }
}

#[test]
fn 两个退订先后在途_前一个失败不算后一个失败() {
    let mut s = Sim::running();
    s.finish();
    let first = s.client_unsubscribe(2);
    let second = s.client_unsubscribe(3);
    s.reply(&first, Err(json!({"code":-32001,"message":"overloaded"})));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "后一个还在途");
    s.reply(&second, dropped());
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
}

#[test]
fn 开工前的恢复失败又遇退订_照旧开工() {
    let mut s = Sim::new(Machine::new(false));
    let params = json!({"threadId":T,"input":[]});
    let actions = s.send(client(request(1, 8, "turn/start", params)));
    let barrier = sent(&actions, "thread/resume").unwrap();
    let params = json!({"threadId":T});
    s.send(client(request(2, 9, "thread/unsubscribe", params)));
    let failed = Err(json!({"code":-32603,"message":"failed"}));
    assert_eq!(count(&s.reply(&barrier, failed), "turn/start"), 1);
}

#[test]
fn 按路径恢复的客户端也算在用_回包前已断开的不算() {
    for gone in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        s.send(Event::Connected { conn: 1 });
        let params = json!({"threadId":"","path":"rollout.jsonl"});
        let actions = s.send(client(request(1, 7, "thread/resume", params)));
        let resume = sent(&actions, "thread/resume").unwrap();
        if gone {
            s.send(Event::Disconnected { conn: 1 });
        }
        s.reply(&resume, resumed());
        assert!(!s.m.records.contains_key(""));
        if !gone {
            assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
            s.send(Event::Disconnected { conn: 1 });
        }
        assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 1);
    }
}

#[test]
fn 恢复超时后迟到成功_只有仍连着的客户端算在用() {
    for gone in [false, true] {
        let mut s = Sim::new(Machine::new(false));
        s.send(Event::Connected { conn: 1 });
        let resume = s.client_resume(1);
        s.send(timed_out(&resume));
        if gone {
            s.send(Event::Disconnected { conn: 1 });
        }
        s.send(Event::LateReply {
            context: resume,
            result: resumed(),
        });
        assert_eq!(
            count(&s.elapse(), "thread/unsubscribe"),
            usize::from(gone),
            "已断开={gone}"
        );
    }
}

#[test]
fn 早于退订的恢复迟到成功_不当作仍订阅() {
    let mut s = Sim::new(Machine::new(false));
    let resume = s.client_resume(1);
    s.send(timed_out(&resume));
    s.send(Event::Disconnected { conn: 1 });
    let unsubscribe = sent(&s.elapse(), "thread/unsubscribe").expect("没人用时退订");
    s.send(timed_out(&unsubscribe));
    s.send(Event::LateReply {
        context: resume,
        result: resumed(),
    });
    let actions = s.send(client(request(
        3,
        10,
        "turn/start",
        json!({"threadId":T,"input":[]}),
    )));
    assert_eq!(
        count(&actions, "thread/resume"),
        1,
        "上游已按顺序执行了退订"
    );
}

#[test]
fn 紧接着再次开工_不退订也不重新恢复() {
    let mut s = Sim::running();
    s.finish();
    let actions = s.send(client(request(
        1,
        10,
        "turn/start",
        json!({"threadId":T,"input":[]}),
    )));
    assert_eq!(count(&actions, "thread/resume"), 0);
    assert_eq!(count(&actions, "turn/start"), 1);
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0, "旧唤醒已作废");
}

#[test]
fn 线程关闭后不再退订() {
    let mut s = Sim::running();
    s.finish();
    s.send(notify("thread/closed", json!({"threadId":T})));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
}

#[test]
fn 退订在途时线程关闭_失败也不重试() {
    let mut s = Sim::running();
    s.finish();
    let context = sent(&s.elapse(), "thread/unsubscribe").unwrap();
    s.send(notify("thread/closed", json!({"threadId":T})));
    s.reply(&context, Err(json!({"code":-32001,"message":"overloaded"})));
    assert_eq!(count(&s.elapse(), "thread/unsubscribe"), 0);
}
