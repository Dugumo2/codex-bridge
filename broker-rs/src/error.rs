use crate::i18n::trf;
use thiserror::Error;

/// broker 进程级错误：导致 `serve` 或 `launch` 无法继续、需要以非零码退出的情况。
/// 单条消息的处理错误不走这里，而是按 JSON-RPC 错误码回给对端（见 [`crate::proto::code`]）。
#[derive(Debug, Error)]
pub enum BrokerError {
    #[error("{}", trf!("无效的端点「{}」：必须以 unix: 或 pipe: 开头", "Invalid endpoint \"{}\": it must start with unix: or pipe:", .0))]
    EndpointPrefix(String),
    #[error("{}", trf!("无效的端点「{}」：路径为空", "Invalid endpoint \"{}\": the path is empty", .0))]
    EndpointEmpty(String),
    /// 每个平台只接受自己的本机端点。
    #[cfg_attr(windows, error("{}", trf!("当前平台不支持端点「{}」，Windows 上请用 pipe:", "Endpoint \"{}\" is not supported on this platform; use pipe: on Windows", .0)))]
    #[cfg_attr(unix, error("{}", trf!("当前平台不支持端点「{}」，Unix 上请用 unix:", "Endpoint \"{}\" is not supported on this platform; use unix: on Unix", .0)))]
    UnsupportedEndpoint(String),
    /// launch 两次创建 serve 都失败。
    #[error("{}", trf!("拉起 serve 失败：{}", "Starting serve failed: {}", .0))]
    Launch(#[from] crate::launch::LaunchFailed),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
