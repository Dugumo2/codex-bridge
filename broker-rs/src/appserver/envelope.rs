//! 超大信封扫描器。
//!
//! app-server 消息超过业务上限时，正文边丢边扫：broker 不保留消息，
//! 仍要知道它是什么信封，让 RPC 层记下观察缺口。扫描器按固定内存
//! 流式消费：只保留少量状态与提取出的字段。

use serde_json::Value;

/// 扫描器限额：这三个值取自设计定稿，集中放一处方便之后改。
pub const MAX_DEPTH: usize = 128;
pub const MAX_ID_BYTES: usize = 256;
pub const MAX_METHOD_BYTES: usize = 256;

/// `params.threadId` 与 `id`/`method` 字符串同预算。
const MAX_THREAD_ID_BYTES: usize = MAX_ID_BYTES;
/// 数字 `id` 在线上最多这么多字节。
const MAX_ID_NUMBER_BYTES: usize = 32;
/// 键与被捕获字符串/数字的累计上限。再长的内容绝不可能是跟踪键
/// 或合法字段，记下 `acc_over` 后停止累计。
const MAX_CAPTURE_BYTES: usize = 512;

/// `params` 顶层可能带 `threadId` 的方法族。只有 `method` 属于 broker
/// 认识的族时才提取 `thread_id`。
const THREAD_ID_METHOD_PREFIXES: &[&str] = &[
    "thread/",
    "turn/",
    "review/",
    "item/",
    "experimentalThread/",
    "command/execution",
];

fn method_carries_thread_id(method: &str) -> bool {
    THREAD_ID_METHOD_PREFIXES
        .iter()
        .any(|prefix| method.starts_with(prefix))
}

/// 超大消息扫出的信封类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeKind {
    /// `id` 加 `result`（有没有 `error` 都算），`result` 优先。
    Result,
    /// `id` 加 `error`，无 `result`/`method`。
    Error { code: i64 },
    /// `id` 加 `method`，无 `result`/`error`。
    ServerRequest,
    /// 只有 `method`。
    Notification,
    /// 其他组合，或扫描失败。
    Unrecognized,
}

/// 超大信封提取出的字段。
#[derive(Debug, Clone, PartialEq)]
pub struct OversizeEnvelope {
    pub kind: EnvelopeKind,
    pub id: Option<Value>,
    pub method: Option<String>,
    pub thread_id: Option<String>,
    pub bytes: u64,
    pub limit: u64,
}

/// 扫描器跟踪的顶层键；其余键一律略过。
#[derive(Clone, Copy, PartialEq, Eq)]
enum TopKey {
    None,
    Id,
    Method,
    Result,
    Error,
    Params,
}

/// 当前正在扫描的值所在的上下文。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    /// 不在跟踪值内。
    Plain,
    /// 顶层 `id` 的值：只能是 null、数字或字符串。
    Id,
    /// 顶层 `method` 的值：只能是字符串。
    Method,
    /// 顶层 `params` 对象的成员：只跟踪 `threadId`。
    ParamsMember,
    /// 顶层 `error` 对象的成员：跟踪 `code`/`message`。
    ErrorMember,
    /// `params.threadId` 的值：只能是字符串。
    ThreadId,
    /// `error.code` 的值：只能是整数。
    ErrorCode,
    /// `error.message` 的值：只能是字符串。
    ErrorMessage,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// 只见过空白；等外层 `{`。
    Start,
    /// 在对象里：等键 `"` 或 `}`。
    ExpectKey,
    /// 在键字符串里。
    InKey,
    /// 键里见到 `\`。
    InKeyEsc,
    /// 键里 `\u`；剩余十六进制位数。
    InKeyHex(u8),
    /// 键后等 `:`。
    ExpectColon,
    /// 等值的第一个字节。
    ExpectValue,
    /// 在字符串值里。
    InStr,
    /// 字符串里见到 `\`。
    InStrEsc,
    /// 字符串里 `\u`；剩余十六进制位数。
    InStrHex(u8),
    /// 已解码高代理；等 `\uXXXX` 低代理。
    InStrLowSurrogate,
    /// 高代理已解码且 `\` 已消费；等 `u`。
    InStrLowU,
    /// 低代理的 `\u`；剩余十六进制位数。
    InStrHexLow(u8),
    /// 在数字里。
    InNum,
    /// 在 `true`/`false`/`null` 字面量里：剩余字节与首字节
    ///（首字节用来区分 `null` 与 `true`/`false`）。
    InLit(&'static [u8], u8),
    /// 值结束：等 `,` 或匹配的括号收尾。
    AfterValue,
    /// 外层对象已闭合：只许空白。
    Finished,
}

/// 流式信封扫描器。`push` 喂块，最后 `finish`。
pub struct EnvelopeScanner {
    state: State,
    /// 已开括号的栈：`{` 或 `[`，固定容量。
    stack: [u8; MAX_DEPTH],
    depth: usize,
    /// 当前键或被捕获字符串的累计区。
    acc: Vec<u8>,
    /// `acc` 一旦超预算置真（内容不再有意义）。
    acc_over: bool,
    /// 刚解析出的键，等 `:` 和值。
    pending_key: TopKey,
    /// 正在扫描的值的上下文。
    ctx: Ctx,
    /// 上一个分隔符是 `,`：用来拒绝 `{"a":1,}` 这类尾随逗号。
    after_comma: bool,
    /// 已见跟踪顶层键的位掩码，查重复键。
    seen: u8,
    /// 提取出的字段。
    id: Option<Value>,
    id_present: bool,
    method: Option<String>,
    method_present: bool,
    has_result: bool,
    has_error: bool,
    error_code: Option<i64>,
    error_message: bool,
    thread_id: Option<String>,
    /// 在 `params` 对象内（深度 2 的成员位置）。
    in_params: bool,
    /// 在 `error` 对象内（深度 2 的成员位置）。
    in_error: bool,
    /// 解码 `\u` 转义：累计码点。
    esc_code: u32,
    /// 解码 `\uXXXX\uXXXX` 代理对时暂存的高代理。
    pending_high: u32,
    /// 增量 UTF-8 校验：还差的续写字节数与第一个续写字节的允许范围。
    utf8_need: u8,
    utf8_min: u8,
    utf8_max: u8,
    /// 已遇到非法输入。
    invalid: bool,
}

