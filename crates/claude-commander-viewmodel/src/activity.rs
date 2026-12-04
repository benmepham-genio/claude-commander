//! What a session is doing, from the operator's point of view.
//!
//! A session's lifecycle [`SessionStatus`] and its detected [`AgentState`] are
//! two separate signals; an operator asking "what's going on" wants one answer.
//! [`Activity::classify`] folds them together. The wording a frontend puts on
//! each activity is its own business — this module only decides which one a
//! session is in, and the order they are reported in.

use claude_commander_protocol::session::{AgentState, SessionStatus};

/// One session's activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Activity {
    /// The agent is waiting on the operator (a permission prompt, a question).
    NeedsInput,
    /// The agent (or a git operation on its worktree) is busy.
    Working,
    /// Running and at its prompt, or running with an undetectable state.
    Idle,
    /// A cascade merge paused on a conflict in this session
    /// ([`SessionStatus::CascadePaused`]).
    Paused,
    /// Not running.
    Stopped,
}

impl Activity {
    /// Every activity, most urgent first: the order a summary reports them in.
    pub const ALL: [Self; 5] = [
        Self::NeedsInput,
        Self::Working,
        Self::Idle,
        Self::Paused,
        Self::Stopped,
    ];

    /// Classify a session from its lifecycle status and detected agent state.
    ///
    /// The lifecycle status wins: a stale agent state never makes a stopped or
    /// paused session look busy. Takes the two scalars rather than a session
    /// DTO so any frontend's session type can call it.
    pub fn classify(status: SessionStatus, agent: Option<AgentState>) -> Self {
        match status {
            SessionStatus::Stopped => Self::Stopped,
            SessionStatus::CascadePaused => Self::Paused,
            SessionStatus::Creating | SessionStatus::Merging | SessionStatus::Pushing => {
                Self::Working
            }
            SessionStatus::Running => match agent {
                Some(AgentState::WaitingForInput) => Self::NeedsInput,
                Some(AgentState::Working) => Self::Working,
                Some(AgentState::Idle | AgentState::Unknown) | None => Self::Idle,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_maps_status_and_agent_state() {
        let running = SessionStatus::Running;
        assert_eq!(
            Activity::classify(running, Some(AgentState::WaitingForInput)),
            Activity::NeedsInput
        );
        assert_eq!(
            Activity::classify(running, Some(AgentState::Working)),
            Activity::Working
        );
        assert_eq!(
            Activity::classify(running, Some(AgentState::Idle)),
            Activity::Idle
        );
        assert_eq!(Activity::classify(running, None), Activity::Idle);
        // A stale agent state never outranks the lifecycle status.
        assert_eq!(
            Activity::classify(SessionStatus::Stopped, Some(AgentState::WaitingForInput)),
            Activity::Stopped
        );
        assert_eq!(
            Activity::classify(SessionStatus::CascadePaused, None),
            Activity::Paused
        );
        assert_eq!(
            Activity::classify(SessionStatus::Creating, None),
            Activity::Working
        );
    }

    #[test]
    fn all_lists_every_activity_once_most_urgent_first() {
        assert_eq!(Activity::ALL[0], Activity::NeedsInput);
        assert_eq!(Activity::ALL[4], Activity::Stopped);
        let unique: std::collections::HashSet<_> = Activity::ALL.iter().collect();
        assert_eq!(unique.len(), Activity::ALL.len());
    }
}
