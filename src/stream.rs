//! Streaming CSV decoder, diagnostic sink, and balance report writer.

use std::error::Error;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::io;
use std::io::Read;
use std::io::Write;

use csv::Reader;
use csv::ReaderBuilder;
use csv::StringRecord;

use crate::ledger::ClientId;
use crate::ledger::Command;
use crate::ledger::Ledger;
use crate::ledger::LedgerFault;
use crate::ledger::Outcome;
use crate::ledger::TransactionId;
use crate::money::AmountError;
use crate::money::PositiveAmount;

/// Maximum number of individual decline diagnostics written to `stderr`.
const MAX_DETAILED_DECLINES: usize = 100;

/// Leading UTF-8 byte order mark stripped across arbitrary read boundaries.
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Summary counts for a completed batch run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct RunSummary {
    /// Number of commands accepted and applied by the ledger.
    pub applied: u64,
    /// Number of rows declined at decode time or by ledger business rules.
    pub declined: u64,
}

/// Reason a readable CSV instruction row was declined before reaching the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowDecline {
    UnknownTransactionType,
    MissingAmount,
    UnexpectedAmount,
    NonPositiveAmount,
    ExcessPrecision,
}

impl Display for RowDecline {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTransactionType => f.write_str("unknown transaction type"),
            Self::MissingAmount => f.write_str("missing required amount"),
            Self::UnexpectedAmount => f.write_str("unexpected amount on reference transaction"),
            Self::NonPositiveAmount => f.write_str("amount must be greater than zero"),
            Self::ExcessPrecision => f.write_str("amount has more than four decimal places"),
        }
    }
}

/// Decoded CSV row produced by [`CommandReader::next_row`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowEvent {
    Command {
        line: u64,
        command: Command,
    },
    Declined {
        line: u64,
        client: ClientId,
        tx: TransactionId,
        reason: RowDecline,
    },
}

/// Batch-fatal error that aborts processing without emitting a balance report.
#[derive(Debug)]
pub enum BatchError {
    Csv {
        line: u64,
        source: csv::Error,
    },
    InvalidHeader(&'static str),
    EmbeddedNewline {
        line: u64,
    },
    InvalidColumnCount {
        line: u64,
        found: usize,
    },
    InvalidField {
        line: u64,
        field: &'static str,
    },
    AmountOverflow {
        line: u64,
    },
    Ledger {
        line: u64,
        source: LedgerFault,
    },
    ReportInvariant {
        client: ClientId,
        source: LedgerFault,
    },
    Output(io::Error),
}

impl Display for BatchError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Csv { line, .. } => write!(f, "line {line}: csv error"),
            Self::InvalidHeader(reason) => write!(f, "line 1: invalid header: {reason}"),
            Self::EmbeddedNewline { line } => {
                write!(f, "line {line}: embedded line break inside field")
            }
            Self::InvalidColumnCount { line, found } => {
                write!(f, "line {line}: invalid column count ({found})")
            }
            Self::InvalidField { line, field } => {
                write!(f, "line {line}: invalid value in field '{field}'")
            }
            Self::AmountOverflow { line } => {
                write!(f, "line {line}: amount overflows fixed-point range")
            }
            Self::Ledger { line, .. } => write!(f, "line {line}: ledger fault"),
            Self::ReportInvariant { client, .. } => {
                write!(f, "report invariant fault for client {client}")
            }
            Self::Output(_) => f.write_str("output write error"),
        }
    }
}

