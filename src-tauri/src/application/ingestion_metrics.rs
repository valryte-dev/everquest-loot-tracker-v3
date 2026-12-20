//! Opt-in, process-local telemetry. No SQL, filesystem, or per-line logging.
use serde::Serialize;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const REPORT_INTERVAL: Duration = Duration::from_secs(10);
const BOUNDS_MS: [u64; 12] = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1000, 5000, u64::MAX];
static NOTIFICATIONS: AtomicU64 = AtomicU64::new(0);
static NOTIFICATIONS_QUEUE_FULL: AtomicU64 = AtomicU64::new(0);

pub(super) fn notification(queue_full: bool) {
    NOTIFICATIONS.fetch_add(1, Ordering::Relaxed);
    if queue_full {
        NOTIFICATIONS_QUEUE_FULL.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ELT_INGESTION_METRICS").as_deref() == Ok("1"))
}

#[derive(Default, Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Histogram {
    counts: [u64; 12],
    samples: u64,
}
impl Histogram {
    fn record(&mut self, duration: Duration) {
        let ms = duration.as_micros().div_ceil(1000);
        let index = BOUNDS_MS.partition_point(|bound| (*bound as u128) < ms);
        self.counts[index.min(BOUNDS_MS.len() - 1)] += 1;
        self.samples += 1;
    }
    fn p95_upper_ms(&self) -> Option<u64> {
        if self.samples == 0 {
            return None;
        }
        let rank = (self.samples * 95).div_ceil(100);
        let mut cumulative = 0;
        for (index, count) in self.counts.iter().enumerate() {
            cumulative += count;
            if cumulative >= rank {
                return (BOUNDS_MS[index] != u64::MAX).then_some(BOUNDS_MS[index]);
            }
        }
        None
    }
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Totals {
    committed_batches: u64,
    failed_batches: u64,
    bytes_read: u64,
    committed_bytes: u64,
    complete_lines: u64,
    recognized_lines: u64,
    ignored_lines: u64,
    malformed_lines: u64,
    connections: u64,
    committed_row_changes: u64,
    notifications: u64,
    notifications_queue_full: u64,
    read_us: u64,
    parse_us: u64,
    apply_us: u64,
    dot_us: u64,
    writer_wait_us: u64,
    writer_hold_us: u64,
    max_writer_hold_us: u64,
    transaction_us: u64,
    max_transaction_us: u64,
    commit_us: u64,
    last_file_size: u64,
    last_committed_offset: u64,
    last_backlog_bytes: u64,
    last_batch_lines: u64,
    writer_wait_histogram: Histogram,
    transaction_histogram: Histogram,
}

struct Window {
    total: Totals,
    last_report: Instant,
    previous_lines: u64,
    previous_bytes: u64,
}

fn state() -> &'static Mutex<Window> {
    static STATE: OnceLock<Mutex<Window>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(Window {
            total: Totals::default(),
            last_report: Instant::now(),
            previous_lines: 0,
            previous_bytes: 0,
        })
    })
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

pub(super) struct Batch {
    pub(super) file_size: u64,
    pub(super) start_offset: u64,
    pub(super) bytes_read: u64,
    pub(super) lines: u64,
    pub(super) recognized: u64,
    pub(super) ignored: u64,
    pub(super) malformed: u64,
    pub(super) connections: u64,
    pub(super) row_changes: u64,
    pub(super) read: Duration,
    pub(super) parse: Duration,
    pub(super) apply: Duration,
    pub(super) dot: Duration,
    pub(super) writer_wait: Duration,
    pub(super) writer_hold: Duration,
    pub(super) transaction: Duration,
    pub(super) commit: Duration,
    committed_offset: Option<u64>,
}

impl Batch {
    pub(super) fn begin(file_size: u64, start_offset: u64) -> Option<Self> {
        enabled().then_some(Self {
            file_size,
            start_offset,
            bytes_read: 0,
            lines: 0,
            recognized: 0,
            ignored: 0,
            malformed: 0,
            connections: 0,
            row_changes: 0,
            read: Duration::ZERO,
            parse: Duration::ZERO,
            apply: Duration::ZERO,
            dot: Duration::ZERO,
            writer_wait: Duration::ZERO,
            writer_hold: Duration::ZERO,
            transaction: Duration::ZERO,
            commit: Duration::ZERO,
            committed_offset: None,
        })
    }
    pub(super) fn committed(&mut self, offset: u64) {
        self.committed_offset = Some(offset);
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let mut window = state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let total = &mut window.total;
        total.bytes_read += self.bytes_read;
        total.connections += self.connections;
        total.read_us += micros(self.read);
        total.parse_us += micros(self.parse);
        total.apply_us += micros(self.apply);
        total.dot_us += micros(self.dot);
        total.writer_wait_us += micros(self.writer_wait);
        total.writer_hold_us += micros(self.writer_hold);
        total.transaction_us += micros(self.transaction);
        total.max_writer_hold_us = total.max_writer_hold_us.max(micros(self.writer_hold));
        total.max_transaction_us = total.max_transaction_us.max(micros(self.transaction));
        total.commit_us += micros(self.commit);
        if let Some(offset) = self.committed_offset {
            total.committed_batches += 1;
            total.committed_row_changes += self.row_changes;
            total.committed_bytes += offset.saturating_sub(self.start_offset);
            total.complete_lines += self.lines;
            total.recognized_lines += self.recognized;
            total.ignored_lines += self.ignored;
            total.malformed_lines += self.malformed;
            total.last_file_size = self.file_size;
            total.last_committed_offset = offset;
            total.last_backlog_bytes = self.file_size.saturating_sub(offset);
            total.last_batch_lines = self.lines;
            total.writer_wait_histogram.record(self.writer_wait);
            total.transaction_histogram.record(self.transaction);
        } else {
            total.failed_batches += 1;
        }
        total.notifications = NOTIFICATIONS.load(Ordering::Relaxed);
        total.notifications_queue_full = NOTIFICATIONS_QUEUE_FULL.load(Ordering::Relaxed);
        let elapsed = window.last_report.elapsed();
        if elapsed >= REPORT_INTERVAL {
            let total = &window.total;
            let lines_per_sec =
                (total.complete_lines - window.previous_lines) as f64 / elapsed.as_secs_f64();
            let bytes_per_sec =
                (total.committed_bytes - window.previous_bytes) as f64 / elapsed.as_secs_f64();
            tracing::info!(
                lines_per_sec, bytes_per_sec,
                transaction_p95_upper_ms = ?total.transaction_histogram.p95_upper_ms(),
                writer_wait_p95_upper_ms = ?total.writer_wait_histogram.p95_upper_ms(),
                totals = %serde_json::to_string(total).unwrap_or_default(),
                "live ingestion telemetry"
            );
            window.previous_lines = window.total.complete_lines;
            window.previous_bytes = window.total.committed_bytes;
            window.last_report = Instant::now();
        }
    }
}

#[cfg(test)]
pub(super) fn snapshot() -> Totals {
    state().lock().unwrap().total.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_histogram_reports_bounded_percentile() {
        let mut histogram = Histogram::default();
        assert_eq!(histogram.p95_upper_ms(), None);
        for _ in 0..95 {
            histogram.record(Duration::from_millis(7));
        }
        for _ in 0..5 {
            histogram.record(Duration::from_millis(500));
        }
        assert_eq!(histogram.p95_upper_ms(), Some(10));
    }
}
