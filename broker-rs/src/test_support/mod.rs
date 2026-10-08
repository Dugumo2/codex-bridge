//! 各模块单测共用的测试驱动；不进入生产编译。
#![allow(dead_code)] // 供各测试模块按需调用的辅助接口。
pub(crate) mod status_read;
pub(crate) mod subagent;
