//! End-to-end CLI tests running the compiled `payments-engine` binary.

#![allow(clippy::expect_used)]

use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::process::Command;
use std::process::Output;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn binary_path() -> &'static str {
    env!("CARGO_BIN_EXE_payments-engine")
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name)
}

fn run_with_file(path: &Path) -> Output {
    Command::new(binary_path())
        .arg(path)
        .output()
        .expect("failed to execute payments-engine binary")
}

fn run_with_temp_csv(contents: &[u8]) -> Output {
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = process::id();
    let path = env::temp_dir().join(format!("payments_engine_test_{pid}_{unique}.csv"));
    fs::write(&path, contents).expect("failed to write temp csv fixture");
    let output = run_with_file(&path);
    let _ = fs::remove_file(&path);
    output
}

#[test]
fn sample_fixture_matches_expected_output() {
    let output = run_with_file(&fixture_path("sample.csv"));
    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = fs::read_to_string(fixture_path("sample_expected.csv"))
        .expect("sample_expected.csv fixture must be readable");
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout is valid UTF-8"),
        expected
    );
    assert_eq!(
        String::from_utf8(output.stderr).expect("CLI stderr is valid UTF-8"),
        "line 6: client 2, tx 5: insufficient available funds\n"
    );
}

#[test]
fn sample_fixture_with_crlf_matches_lf_output() {
    let lf = fs::read_to_string(fixture_path("sample.csv"))
        .expect("sample.csv fixture must be readable");
    let crlf = lf.replace('\n', "\r\n");
    let expected = fs::read_to_string(fixture_path("sample_expected.csv"))
        .expect("sample_expected.csv fixture must be readable");

    let output = run_with_temp_csv(crlf.as_bytes());
    assert!(
        output.status.success(),
        "CRLF input should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout is valid UTF-8"),
        expected
    );
}

#[test]
fn out_of_order_transaction_ids_follow_file_order() {
    let output = run_with_file(&fixture_path("out_of_order.csv"));
    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = fs::read_to_string(fixture_path("out_of_order_expected.csv"))
        .expect("out_of_order_expected.csv fixture must be readable");
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout is valid UTF-8"),
        expected
    );
}

#[test]
fn holds_and_clearing_fixture_matches_expected_output() {
    let output = run_with_file(&fixture_path("holds_and_clearing.csv"));
    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = fs::read_to_string(fixture_path("holds_and_clearing_expected.csv"))
        .expect("holds_and_clearing_expected.csv fixture must be readable");
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout is valid UTF-8"),
        expected
    );
}

#[test]
fn refused_chargeback_does_not_lock_via_cli() {
    let csv = b"type,client,tx,amount\n\
                deposit,7,42,10.0\n\
                chargeback,7,42,\n\
                withdrawal,7,43,4.0\n";
    let output = run_with_temp_csv(csv);
    assert!(
        output.status.success(),
        "refused chargeback batch should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout is valid UTF-8"),
        "client,available,held,total,locked\n7,6.0000,0.0000,6.0000,false\n"
    );
}

#[test]
fn formats_sub_unit_negative_balance_with_bom_and_quoted_amounts() {
    let csv = concat!(
        "\u{FEFF}type,client,tx,amount\n",
        "deposit,3,1,\"0.5000\"\n",
        "   \t \n",
        "withdrawal,3,2,0.5\n",
        "dispute,3,1\n",
    );
    assert!(
        csv.contains("\n   \t \n"),
        "CLI test fixture must contain a literal whitespace-only row"
    );
    let output = run_with_temp_csv(csv.as_bytes());
    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout is valid UTF-8"),
        "client,available,held,total,locked\n3,-0.5000,0.5000,0.0000,false\n"
    );
}

#[test]
fn unreadable_rows_and_stray_quotes_fail_with_empty_stdout() {
    let bad_inputs: &[(&str, &str)] = &[
        (
            "non-numeric tx",
            "type,client,tx,amount\ndeposit,1,1,10.0\ndeposit,1,x2,5.0\n",
        ),
        (
            "unknown type with non-numeric tx",
            "type,client,tx,amount\nrefund,7,x,1\n",
        ),
        (
            "all empty comma row",
            "type,client,tx,amount\ndeposit,1,1,10.0\n,,,\n",
        ),
        (
            "stray quote on dispute swallowing later rows",
            "type,client,tx,amount\ndeposit,1,1,10.0\ndispute,1,1,\"\ndeposit,2,2,20.0\n",
        ),
        (
            "stray quote on unknown type swallowing later rows",
            "type,client,tx,amount\ndeposit,1,1,10.0\nrefund,9,9,\"1.0\ndeposit,2,2,20.0\n",
        ),
        (
            "missing amount cell on deposit without comma",
            "type,client,tx,amount\ndeposit,1,5\n",
        ),
        (
            "non-numeric amount",
            "type,client,tx,amount\ndeposit,1,1,abc\n",
        ),
        (
            "amount overflowing i128",
            "type,client,tx,amount\ndeposit,1,1,999999999999999999999999999999999999999\n",
        ),
        (
            "extra fifth column",
            "type,client,tx,amount\ndeposit,1,1,1.0,extra\n",
        ),
    ];

    for (label, input) in bad_inputs {
        let output = run_with_temp_csv(input.as_bytes());
        assert!(!output.status.success(), "case '{label}' must exit nonzero");
        assert!(
            output.stdout.is_empty(),
            "case '{label}' must leave stdout empty, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            !output.stderr.is_empty(),
            "case '{label}' must write diagnostic to stderr"
        );
    }
}

#[test]
fn invalid_cli_argument_count_exits_nonzero() {
    let no_args = Command::new(binary_path())
        .output()
        .expect("failed to run binary with no args");
    assert!(
        !no_args.status.success(),
        "invoking CLI without an input path must exit nonzero"
    );
    assert!(
        no_args.stdout.is_empty(),
        "invoking CLI without an input path must leave stdout empty"
    );

    let two_args = Command::new(binary_path())
        .args(["a.csv", "b.csv"])
        .output()
        .expect("failed to run binary with two args");
    assert!(
        !two_args.status.success(),
        "invoking CLI with extra arguments must exit nonzero"
    );
    assert!(
        two_args.stdout.is_empty(),
        "invoking CLI with extra arguments must leave stdout empty"
    );
}

#[test]
fn directory_path_exits_nonzero_with_empty_stdout() {
    let output = run_with_file(Path::new(env!("CARGO_MANIFEST_DIR")));
    assert!(!output.status.success(), "directory path must exit nonzero");
    assert!(
        output.stdout.is_empty(),
        "directory error must leave stdout empty, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("error:"),
        "directory error must write CLI error diagnostic to stderr, got: {stderr:?}"
    );
}

#[test]
fn invalid_utf8_mid_stream_exits_nonzero_with_empty_stdout() {
    let bad_utf8: &[u8] = b"type,client,tx,amount\ndeposit,1,1,10.0\ndeposit,2,2,\xff\xfe\n";
    let output = run_with_temp_csv(bad_utf8);
    assert!(
        !output.status.success(),
        "invalid UTF-8 mid-stream must exit nonzero"
    );
    assert!(
        output.stdout.is_empty(),
        "invalid UTF-8 must leave stdout empty, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("error: line 3: csv error:"),
        "invalid UTF-8 must report line 3 csv error chain on stderr, got: {stderr:?}"
    );
}
