//! Host fuel for one interpreter evaluation.
//!
//! A [`FuelBudget`] is optional. When both limits are unset the interpreter
//! does not count steps and does not read a clock. When a limit is set, the
//! interpreter charges one step at each loop iteration, call, and recursive
//! entry, and stops with [`FuelExhausted`] before the next one. The meter is
//! local to that evaluation, so the session stays usable afterwards.

use std::fmt;
use std::time::Duration;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::time::Instant;

use grapheme_artifact::MirSpan;

/// How many steps one evaluation may take, and how long it may run.
///
/// Both fields unset ([`FuelBudget::unset`], the default) leaves the
/// interpreter on its existing path: no counter, no clock.
///
/// `timeout` is checked only at the same boundaries as `max_steps`. On
/// `wasm32-unknown-unknown`, where `Instant` is not available, a timeout is
/// not enforced; `max_steps` still is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FuelBudget {
    /// Successful loop, call, and recursion boundaries allowed in one eval.
    /// The next boundary stops the eval. `None` does not count.
    pub max_steps: Option<u64>,
    /// Wall-clock limit measured from the start of the eval. `None` does not
    /// read a clock. [`Duration::ZERO`] stops at the first charged boundary.
    pub timeout: Option<Duration>,
}

impl FuelBudget {
    /// No step limit and no deadline.
    pub const fn unset() -> Self {
        Self {
            max_steps: None,
            timeout: None,
        }
    }

    /// Stop after `max_steps` charged boundaries. No deadline.
    pub const fn steps(max_steps: u64) -> Self {
        Self {
            max_steps: Some(max_steps),
            timeout: None,
        }
    }

    /// Stop at the first charged boundary once `timeout` has elapsed. No step limit.
    pub const fn timeout(timeout: Duration) -> Self {
        Self {
            max_steps: None,
            timeout: Some(timeout),
        }
    }

    /// Keep the step limit and set a deadline.
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Keep the deadline and set a step limit.
    pub const fn with_steps(mut self, max_steps: u64) -> Self {
        self.max_steps = Some(max_steps);
        self
    }

    /// True when the host has not set either limit.
    pub const fn is_unset(self) -> bool {
        self.max_steps.is_none() && self.timeout.is_none()
    }
}

/// Which limit stopped the evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuelStop {
    /// [`FuelBudget::max_steps`] was reached.
    Steps,
    /// [`FuelBudget::timeout`] elapsed.
    Deadline,
}

/// 1-based source position of the loop, call, or view node being charged,
/// when the compiler recorded one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuelSpan {
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub column: u32,
}

impl FuelSpan {
    pub(crate) fn from_mir(span: Option<MirSpan>) -> Option<Self> {
        span.map(|span| Self {
            line: span.line,
            column: span.column,
        })
    }
}

impl fmt::Display for FuelSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// A fuel limit stopped the evaluation before it finished.
///
/// The session is not poisoned: the next eval starts a new meter from the
/// same budget. A mutation that stops here commits nothing. A task keeps
/// revisions it already committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuelExhausted {
    /// Which limit fired. When both would fire, [`FuelStop::Steps`] wins.
    pub stop: FuelStop,
    /// Boundaries charged successfully before the one that stopped the eval.
    pub steps: u64,
    /// The step limit, when the host set one.
    pub max_steps: Option<u64>,
    /// The deadline, when the host set one.
    pub timeout: Option<Duration>,
    /// Time from the start of the eval, when a deadline was set and a clock
    /// is available.
    pub elapsed: Option<Duration>,
    /// Source position of the boundary that stopped the eval, when known.
    pub span: Option<FuelSpan>,
}

impl fmt::Display for FuelExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.stop {
            FuelStop::Steps => write!(
                f,
                "fuel exhausted: step budget of {} reached after {} steps",
                self.max_steps.unwrap_or(self.steps),
                self.steps
            )?,
            FuelStop::Deadline => write!(
                f,
                "fuel exhausted: deadline of {:?} reached after {} steps",
                self.timeout.unwrap_or_default(),
                self.steps
            )?,
        }
        if let Some(span) = self.span {
            write!(f, " at {span}")?;
        }
        Ok(())
    }
}

