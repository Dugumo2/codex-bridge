//! cxb-broker：每个工作区一个的 broker 进程。
//!
//! 本 crate 同时提供库和二进制：纯逻辑（帧、消息分类、认领状态机）
//! 放在库里，便于不起进程做表驱动单测。

pub mod appserver;
pub mod claim;
pub mod cli;
pub mod core;
pub mod endpoint;
pub mod error;
pub mod i18n;
pub mod inbox;
pub mod ipc;
pub mod job;
pub mod launch;
pub mod logging;
pub mod notify;
pub mod policy;
pub mod proto;
pub mod relations;
pub mod requests;
pub mod results;
pub mod rollout;
pub mod runs;
pub mod serve;
pub mod stop;
pub mod store;
pub mod subagent_join;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(unix)]
mod unix_dir;
pub mod watchdog;
