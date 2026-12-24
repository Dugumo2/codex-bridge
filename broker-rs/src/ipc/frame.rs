//! 行帧：每行一条 UTF-8 JSON，以 `\n` 分隔。
//!
//! 规则：
//! - 按行 trim，忽略空行；
//! - 在 `\n` 字节处切分再逐行解码，所以跨读块的多字节字符会先拼好再解码；
//!   非法 UTF-8 用替换字符解码，与上游 `setEncoding("utf8")` 的行为一致；
//! - EOF 时没有换行的尾巴直接丢弃（调用方丢弃 [`LineFramer`] 即可）；
//! - 未换行的数据累计超过 [`MAX_PENDING_BYTES`] 就报溢出，调用方断开连接。
//!   上游按 UTF-16 字符数、在切行之前检查整块；这里按 UTF-8 字节数、只计未换行部分，
//!   是有意偏离；ASCII 输入不受两种计法影响。

use thiserror::Error;

use crate::appserver::envelope::{EnvelopeScanner, OversizeEnvelope};
use crate::i18n::trf;

/// 单连接未换行数据的上限：10 MiB（上游 rpc.ts:22）。
pub const MAX_PENDING_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("{}", trf!("连接上未换行的数据超过 {} 字节", "The connection received more than {} bytes without a line break", .limit))]
pub struct FrameOverflow {
    pub limit: usize,
}

#[derive(Debug)]
pub struct LineFramer {
    pending: Vec<u8>,
    /// `pending` 中已确认没有 `\n` 的前缀长度，避免每次从头扫描（大块无换行输入时为线性开销）。
    scanned: usize,
    limit: usize,
}

impl Default for LineFramer {
    fn default() -> Self {
        Self::with_limit(MAX_PENDING_BYTES)
    }
}

impl LineFramer {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            scanned: 0,
            limit,
        }
    }

    /// 追加一块读到的字节，返回其中完整的非空行（已 trim）。
    /// 返回溢出错误时，本块中的行一并丢弃，调用方应断开连接。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, FrameOverflow> {
        self.pending.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut consumed = 0;
        let mut search_from = self.scanned;
        while let Some(offset) = self.pending[search_from..].iter().position(|&b| b == b'\n') {
            let end = search_from + offset;
            let text = String::from_utf8_lossy(&self.pending[consumed..end]);
            let line = text.trim();
            if !line.is_empty() {
                lines.push(line.to_owned());
            }
            consumed = end + 1;
            search_from = consumed;
        }
        self.pending.drain(..consumed);
        self.scanned = self.pending.len();
        if self.pending.len() > self.limit {
            return Err(FrameOverflow { limit: self.limit });
        }
        Ok(lines)
    }

    /// 尚未换行的字节数。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// app-server 方向一帧的产出：一条完整行，或一条超大行的信封标记。
#[derive(Debug, Clone, PartialEq)]
pub enum FramedInbound {
    /// 完整行（已 trim，不含换行）。
    Line(String),
    /// 一条超过上限的行；正文已丢弃，只保留扫描出的信封。
    Oversize(OversizeEnvelope),
}

/// app-server 方向的行帧器：超过上限的行不再断开连接，而是边丢正文边扫出
/// 信封，按原顺序产出 [`FramedInbound::Oversize`] 标记。
///
/// 与 [`LineFramer`] 的差异：
/// - 逐行按线上字节计数（从上一个 `\n` 之后到这个 `\n` 之前），正好到上限
///   的行照常交付，多一字节才算超大（[`LineFramer`] 只对未换行尾巴报错）；
/// - 超大行进入丢弃模式：已缓冲的部分喂给 [`EnvelopeScanner`] 后释放，之后
///   的字节边扫边丢直到 `\n`，在换行处产出标记；标记前后的正常行仍按序产出；
/// - 内存保持在上限加一小块信封以内。
pub struct AppFramer {
    pending: Vec<u8>,
    /// `pending` 中已确认没有 `\n` 的前缀长度。
    scanned: usize,
    limit: usize,
    /// 处于丢弃模式时的信封扫描器。
    scanner: Option<EnvelopeScanner>,
    /// 当前这条线已喂给扫描器的线上字节数。
    line_bytes: usize,
}