impl Error for BatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Csv { source, .. } => Some(source),
            Self::Ledger { source, .. } | Self::ReportInvariant { source, .. } => Some(source),
            Self::Output(source) => Some(source),
            Self::InvalidHeader(_)
            | Self::EmbeddedNewline { .. }
            | Self::InvalidColumnCount { .. }
            | Self::InvalidField { .. }
            | Self::AmountOverflow { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ColumnMap {
    kind: usize,
    client: usize,
    tx: usize,
    amount: usize,
}

impl ColumnMap {
    fn try_from_headers(headers: &StringRecord) -> Result<Self, BatchError> {
        if has_embedded_newline(headers) {
            return Err(BatchError::EmbeddedNewline { line: 1 });
        }
        if headers.len() != 4 {
            return Err(BatchError::InvalidHeader(
                "expected exactly four columns: type, client, tx, amount",
            ));
        }

        let mut kind = None;
        let mut client = None;
        let mut tx = None;
        let mut amount = None;

        for (index, raw) in headers.iter().enumerate() {
            let slot = match raw.trim() {
                "type" => &mut kind,
                "client" => &mut client,
                "tx" => &mut tx,
                "amount" => &mut amount,
                _ => {
                    return Err(BatchError::InvalidHeader(
                        "unexpected column name (expected type, client, tx, amount)",
                    ));
                }
            };
            if slot.is_some() {
                return Err(BatchError::InvalidHeader("duplicate column name"));
            }
            *slot = Some(index);
        }

        match (kind, client, tx, amount) {
            (Some(kind), Some(client), Some(tx), Some(amount)) => Ok(Self {
                kind,
                client,
                tx,
                amount,
            }),
            _ => Err(BatchError::InvalidHeader("missing required column")),
        }
    }
}

/// Wraps a [`Read`] stream to strip a leading UTF-8 BOM across short reads.
///
/// `csv::Reader` only inspects the first read buffer for a BOM, so a stream
/// delivering 1 or 2 BOM bytes fails header parsing and one delivering exactly
/// 3 BOM bytes can look like EOF. Buffering up to 3 bytes upfront avoids both.
struct BomStrippingReader<R> {
    inner: R,
    prefix: [u8; 3],
    prefix_offset: usize,
    prefix_len: usize,
    checked_bom: bool,
}

impl<R> BomStrippingReader<R> {
    const fn new(inner: R) -> Self {
        Self {
            inner,
            prefix: [0; 3],
            prefix_offset: 0,
            prefix_len: 0,
            checked_bom: false,
        }
    }
}

impl<R: Read> Read for BomStrippingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        if !self.checked_bom {
            while self.prefix_len < UTF8_BOM.len() {
                let Some(slot) = self.prefix.get_mut(self.prefix_len..) else {
                    break;
                };
                match self.inner.read(slot) {
                    Ok(0) => break,
                    Ok(bytes_read) => self.prefix_len += bytes_read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            self.checked_bom = true;
            if self.prefix_len == UTF8_BOM.len() && self.prefix == UTF8_BOM {
                self.prefix_len = 0;
            }
        }

        if self.prefix_offset < self.prefix_len
            && let Some(mut remaining) = self.prefix.get(self.prefix_offset..self.prefix_len)
        {
            let copied = remaining.read(buf)?;
            self.prefix_offset += copied;
            return Ok(copied);
        }

        self.inner.read(buf)
    }
}

/// Streaming CSV-to-[`Command`] decoder using a single reused record buffer.
///
/// Strips a leading UTF-8 BOM across arbitrary chunk boundaries, leaves
/// `csv::Reader` trimming disabled, and trims borrowed field slices manually
/// to avoid reallocating a replacement `StringRecord` per row.
pub struct CommandReader<R> {
    reader: Reader<BomStrippingReader<R>>,
    columns: Option<ColumnMap>,
    record: StringRecord,
    line: u64,
}

impl<R: Read> CommandReader<R> {
    /// Initializes a streaming reader and validates headers on non-empty input.
    ///
    /// # Errors
    ///
    /// Returns [`BatchError::Csv`] on underlying CSV/I/O read errors,
    /// [`BatchError::EmbeddedNewline`] if a header field contains a line break, or
    /// [`BatchError::InvalidHeader`] if the header does not contain the exact four
    /// unique columns `type`, `client`, `tx`, and `amount`.
    pub fn try_new(input: R) -> Result<Self, BatchError> {
        let mut reader = ReaderBuilder::new()
            .flexible(true)
            .has_headers(true)
            .from_reader(BomStrippingReader::new(input));

        let headers = reader
            .headers()
            .map_err(|source| BatchError::Csv { line: 1, source })?;

        let columns = if headers.is_empty() {
            None
        } else {
            Some(ColumnMap::try_from_headers(headers)?)
        };

        Ok(Self {
            reader,
            columns,
            record: StringRecord::new(),
            line: 1,
        })
    }

    /// Reads and validates the next non-blank CSV record.
    ///
    /// # Errors
    ///
    /// Returns a [`BatchError`] if reading fails, a field contains an embedded line
    /// break, the column count is invalid, `client`/`tx`/`amount` syntax is unreadable,
    /// or the amount overflows `i128` fixed-point scaling.
    pub fn next_row(&mut self) -> Result<Option<RowEvent>, BatchError> {
        let Some(columns) = self.columns else {
            return Ok(None);
        };

        loop {
            let next_line = self.line + 1;
            let has_record = self
                .reader
                .read_record(&mut self.record)
                .map_err(|source| BatchError::Csv {
                    line: next_line,
                    source,
                })?;
            if !has_record {
                return Ok(None);
            }
            self.line = next_line;
            let line = self.line;

            // Step 1: Reject embedded line breaks (prevents stray quotes from swallowing rows).
            if has_embedded_newline(&self.record) {
                return Err(BatchError::EmbeddedNewline { line });
            }

            // Step 2: Skip whitespace-only single-field blank lines (while rejecting `,,,`).
            if self.record.len() == 1
                && self
                    .record
                    .get(0)
                    .is_some_and(|field| field.trim().is_empty())
            {
                continue;
            }

            // Step 3: Structural width check.
            let kind_str = self.record.get(columns.kind).map(str::trim);
            let valid_width = self.record.len() == 4
                || (self.record.len() == 3
                    && columns.amount == 3
                    && matches!(kind_str, Some("dispute" | "resolve" | "chargeback")));
            if !valid_width {
                return Err(BatchError::InvalidColumnCount {
                    line,
                    found: self.record.len(),
                });
            }

            // Step 4: Parse IDs before dispatching on transaction kind.
            let client_raw =
                self.record
                    .get(columns.client)
                    .map(str::trim)
                    .ok_or(BatchError::InvalidField {
                        line,
                        field: "client",
                    })?;
            let client_id: u16 = client_raw.parse().map_err(|_| BatchError::InvalidField {
                line,
                field: "client",
            })?;
            let client = ClientId::new(client_id);

            let tx_raw = self
                .record
                .get(columns.tx)
                .map(str::trim)
                .ok_or(BatchError::InvalidField { line, field: "tx" })?;
            let tx_id: u32 = tx_raw
                .parse()
                .map_err(|_| BatchError::InvalidField { line, field: "tx" })?;
            let tx = TransactionId::new(tx_id);

            // Step 5: Instruction dispatch and amount checks.
            let kind = kind_str.ok_or(BatchError::InvalidField {
                line,
                field: "type",
            })?;
            let amount_raw = self.record.get(columns.amount).map_or("", str::trim);

            return match kind {
                "deposit" | "withdrawal" => {
                    if amount_raw.is_empty() {
                        return Ok(Some(RowEvent::Declined {
                            line,
                            client,
                            tx,
                            reason: RowDecline::MissingAmount,
                        }));
                    }
                    match PositiveAmount::parse(amount_raw) {
                        Ok(amount) => {
                            let command = if kind == "deposit" {
                                Command::Deposit { client, tx, amount }
                            } else {
                                Command::Withdrawal { client, tx, amount }
                            };
                            Ok(Some(RowEvent::Command { line, command }))
                        }
                        Err(AmountError::NonPositive) => Ok(Some(RowEvent::Declined {
                            line,
                            client,
                            tx,
                            reason: RowDecline::NonPositiveAmount,
                        })),
                        Err(AmountError::ExcessPrecision) => Ok(Some(RowEvent::Declined {
                            line,
                            client,
                            tx,
                            reason: RowDecline::ExcessPrecision,
                        })),
                        Err(AmountError::InvalidSyntax) => Err(BatchError::InvalidField {
                            line,
                            field: "amount",
                        }),
                        Err(AmountError::Overflow) => Err(BatchError::AmountOverflow { line }),
                    }
                }
                "dispute" | "resolve" | "chargeback" => {
                    if !amount_raw.is_empty() {
                        return Ok(Some(RowEvent::Declined {
                            line,
                            client,
                            tx,
                            reason: RowDecline::UnexpectedAmount,
                        }));
                    }
                    let command = match kind {
                        "dispute" => Command::Dispute { client, tx },
                        "resolve" => Command::Resolve { client, tx },
                        _ => Command::Chargeback { client, tx },
                    };
                    Ok(Some(RowEvent::Command { line, command }))
                }
                _ => Ok(Some(RowEvent::Declined {
                    line,
                    client,
                    tx,
                    reason: RowDecline::UnknownTransactionType,
                })),
            };
        }
    }
}

/// Writes the sorted client balance report as CSV and checks the final flush.
///
/// # Errors
///
/// Returns [`BatchError::Output`] if writing or flushing `output` fails, or
/// [`BatchError::ReportInvariant`] if deriving an account's `available` balance overflows.
pub fn write_report<W: Write>(ledger: &Ledger, mut output: W) -> Result<(), BatchError> {
    writeln!(output, "client,available,held,total,locked").map_err(BatchError::Output)?;
    for (client, account) in ledger.accounts() {
        let available = account.available().ok_or(BatchError::ReportInvariant {
            client,
            source: LedgerFault::BalanceOverflow,
        })?;
        writeln!(
            output,
            "{},{},{},{},{}",
            client,
            available,
            account.held(),
            account.total(),
            account.is_locked()
        )
        .map_err(BatchError::Output)?;
    }
    output.flush().map_err(BatchError::Output)
}

/// Processes a CSV transaction stream into a sorted CSV balance report.
///
/// Diagnostic writes to `diagnostics` are bounded and best-effort so a broken
/// `stderr` pipe cannot fail an otherwise valid batch; writes and `flush()` on
/// `output` are strictly checked.
///
/// # Errors
///
/// Returns a [`BatchError`] on fatal CSV/header/field/overflow errors, ledger
/// arithmetic/invariant faults, or `output` write/flush failures.
pub fn process<R: Read, W: Write, E: Write>(
    input: R,
    output: W,
    diagnostics: E,
) -> Result<RunSummary, BatchError> {
    let mut reader = CommandReader::try_new(input)?;
    let mut ledger = Ledger::new();
    let mut diagnostic_sink = DiagnosticSink::new(diagnostics);
    let mut summary = RunSummary::default();

    while let Some(event) = reader.next_row()? {
        match event {
            RowEvent::Declined {
                line,
                client,
                tx,
                reason,
            } => {
                summary.declined += 1;
                diagnostic_sink.record_decline(line, client, tx, &reason);
            }
            RowEvent::Command { line, command } => {
                let outcome = ledger
                    .apply(command)
                    .map_err(|source| BatchError::Ledger { line, source })?;
                match outcome {
                    Outcome::Applied => summary.applied += 1,
                    Outcome::Declined(reason) => {
                        summary.declined += 1;
                        diagnostic_sink.record_decline(
                            line,
                            command.client(),
                            command.tx(),
                            &reason,
                        );
                    }
                }
            }
        }
    }

    diagnostic_sink.finish();
    write_report(&ledger, output)?;
    Ok(summary)
}

fn has_embedded_newline(record: &StringRecord) -> bool {
    record
        .as_slice()
        .bytes()
        .any(|byte| byte == b'\n' || byte == b'\r')
}

struct DiagnosticSink<E> {
    writer: E,
    detailed_written: usize,
    suppressed: u64,
    broken: bool,
}

impl<E: Write> DiagnosticSink<E> {
    fn new(writer: E) -> Self {
        Self {
            writer,
            detailed_written: 0,
            suppressed: 0,
            broken: false,
        }
    }

    fn record_decline(
        &mut self,
        line: u64,
        client: ClientId,
        tx: TransactionId,
        reason: &dyn Display,
    ) {
        if self.detailed_written < MAX_DETAILED_DECLINES {
            self.detailed_written += 1;
            if !self.broken
                && writeln!(
                    self.writer,
                    "line {line}: client {client}, tx {tx}: {reason}"
                )
                .is_err()
            {
                self.broken = true;
            }
        } else {
            self.suppressed += 1;
        }
    }

    fn finish(&mut self) {
        if !self.broken
            && self.suppressed > 0
            && writeln!(
                self.writer,
                "... and {} more declined rows",
                self.suppressed
            )
            .is_err()
        {
            self.broken = true;
        }
        if !self.broken {
            let _ = self.writer.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io;
    use std::io::Cursor;
    use std::io::ErrorKind;
    use std::io::Read;
    use std::io::Write;
    use std::thread;

    use proptest::arbitrary::any;
    use proptest::collection;
    use proptest::prop_assert;
    use proptest::prop_oneof;
    use proptest::sample;
    use proptest::strategy::Strategy;
    use proptest::test_runner::Config as ProptestConfig;
    use proptest::test_runner::TestRunner;

    use super::BatchError;
    use super::CommandReader;
    use super::MAX_DETAILED_DECLINES;
    use super::RowEvent;
    use crate::ledger::Ledger;
    use crate::ledger::Outcome;

    struct FailingWriter {
        fail_on_write: bool,
        fail_on_flush: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_on_write {
                Err(io::Error::new(ErrorKind::BrokenPipe, "broken pipe"))
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_on_flush {
                Err(io::Error::new(ErrorKind::BrokenPipe, "flush failed"))
            } else {
                Ok(())
            }
        }
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(ErrorKind::UnexpectedEof, "read failed"))
        }
    }

    struct CountingReader<'a, R> {
        inner: R,
        bytes_read: &'a mut usize,
    }

    impl<R: Read> Read for CountingReader<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buf)?;
            *self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn empty_and_header_only_inputs_emit_only_header() {
        for input in ["", "type,client,tx,amount\n"] {
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let summary = super::process(Cursor::new(input), &mut output, &mut diagnostics)
                .expect("empty or header-only CSV must succeed");
            assert_eq!(summary.applied, 0, "unexpected applied count for {input:?}");
            assert_eq!(
                summary.declined, 0,
                "unexpected declined count for {input:?}"
            );
            assert_eq!(
                String::from_utf8(output).expect("report output is valid UTF-8"),
                "client,available,held,total,locked\n",
                "unexpected CSV report for {input:?}"
            );
            assert!(
                diagnostics.is_empty(),
                "expected no diagnostics for {input:?}, got: {}",
                String::from_utf8_lossy(&diagnostics)
            );
        }
    }

    #[test]
    fn parses_reordered_headers_bom_crlf_and_three_column_references() {
        let cases = [
            (
                "amount first with empty reference cells",
                concat!(
                    "\u{FEFF} amount , tx , client , type \r\n",
                    " 10.0 , 1 , 1 , deposit \r\n",
                    "   \t \r\n",
                    "  , 1 , 1 , dispute \r\n",
                    "  , 1 , 1 , resolve \r\n",
                ),
            ),
            (
                "amount last with three-column references",
                concat!(
                    "\u{FEFF} client , tx , type , amount \r\n",
                    " 1 , 1 , deposit , 10.0 \r\n",
                    "   \t \r\n",
                    " 1 , 1 , dispute \r\n",
                    " 1 , 1 , resolve \r\n",
                ),
            ),
        ];

        for (label, input) in cases {
            assert!(
                input.contains("\r\n   \t \r\n"),
                "test fixture '{label}' must contain a literal whitespace-only row"
            );
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let summary = super::process(Cursor::new(input), &mut output, &mut diagnostics)
                .expect("reordered BOM/CRLF CSV must succeed");
            assert_eq!(summary.applied, 3, "unexpected applied count for '{label}'");
            assert_eq!(
                summary.declined, 0,
                "unexpected declined count for '{label}'"
            );
            assert_eq!(
                String::from_utf8(output).expect("report output is valid UTF-8"),
                "client,available,held,total,locked\n1,10.0000,0.0000,10.0000,false\n",
                "unexpected CSV report for '{label}'"
            );
            assert!(
                diagnostics.is_empty(),
                "expected no diagnostics for '{label}', got: {}",
                String::from_utf8_lossy(&diagnostics)
            );
        }
    }

    #[test]
    fn missing_and_unexpected_amounts_are_declined_without_stopping() {
        let input = "type,client,tx,amount\n\
                     deposit,1,1,10.0\n\
                     deposit,2,2,\n\
                     withdrawal,3,3,\n\
                     dispute,1,1,5.0\n\
                     resolve,1,1,5.0\n\
                     chargeback,1,1,5.0\n";
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let summary = super::process(Cursor::new(input), &mut output, &mut diagnostics)
            .expect("row-level amount declines must not abort batch");
        assert_eq!(summary.applied, 1);
        assert_eq!(summary.declined, 5);
        assert_eq!(
            String::from_utf8(output).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n1,10.0000,0.0000,10.0000,false\n"
        );
    }

    #[test]
    fn composable_command_reader_feeds_shared_ledger_across_streams() {
        let stream_a = "type,client,tx,amount\ndeposit,1,1,10.0\n";
        let stream_b = "type,client,tx,amount\nwithdrawal,1,2,3.5\n";
        let mut ledger = Ledger::new();

        for stream in [stream_a, stream_b] {
            let mut reader =
                CommandReader::try_new(Cursor::new(stream)).expect("stream header is valid");
            while let Some(event) = reader.next_row().expect("stream rows are valid") {
                if let RowEvent::Command { command, .. } = event {
                    let outcome = ledger.apply(command).expect("ledger transition succeeds");
                    assert_eq!(
                        outcome,
                        Outcome::Applied,
                        "expected {command:?} to be applied"
                    );
                }
            }
        }

        let mut output = Vec::new();
        super::write_report(&ledger, &mut output).expect("writing report to Vec succeeds");
        assert_eq!(
            String::from_utf8(output).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n1,6.5000,0.0000,6.5000,false\n"
        );
    }

    #[test]
    fn three_column_reference_rejected_when_amount_is_not_last_column() {
        let input = "amount,client,tx,type\n10.0,1,1,deposit\n1,1,dispute\n";
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let err = super::process(Cursor::new(input), &mut output, &mut diagnostics)
            .expect_err("3-column row must fail when amount is not the trailing column");
        assert!(
            matches!(err, BatchError::InvalidColumnCount { line: 3, found: 3 }),
            "expected InvalidColumnCount at line 3 with 3 columns, got: {err:?}"
        );
        assert!(
            output.is_empty(),
            "failed batch must not write report bytes, got: {}",
            String::from_utf8_lossy(&output)
        );
    }

    #[test]
    fn stray_quote_swallowing_rows_aborts_batch() {
        let input = "type,client,tx,amount\n\
                     deposit,1,1,10.0\n\
                     dispute,1,1,\"\n\
                     deposit,2,2,20.0\n";
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let err = super::process(Cursor::new(input), &mut output, &mut diagnostics)
            .expect_err("embedded newline from stray quote must abort batch");
        assert!(
            matches!(err, BatchError::EmbeddedNewline { line: 3 }),
            "expected EmbeddedNewline at line 3, got: {err:?}"
        );
        assert!(
            output.is_empty(),
            "failed batch must not write report bytes, got: {}",
            String::from_utf8_lossy(&output)
        );
    }

    #[test]
    fn diagnostics_are_capped_and_broken_diagnostics_writer_never_fails_batch() {
        use std::fmt::Write as _;

        let mut csv = String::from("type,client,tx,amount\n");
        for tx in 1..=(MAX_DETAILED_DECLINES + 25) {
            let _ = writeln!(csv, "withdrawal,1,{tx},1.0");
        }

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let summary = super::process(Cursor::new(&csv), &mut output, &mut diagnostics)
            .expect("declined withdrawals batch must succeed");
        assert_eq!(summary.declined, MAX_DETAILED_DECLINES as u64 + 25);

        let diagnostics_text = String::from_utf8(diagnostics).expect("diagnostics are valid UTF-8");
        let lines: Vec<&str> = diagnostics_text.lines().collect();
        assert_eq!(lines.len(), MAX_DETAILED_DECLINES + 1);
        assert_eq!(lines.last(), Some(&"... and 25 more declined rows"));
        assert_eq!(
            String::from_utf8(output.clone()).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n",
            "declined withdrawals for an unseen client must not create an account"
        );

        let mut output_with_broken_diagnostics = Vec::new();
        let broken_diagnostics = FailingWriter {
            fail_on_write: true,
            fail_on_flush: true,
        };
        super::process(
            Cursor::new(&csv),
            &mut output_with_broken_diagnostics,
            broken_diagnostics,
        )
        .expect("broken diagnostics writer must not fail a valid batch");
        assert_eq!(output_with_broken_diagnostics, output);
    }

    #[test]
    fn read_write_and_flush_io_errors_propagate() {
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let read_result = super::process(FailingReader, &mut output, &mut diagnostics);
        assert!(
            matches!(read_result, Err(BatchError::Csv { .. })),
            "expected Csv error on failing reader, got: {read_result:?}"
        );

        let sample = "type,client,tx,amount\ndeposit,1,1,1.0\n";
        let failing_write = FailingWriter {
            fail_on_write: true,
            fail_on_flush: false,
        };
        let write_error = super::process(Cursor::new(sample), failing_write, Vec::new())
            .expect_err("failing output writer must abort reporting");
        assert!(
            matches!(write_error, BatchError::Output(_)),
            "expected Output error on failing write, got: {write_error:?}"
        );
        assert_eq!(
            write_error.to_string(),
            "output write error",
            "Display should report outer context without duplicating Error::source()"
        );
        assert!(
            std::error::Error::source(&write_error)
                .is_some_and(|source| source.to_string().contains("broken pipe")),
            "Error::source() should expose underlying I/O cause"
        );

        let failing_flush = FailingWriter {
            fail_on_write: false,
            fail_on_flush: true,
        };
        let flush_result = super::process(Cursor::new(sample), failing_flush, Vec::new());
        assert!(
            matches!(flush_result, Err(BatchError::Output(_))),
            "expected Output error on failing flush, got: {flush_result:?}"
        );
    }

    #[test]
    fn rejects_bad_headers() {
        for bad in [
            "type,client,tx\n",
            "type,client,tx,amount,extra\n",
            "type,client,tx,tx\n",
            "type,client,tx,value\n",
        ] {
            let mut output = Vec::new();
            let err = super::process(Cursor::new(bad), &mut output, Vec::new())
                .expect_err("malformed header must abort batch");
            assert!(
                matches!(err, BatchError::InvalidHeader(_)),
                "expected InvalidHeader for {bad:?}, got: {err:?}"
            );
            assert!(
                output.is_empty(),
                "bad header {bad:?} must not write report bytes, got: {}",
                String::from_utf8_lossy(&output)
            );
        }
    }

    #[test]
    fn streams_over_os_pipe_without_file_io() {
        let (pipe_reader, mut pipe_writer) = io::pipe().expect("create OS pipe");
        let writer_handle = thread::spawn(move || {
            let chunks = [
                "type,client,tx,amount\n",
                "deposit,1,1,10.0\n",
                "deposit,2,2,4.25\n",
                "dispute,1,1,\n",
                "withdrawal,2,3,1.25\n",
                "resolve,1,1,\n",
            ];
            for chunk in chunks {
                pipe_writer
                    .write_all(chunk.as_bytes())
                    .expect("write chunk to pipe");
            }
            // Dropping `pipe_writer` closes the write end and signals EOF to `process`.
        });

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let summary = super::process(pipe_reader, &mut output, &mut diagnostics)
            .expect("process pipe stream");
        writer_handle.join().expect("writer thread completed");

        assert_eq!(summary.applied, 5);
        assert_eq!(summary.declined, 0);
        assert!(
            diagnostics.is_empty(),
            "expected no diagnostics from valid pipe stream, got: {}",
            String::from_utf8_lossy(&diagnostics)
        );
        assert_eq!(
            String::from_utf8(output).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n\
             1,10.0000,0.0000,10.0000,false\n\
             2,3.0000,0.0000,3.0000,false\n",
            "streamed OS pipe input must produce the exact sorted CSV report"
        );
    }

    #[test]
    fn command_reader_streams_lazily_without_buffering_entire_input() {
        use std::fmt::Write as _;

        let mut csv = String::from("type,client,tx,amount\n");
        for tx in 1..=50_000_u32 {
            let _ = writeln!(csv, "deposit,1,{tx},1.0000");
        }
        let total_bytes = csv.len();
        let mut bytes_read = 0;
        let reader = CountingReader {
            inner: Cursor::new(csv.into_bytes()),
            bytes_read: &mut bytes_read,
        };

        let mut commands = CommandReader::try_new(reader).expect("valid CSV header");
        let first = commands.next_row().expect("first row decodes cleanly");
        drop(commands);

        assert!(first.is_some(), "expected first deposit row from stream");
        assert!(
            bytes_read < total_bytes / 10,
            "reader consumed {bytes_read} of {total_bytes} bytes for a single record"
        );
    }

    fn mutated_csv_bytes_strategy() -> impl Strategy<Value = Vec<u8>> {
        let header = sample::select(vec![
            b"type,client,tx,amount\n".as_slice(),
            "\u{FEFF}type,client,tx,amount\r\n".as_bytes(),
            b" amount , tx , client , type \n".as_slice(),
        ]);
        let token = sample::select(vec![
            b"deposit".as_slice(),
            b"withdrawal".as_slice(),
            b"dispute".as_slice(),
            b"resolve".as_slice(),
            b"chargeback".as_slice(),
            b"refund".as_slice(),
            b"1".as_slice(),
            b"2".as_slice(),
            b"0".as_slice(),
            b"65536".as_slice(),
            b"4294967295".as_slice(),
            b"1.0".as_slice(),
            b"0.0001".as_slice(),
            b"-1.0".as_slice(),
            b"1.12345".as_slice(),
            b"999999999999999999999999999999999999999".as_slice(),
            b"\"1.5\"".as_slice(),
            b"\"".as_slice(),
            b",".as_slice(),
            b" ".as_slice(),
            b"".as_slice(),
            b"\r\n".as_slice(),
            b"\n".as_slice(),
            b"\xff\xfe".as_slice(),
        ]);
        let mutated_csv = (
            header,
            collection::vec(collection::vec(token, 0..=6), 0..=20),
        )
            .prop_map(|(header_bytes, rows)| {
                let mut payload = header_bytes.to_vec();
                for row in rows {
                    for (index, part) in row.into_iter().enumerate() {
                        if index > 0 {
                            payload.push(b',');
                        }
                        payload.extend_from_slice(part);
                    }
                    payload.push(b'\n');
                }
                payload
            });
        let valid_row = sample::select(vec![
            b"deposit,1,1,10.0\n".as_slice(),
            b"deposit,2,2,5.2500\n".as_slice(),
            b"withdrawal,1,3,2.5\n".as_slice(),
            b"withdrawal,9,4,1.0\n".as_slice(),
            b"dispute,1,1\n".as_slice(),
            b"resolve,1,1,\n".as_slice(),
            b"chargeback,2,2\n".as_slice(),
            b"refund,3,5,1.0\n".as_slice(),
            b"deposit,4,6,-1.0\n".as_slice(),
            b"deposit,5,7,1.12345\n".as_slice(),
            b"   \n".as_slice(),
        ]);
        let valid_or_declined_csv = collection::vec(valid_row, 0..=20).prop_map(|rows| {
            let mut payload = b"type,client,tx,amount\n".to_vec();
            for row in rows {
                payload.extend_from_slice(row);
            }
            payload
        });

        prop_oneof![
            1 => collection::vec(any::<u8>(), 0..=512),
            2 => mutated_csv,
            1 => valid_or_declined_csv,
        ]
    }

    #[test]
    fn arbitrary_and_mutated_csv_bytes_never_panic_or_emit_partial_stdout_on_error() {
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        let succeeded = Cell::new(0_usize);
        let failed = Cell::new(0_usize);

        let strategy = mutated_csv_bytes_strategy();
        runner
            .run(&strategy, |bytes| {
                let mut output = Vec::new();
                let mut diagnostics = Vec::new();
                match super::process(Cursor::new(bytes), &mut output, &mut diagnostics) {
                    Ok(_) => {
                        succeeded.set(succeeded.get() + 1);
                        let report = String::from_utf8(output)
                            .expect("successful report must always be valid UTF-8");
                        prop_assert!(
                            report.starts_with("client,available,held,total,locked\n"),
                            "successful report missing header: {report:?}"
                        );
                        for line in report.lines().skip(1) {
                            prop_assert!(
                                line.split(',').count() == 5,
                                "report row must have exactly 5 columns, got: {line:?}"
                            );
                        }
                    }
                    Err(BatchError::Output(_)) => unreachable!("Vec<u8> output cannot fail"),
                    Err(_) => {
                        failed.set(failed.get() + 1);
                        prop_assert!(
                            output.is_empty(),
                            "fatal input/ledger error must leave stdout empty, got: {}",
                            String::from_utf8_lossy(&output)
                        );
                    }
                }
                let diagnostics_text =
                    String::from_utf8(diagnostics).expect("diagnostics must always be valid UTF-8");
                prop_assert!(
                    diagnostics_text.lines().count() <= MAX_DETAILED_DECLINES + 1,
                    "diagnostics exceeded bounded line cap: {} lines",
                    diagnostics_text.lines().count()
                );
                Ok(())
            })
            .unwrap_or_else(|err| panic!("{err}"));

        assert!(
            succeeded.get() > 0 && failed.get() > 0,
            "fuzz strategy must exercise both Ok ({}) and Err ({}) paths",
            succeeded.get(),
            failed.get()
        );
    }

    #[test]
    fn handles_zero_and_max_client_and_transaction_id_boundaries() {
        let input = "type,client,tx,amount\n\
                     deposit,65535,4294967295,2.5000\n\
                     deposit,0,0,1.2500\n\
                     dispute,65535,4294967295,\n\
                     resolve,65535,4294967295,\n\
                     withdrawal,0,4294967294,0.2500\n";
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let summary = super::process(Cursor::new(input), &mut output, &mut diagnostics)
            .expect("zero and max u16/u32 IDs must succeed");

        assert_eq!(summary.applied, 5);
        assert_eq!(summary.declined, 0);
        assert!(diagnostics.is_empty());
        assert_eq!(
            String::from_utf8(output).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n\
             0,1.0000,0.0000,1.0000,false\n\
             65535,2.5000,0.0000,2.5000,false\n"
        );

        let client_overflow = "type,client,tx,amount\ndeposit,65536,1,1.0\n";
        let mut overflow_out = Vec::new();
        let mut overflow_err = Vec::new();
        let client_err = super::process(
            Cursor::new(client_overflow),
            &mut overflow_out,
            &mut overflow_err,
        )
        .expect_err("u16::MAX + 1 client id must fail");
        assert!(matches!(
            client_err,
            BatchError::InvalidField {
                line: 2,
                field: "client"
            }
        ));
        assert!(overflow_out.is_empty());

        let tx_overflow = "type,client,tx,amount\ndeposit,1,4294967296,1.0\n";
        let tx_err = super::process(
            Cursor::new(tx_overflow),
            &mut overflow_out,
            &mut overflow_err,
        )
        .expect_err("u32::MAX + 1 tx id must fail");
        assert!(matches!(
            tx_err,
            BatchError::InvalidField {
                line: 2,
                field: "tx"
            }
        ));
        assert!(overflow_out.is_empty());
    }

    struct ChunkedReader<'a> {
        bytes: &'a [u8],
        chunk_sizes: &'a [usize],
        offset: usize,
        chunk_index: usize,
    }

    impl<'a> ChunkedReader<'a> {
        fn new(bytes: &'a [u8], chunk_sizes: &'a [usize]) -> Self {
            Self {
                bytes,
                chunk_sizes,
                offset: 0,
                chunk_index: 0,
            }
        }
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = &self.bytes[self.offset..];
            if remaining.is_empty() {
                return Ok(0);
            }
            let max_chunk = self
                .chunk_sizes
                .get(self.chunk_index)
                .copied()
                .unwrap_or(remaining.len());
            self.chunk_index += 1;
            let to_copy = remaining.len().min(buf.len()).min(max_chunk);
            buf[..to_copy].copy_from_slice(&remaining[..to_copy]);
            self.offset += to_copy;
            Ok(to_copy)
        }
    }

    #[test]
    fn strips_utf8_bom_across_short_read_boundaries() {
        let payload =
            concat!("\u{FEFF}type,client,tx,amount\n", "deposit,1,1,10.0000\n",).as_bytes();

        for first_chunk in [1_usize, 2, 3] {
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let chunks = [first_chunk];
            let summary = super::process(
                ChunkedReader::new(payload, &chunks),
                &mut output,
                &mut diagnostics,
            )
            .expect("BOM split across short reads must succeed");

            assert_eq!(
                summary.applied, 1,
                "first_chunk={first_chunk} must apply the deposit"
            );
            assert_eq!(summary.declined, 0);
            assert!(diagnostics.is_empty());
            assert_eq!(
                String::from_utf8(output).expect("report output is valid UTF-8"),
                "client,available,held,total,locked\n1,10.0000,0.0000,10.0000,false\n",
                "first_chunk={first_chunk} produced wrong report"
            );
        }

        // BOM-only stream split 1 byte at a time yields header-only output.
        let mut bom_only_out = Vec::new();
        let mut bom_only_err = Vec::new();
        let bom_only_summary = super::process(
            ChunkedReader::new("\u{FEFF}".as_bytes(), &[1, 1, 1]),
            &mut bom_only_out,
            &mut bom_only_err,
        )
        .expect("BOM-only stream must succeed as empty batch");
        assert_eq!(bom_only_summary.applied, 0);
        assert_eq!(
            String::from_utf8(bom_only_out).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n"
        );

        // Non-BOM input arriving 1 byte at a time replays its prefix cleanly.
        let non_bom = b"type,client,tx,amount\ndeposit,2,9,3.5\n";
        let mut non_bom_out = Vec::new();
        let mut non_bom_err = Vec::new();
        let non_bom_summary = super::process(
            ChunkedReader::new(non_bom, &[1, 1, 1, 1]),
            &mut non_bom_out,
            &mut non_bom_err,
        )
        .expect("non-BOM input delivered 1 byte at a time must succeed");
        assert_eq!(non_bom_summary.applied, 1);
        assert_eq!(
            String::from_utf8(non_bom_out).expect("report output is valid UTF-8"),
            "client,available,held,total,locked\n2,3.5000,0.0000,3.5000,false\n"
        );
    }
}