const SEEN_ID: u8 = 1;
const SEEN_METHOD: u8 = 2;
const SEEN_RESULT: u8 = 4;
const SEEN_ERROR: u8 = 8;

impl EnvelopeScanner {
    /// 与 `EnvelopeScanner::new()` 等价。
    pub fn new() -> Self {
        Self {
            state: State::Start,
            stack: [0; MAX_DEPTH],
            depth: 0,
            acc: Vec::with_capacity(64),
            acc_over: false,
            pending_key: TopKey::None,
            ctx: Ctx::Plain,
            after_comma: false,
            seen: 0,
            id: None,
            id_present: false,
            method: None,
            method_present: false,
            has_result: false,
            has_error: false,
            error_code: None,
            error_message: false,
            thread_id: None,
            in_params: false,
            in_error: false,
            esc_code: 0,
            pending_high: 0,
            utf8_need: 0,
            utf8_min: 0x80,
            utf8_max: 0xbf,
            invalid: false,
        }
    }

    /// One-shot convenience: scan a complete message.
    pub fn scan(bytes: &[u8]) -> EnvelopeScan {
        let mut scanner = Self::new();
        scanner.push(bytes);
        scanner.finish()
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.invalid {
            return;
        }
        for &byte in chunk {
            self.byte(byte);
            if self.invalid {
                return;
            }
        }
    }

    /// 输入结束，返回提取出的字段；扫描失败或无法分类时
    /// 一律给 `EnvelopeKind::Unrecognized`。
    pub fn finish(self) -> EnvelopeScan {
        let unrecognized = || EnvelopeScan {
            kind: EnvelopeKind::Unrecognized,
            id: None,
            method: None,
            thread_id: None,
        };
        if self.invalid || self.state != State::Finished || self.depth != 0 {
            return unrecognized();
        }
        // `error` 必须是带整数 `code` 和字符串 `message` 的对象，
        // 否则整条无法识别。
        if self.has_error && (self.error_code.is_none() || !self.error_message) {
            return unrecognized();
        }
        let kind = if self.id_present && self.has_result && !self.method_present {
            // `result` 优先：有没有 `error` 都算，但带 `method` 一律无法识别。
            EnvelopeKind::Result
        } else if self.id_present && self.has_error && !self.method_present && !self.has_result {
            EnvelopeKind::Error {
                code: self.error_code.unwrap_or(0),
            }
        } else if self.method_present && self.id_present && !self.has_result && !self.has_error {
            EnvelopeKind::ServerRequest
        } else if self.method_present && !self.id_present && !self.has_result && !self.has_error {
            EnvelopeKind::Notification
        } else {
            EnvelopeKind::Unrecognized
        };
        if kind == EnvelopeKind::Unrecognized {
            return unrecognized();
        }
        let thread_id = self
            .thread_id
            .filter(|_| self.method.as_deref().is_some_and(method_carries_thread_id));
        EnvelopeScan {
            kind,
            id: self.id,
            method: self.method,
            thread_id,
        }
    }

