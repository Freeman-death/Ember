use ember::agent::TurnStats;

pub(crate) fn print_stats(label: &str, stats: &TurnStats) {
    eprintln!(
        "[{label}] rounds={} usage(input={}, output={}, total={})",
        stats.rounds, stats.input_tokens, stats.output_tokens, stats.total_tokens
    );
}
