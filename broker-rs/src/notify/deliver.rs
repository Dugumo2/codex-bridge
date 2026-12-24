//! 往本会话信箱投递两行通知帧。
//!
//! 投递前先把完整帧渲染好；连接与写入各有独立上限，失败不重试，也不读取对端回包。

use super::{validate_endpoint, NotifyTarget, Secret};
use crate::i18n::tr;
use serde::Serialize;
use std::io;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const PIPE_BUSY_RETRY: Duration = Duration::from_millis(50);
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

#[cfg(windows)]
type EndpointStream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(unix)]
type EndpointStream = tokio::net::UnixStream;

#[derive(Serialize)]
struct AuthLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    token: &'a str,
}

#[derive(Serialize)]
struct BodyLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: BodyMessage<'a>,
}

#[derive(Serialize)]
struct BodyMessage<'a> {
    role: &'static str,
    content: &'a str,
}

/// 认证行与正文行都由 serde_json 生成，保证正文里的控制字符不会拆出额外物理行。
pub fn frame(token: &Secret, text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    push_json_line(
        &mut out,
        AuthLine {
            kind: "auth",
            token: token.expose(),
        },
    );
    push_json_line(
        &mut out,
        BodyLine {
            kind: "user",
            message: BodyMessage {
                role: "user",
                content: text,
            },
        },
    );
    out
}

fn push_json_line(out: &mut Vec<u8>, value: impl Serialize) {
    out.extend(serde_json::to_vec(&value).expect("JSON 值可序列化"));
    out.push(b'\n');
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverFailure {
    InvalidEndpoint,
    NotFound,
    Refused,
    ConnectTimeout,
    WriteFailed,
    WriteTimeout,
    Unsupported,
}

impl DeliverFailure {
    pub fn reason(&self) -> &'static str {
        match self {
            DeliverFailure::InvalidEndpoint => tr("地址无效", "invalid address"),
            DeliverFailure::NotFound => tr("信箱不存在", "the inbox does not exist"),
            DeliverFailure::Refused => tr("连接被拒", "connection refused"),
            DeliverFailure::ConnectTimeout => tr("连接超时", "connecting timed out"),
            DeliverFailure::WriteFailed => tr("写入失败", "writing failed"),
            DeliverFailure::WriteTimeout => tr("写入超时", "writing timed out"),
            DeliverFailure::Unsupported => tr("平台不支持", "not supported on this platform"),
        }
    }
}

fn connect_failure(error: io::Error) -> DeliverFailure {
    match error.kind() {
        io::ErrorKind::NotFound => DeliverFailure::NotFound,
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::PermissionDenied => DeliverFailure::Refused,
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => DeliverFailure::ConnectTimeout,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => DeliverFailure::InvalidEndpoint,
        _ => DeliverFailure::Refused,
    }
}

#[cfg(windows)]
async fn connect_endpoint(endpoint: &str) -> Result<EndpointStream, DeliverFailure> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::time::{sleep, Instant};

    let started = Instant::now();
    loop {
        match ClientOptions::new().open(endpoint) {
            Ok(stream) => return Ok(stream),
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                if started.elapsed() >= CONNECT_TIMEOUT {
                    return Err(DeliverFailure::ConnectTimeout);
                }
                sleep(PIPE_BUSY_RETRY).await;
            }
            Err(error) => return Err(connect_failure(error)),
        }
    }
}

#[cfg(unix)]
async fn connect_endpoint(endpoint: &str) -> Result<EndpointStream, DeliverFailure> {
    match timeout(CONNECT_TIMEOUT, EndpointStream::connect(endpoint)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(connect_failure(error)),
        Err(_) => Err(DeliverFailure::ConnectTimeout),
    }
}