    fn byte(&mut self, byte: u8) {
        match self.state {
            State::Start => match byte {
                b'{' => {
                    self.stack[0] = b'{';
                    self.depth = 1;
                    self.state = State::ExpectKey;
                }
                b' ' | b'\t' | b'\r' | b'\n' => {}
                _ => self.fail(),
            },
            State::Finished => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => {}
                _ => self.fail(),
            },
            State::ExpectKey => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => {}
                b'}' => {
                    // 空对象合法，逗号后紧跟 `}` 不合法。
                    if self.after_comma {
                        return self.fail();
                    }
                    self.close(b'}')
                }
                b'"' => {
                    self.acc.clear();
                    self.acc_over = false;
                    self.state = State::InKey;
                }
                _ => self.fail(),
            },
            State::InKey => match byte {
                b'"' => {
                    if self.utf8_need != 0 {
                        return self.fail();
                    }
                    self.pending_key = self.classify_key();
                    self.state = State::ExpectColon;
                }
                b'\\' => self.state = State::InKeyEsc,
                0x00..=0x1f => self.fail(),
                _ => {
                    if !self.utf8(byte) {
                        return self.fail();
                    }
                    self.acc_push(byte);
                }
            },
            State::InKeyEsc => match byte {
                b'"' | b'\\' | b'/' => {
                    self.acc_push(byte);
                    self.state = State::InKey;
                }
                b'b' => {
                    self.acc_push(0x08);
                    self.state = State::InKey;
                }
                b'f' => {
                    self.acc_push(0x0c);
                    self.state = State::InKey;
                }
                b'n' => {
                    self.acc_push(b'\n');
                    self.state = State::InKey;
                }
                b'r' => {
                    self.acc_push(b'\r');
                    self.state = State::InKey;
                }
                b't' => {
                    self.acc_push(b'\t');
                    self.state = State::InKey;
                }
                b'u' => {
                    self.esc_code = 0;
                    self.state = State::InKeyHex(4);
                }
                _ => self.fail(),
            },
            State::InKeyHex(n) => {
                let digit = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => return self.fail(),
                };
                self.esc_code = self.esc_code * 16 + u32::from(digit);
                if n > 1 {
                    self.state = State::InKeyHex(n - 1);
                } else {
                    let Some(ch) = char::from_u32(self.esc_code) else {
                        return self.fail();
                    };
                    let mut buf = [0u8; 4];
                    for b in ch.encode_utf8(&mut buf).as_bytes() {
                        self.acc_push(*b);
                    }
                    self.state = State::InKey;
                }
            }
            State::ExpectColon => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => {}
                b':' => {
                    self.enter_value();
                    self.state = State::ExpectValue;
                }
                _ => self.fail(),
            },
            State::ExpectValue => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => {}
                b'{' | b'[' => {
                    // 关键键的值只能是标量：容器一律无法识别。
                    // `params.threadId` 除外：非字符串只是不提取。
                    match self.ctx {
                        Ctx::Id | Ctx::Method | Ctx::ErrorCode | Ctx::ErrorMessage => self.fail(),
                        Ctx::ThreadId => {
                            // 容器值不提取，也不让里面的元素被当成 threadId。
                            self.thread_id = None;
                            self.ctx = Ctx::Plain;
                            self.open(byte)
                        }
                        _ => self.open(byte),
                    }
                }
                b']' => {
                    // 空数组合法收尾；逗号后的 `]` 不合法。
                    if self.after_comma {
                        return self.fail();
                    }
                    self.close(b']')
                }
                b'"' => {
                    self.acc.clear();
                    self.acc_over = false;
                    self.state = State::InStr;
                }
                b'-' | b'0'..=b'9' => {
                    self.acc.clear();
                    self.acc_over = false;
                    self.acc_push(byte);
                    self.state = State::InNum;
                }
                b't' => self.state = State::InLit(b"rue", b't'),
                b'f' => self.state = State::InLit(b"alse", b'f'),
                b'n' => self.state = State::InLit(b"ull", b'n'),
                _ => self.fail(),
            },
            State::InStr => match byte {
                b'"' => {
                    if self.utf8_need != 0 {
                        return self.fail();
                    }
                    self.finish_string();
                    if self.invalid {
                        return;
                    }
                    self.after_value();
                }
                b'\\' => self.state = State::InStrEsc,
                0x00..=0x1f => self.fail(),
                _ => {
                    if !self.utf8(byte) {
                        return self.fail();
                    }
                    self.acc_push(byte);
                }
            },
            State::InStrEsc => match byte {
                b'"' | b'\\' | b'/' => {
                    self.acc_push(byte);
                    self.state = State::InStr;
                }
                b'b' => {
                    self.acc_push(0x08);
                    self.state = State::InStr;
                }
                b'f' => {
                    self.acc_push(0x0c);
                    self.state = State::InStr;
                }
                b'n' => {
                    self.acc_push(b'\n');
                    self.state = State::InStr;
                }
                b'r' => {
                    self.acc_push(b'\r');
                    self.state = State::InStr;
                }
                b't' => {
                    self.acc_push(b'\t');
                    self.state = State::InStr;
                }
                b'u' => {
                    self.esc_code = 0;
                    self.state = State::InStrHex(4);
                }
                _ => self.fail(),
            },
            State::InStrHex(n) => {
                let digit = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => return self.fail(),
                };
                self.esc_code = self.esc_code * 16 + u32::from(digit);
                if n > 1 {
                    self.state = State::InStrHex(n - 1);
                    return;
                }
                if (0xd800..=0xdbff).contains(&self.esc_code) {
                    self.pending_high = self.esc_code;
                    self.state = State::InStrLowSurrogate;
                    return;
                }
                let Some(ch) = char::from_u32(self.esc_code) else {
                    return self.fail();
                };
                self.push_char(ch);
                self.state = State::InStr;
            }
            State::InStrLowSurrogate => match byte {
                b'\\' => self.state = State::InStrLowU,
                _ => self.fail(),
            },
            State::InStrLowU => match byte {
                b'u' => {
                    self.esc_code = 0;
                    self.state = State::InStrHexLow(4);
                }
                _ => self.fail(),
            },
            State::InStrHexLow(n) => {
                let digit = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => return self.fail(),
                };
                self.esc_code = self.esc_code * 16 + u32::from(digit);
                if n > 1 {
                    self.state = State::InStrHexLow(n - 1);
                    return;
                }
                if !(0xdc00..=0xdfff).contains(&self.esc_code) {
                    return self.fail();
                }
                // 合并代理对为一个码点。
                let high = self.pending_high;
                let cp = 0x10000 + ((high - 0xd800) << 10) + (self.esc_code - 0xdc00);
                let Some(ch) = char::from_u32(cp) else {
                    return self.fail();
                };
                self.push_char(ch);
                self.state = State::InStr;
            }
            State::InNum => match byte {
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E' => {
                    // 逐字节宽松收下，收尾时按完整语法解析校验。
                    self.acc_push(byte);
                }
                _ => {
                    self.finish_number();
                    if self.invalid {
                        return;
                    }
                    // Reprocess as the value terminator.
                    self.value_terminator(byte);
                }
            },
            State::InLit(rest, first) => {
                if byte == rest[0] {
                    if rest.len() == 1 {
                        self.finish_literal(first);
                        if self.invalid {
                            return;
                        }
                        self.after_value();
                    } else {
                        self.state = State::InLit(&rest[1..], first);
                    }
                } else {
                    self.fail();
                }
            }
            State::AfterValue => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => {}
                b',' => {
                    match self.stack[self.depth - 1] {
                        b'{' => self.state = State::ExpectKey,
                        _ => self.state = State::ExpectValue,
                    }
                    self.pending_key = TopKey::None;
                    self.ctx = Ctx::Plain;
                    self.after_comma = true;
                }
                b'}' | b']' => self.close(byte),
                _ => self.fail(),
            },
        }
    }

    fn fail(&mut self) {
        self.invalid = true;
    }

    /// 对单个原始字符串字节做增量 UTF-8 校验。
    fn utf8(&mut self, byte: u8) -> bool {
        if self.utf8_need == 0 {
            match byte {
                0x00..=0x7f => true,
                0xc2..=0xdf => {
                    self.utf8_need = 1;
                    true
                }
                0xe0 => {
                    self.utf8_need = 2;
                    self.utf8_min = 0xa0;
                    true
                }
                0xed => {
                    self.utf8_need = 2;
                    self.utf8_min = 0x80;
                    self.utf8_max = 0x9f;
                    true
                }
                0xe1..=0xec | 0xee..=0xef => {
                    self.utf8_need = 2;
                    true
                }
                0xf0 => {
                    self.utf8_need = 3;
                    self.utf8_min = 0x90;
                    true
                }
                0xf4 => {
                    self.utf8_need = 3;
                    self.utf8_min = 0x80;
                    self.utf8_max = 0x8f;
                    true
                }
                0xf1..=0xf3 => {
                    self.utf8_need = 3;
                    true
                }
                _ => false,
            }
        } else {
            if !(self.utf8_min..=self.utf8_max).contains(&byte) {
                return false;
            }
            self.utf8_need -= 1;
            self.utf8_min = 0x80;
            self.utf8_max = 0xbf;
            true
        }
    }

    fn acc_push(&mut self, byte: u8) {
        // 键与被捕获字符串共用一个有界累计区；溢出后继续扫语法，
        // 不再存内容。
        if self.acc.len() >= MAX_CAPTURE_BYTES {
            self.acc_over = true;
            return;
        }
        self.acc.push(byte);
    }

    fn push_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        for b in ch.encode_utf8(&mut buf).as_bytes() {
            self.acc_push(*b);
        }
    }

    fn classify_key(&self) -> TopKey {
        if self.acc_over {
            return TopKey::None;
        }
        match self.acc.as_slice() {
            b"id" => TopKey::Id,
            b"method" => TopKey::Method,
            b"result" => TopKey::Result,
            b"error" => TopKey::Error,
            b"params" => TopKey::Params,
            _ => TopKey::None,
        }
    }

    /// 决定成员值开头的上下文。只适用于 `params`/`error` 对象的
    /// 直接成员（深度 2 的键）。
    fn member_ctx(&self) -> Ctx {
        if self.depth != 2 {
            return Ctx::Plain;
        }
        match (self.in_error, self.in_params) {
            (true, _) => match self.acc_key() {
                b"code" => Ctx::ErrorCode,
                b"message" => Ctx::ErrorMessage,
                _ => Ctx::ErrorMember,
            },
            (false, true) => match self.acc_key() {
                b"threadId" => Ctx::ThreadId,
                _ => Ctx::ParamsMember,
            },
            _ => Ctx::Plain,
        }
    }

    fn acc_key(&self) -> &[u8] {
        if self.acc_over {
            &[]
        } else {
            &self.acc
        }
    }

    fn enter_value(&mut self) {
        let bit = match self.pending_key {
            TopKey::Id => SEEN_ID,
            TopKey::Method => SEEN_METHOD,
            TopKey::Result => SEEN_RESULT,
            TopKey::Error => SEEN_ERROR,
            _ => 0,
        };
        // 重复检测只覆盖跟踪的顶层键。
        if self.depth == 1 && bit != 0 && self.seen & bit != 0 {
            self.fail();
            return;
        }
        if self.depth == 1 && bit != 0 {
            self.seen |= bit;
        }
        self.ctx = if self.depth == 1 {
            match self.pending_key {
                TopKey::Id => Ctx::Id,
                TopKey::Method => Ctx::Method,
                TopKey::Result => {
                    self.has_result = true;
                    Ctx::Plain
                }
                TopKey::Error => {
                    self.has_error = true;
                    Ctx::Plain
                }
                TopKey::Params => {
                    // 重复的 `params` 以后者为准。
                    self.thread_id = None;
                    Ctx::Plain
                }
                _ => Ctx::Plain,
            }
        } else {
            self.member_ctx()
        };
    }

    fn open(&mut self, brace: u8) {
        if self.depth >= MAX_DEPTH {
            return self.fail();
        }
        // 进入 `params`/`error` 对象后，下一层深度开启成员跟踪。
        if self.depth == 1 {
            match self.pending_key {
                TopKey::Params => self.in_params = true,
                TopKey::Error => self.in_error = true,
                _ => {}
            }
        }
        self.stack[self.depth] = brace;
        self.depth += 1;
        self.state = if brace == b'{' {
            State::ExpectKey
        } else {
            State::ExpectValue
        };
        self.pending_key = TopKey::None;
        self.after_comma = false;
    }

    fn close(&mut self, brace: u8) {
        let opener = if brace == b'}' { b'{' } else { b'[' };
        if self.depth == 0 || self.stack[self.depth - 1] != opener {
            return self.fail();
        }
        self.depth -= 1;
        if self.depth == 1 {
            self.in_params = false;
            self.in_error = false;
        }
        if self.depth == 0 {
            self.state = State::Finished;
        } else {
            self.after_value();
        }
    }

    fn finish_string(&mut self) {
        match self.ctx {
            Ctx::Id => {
                if self.acc_over || self.acc.len() > MAX_ID_BYTES {
                    self.fail();
                    return;
                }
                match String::from_utf8(self.acc.clone()) {
                    Ok(s) => {
                        self.id = Some(Value::String(s));
                        self.id_present = true;
                    }
                    Err(_) => self.fail(),
                }
            }
            Ctx::Method => {
                if self.acc_over || self.acc.len() > MAX_METHOD_BYTES {
                    self.fail();
                    return;
                }
                match String::from_utf8(self.acc.clone()) {
                    Ok(s) => {
                        self.method = Some(s);
                        self.method_present = true;
                    }
                    Err(_) => self.fail(),
                }
            }
            Ctx::ThreadId => {
                if self.acc_over || self.acc.len() > MAX_THREAD_ID_BYTES {
                    self.fail();
                    return;
                }
                match String::from_utf8(self.acc.clone()) {
                    Ok(s) => self.thread_id = Some(s),
                    Err(_) => self.fail(),
                }
            }
            Ctx::ErrorMessage => {
                self.error_message = true;
            }
            _ => {}
        }
        self.ctx = Ctx::Plain;
    }

    fn finish_literal(&mut self, first: u8) {
        match self.ctx {
            Ctx::Id => {
                if first == b'n' {
                    self.id = Some(Value::Null);
                    self.id_present = true;
                } else {
                    // `id` 只能是 null、数字或字符串。
                    self.fail();
                    return;
                }
            }
            Ctx::Method | Ctx::ErrorCode | Ctx::ErrorMessage => {
                self.fail();
                return;
            }
            // 重复的 `threadId` 以后者为准：后者不是字符串就不提取。
            Ctx::ThreadId => self.thread_id = None,
            _ => {}
        }
        self.ctx = Ctx::Plain;
    }

    fn finish_number(&mut self) {
        match self.ctx {
            Ctx::Id => {
                if self.acc_over || self.acc.len() > MAX_ID_NUMBER_BYTES {
                    self.fail();
                    return;
                }
                match serde_json::from_slice::<Value>(&self.acc) {
                    Ok(v @ Value::Number(_)) => {
                        self.id = Some(v);
                        self.id_present = true;
                    }
                    _ => self.fail(),
                }
            }
            Ctx::ErrorCode => match serde_json::from_slice::<Value>(&self.acc) {
                Ok(Value::Number(n)) => {
                    let Some(code) = n.as_i64() else {
                        return self.fail();
                    };
                    self.error_code = Some(code);
                }
                _ => self.fail(),
            },
            Ctx::Method | Ctx::ErrorMessage => {
                self.fail();
                return;
            }
            _ => {
                if self.ctx == Ctx::ThreadId {
                    self.thread_id = None;
                }
                // 不捕获的数字也要按完整语法校验；`params.threadId` 的非字符串值只不提取。
                if self.acc_over || serde_json::from_slice::<Value>(&self.acc).is_err() {
                    self.fail();
                    return;
                }
            }
        }
        self.ctx = Ctx::Plain;
    }

    /// 一个字节结束了裸值（数字）。它是收尾：`,`、括号或空白。
    fn value_terminator(&mut self, byte: u8) {
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' => self.state = State::AfterValue,
            b',' | b'}' | b']' => {
                self.state = State::AfterValue;
                self.byte(byte);
            }
            _ => self.fail(),
        }
    }

    fn after_value(&mut self) {
        self.state = State::AfterValue;
        self.pending_key = TopKey::None;
        self.ctx = Ctx::Plain;
    }
}

