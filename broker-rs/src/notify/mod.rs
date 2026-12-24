//! 主动推送的输入校验、正文渲染与投递。
//!
//! 令牌只在本模块的内存类型里短暂保存：不实现序列化与克隆，调试输出也不含原值。

use crate::i18n::tr;
mod deliver;
mod message;
pub mod registry;

pub use deliver::{deliver, frame, DeliverFailure};
pub use message::{ended_kind, render_ended, render_pending, EndedKind, PendingCounts};

use serde_json::Value;
use std::fmt;

/// 推送令牌。只在 crate 内暴露原值，不能复制到状态机以外的存储或日志类型。
pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    pub(crate) fn duplicate(&self) -> Secret {
        Secret(self.0.clone())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// 一次推送的投递目标。端点也只以长度出现在调试输出里。
pub struct NotifyTarget {
    pub endpoint: String,
    pub token: Secret,
}

impl fmt::Debug for NotifyTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotifyTarget")
            .field("endpoint_len", &self.endpoint.chars().count())
            .field("token", &self.token)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    Endpoint,
    Token,
    Shape,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Endpoint => tr("地址格式不符", "the address format is not valid"),
            InputError::Token => tr("令牌格式不符", "the token format is not valid"),
            InputError::Shape => tr(
                "推送参数格式不符",
                "the notification parameters are not valid",
            ),
        })
    }
}

impl std::error::Error for InputError {}

/// Unix 套接字路径的系统上限，末位留给 NUL：Linux 108 字节，macOS 等 104 字节。
#[cfg(unix)]
const UNIX_SOCKET_PATH_BYTES: usize = if cfg!(target_os = "linux") { 108 } else { 104 };

/// 按本平台校验信箱地址；校验失败不携带输入值。
pub fn validate_endpoint(s: &str) -> Result<(), InputError> {
    if s.is_empty() || s.chars().any(|c| matches!(c, '\0' | '\n' | '\r')) {
        return Err(InputError::Endpoint);
    }

    #[cfg(windows)]
    {
        const PIPE_PREFIX: &str = "\\\\.\\pipe\\";
        if !s.starts_with(PIPE_PREFIX) || s.len() <= PIPE_PREFIX.len() || s.chars().count() > 256 {
            return Err(InputError::Endpoint);
        }
    }

    #[cfg(unix)]
    {
        if !std::path::Path::new(s).is_absolute() || s.len() >= UNIX_SOCKET_PATH_BYTES {
            return Err(InputError::Endpoint);
        }
    }

    #[cfg(not(any(windows, unix)))]
    {
        return Err(InputError::Endpoint);
    }

    Ok(())
}

