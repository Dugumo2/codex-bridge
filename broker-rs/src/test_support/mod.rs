//! 共同测试驱动由各路填充；不进入生产编译。
#![allow(dead_code)] // 骨架签名暂未被测试使用，状态读取和子代理功能启用后移除。
pub(crate) mod status_read;
pub(crate) mod subagent;