/// 投递一条已经渲染好的正文。返回「已投出」或固定分类的失败；不做重试。
pub async fn deliver(target: &NotifyTarget, text: &str) -> Result<(), DeliverFailure> {
    validate_endpoint(&target.endpoint).map_err(|_| DeliverFailure::InvalidEndpoint)?;
    let bytes = frame(&target.token, text);

    #[cfg(any(windows, unix))]
    {
        let mut stream = connect_endpoint(&target.endpoint).await?;
        let write = async {
            // 正常通知只有百余字节，单次写入；超长负载分块写，才能在对端不读时观察到写入背压。
            if bytes.len() <= 1024 {
                stream.write_all(&bytes).await?;
            } else {
                for chunk in bytes.chunks(1024) {
                    stream.write_all(chunk).await?;
                }
            }
            stream.flush().await?;
            stream.shutdown().await?;
            Ok::<(), io::Error>(())
        };
        return match timeout(WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(DeliverFailure::WriteFailed),
            Err(_) => Err(DeliverFailure::WriteTimeout),
        };
    }

    #[cfg(not(any(windows, unix)))]
    {
        let _ = bytes;
        Err(DeliverFailure::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::NotifyTarget;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Instant};

    #[cfg(windows)]
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    #[cfg(unix)]
    use tokio::net::UnixListener;

    const TEST_TOKEN: &str = "cxb-test-token-0123456789abcdef";

    fn unique_endpoint() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\cxb-notify-test-{}-{}", std::process::id(), n)
        }
        #[cfg(unix)]
        {
            format!("/tmp/cxb-notify-test-{}-{}.sock", std::process::id(), n)
        }
    }

    fn target(endpoint: String) -> NotifyTarget {
        NotifyTarget {
            endpoint,
            token: Secret::new(TEST_TOKEN.to_owned()),
        }
    }

    #[cfg(windows)]
    async fn read_pipe_to_end(server: NamedPipeServer) -> io::Result<Vec<u8>> {
        let mut server = server;
        server.connect().await?;
        let mut bytes = Vec::new();
        server.read_to_end(&mut bytes).await?;
        Ok(bytes)
    }

    #[cfg(unix)]
    async fn read_socket_to_end(listener: UnixListener, endpoint: String) -> io::Result<Vec<u8>> {
        let (mut stream, _) = listener.accept().await?;
        let _ = std::fs::remove_file(endpoint);
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        Ok(bytes)
    }

    #[test]
    fn 帧恰好两行且正文控制字符不拆行() {
        let text = "状态 \"引用\"\n第二行\0结束";
        let bytes = frame(&Secret::new(TEST_TOKEN.to_owned()), text);
        assert!(!bytes.starts_with(&[0xef, 0xbb]));
        assert!(bytes.ends_with(b"\n"));
        let encoded = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = encoded.split_inclusive('\n').collect();
        assert_eq!(lines.len(), 2, "实际帧：{encoded:?}");
        assert!(lines[0].ends_with('\n'));
        assert!(lines[1].ends_with('\n'));

        assert!(lines[0].starts_with("{\"type\":\"auth\",\"token\":"));
        assert!(lines[1].starts_with("{\"type\":\"user\",\"message\":{"));
        let auth: Value = serde_json::from_str(lines[0].trim_end_matches('\n')).unwrap();
        assert_eq!(
            auth,
            json!({
                "type": "auth",
                "token": TEST_TOKEN,
            })
        );
        let body: Value = serde_json::from_str(lines[1].trim_end_matches('\n')).unwrap();
        assert_eq!(body["type"], "user");
        assert_eq!(body["message"]["role"], "user");
        assert_eq!(body["message"]["content"], text);
    }

    #[tokio::test]
    async fn 投递先认证后正文且写完关闭() {
        let endpoint = unique_endpoint();
        #[cfg(windows)]
        let server_task = {
            let server = ServerOptions::new().create(&endpoint).unwrap();
            tokio::spawn(read_pipe_to_end(server))
        };
        #[cfg(unix)]
        let server_task = {
            let listener = UnixListener::bind(&endpoint).unwrap();
            tokio::spawn(read_socket_to_end(listener, endpoint.clone()))
        };

        let text = "状态 \"引用\"\n第二行\0结束";
        deliver(&target(endpoint.clone()), text).await.unwrap();
        let received = timeout(Duration::from_secs(5), server_task)
            .await
            .expect("等待服务端读完超时")
            .unwrap()
            .unwrap();
        assert!(received.ends_with(b"\n"));
        let encoded = String::from_utf8(received).unwrap();
        let lines: Vec<&str> = encoded.split_inclusive('\n').collect();
        assert_eq!(lines.len(), 2, "实际收到：{encoded:?}");

        let auth: Value = serde_json::from_str(lines[0].trim_end_matches('\n')).unwrap();
        assert_eq!(auth["type"], "auth");
        assert_eq!(auth["token"], TEST_TOKEN);
        let body: Value = serde_json::from_str(lines[1].trim_end_matches('\n')).unwrap();
        assert_eq!(body["type"], "user");
        assert_eq!(body["message"]["role"], "user");
        assert_eq!(body["message"]["content"], text);
    }

    #[tokio::test]
    async fn 信箱不存在立即返回固定分类() {
        let endpoint = unique_endpoint();
        let started = Instant::now();
        let failure = deliver(&target(endpoint), "状态").await.unwrap_err();
        assert!(
            matches!(failure, DeliverFailure::NotFound | DeliverFailure::Refused),
            "实际分类：{failure:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "耗时 {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn 非法地址不连接并返回地址无效() {
        let failure = deliver(&target("not-an-inbox-endpoint".to_owned()), "状态")
            .await
            .unwrap_err();
        assert_eq!(failure, DeliverFailure::InvalidEndpoint);
    }

    #[cfg(windows)]
    async fn hold_pipe_without_reading(server: NamedPipeServer) -> io::Result<()> {
        server.connect().await?;
        std::future::pending::<()>().await;
        drop(server);
        Ok(())
    }

    #[cfg(unix)]
    async fn hold_socket_without_reading(
        listener: UnixListener,
        endpoint: String,
    ) -> io::Result<()> {
        let (stream, _) = listener.accept().await?;
        let _ = std::fs::remove_file(endpoint);
        std::future::pending::<()>().await;
        drop(stream);
        Ok(())
    }

    #[tokio::test]
    async fn 对端不读取时写入在五秒内超时() {
        let endpoint = unique_endpoint();
        #[cfg(windows)]
        let server_task = {
            let server = ServerOptions::new()
                .in_buffer_size(1)
                .create(&endpoint)
                .unwrap();
            tokio::spawn(hold_pipe_without_reading(server))
        };
        #[cfg(unix)]
        let server_task = {
            let listener = UnixListener::bind(&endpoint).unwrap();
            tokio::spawn(hold_socket_without_reading(listener, endpoint.clone()))
        };

        let text = "x".repeat(4 * 1024 * 1024);
        let outcome = timeout(Duration::from_secs(8), deliver(&target(endpoint), &text))
            .await
            .expect("投递超出外层期限");
        assert_eq!(outcome.unwrap_err(), DeliverFailure::WriteTimeout);
        server_task.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn 管道持续忙碌时连接在五秒内超时() {
        let endpoint = unique_endpoint();
        let server = ServerOptions::new().create(&endpoint).unwrap();
        let connect_task = tokio::spawn(async move {
            server.connect().await.unwrap();
            server
        });
        let first_client = loop {
            match ClientOptions::new().open(&endpoint) {
                Ok(client) => break client,
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("第一个客户端连接失败：{error}"),
            }
        };
        let _server = timeout(Duration::from_secs(5), connect_task)
            .await
            .expect("服务端未接入第一个客户端")
            .unwrap();
        let _first_client = first_client;

        let started = Instant::now();
        let outcome = timeout(Duration::from_secs(8), deliver(&target(endpoint), "状态"))
            .await
            .expect("投递超出外层期限");
        assert_eq!(outcome.unwrap_err(), DeliverFailure::ConnectTimeout);
        assert!(started.elapsed() >= Duration::from_secs(5));
    }

    #[test]
    fn 失败原因是不含地址与令牌的固定词表() {
        let cases = [
            (DeliverFailure::InvalidEndpoint, "地址无效"),
            (DeliverFailure::NotFound, "信箱不存在"),
            (DeliverFailure::Refused, "连接被拒"),
            (DeliverFailure::ConnectTimeout, "连接超时"),
            (DeliverFailure::WriteFailed, "写入失败"),
            (DeliverFailure::WriteTimeout, "写入超时"),
            (DeliverFailure::Unsupported, "平台不支持"),
        ];
        for (failure, expected) in cases {
            assert_eq!(failure.reason(), expected);
            assert!(!failure.reason().contains(TEST_TOKEN));
            assert!(!failure.reason().contains("cxb-notify-test"));
        }
    }
}