impl Default for AppFramer {
    fn default() -> Self {
        Self::with_limit(MAX_PENDING_BYTES)
    }
}

impl AppFramer {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            scanned: 0,
            limit,
            scanner: None,
            line_bytes: 0,
        }
    }

    /// 追加一块读到的字节，按原顺序返回完整的非空行与超大行标记。
    pub fn push(&mut self, chunk: &[u8]) -> Vec<FramedInbound> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut consumed = 0;
        let mut search_from = self.scanned;
        while let Some(offset) = self.pending[search_from..].iter().position(|&b| b == b'\n') {
            let end = search_from + offset;
            // 本条线的线上字节数：已喂扫描器的部分 + 本块内的部分（含 `\r`）。
            let line_len = self.line_bytes + (end - consumed);
            if self.scanner.is_some() || line_len > self.limit {
                let scanner = self.scanner.get_or_insert_with(EnvelopeScanner::new);
                scanner.push(&self.pending[consumed..end]);
                let bytes = self.line_bytes + (end - consumed);
                let scan = std::mem::take(scanner).finish();
                let envelope = OversizeEnvelope {
                    kind: scan.kind,
                    id: scan.id,
                    method: scan.method,
                    thread_id: scan.thread_id,
                    bytes: bytes as u64,
                    limit: self.limit as u64,
                };
                out.push(FramedInbound::Oversize(envelope));
                self.scanner = None;
                self.line_bytes = 0;
            } else {
                let text = String::from_utf8_lossy(&self.pending[consumed..end]);
                let line = text.trim();
                if !line.is_empty() {
                    out.push(FramedInbound::Line(line.to_owned()));
                }
            }
            consumed = end + 1;
            search_from = consumed;
        }
        // 未换行的尾巴：还在上限内则留到下一块；越线即进入丢弃模式，
        // 已缓冲的部分喂给扫描器后释放，之后边扫边丢直到 `\n`。
        let rest = self.pending.len() - consumed;
        if rest > self.limit {
            let scanner = self.scanner.get_or_insert_with(EnvelopeScanner::new);
            scanner.push(&self.pending[consumed..]);
            self.line_bytes += rest;
            consumed = self.pending.len();
        }
        self.pending.drain(..consumed);
        self.scanned = self.pending.len();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appserver::envelope::EnvelopeKind;

    #[test]
    fn 按换行切分并忽略空行和首尾空白() {
        let mut f = LineFramer::default();
        let lines = f.push(b"  {\"a\":1}  \n\n\r\n{\"b\":2}\r\n").unwrap();
        assert_eq!(lines, vec!["{\"a\":1}", "{\"b\":2}"]);
        assert_eq!(f.pending_len(), 0);
    }

    #[test]
    fn 跨块的行和多字节字符能拼好() {
        let mut f = LineFramer::default();
        let text = "{\"msg\":\"中文\"}\n".as_bytes();
        // 在「中」字的三个字节中间切开
        let cut = text.iter().position(|&b| b >= 0x80).unwrap() + 1;
        assert!(f.push(&text[..cut]).unwrap().is_empty());
        assert_eq!(f.push(&text[cut..]).unwrap(), vec!["{\"msg\":\"中文\"}"]);
    }

    #[test]
    fn 未换行的尾巴保留到下一块() {
        let mut f = LineFramer::default();
        assert_eq!(f.push(b"{\"a\":1}\n{\"b\"").unwrap(), vec!["{\"a\":1}"]);
        assert_eq!(f.pending_len(), "{\"b\"".len());
        assert_eq!(f.push(b":2}\n").unwrap(), vec!["{\"b\":2}"]);
    }

    #[test]
    fn 未换行数据超过上限时报溢出() {
        let mut f = LineFramer::with_limit(8);
        assert!(f.push(b"12345678").unwrap().is_empty());
        assert_eq!(f.push(b"9"), Err(FrameOverflow { limit: 8 }));
    }

    #[test]
    fn 已换行的数据不计入上限() {
        let mut f = LineFramer::with_limit(8);
        let lines = f.push(b"0123456789abcdef\n1234").unwrap();
        assert_eq!(lines, vec!["0123456789abcdef"]);
        assert_eq!(f.pending_len(), 4);
    }

    #[test]
    fn 非法_utf8_用替换字符解码() {
        let mut f = LineFramer::default();
        let lines = f.push(b"\xff{}\n").unwrap();
        assert_eq!(lines, vec!["\u{fffd}{}"]);
    }

    #[test]
    fn 十兆无换行输入分块推送开销为线性() {
        let mut f = LineFramer::default();
        let block = vec![b'x'; 64 * 1024];
        let mut overflowed = false;
        for _ in 0..170 {
            if f.push(&block).is_err() {
                overflowed = true;
                break;
            }
        }
        assert!(overflowed, "超过 10 MiB 时应报溢出");
    }

    #[test]
    fn app_framer_正常行照常交付() {
        let mut f = AppFramer::with_limit(64);
        let out = f.push(b"  {\"a\":1}  \n\n{\"b\":2}\r\n{\"c\":3}");
        assert_eq!(
            out,
            vec![
                FramedInbound::Line("{\"a\":1}".into()),
                FramedInbound::Line("{\"b\":2}".into()),
            ]
        );
        assert_eq!(f.push(b"\n"), vec![FramedInbound::Line("{\"c\":3}".into())]);
    }

    #[test]
    fn app_framer_正好到上限照常交付_超一字节出标记() {
        // 线上字节数 == limit 交付，+1 即超大。
        let mut f = AppFramer::with_limit(4);
        assert_eq!(f.push(b"abcd\n"), vec![FramedInbound::Line("abcd".into())]);
        let out = f.push(b"abcde\n");
        assert_eq!(out.len(), 1);
        match &out[0] {
            FramedInbound::Oversize(env) => {
                assert_eq!(env.bytes, 5);
                assert_eq!(env.limit, 4);
                assert_eq!(env.kind, EnvelopeKind::Unrecognized);
            }
            _ => panic!("应为超大标记"),
        }
        // `\r` 计入线上字节：`abcd\r` 是 5 字节。
        assert!(matches!(f.push(b"abcd\r\n")[0], FramedInbound::Oversize(_)));
    }

    #[test]
    fn app_framer_超大行前后顺序保持() {
        // 标记占原位置；前后正常行仍按序产出，跨块同理。
        let mut f = AppFramer::with_limit(8);
        let out = f.push(b"{\"a\":1}\n{\"id\":1,\"result\":{\"pad\":\"xxxxxxxxx\"}}\n{\"b\":2}\n");
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[0], FramedInbound::Line(l) if l == "{\"a\":1}"));
        match &out[1] {
            FramedInbound::Oversize(env) => {
                assert_eq!(env.kind, EnvelopeKind::Result);
                assert_eq!(env.id, Some(serde_json::json!(1)));
            }
            _ => panic!("应为超大标记"),
        }
        assert!(matches!(&out[2], FramedInbound::Line(l) if l == "{\"b\":2}"));
    }

    #[test]
    fn app_framer_丢弃模式跨块到换行才出标记() {
        // 超过上限后不产任何东西，直到换行。
        let mut f = AppFramer::with_limit(8);
        assert!(f.push(b"{\"id\":1").is_empty());
        assert!(f.push(b",\"result\":\"").is_empty());
        assert!(f.push(&[b'x'; 100]).is_empty());
        let out = f.push(b"\"}\n");
        assert_eq!(out.len(), 1);
        match &out[0] {
            FramedInbound::Oversize(env) => assert_eq!(env.kind, EnvelopeKind::Result),
            _ => panic!("应为超大标记"),
        }
        // 换行后恢复正常模式。
        assert_eq!(
            f.push(b"{\"a\":1}\n"),
            vec![FramedInbound::Line("{\"a\":1}".into())]
        );
    }

    #[test]
    fn app_framer_超大行非法_json_出_unrecognized() {
        let mut f = AppFramer::with_limit(8);
        let out = f.push(b"not json at all here\n{\"a\":1}\n");
        assert!(
            matches!(&out[0], FramedInbound::Oversize(env) if env.kind == EnvelopeKind::Unrecognized)
        );
        assert!(matches!(&out[1], FramedInbound::Line(_)));
    }
}
