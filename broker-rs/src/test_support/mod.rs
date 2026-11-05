//! 各模块单测共用的测试驱动；不进入生产编译。
#[allow(dead_code)]
pub(crate) mod rollout;
pub(crate) mod status_read;
pub(crate) mod subagent;

pub(crate) mod background;

// 各模块单测可复用；独立集成测试也按 path 引入同一实现。
#[allow(dead_code)]
pub(crate) mod subagent_join;