impl std::error::Error for FuelExhausted {}

/// Per-eval counter. Inactive meters return from [`FuelMeter::charge`]
/// without incrementing or reading a clock.
#[derive(Debug)]
pub(crate) struct FuelMeter {
    active: bool,
    steps: u64,
    max_steps: Option<u64>,
    timeout: Option<Duration>,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    started: Option<Instant>,
    span: Option<FuelSpan>,
}

impl FuelMeter {
    pub(crate) fn off() -> Self {
        Self {
            active: false,
            steps: 0,
            max_steps: None,
            timeout: None,
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            started: None,
            span: None,
        }
    }

    pub(crate) fn start(budget: FuelBudget) -> Self {
        if budget.is_unset() {
            return Self::off();
        }
        Self {
            active: true,
            steps: 0,
            max_steps: budget.max_steps,
            timeout: budget.timeout,
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            started: budget.timeout.map(|_| Instant::now()),
            span: None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// Charge one loop, call, or recursion boundary.
    ///
    /// `span` is the source position of that boundary. An inactive meter
    /// ignores it and returns `Ok`.
    #[inline(always)]
    pub(crate) fn charge(&mut self, span: Option<FuelSpan>) -> Result<(), FuelExhausted> {
        if !self.active {
            return Ok(());
        }
        self.charge_active(span)
    }

    fn charge_active(&mut self, span: Option<FuelSpan>) -> Result<(), FuelExhausted> {
        if let Some(max_steps) = self.max_steps
            && self.steps >= max_steps
        {
            return Err(self.exhausted(FuelStop::Steps, span));
        }
        if self.deadline_reached() {
            return Err(self.exhausted(FuelStop::Deadline, span));
        }
        self.steps = self.steps.saturating_add(1);
        if span.is_some() {
            self.span = span;
        }
        Ok(())
    }

    fn exhausted(&self, stop: FuelStop, span: Option<FuelSpan>) -> FuelExhausted {
        FuelExhausted {
            stop,
            steps: self.steps,
            max_steps: self.max_steps,
            timeout: self.timeout,
            elapsed: self.elapsed(),
            span: span.or(self.span),
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn deadline_reached(&self) -> bool {
        match (self.started, self.timeout) {
            (Some(started), Some(timeout)) => started.elapsed() >= timeout,
            _ => false,
        }
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    fn deadline_reached(&self) -> bool {
        let _ = self.timeout;
        false
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn elapsed(&self) -> Option<Duration> {
        self.started.map(|started| started.elapsed())
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    fn elapsed(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_meter_does_not_count() {
        let mut meter = FuelMeter::start(FuelBudget::unset());
        for _ in 0..1_000 {
            meter.charge(None).unwrap();
        }
        assert!(!meter.is_active());
        assert_eq!(meter.steps, 0);
    }

    #[test]
    fn step_budget_stops_on_the_next_boundary() {
        let mut meter = FuelMeter::start(FuelBudget::steps(2));
        let at = Some(FuelSpan { line: 4, column: 1 });
        meter.charge(at).unwrap();
        meter.charge(at).unwrap();
        let err = meter.charge(at).unwrap_err();
        assert_eq!(err.stop, FuelStop::Steps);
        assert_eq!(err.steps, 2);
        assert_eq!(err.max_steps, Some(2));
        assert_eq!(err.span, at);
        assert!(err.elapsed.is_none());
        assert!(err.to_string().contains("step budget of 2"));
        assert!(err.to_string().contains("at 4:1"));
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[test]
    fn zero_deadline_stops_at_the_first_boundary() {
        let mut meter = FuelMeter::start(FuelBudget::timeout(Duration::ZERO));
        let err = meter.charge(None).unwrap_err();
        assert_eq!(err.stop, FuelStop::Deadline);
        assert_eq!(err.steps, 0);
        assert_eq!(err.timeout, Some(Duration::ZERO));
        assert!(err.elapsed.is_some());
    }
}
