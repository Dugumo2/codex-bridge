//! 收敛事实入口；缺失上下文不能当作空树。

use crate::claim::Machine;
use crate::subagent_join::ConvergenceFacts;

impl Machine {
    pub fn convergence_facts(&self, _run_id: &str) -> Option<ConvergenceFacts> {
        None
    }
}
