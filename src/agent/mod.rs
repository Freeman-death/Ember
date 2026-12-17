//! Agent session wiring: Infinity system construction, thread
//! attach-or-launch (resume), turn driving, pending-job reconciliation on
//! startup, and the `/model` selection flow.

pub mod budget;
pub mod children;
pub mod context;
mod interactive;
pub mod model;
pub mod prompt;
pub mod roles;
pub mod session;
pub mod supervisor;
mod workflow;
pub(crate) use workflow::WorkflowSession;

use crate::store::{SqliteConversationStore, SqliteStateStore};
use infinity_agent_core::system::local::LaunchingSystem;
use infinity_agent_core::system::NoRapHttp;
use std::sync::{Arc, Mutex};

pub type EmberSystem = LaunchingSystem<SqliteConversationStore, SqliteStateStore, NoRapHttp>;

/// Shared slot holding the running system. `LaunchingSystem` is not
/// `Clone` (it owns the router task handle), so the one system instance
/// lives here after `Session::start` builds it: the budget supervisor,
/// the stop-child control task, and `Session` itself all borrow it
/// from this slot (the `stop_child` *tool* only sends on a channel —
/// T00 Q7). `None` only before start completes and after
/// `Session::shutdown` takes the system out to wind it down.
pub type SystemSlot = Arc<Mutex<Option<EmberSystem>>>;

pub use budget::{check_budget, child_budget_exceeded};
pub use children::{reconcile_children_on_startup, stop_child_on_system};
pub use model::{build_registry, initial_selection};
pub use prompt::{assemble_prompt, is_worker_thread, EmberThreadConfigSource, PromptSectionBytes};
pub use session::{Session, SessionError, TurnStats};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BudgetConfig;

    fn make_budget(max_rounds: u64, max_tokens: u64) -> BudgetConfig {
        BudgetConfig {
            max_rounds_per_turn: max_rounds,
            max_total_tokens_per_turn: max_tokens,
            ..BudgetConfig::default()
        }
    }

    #[test]
    fn check_budget_at_limit_is_ok() {
        let budget = make_budget(2, 100);
        assert!(check_budget(0, 0, &budget).is_ok());
        assert!(check_budget(1, 99, &budget).is_ok());
        // Exactly at the limit on both caps is still OK.
        assert!(check_budget(2, 100, &budget).is_ok());
    }

    #[test]
    fn check_budget_over_rounds_limit_errs_naming_cap() {
        let budget = make_budget(2, 100);
        let err = check_budget(3, 0, &budget).unwrap_err();
        assert!(
            err.contains("max_rounds_per_turn"),
            "error should name the cap: {err}"
        );
        assert!(err.contains('2'), "error should name the limit: {err}");
    }

    #[test]
    fn check_budget_over_tokens_limit_errs_naming_cap() {
        let budget = make_budget(2, 100);
        let err = check_budget(0, 101, &budget).unwrap_err();
        assert!(
            err.contains("max_total_tokens_per_turn"),
            "error should name the cap: {err}"
        );
        assert!(err.contains("100"), "error should name the limit: {err}");
    }

    #[test]
    fn check_budget_unlimited_zeros_never_err() {
        let budget = make_budget(0, 0);
        assert!(check_budget(0, 0, &budget).is_ok());
        assert!(check_budget(10_000, 1_000_000, &budget).is_ok());
        assert!(check_budget(usize::MAX, u64::MAX, &budget).is_ok());
        // The default budget (rounds/tokens 0) is also unlimited.
        assert!(check_budget(999, u64::MAX, &BudgetConfig::default()).is_ok());
    }

    #[test]
    fn check_budget_each_field_independently_unlimited() {
        // Rounds unlimited, tokens capped.
        let budget = make_budget(0, 10);
        assert!(check_budget(1_000_000, 10, &budget).is_ok());
        assert!(check_budget(1_000_000, 11, &budget).is_err());
        // Tokens unlimited, rounds capped.
        let budget = make_budget(1, 0);
        assert!(check_budget(1, u64::MAX, &budget).is_ok());
        assert!(check_budget(2, u64::MAX, &budget).is_err());
    }

    #[test]
    fn child_budget_at_limits_is_ok() {
        let budget = BudgetConfig::default();
        // Exactly at every child limit is OK; zero disables a cap.
        assert!(child_budget_exceeded(20, 200_000, 40, 600, &budget).is_none());
        assert!(child_budget_exceeded(0, 0, 0, 0, &budget).is_none());
    }

    #[test]
    fn child_budget_exceeded_names_the_field() {
        let budget = BudgetConfig::default();
        let reason = child_budget_exceeded(21, 0, 0, 0, &budget).expect("rounds over");
        assert!(reason.contains("budget exceeded"), "{reason}");
        assert!(reason.contains("child_max_rounds"), "{reason}");
        assert!(reason.contains("20"), "{reason}");

        let reason = child_budget_exceeded(0, 200_001, 0, 0, &budget).expect("tokens over");
        assert!(reason.contains("child_max_total_tokens"), "{reason}");

        let reason = child_budget_exceeded(0, 0, 41, 0, &budget).expect("tool calls over");
        assert!(reason.contains("child_max_tool_calls"), "{reason}");
        assert!(reason.contains("41"), "{reason}");

        let reason = child_budget_exceeded(0, 0, 0, 601, &budget).expect("timeout over");
        assert!(reason.contains("child_timeout_secs"), "{reason}");
    }

    #[test]
    fn child_budget_zero_limits_disable_caps() {
        let budget = BudgetConfig {
            child_max_rounds: 0,
            child_max_total_tokens: 0,
            child_max_tool_calls: 0,
            child_timeout_secs: 0,
            ..BudgetConfig::default()
        };
        assert!(child_budget_exceeded(u64::MAX, u64::MAX, u64::MAX, i64::MAX, &budget).is_none());
    }

    #[test]
    fn turn_stats_merge_accumulates() {
        let mut merged = TurnStats {
            text: "a".into(),
            input_tokens: 1,
            output_tokens: 2,
            total_tokens: 3,
            rounds: 1,
        };
        merged.merge(&TurnStats {
            text: "b".into(),
            input_tokens: 10,
            output_tokens: 20,
            total_tokens: 30,
            rounds: 2,
        });
        assert_eq!(merged.text, "ab");
        assert_eq!(merged.input_tokens, 11);
        assert_eq!(merged.output_tokens, 22);
        assert_eq!(merged.total_tokens, 33);
        assert_eq!(merged.rounds, 3);
    }
}