impl Default for EnvelopeScanner {
    fn default() -> Self {
        Self::new()
    }
}

/// 一次完整扫描的结果（`finish` 提取的全部字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct EnvelopeScan {
    pub kind: EnvelopeKind,
    pub id: Option<Value>,
    pub method: Option<String>,
    pub thread_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scan(text: &str) -> EnvelopeScan {
        EnvelopeScanner::scan(text.as_bytes())
    }

    fn assert_unrecognized(text: &str) {
        assert_eq!(scan(text).kind, EnvelopeKind::Unrecognized, "{text}");
    }

    #[test]
    fn 回包_请求_通知的分类() {
        // 用例 1/2/3：id+result → Result；id+error → Error；method+id → ServerRequest；
        // 仅 method → Notification；键序无关。
        let r = scan(r#"{"id":1,"result":{"ok":true}}"#);
        assert_eq!(r.kind, EnvelopeKind::Result);
        assert_eq!(r.id, Some(json!(1)));

        let e = scan(r#"{"error":{"code":-32600,"message":"bad"},"id":"req-9"}"#);
        assert_eq!(e.kind, EnvelopeKind::Error { code: -32600 });
        assert_eq!(e.id, Some(json!("req-9")));

        let s = scan(r#"{"method":"thread/read","id":7,"params":{"threadId":"t-1"}}"#);
        assert_eq!(s.kind, EnvelopeKind::ServerRequest);
        assert_eq!(s.method.as_deref(), Some("thread/read"));
        assert_eq!(s.thread_id.as_deref(), Some("t-1"));

        let n = scan(r#"{"method":"turn/started","params":{"threadId":"t-2"}}"#);
        assert_eq!(n.kind, EnvelopeKind::Notification);
        assert_eq!(n.thread_id.as_deref(), Some("t-2"));

        // result 优先于 error。
        let both = scan(r#"{"id":1,"error":{"code":1,"message":"x"},"result":null}"#);
        assert_eq!(both.kind, EnvelopeKind::Result);
    }

    #[test]
    fn 无法识别和其他组合() {
        assert_unrecognized(r#"{"a":1}"#);
        assert_eq!(scan(r#"{"id":1}"#).kind, EnvelopeKind::Unrecognized);
        assert_eq!(
            scan(r#"{"id":1,"result":null,"method":"m"}"#).kind,
            EnvelopeKind::Unrecognized
        );
        // 不是对象。
        assert_unrecognized(r#"[1,2]"#);
        assert_unrecognized(r#"hello"#);
        assert_unrecognized(r#"{}"#);
    }

    #[test]
    fn id_只收数字字符串或_null() {
        assert_eq!(scan(r#"{"id":null,"result":1}"#).id, Some(json!(null)));
        assert_unrecognized(r#"{"id":true,"result":1}"#);
        assert_unrecognized(r#"{"id":{},"result":1}"#);
        assert_unrecognized(r#"{"id":[],"result":1}"#);
        // id 数字 33 字节超限；32 合法。
        assert_unrecognized(&format!(r#"{{"id":{},"result":1}}"#, "1".repeat(33)));
        assert_eq!(
            scan(&format!(r#"{{"id":{},"result":1}}"#, "1".repeat(32))).kind,
            EnvelopeKind::Result
        );
    }

    #[test]
    fn 用例26_语法严格() {
        // 括号平衡但语法错误 → 无法识别。
        assert_unrecognized(r#"{"id":1,}"#);
        assert_unrecognized(r#"{"id" 1}"#);
        assert_unrecognized(r#"{"id":1 "result":{}}"#);
        assert_unrecognized(r#"{"id":01}"#);
        assert_unrecognized(r#"{"id":1} extra"#);
        assert_unrecognized(r#"{"id":tru}"#);
        assert_eq!(
            EnvelopeScanner::scan(b"{\"id\":\"a\xff\"}").kind,
            EnvelopeKind::Unrecognized
        );
        // error 不是对象 / code 不是整数 / message 不是字符串 → 无法识别。
        assert_unrecognized(r#"{"id":1,"error":5}"#);
        assert_unrecognized(r#"{"id":1,"error":{"code":"x","message":"m"}}"#);
        assert_unrecognized(r#"{"id":1,"error":{"code":1}}"#);
        assert_unrecognized(r#"{"id":1,"error":{"code":1,"message":2}}"#);
        assert_unrecognized(r#"{"id":1,"error":{"code":1.5,"message":"m"}}"#);
        // 129 层嵌套超过上限；128 层合法（外层 `{` 算第 1 层）。
        let deep_ok = format!("{}\"x\"{}", "[".repeat(127), "]".repeat(127));
        assert_eq!(
            scan(&format!(r#"{{"id":1,"result":{}}}"#, deep_ok)).kind,
            EnvelopeKind::Result
        );
        let deep_bad = format!("{}\"x\"{}", "[".repeat(128), "]".repeat(128));
        assert_unrecognized(&format!(r#"{{"id":1,"result":{}}}"#, deep_bad));
        // id 字符串 257 字节超限；256 合法。
        let id_ok = format!(r#"{{"id":"{}","result":1}}"#, "x".repeat(256));
        assert_eq!(scan(&id_ok).kind, EnvelopeKind::Result);
        let id_bad = format!(r#"{{"id":"{}","result":1}}"#, "x".repeat(257));
        assert_unrecognized(&id_bad);
    }

    #[test]
    fn 重复键只查四个关键键() {
        assert_unrecognized(r#"{"id":1,"id":2,"result":1}"#);
        assert_unrecognized(r#"{"id":1,"method":"a","method":"b"}"#);
        // 非关键键大量重复照常分类。
        let dup = format!(
            "{{{}}}",
            (0..100_000)
                .map(|_| r#""pad":1"#)
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_unrecognized(&dup);
    }

    #[test]
    fn 转义与控制字符() {
        // 合法转义照常。
        assert_eq!(
            scan(r#"{"method":"a\nb","id":1}"#).kind,
            EnvelopeKind::ServerRequest
        );
        assert_eq!(
            scan(r#"{"method":"a中b","id":1}"#).kind,
            EnvelopeKind::ServerRequest
        );
        assert_eq!(
            scan(r#"{"method":"a\uD83D\uDE00b","id":1}"#).kind,
            EnvelopeKind::ServerRequest
        );
        // 裸控制字符 / 坏转义 / 孤代理 → 无法识别。
        assert_unrecognized("{\"method\":\"a\x01b\",\"id\":1}");
        assert_unrecognized(r#"{"method":"a\xb","id":1}"#);
        assert_unrecognized(r#"{"method":"a\uD800b","id":1}"#);
        assert_unrecognized(r#"{"method":"a\uD800\uD800","id":1}"#);
    }

    #[test]
    fn thread_id_只在已知方法取() {
        let known = scan(r#"{"method":"thread/read","params":{"threadId":"t"}}"#);
        assert_eq!(known.thread_id.as_deref(), Some("t"));
        let unknown = scan(r#"{"method":"other/op","params":{"threadId":"t"}}"#);
        assert_eq!(unknown.thread_id, None);
        // threadId 不是字符串：只是不提取，不是无法识别。
        let num = scan(r#"{"method":"thread/read","params":{"threadId":5}}"#);
        assert_eq!(
            (num.kind, num.thread_id),
            (EnvelopeKind::Notification, None)
        );
        let arr = scan(r#"{"method":"thread/read","params":["t"]}"#);
        assert_eq!(arr.thread_id, None);
        // 嵌套在非顶层不取。
        let nested = scan(r#"{"method":"thread/read","params":{"x":{"threadId":"t"}}}"#);
        assert_eq!(nested.thread_id, None);
        // method 出现在 params 之后也能取到。
        let late = scan(r#"{"params":{"threadId":"t"},"method":"turn/interrupt"}"#);
        assert_eq!(late.thread_id.as_deref(), Some("t"));
    }

    #[test]
    fn 分块喂入与逐字节等价() {
        let text =
            r#"{"method":"thread/read","id":"req","params":{"threadId":"t","a":[1,{"b":"x "}]}}"#;
        let whole = EnvelopeScanner::scan(text.as_bytes());
        for step in [1usize, 3, 7, 64] {
            let mut s = EnvelopeScanner::new();
            for chunk in text.as_bytes().chunks(step) {
                s.push(chunk);
            }
            assert_eq!(s.finish(), whole);
        }
    }
}

#[cfg(test)]
mod differential {
    use super::*;
    use serde_json::Value;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn gen_value(r: &mut Lcg, depth: usize) -> String {
        match r.below(if depth > 3 { 6 } else { 8 }) {
            0 => "null".into(),
            1 => ["true", "false"][r.below(2)].into(),
            2 => [
                "0",
                "-1",
                "12",
                "1.5",
                "-0.25e3",
                "1E-2",
                "9007199254740993",
                "1e400",
            ][r.below(8)]
            .into(),
            3 | 4 => gen_string(r),
            5 => format!("{}", r.next() as i64 - 1000),
            6 => {
                let n = r.below(4);
                let items: Vec<String> = (0..n).map(|_| gen_value(r, depth + 1)).collect();
                format!(
                    "[{}]",
                    items.join(if r.below(5) == 0 { " , " } else { "," })
                )
            }
            _ => {
                let n = r.below(4);
                let items: Vec<String> = (0..n)
                    .map(|i| {
                        format!(
                            "\"k{i}{}\":{}",
                            ["", "id", "code", "threadId"][r.below(4)],
                            gen_value(r, depth + 1)
                        )
                    })
                    .collect();
                format!("{{{}}}", items.join(","))
            }
        }
    }

    fn gen_string(r: &mut Lcg) -> String {
        let parts = [
            "a",
            "线程",
            "\\n",
            "\\\"",
            "\\u00e9",
            "\\ud83d\\ude00",
            "\\\\",
            " ",
            "}",
            "[",
            ",",
            ":",
            "thr-1",
            "\\/",
        ];
        let n = r.below(5);
        let body: String = (0..n).map(|_| parts[r.below(parts.len())]).collect();
        format!("\"{body}\"")
    }

    fn gen_message(r: &mut Lcg) -> String {
        let mut members: Vec<String> = Vec::new();
        if r.below(3) > 0 {
            let id = match r.below(5) {
                0 => "null".to_string(),
                1 => gen_string(r),
                2 => "1.5".into(),
                3 => gen_value(r, 0),
                _ => format!("{}", r.below(1000)),
            };
            members.push(format!("\"id\":{id}"));
        }
        if r.below(2) == 0 {
            let m = [
                "\"turn/started\"",
                "\"thread/started\"",
                "\"item/completed\"",
                "\"account/updated\"",
                "7",
                "null",
            ][r.below(6)];
            members.push(format!("\"method\":{m}"));
        }
        if r.below(3) == 0 {
            members.push(format!("\"result\":{}", gen_value(r, 0)));
        }
        if r.below(3) == 0 {
            let e = match r.below(6) {
                0 => "{\"code\":-32600,\"message\":\"x\"}".to_string(),
                1 => "{\"message\":\"x\",\"code\":7,\"data\":{\"code\":\"n\"}}".into(),
                2 => "{\"code\":1.5,\"message\":\"x\"}".into(),
                3 => "{\"code\":1}".into(),
                4 => {
                    "{\"data\":{\"code\":1,\"message\":\"m\"},\"code\":2,\"message\":\"y\"}".into()
                }
                _ => gen_value(r, 0),
            };
            members.push(format!("\"error\":{e}"));
        }
        if r.below(2) == 0 {
            let p = match r.below(9) {
                0 => "{\"threadId\":\"thr-1\"}".to_string(),
                4 => "{\"threadId\":[\"thr-1\"]}".into(),
                5 => "{\"threadId\":[[7,[\"thr-1\"]]],\"a\":1}".into(),
                6 => "{\"threadId\":\"a\",\"threadId\":5}".into(),
                7 => "{\"threadId\":\"a\",\"threadId\":[\"b\"]}".into(),
                8 => "{\"threadId\":\"a\",\"threadId\":null}".into(),
                1 => "{\"x\":{\"threadId\":\"deep\"},\"threadId\":\"top\"}".into(),
                2 => "{\"threadId\":5}".into(),
                _ => gen_value(r, 0),
            };
            members.push(format!("\"params\":{p}"));
            if r.below(8) == 0 {
                members.push("\"params\":{\"a\":1}".into());
            }
        }
        if r.below(3) == 0 {
            members.push(format!("\"extra\":{}", gen_value(r, 0)));
        }
        // 打乱顺序
        for i in (1..members.len()).rev() {
            members.swap(i, r.below(i + 1));
        }
        let ws = ["", " ", "\t", "\r"][r.below(4)];
        format!("{ws}{{{}}}{ws}", members.join(","))
    }

    fn reference(v: &Value) -> (EnvelopeKind, Option<Value>, Option<String>, Option<String>) {
        let none = (EnvelopeKind::Unrecognized, None, None, None);
        let Some(o) = v.as_object() else { return none };
        let id = o.get("id");
        if id.is_some_and(|i| !(i.is_number() || i.is_string() || i.is_null())) {
            return none;
        }
        let method = o.get("method");
        if method.is_some_and(|m| !m.is_string()) {
            return none;
        }
        let (has_result, has_error) = (o.contains_key("result"), o.contains_key("error"));
        let mut code = None;
        if let Some(e) = o.get("error") {
            let (Some(c), true) = (
                e.get("code")
                    .and_then(Value::as_i64)
                    .filter(|_| e.get("code").is_some_and(|c| c.is_i64() || c.is_u64())),
                e.get("message").is_some_and(Value::is_string),
            ) else {
                return none;
            };
            code = Some(c);
        }
        let kind = match (id.is_some(), method.is_some(), has_result, has_error) {
            (true, false, true, _) => EnvelopeKind::Result,
            (true, false, false, true) => EnvelopeKind::Error {
                code: code.unwrap(),
            },
            (true, true, false, false) => EnvelopeKind::ServerRequest,
            (false, true, false, false) => EnvelopeKind::Notification,
            _ => return none,
        };
        let m = method.and_then(Value::as_str).map(str::to_owned);
        let thread = m
            .as_deref()
            .filter(|m| method_carries_thread_id(m))
            .and_then(|_| {
                o.get("params")?
                    .get("threadId")?
                    .as_str()
                    .map(str::to_owned)
            });
        (kind, id.cloned(), m, thread)
    }

    #[test]
    fn 差分最小复现() {
        // 空数组不影响分类。
        for text in [
            r#"{"id":1,"result":[]}"#,
            r#"{"result":[],"id":1}"#,
            r#"{"extra":[],"result":false,"id":1}"#,
        ] {
            let s = EnvelopeScanner::scan(text.as_bytes());
            assert_eq!(
                (s.kind, s.id),
                (EnvelopeKind::Result, Some(Value::from(1))),
                "{text}"
            );
        }
        // 关键键的值是数组或对象：一律无法识别，不从里面取值。
        for text in [
            r#"{"id":[7],"result":1}"#,
            r#"{"id":[null],"result":1}"#,
            r#"{"id":{"a":7},"result":1}"#,
            r#"{"id":{},"method":"turn/started"}"#,
            r#"{"id":[],"method":"turn/started"}"#,
            r#"{"id":["x"],"method":"turn/started"}"#,
            r#"{"method":["turn/started"]}"#,
            r#"{"id":1,"error":[{"code":1,"message":"m"}]}"#,
        ] {
            let s = EnvelopeScanner::scan(text.as_bytes());
            assert_eq!(
                (s.kind, s.id, s.method),
                (EnvelopeKind::Unrecognized, None, None),
                "{text}"
            );
        }
    }

    #[test]
    fn 合法消息与完整解析分类一致() {
        let mut r = Lcg(20261123);
        let (mut classified, mut skipped) = (0, 0);
        for _ in 0..200_000 {
            let text = gen_message(&mut r);
            let scan = EnvelopeScanner::scan(text.as_bytes());
            // 生成器里只有 `1e400` 这一种数值超出 serde_json 的范围：只跳过这一种，
            // 并断言扫描器同样判无法识别。
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                assert!(text.contains("1e400"), "不该被跳过的样本：{text}");
                assert_eq!(scan.kind, EnvelopeKind::Unrecognized, "{text}");
                skipped += 1;
                continue;
            };
            let want = reference(&v);
            let got = (
                scan.kind,
                scan.id.clone(),
                scan.method.clone(),
                scan.thread_id.clone(),
            );
            assert_eq!(got, want, "{text}");
            if scan.kind != EnvelopeKind::Unrecognized {
                classified += 1;
            }
            // 分块不变
            let bytes = text.as_bytes();
            let mut s = EnvelopeScanner::new();
            let mut at = 0;
            while at < bytes.len() {
                let n = 1 + r.below(7);
                let end = (at + n).min(bytes.len());
                s.push(&bytes[at..end]);
                at = end;
            }
            let chunked = s.finish();
            assert_eq!(
                (chunked.kind, chunked.id, chunked.method, chunked.thread_id),
                got,
                "分块：{text}"
            );
        }
        assert!(
            classified > 20_000,
            "样本里要有足够多可分类消息：{classified}"
        );
        assert!(
            (1..10_000).contains(&skipped),
            "跳过的样本数不在预期内：{skipped}"
        );
    }

    #[test]
    fn 变异后非法的消息一律无法识别() {
        let mut r = Lcg(42);
        let junk: &[&[u8]] = &[
            b"{",
            b"}",
            b"[",
            b"]",
            b",",
            b":",
            b"\"",
            b"\\",
            b"0",
            b"-",
            b".",
            b"e",
            b"t",
            b"n",
            b" ",
            b"\x00",
            b"\x1f",
            b"\xff",
            b"\xc3",
            b"\xed\xa0\x80",
            b"\\u12",
            b"01",
            b"+1",
            b"tru",
            b"nul",
        ];
        let (mut invalid, mut accepted_invalid) = (0, 0);
        for _ in 0..300_000 {
            let mut bytes = gen_message(&mut r).into_bytes();
            for _ in 0..1 + r.below(2) {
                let at = r.below(bytes.len() + 1);
                match r.below(3) {
                    0 if at < bytes.len() => {
                        bytes.remove(at);
                    }
                    1 if at < bytes.len() => {
                        let j = junk[r.below(junk.len())];
                        bytes.splice(at..at + 1, j.iter().copied());
                    }
                    _ => {
                        let j = junk[r.below(junk.len())];
                        bytes.splice(at..at, j.iter().copied());
                    }
                }
            }
            let scan = EnvelopeScanner::scan(&bytes);
            match serde_json::from_slice::<Value>(&bytes) {
                Err(_) => {
                    invalid += 1;
                    if scan.kind != EnvelopeKind::Unrecognized {
                        accepted_invalid += 1;
                        eprintln!(
                            "非法却被分类：{:?} -> {:?}",
                            String::from_utf8_lossy(&bytes),
                            scan.kind
                        );
                        if accepted_invalid > 10 {
                            break;
                        }
                    }
                }
                Ok(v) => {
                    let want = reference(&v);
                    let got = (scan.kind, scan.id, scan.method, scan.thread_id);
                    if got != want && scan.kind != EnvelopeKind::Unrecognized {
                        accepted_invalid += 1;
                        eprintln!(
                            "合法但分类不同：{:?} got {:?} want {:?}",
                            String::from_utf8_lossy(&bytes),
                            got,
                            want
                        );
                        if accepted_invalid > 10 {
                            break;
                        }
                    }
                }
            }
        }
        assert!(invalid > 50_000, "{invalid}");
        assert_eq!(accepted_invalid, 0);
    }
}
