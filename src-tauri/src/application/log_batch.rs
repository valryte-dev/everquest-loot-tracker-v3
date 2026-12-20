//! Bounded log record reading and transaction budgets shared by historical scans.
use std::{
    io::{self, BufRead},
    time::{Duration, Instant},
};

// More than enough for an EQ chat message, including serialized item links.
// Keeping an explicit limit protects against corrupt files with no newline.
pub(super) const MAX_RECORD_BYTES: usize = 1024 * 1024;
const MAX_HISTORY_BATCH_BYTES: u64 = 256 * 1024;
const MAX_HISTORY_BATCH_LINES: usize = 1_000;
const MAX_HISTORY_BATCH_TIME: Duration = Duration::from_millis(75);

pub(super) struct HistoryBudget {
    started: Instant,
    start_offset: u64,
    lines: usize,
}

impl HistoryBudget {
    pub(super) fn new(start_offset: u64) -> Self {
        Self {
            started: Instant::now(),
            start_offset,
            lines: 0,
        }
    }

    pub(super) fn record(&mut self, offset: u64) -> bool {
        self.lines += 1;
        self.lines >= MAX_HISTORY_BATCH_LINES
            || offset.saturating_sub(self.start_offset) >= MAX_HISTORY_BATCH_BYTES
            || self.started.elapsed() >= MAX_HISTORY_BATCH_TIME
    }
}

pub(super) struct CompleteRecord {
    pub(super) bytes: u64,
    pub(super) oversized: bool,
}

/// Read one complete record with bounded memory. An unterminated tail never
/// advances the caller's durable cursor. For an oversized complete record,
/// return its exact length without storing its contents.
pub(super) fn read_complete_record(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
) -> io::Result<Option<CompleteRecord>> {
    line.clear();
    let mut bytes = 0_u64;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(None);
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let len = newline.map_or(chunk.len(), |index| index + 1);
        bytes += len as u64;
        if bytes <= MAX_RECORD_BYTES as u64 {
            line.extend_from_slice(&chunk[..len]);
        } else {
            line.clear();
        }
        reader.consume(len);
        if newline.is_some() {
            return Ok(Some(CompleteRecord {
                bytes,
                oversized: bytes > MAX_RECORD_BYTES as u64,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    #[test]
    fn bounded_records_preserve_crlf_offsets_oversized_and_partial_tails() {
        let mut bytes = b"one\r\n".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', MAX_RECORD_BYTES + 1));
        bytes.extend_from_slice(b"\ntwo\npartial");
        let mut reader = BufReader::with_capacity(17, Cursor::new(bytes));
        let mut line = Vec::new();
        let first = read_complete_record(&mut reader, &mut line)
            .unwrap()
            .unwrap();
        assert_eq!(first.bytes, 5);
        assert_eq!(line, b"one\r\n");
        let large = read_complete_record(&mut reader, &mut line)
            .unwrap()
            .unwrap();
        assert_eq!(large.bytes, MAX_RECORD_BYTES as u64 + 2);
        assert!(large.oversized);
        assert!(line.is_empty());
        assert_eq!(
            read_complete_record(&mut reader, &mut line)
                .unwrap()
                .unwrap()
                .bytes,
            4
        );
        assert_eq!(line, b"two\n");
        assert!(read_complete_record(&mut reader, &mut line)
            .unwrap()
            .is_none());
    }
}
