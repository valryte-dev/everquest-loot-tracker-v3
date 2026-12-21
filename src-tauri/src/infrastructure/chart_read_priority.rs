//! Cooperative priority for the visible combat read path.
//! SQLite remains the source of truth. Reads use WAL snapshots and never
//! hold the writer gate, and writers yield only outside transactions.
use std::{
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

const MAX_WRITER_YIELD: Duration = Duration::from_millis(8);
const MIN_YIELD_SPACING: Duration = Duration::from_millis(150);
const RECENT_CHART_DEMAND: Duration = Duration::from_millis(1250);

#[derive(Default)]
struct State {
    readers: usize,
    last_yield: Option<Instant>,
    last_read: Option<Instant>,
    yields: u64,
    yielded_micros: u64,
    backlog_preemptions: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ChartPriorityStats {
    pub(crate) enabled: bool,
    pub(crate) writer_yields: u64,
    pub(crate) writer_yield_ms: f64,
    pub(crate) backlog_preemptions: u64,
}

pub(crate) struct ChartReadPriority {
    enabled: bool,
    state: Mutex<State>,
    readers_finished: Condvar,
}

impl Default for ChartReadPriority {
    fn default() -> Self {
        Self::new(!std::env::var_os("ELT_CHART_READ_PRIORITY").is_some_and(|v| v == "0"))
    }
}

impl ChartReadPriority {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            state: Mutex::new(State::default()),
            readers_finished: Condvar::new(),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(crate) fn begin(&self) -> Option<ChartReadLease<'_>> {
        if !self.enabled {
            return None;
        }
        let mut state = self.lock();
        state.readers += 1;
        state.last_read = Some(Instant::now());
        Some(ChartReadLease(self))
    }
    #[cfg(test)]
    pub(crate) fn active(&self) -> bool {
        self.enabled && self.lock().readers > 0
    }
    pub(crate) fn demand_recent(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let state = self.lock();
        state.readers > 0
            || state
                .last_read
                .is_some_and(|last| last.elapsed() < RECENT_CHART_DEMAND)
    }
    /// At most one short handoff per spacing window, even if chart windows
    /// read continuously. An early reader completion wakes the writer.
    pub(crate) fn yield_writer(&self, caught_up: bool) {
        if !self.enabled {
            return;
        }
        let mut state = self.lock();
        let now = Instant::now();
        if state.readers > 0 && !caught_up {
            // Charts only observe committed data. During a parser backlog,
            // pausing the writer makes the visible graph older, not faster.
            state.backlog_preemptions += 1;
            return;
        }
        if state.readers == 0
            || state
                .last_yield
                .is_some_and(|last| now.duration_since(last) < MIN_YIELD_SPACING)
        {
            return;
        }
        state.last_yield = Some(now);
        let (mut state, _) = self
            .readers_finished
            .wait_timeout_while(state, MAX_WRITER_YIELD, |state| state.readers > 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.yields += 1;
        state.yielded_micros = state
            .yielded_micros
            .saturating_add(now.elapsed().as_micros().min(u64::MAX as u128) as u64);
    }
    pub(crate) fn stats(&self) -> ChartPriorityStats {
        let state = self.lock();
        ChartPriorityStats {
            enabled: self.enabled,
            writer_yields: state.yields,
            writer_yield_ms: state.yielded_micros as f64 / 1000.0,
            backlog_preemptions: state.backlog_preemptions,
        }
    }
}

pub(crate) struct ChartReadLease<'a>(&'a ChartReadPriority);
impl Drop for ChartReadLease<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.readers -= 1;
        if state.readers == 0 {
            self.0.readers_finished.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn priority_is_bounded_and_inactive_when_no_chart_is_reading() {
        let lane = ChartReadPriority::new(true);
        lane.yield_writer(true);
        assert_eq!(lane.stats().writer_yields, 0);
        let first = lane.begin().unwrap();
        let second = lane.begin().unwrap();
        assert!(lane.active());
        lane.yield_writer(false);
        assert_eq!(lane.stats().backlog_preemptions, 1);
        assert_eq!(lane.stats().writer_yields, 0);
        lane.yield_writer(true);
        assert_eq!(lane.stats().writer_yields, 1);
        lane.yield_writer(true);
        assert_eq!(lane.stats().writer_yields, 1);
        drop(first);
        assert!(lane.active());
        drop(second);
        assert!(!lane.active());
        assert!(lane.demand_recent());
        lane.lock().last_read = Some(Instant::now() - RECENT_CHART_DEMAND);
        assert!(!lane.demand_recent());
        lane.yield_writer(true);
        assert_eq!(lane.stats().writer_yields, 1);
    }
    #[test]
    fn opt_out_never_waits_or_marks_chart_activity() {
        let lane = ChartReadPriority::new(false);
        assert!(lane.begin().is_none());
        assert!(!lane.active());
        assert!(!lane.demand_recent());
        lane.yield_writer(true);
        assert_eq!(lane.stats().writer_yields, 0);
    }
}
