//! Small deterministic agent loop for coordinating the paper trader.
//!
//! Agents do not place orders or invent signals. They read the shared state,
//! decide which bounded objective is salient, and return an observation or a
//! task for the existing strategy authority to handle.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKind {
    Orchestrator,
    Execution,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentTask {
    ObserveMarket,
    EvaluatePaperExecution,
    RunResearchCycle,
    VerifyCompletion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedAgentState {
    pub goals: Vec<String>,
    pub history: Vec<String>,
    pub current_focus: AgentTask,
    pub last_owner: AgentKind,
    pub cycle: u64,
}

impl Default for SharedAgentState {
    fn default() -> Self {
        Self {
            goals: vec!["Protect paper account".into(), "Improve validated BTCUSDT strategy".into()],
            history: Vec::new(),
            current_focus: AgentTask::ObserveMarket,
            last_owner: AgentKind::Orchestrator,
            cycle: 0,
        }
    }
}

impl SharedAgentState {
    pub fn record(&mut self, owner: AgentKind, note: impl Into<String>) {
        self.last_owner = owner;
        self.history.push(note.into());
        const MAX_HISTORY: usize = 64;
        if self.history.len() > MAX_HISTORY {
            self.history.drain(..self.history.len() - MAX_HISTORY);
        }
    }
}

/// The salience loop: choose one bounded objective, let an agent report, then
/// update shared state. The returned task is consumed by the existing runner.
#[derive(Debug, Default)]
pub struct AgentOrchestrator {
    pub state: SharedAgentState,
}

impl AgentOrchestrator {
    pub fn step(&mut self, running: bool, has_position: bool, research_pending: bool) -> AgentTask {
        self.state.cycle = self.state.cycle.saturating_add(1);
        let task = if !running {
            AgentTask::VerifyCompletion
        } else if has_position {
            AgentTask::EvaluatePaperExecution
        } else if research_pending {
            AgentTask::RunResearchCycle
        } else {
            AgentTask::ObserveMarket
        };
        self.state.current_focus = task.clone();
        self.state.record(AgentKind::Orchestrator, format!("cycle {} -> {:?}", self.state.cycle, task));
        task
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_prioritizes_position_safety() {
        let mut loop_ = AgentOrchestrator::default();
        assert_eq!(loop_.step(true, true, true), AgentTask::EvaluatePaperExecution);
        assert_eq!(loop_.step(false, false, false), AgentTask::VerifyCompletion);
        assert!(loop_.state.history.len() == 2);
    }
}
