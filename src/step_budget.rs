//! Per-peer step budget, including compaction and a final tool-free turn.
use anyhow::{Result, ensure};

/// The instruction for the last call.
pub const FORCE_ANSWER: &str = "[SYSTEM: You have reached your maximum number of steps. Tools are disabled. Give your final answer as text now, based on what you have done so far.]";

#[derive(Clone, Copy, Debug, Default)]
pub struct StepBudget {
    /// Model calls per peer, compaction calls included.
    pub calls: Option<usize>,
    /// Append a budget counter at the first call, at 50/75/90/95% and at the last.
    pub reminders: bool,
    /// Once `calls` are spent, make one last call with tools disabled.
    pub final_answer: bool,
}

impl StepBudget {
    pub fn validate(&self, max_steps: Option<usize>) -> Result<()> {
        ensure!(
            self.calls.is_none_or(|calls| calls > 0),
            "step budget must be positive when supplied"
        );
        ensure!(
            self.calls.is_some() || !(self.reminders || self.final_answer),
            "budget reminders and the final answer need a step budget"
        );
        // A final answer and a compaction before it run past the budget.
        ensure!(
            self.calls
                .zip(max_steps)
                .is_none_or(|(calls, max_steps)| calls.saturating_add(2) <= max_steps),
            "max_steps must leave two calls after the step budget"
        );
        Ok(())
    }

    fn enabled(&self) -> bool {
        self.calls.is_some() && (self.reminders || self.final_answer)
    }

    /// Budget guidance for the system prompt, which compaction preserves.
    pub fn instructions(&self) -> Option<String> {
        let calls = self.calls.filter(|_| self.enabled())?;
        let mut text = format!(
            "You have up to {calls} model calls. Each response spends one, as does a context \
             compaction. [Step budget: ...] messages are harness status; count later calls from \
             the latest counter."
        );
        if self.final_answer {
            text.push_str(
                " When they are spent you get one last response for your final answer, with tools \
                 disabled. Save any required files before the budget runs out.",
            );
        }
        Some(text)
    }

    /// Whether the call after `step` calls gets a counter: at a milestone, or first
    /// after a compaction, which drops the earlier counters.
    pub fn reminder_due(&self, step: usize, compacted: bool) -> bool {
        let Some(calls) = self.calls.filter(|_| self.reminders) else {
            return false;
        };
        // Milestones round down and coincide for small budgets.
        step < calls
            && (compacted
                || step == 0
                || step + 1 == calls
                || [50, 75, 90, 95]
                    .iter()
                    .any(|percent| step == calls.saturating_mul(*percent) / 100))
    }

    /// The counter for the call after `step` calls, for the user turn before it.
    pub fn reminder(&self, step: usize) -> String {
        let calls = self.calls.unwrap_or_default();
        let call = step + 1;
        let remaining = calls.saturating_sub(call);
        let last = if self.final_answer && remaining == 0 {
            " Your next response is your last: give your final answer."
        } else {
            ""
        };
        format!("[Step budget: call {call}/{calls}; {remaining} calls remain afterward.{last}]")
    }

    /// Whether the call after `step` calls is the last, for the final answer.
    pub fn final_answer_due(&self, step: usize) -> bool {
        self.final_answer && self.calls.is_some_and(|calls| step >= calls)
    }
}