/// 令牌是单行不透明字符串，长度按字符计。
pub fn validate_token(s: &str) -> Result<(), InputError> {
    let len = s.chars().count();
    if len == 0 || len > 4096 || s.chars().any(char::is_control) {
        return Err(InputError::Token);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipState {
    Off,
    Unavailable,
}

#[derive(Debug)]
pub enum NotifyInput {
    Register(NotifyTarget),
    Status { state: SkipState, reason: String },
}

/// 解析 CLI 附加在请求参数里的推送输入。形状错误、地址错误与令牌错误分开返回，
/// 但错误文本都不带输入值。
pub fn parse_input(v: Value) -> Result<NotifyInput, InputError> {
    let object = v.as_object().ok_or(InputError::Shape)?;
    let has_endpoint = object.contains_key("endpoint");
    let has_token = object.contains_key("token");
    let has_state = object.contains_key("state");

    if has_endpoint || has_token {
        if has_state || !has_endpoint || !has_token {
            return Err(InputError::Shape);
        }
        let endpoint = object["endpoint"].as_str().ok_or(InputError::Shape)?;
        let token = object["token"].as_str().ok_or(InputError::Shape)?;
        validate_endpoint(endpoint)?;
        validate_token(token)?;
        return Ok(NotifyInput::Register(NotifyTarget {
            endpoint: endpoint.to_owned(),
            token: Secret::new(token.to_owned()),
        }));
    }

    if !has_state {
        return Err(InputError::Shape);
    }
    let state = match object["state"].as_str().ok_or(InputError::Shape)? {
        "off" => SkipState::Off,
        "unavailable" => SkipState::Unavailable,
        _ => return Err(InputError::Shape),
    };
    let reason = object
        .get("reason")
        .and_then(Value::as_str)
        .ok_or(InputError::Shape)?;
    if reason.chars().count() > 64 {
        return Err(InputError::Shape);
    }
    Ok(NotifyInput::Status {
        state,
        reason: reason.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TEST_TOKEN: &str = "cxb-test-token-0123456789abcdef";

    fn parse_error(v: Value) -> InputError {
        parse_input(v).unwrap_err()
    }

    #[cfg(windows)]
    fn valid_endpoint() -> String {
        r"\\.\pipe\LOCAL\cc-msg-0123456789abcdef".to_owned()
    }

    #[cfg(unix)]
    fn valid_endpoint() -> String {
        "/tmp/cc-msg-0123456789abcdef.sock".to_owned()
    }

    #[test]
    fn 端点校验接受本平台的正常地址() {
        assert_eq!(validate_endpoint(&valid_endpoint()), Ok(()));
    }

    #[cfg(windows)]
    #[test]
    fn 端点校验拒绝非管道地址与危险字符() {
        assert_eq!(validate_endpoint(""), Err(InputError::Endpoint));
        assert_eq!(
            validate_endpoint(r"pipe\LOCAL\cc-msg-x"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint("/tmp/cc-msg-x.sock"),
            Err(InputError::Endpoint)
        );
        assert_eq!(validate_endpoint(r"\\.\pipe\"), Err(InputError::Endpoint));
        assert_eq!(
            validate_endpoint("\\\\.\\pipe\\bad\nname"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint("\\\\.\\pipe\\bad\0name"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint(&format!("\\\\.\\pipe\\{}", "x".repeat(250))),
            Err(InputError::Endpoint)
        );
    }

    #[cfg(unix)]
    #[test]
    fn 端点校验拒绝相对路径与危险字符() {
        assert_eq!(validate_endpoint(""), Err(InputError::Endpoint));
        assert_eq!(
            validate_endpoint("tmp/cc-msg-x.sock"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint("\\\\.\\pipe\\LOCAL\\cc-msg-x"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint("/tmp/bad\nname"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint("/tmp/bad\0name"),
            Err(InputError::Endpoint)
        );
        assert_eq!(
            validate_endpoint(&format!("/{}", "x".repeat(UNIX_SOCKET_PATH_BYTES - 1))),
            Err(InputError::Endpoint)
        );
    }

    #[test]
    fn 令牌校验按长度与控制字符判定() {
        assert_eq!(validate_token("x"), Ok(()));
        assert_eq!(validate_token(&"x".repeat(4096)), Ok(()));
        assert_eq!(validate_token(""), Err(InputError::Token));
        assert_eq!(validate_token(&"x".repeat(4097)), Err(InputError::Token));
        assert_eq!(validate_token("a\nb"), Err(InputError::Token));
        assert_eq!(validate_token("a\0b"), Err(InputError::Token));
        assert_eq!(validate_token("a\tb"), Err(InputError::Token));
    }

    #[test]
    fn 解析登记输入得到端点与内存令牌() {
        let endpoint = valid_endpoint();
        let input = parse_input(json!({
            "endpoint": endpoint,
            "token": TEST_TOKEN,
        }))
        .expect("登记输入");
        match input {
            NotifyInput::Register(target) => {
                assert_eq!(target.endpoint, endpoint);
                assert_eq!(target.token.expose(), TEST_TOKEN);
            }
            NotifyInput::Status { .. } => panic!("应为登记输入"),
        }
    }

    #[test]
    fn 解析状态输入并限制原因长度() {
        let input = parse_input(json!({
            "state": "unavailable",
            "reason": "缺少 CLAUDE_CODE_MESSAGING_TOKEN",
        }))
        .expect("状态输入");
        match input {
            NotifyInput::Status { state, reason } => {
                assert_eq!(state, SkipState::Unavailable);
                assert_eq!(reason, "缺少 CLAUDE_CODE_MESSAGING_TOKEN");
            }
            NotifyInput::Register(_) => panic!("应为状态输入"),
        }
        assert_eq!(
            parse_error(json!({"state": "off", "reason": "x".repeat(65)})),
            InputError::Shape
        );
    }

    #[test]
    fn 解析拒绝缺字段错类型与非法值() {
        assert_eq!(parse_error(json!(null)), InputError::Shape);
        assert_eq!(parse_error(json!({})), InputError::Shape);
        assert_eq!(
            parse_error(json!({"endpoint": valid_endpoint()})),
            InputError::Shape
        );
        assert_eq!(
            parse_error(json!({"endpoint": 1, "token": TEST_TOKEN})),
            InputError::Shape
        );
        assert_eq!(
            parse_error(json!({"endpoint": "bad", "token": TEST_TOKEN})),
            InputError::Endpoint
        );
        assert_eq!(
            parse_error(json!({"endpoint": valid_endpoint(), "token": "a\nb"})),
            InputError::Token
        );
        assert_eq!(
            parse_error(json!({"state": "on", "reason": "x"})),
            InputError::Shape
        );
    }

    #[test]
    fn 调试输出不含令牌和端点原值() {
        let endpoint = valid_endpoint();
        let target = NotifyTarget {
            endpoint: endpoint.clone(),
            token: Secret::new(TEST_TOKEN.to_owned()),
        };
        let debug = format!("{target:?}");
        assert!(debug.contains("Secret(***)"));
        assert!(debug.contains("endpoint_len"));
        assert!(!debug.contains(TEST_TOKEN));
        assert!(!debug.contains(&endpoint));

        let input = parse_input(json!({
            "endpoint": endpoint,
            "token": TEST_TOKEN,
        }))
        .unwrap();
        let debug = format!("{input:?}");
        assert!(!debug.contains(TEST_TOKEN));
        assert!(!debug.contains(&endpoint));
    }

    #[test]
    fn 输入错误文本是不含输入值的固定措辞() {
        let endpoint = valid_endpoint();
        for error in [InputError::Endpoint, InputError::Token, InputError::Shape] {
            let text = error.to_string();
            assert!(!text.contains(&endpoint));
            assert!(!text.contains(TEST_TOKEN));
        }
        assert_eq!(InputError::Endpoint.to_string(), "地址格式不符");
        assert_eq!(InputError::Token.to_string(), "令牌格式不符");
        assert_eq!(InputError::Shape.to_string(), "推送参数格式不符");
    }
}
