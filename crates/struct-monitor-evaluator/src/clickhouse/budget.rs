//! Condition evaluation reads share 60 seconds. Rollup catalog and `IngestedAt` readiness
//! reads are outside that budget. ClickHouse's `max_execution_time` is capped at 30 seconds
//! or the remaining budget, whichever is shorter. The shared deadline covers connection
//! waits and retries too. Expiry closes the connection and late results are rejected.

use tokio::time::Instant;

use struct_ql::pyfmt::float_repr;
use struct_ql::SettingValue;

/// `CONDITION_TIME_BUDGET_SECONDS`.
pub const CHECK_BUDGET_SECONDS: f64 = 60.0;
/// Server-side execution limit for a single read, in seconds.
pub const MAX_EXECUTION_TIME_SECONDS: f64 = 30.0;
/// `MIN_EXECUTION_TIME_SECONDS`: ClickHouse rounds less to 0, which means no limit.
pub const MIN_EXECUTION_TIME_SECONDS: f64 = 0.001;

/// One check's budget, on the runtime's clock (so paused-time tests control it).
#[derive(Clone, Copy, Debug)]
pub struct CheckBudget {
    budget_seconds: f64,
    ends_at: Instant,
}

/// The budget is gone (`ConditionTimeBudgetError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetSpent {
    pub message: String,
}

impl CheckBudget {
    /// A budget of `budget_seconds` starting now: create it before the check's first read.
    pub fn start(budget_seconds: f64) -> CheckBudget {
        let seconds = if budget_seconds.is_finite() {
            budget_seconds.max(0.0)
        } else {
            0.0
        };
        CheckBudget {
            budget_seconds,
            ends_at: Instant::now() + std::time::Duration::from_secs_f64(seconds),
        }
    }

    /// Seconds left (never negative).
    pub fn remaining(&self) -> f64 {
        self.ends_at
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
    }

    pub fn ends_at(&self) -> Instant {
        self.ends_at
    }

    /// `ConditionTimeBudgetError`'s text: `the condition used its whole 60 s time budget; <fix>`.
    pub fn spent(&self) -> BudgetSpent {
        BudgetSpent {
            message: format!(
                "the condition used its whole {} s time budget; shorten its windows, add a service.name filter, \
                 or filter and group on rollup dimensions so rollups serve it",
                format_g(self.budget_seconds)
            ),
        }
    }

    /// `check()`: the work after the last read counts too.
    pub fn check(&self) -> Result<(), BudgetSpent> {
        if self.remaining() <= 0.0 {
            Err(self.spent())
        } else {
            Ok(())
        }
    }

    /// `query_settings`: `settings` with `max_execution_time` capped at the time left and at 30 s, as
    /// URL values. A caller's value is kept only when lower and at least 1 ms. Refused with less than a
    /// second left.
    pub fn cap(
        &self,
        settings: &[(String, SettingValue)],
    ) -> Result<Vec<(String, String)>, BudgetSpent> {
        let left = (self.remaining() * 1000.0).floor() / 1000.0;
        if left < 1.0 {
            return Err(self.spent());
        }
        let mut out: Vec<(String, String)> = settings
            .iter()
            .map(|(name, value)| {
                let text = match value {
                    SettingValue::Int(number) => number.to_string(),
                    // clickhouse-connect sends `str(value)`: Python's repr of a float.
                    SettingValue::Float(number) => struct_ql::pyfmt::float_repr(*number),
                    SettingValue::Str(text) => text.clone(),
                };
                (name.clone(), text)
            })
            .collect();
        let asked = out
            .iter()
            .find(|(name, _)| name == "max_execution_time")
            .and_then(|(_, value)| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        let kept = if asked >= MIN_EXECUTION_TIME_SECONDS {
            asked
        } else {
            MAX_EXECUTION_TIME_SECONDS
        };
        let cap = kept.min(MAX_EXECUTION_TIME_SECONDS).min(left);
        let text = if cap.fract() == 0.0 {
            format!("{}", cap as i64)
        } else {
            float_repr(cap)
        };
        match out
            .iter_mut()
            .find(|(name, _)| name == "max_execution_time")
        {
            Some(slot) => slot.1 = text,
            None => out.push(("max_execution_time".into(), text)),
        }
        Ok(out)
    }
}

/// Python's `format(x, "g")` for the budget's seconds (60 → `60`, 0.5 → `0.5`).
fn format_g(value: f64) -> String {
    struct_ql::pyfmt::format_g(value)
}
