//! High-volume streaming stress test for verifying throughput and reconciliation.

use std::io;
use std::io::Read;

const CLIENT_COUNT: u32 = 1_000;
const TOTAL_ROWS: u32 = 2_000_000;
const CHUNK_ROWS: u32 = 4_096;

struct SyntheticCsvStream {
    total_rows: u32,
    next_row: u32,
    buffer: String,
    offset: usize,
}

impl SyntheticCsvStream {
    fn new(total_rows: u32) -> Self {
        Self {
            total_rows,
            next_row: 0,
            buffer: String::from("type,client,tx,amount\n"),
            offset: 0,
        }
    }
}

impl Read for SyntheticCsvStream {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        use std::fmt::Write as _;

        if self.offset >= self.buffer.len() {
            if self.next_row >= self.total_rows {
                return Ok(0);
            }
            self.buffer.clear();
            self.offset = 0;
            let end = (self.next_row + CHUNK_ROWS).min(self.total_rows);
            for row_index in self.next_row..end {
                let round = row_index / CLIENT_COUNT;
                let client = (row_index % CLIENT_COUNT) + 1;
                let tx = row_index + 1;
                if round.is_multiple_of(2) {
                    let _ = writeln!(self.buffer, "deposit,{client},{tx},10.0000");
                } else {
                    let _ = writeln!(self.buffer, "withdrawal,{client},{tx},5.0000");
                }
            }
            self.next_row = end;
        }

        let mut remaining = self.buffer.as_bytes().get(self.offset..).unwrap_or(&[]);
        let bytes_copied = remaining.read(output)?;
        self.offset += bytes_copied;
        Ok(bytes_copied)
    }
}

#[test]
#[ignore = "run explicitly via `cargo test --test stress -- --ignored`"]
fn processes_two_million_streamed_rows_accurately() {
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let summary = payments_engine::process(
        SyntheticCsvStream::new(TOTAL_ROWS),
        &mut output,
        &mut diagnostics,
    )
    .expect("2M streamed rows must succeed");

    assert_eq!(
        summary.applied,
        u64::from(TOTAL_ROWS),
        "all 2M synthetic rows must be applied"
    );
    assert_eq!(
        summary.declined, 0,
        "synthetic stress stream must have zero declines"
    );
    assert!(
        diagnostics.is_empty(),
        "expected no stderr diagnostics, got: {}",
        String::from_utf8_lossy(&diagnostics)
    );

    let report = String::from_utf8(output).expect("report output is valid UTF-8");
    let mut lines = report.lines();
    assert_eq!(
        lines.next(),
        Some("client,available,held,total,locked"),
        "report must begin with exact CSV header"
    );

    for client in 1..=CLIENT_COUNT {
        let expected_row = format!("{client},5000.0000,0.0000,5000.0000,false");
        assert_eq!(
            lines.next(),
            Some(expected_row.as_str()),
            "unexpected reconciled balance for client {client}"
        );
    }
    assert_eq!(
        lines.next(),
        None,
        "report must contain no extra rows beyond {CLIENT_COUNT} clients"
    );
}
