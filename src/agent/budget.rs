use crate::config::BudgetConfig;

/// Pure supervisor budget check for one child. Returns the stop reason
/// (naming the exceeded field, its limit, and the observed value) when
/// any cap is exceeded, else `None`. A limit of `0` disables that cap.
/// At-limit is OK; strictly over is an exceedance (same convention as
/// `check_budget` for the root turn).
pub fn child_budget_exceeded(
    rounds: u64,
    total_tokens: u64,
    tool_calls: u64,
    elapsed_secs: i64,
    budget: &BudgetConfig,
) -> Option<String> {
    if budget.child_max_rounds > 0 && rounds > budget.child_max_rounds {
        return Some(format!(
            "budget exceeded: child_max_rounds limit {} exceeded (rounds={})",
            budget.child_max_rounds, rounds
        ));
    }
    if budget.child_max_total_tokens > 0 && total_tokens > budget.child_max_total_tokens {
        return Some(format!(
            "budget exceeded: child_max_total_tokens limit {} exceeded (total_tokens={})",
            budget.child_max_total_tokens, total_tokens
        ));
    }
    if budget.child_max_tool_calls > 0 && tool_calls > budget.child_max_tool_calls {
        return Some(format!(
            "budget exceeded: child_max_tool_calls limit {} exceeded (tool_calls={})",
            budget.child_max_tool_calls, tool_calls
        ));
    }
    if budget.child_timeout_secs > 0 && elapsed_secs > budget.child_timeout_secs {
        return Some(format!(
            "budget exceeded: child_timeout_secs limit {} exceeded (elapsed_secs={})",
            budget.child_timeout_secs, elapsed_secs
        ));
    }
    None
}

/// Pure budget check for a turn so far. A limit of `0` means unlimited for
/// that field. At-limit is OK; strictly over the limit is an error naming
/// the cap and its limit.
pub fn check_budget(rounds: usize, total_tokens: u64, budget: &BudgetConfig) -> Result<(), String> {
    if budget.max_rounds_per_turn > 0 && rounds as u64 > budget.max_rounds_per_turn {
        return Err(format!(
            "budget exceeded: max_rounds_per_turn limit {} exceeded (rounds={})",
            budget.max_rounds_per_turn, rounds
        ));
    }
    if budget.max_total_tokens_per_turn > 0 && total_tokens > budget.max_total_tokens_per_turn {
        return Err(format!(
            "budget exceeded: max_total_tokens_per_turn limit {} exceeded (total_tokens={})",
            budget.max_total_tokens_per_turn, total_tokens
        ));
    }
    Ok(())
}
