# payments-engine

A streaming CSV payments engine in Rust. It processes deposits, withdrawals, disputes, resolutions, and chargebacks in file order and writes the final client balances to `stdout` as CSV.

## Usage

```sh
cargo run -- transactions.csv > accounts.csv
```

The binary takes one input file path. Account balances go to `stdout`; decline diagnostics and fatal errors go to `stderr`.

### Build, lint and test

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo build
cargo test

# Optional: run tests with cargo-nextest
cargo nextest run

# Optional: run the 2M-row streaming stress test
cargo test --test stress -- --ignored
```

Sample and regression fixtures live in [`fixtures/`](fixtures/) and are tested against the compiled binary in [`tests/cli.rs`](tests/cli.rs).

## Design summary

### Dependencies and streaming

- **Only `csv` at runtime (no `serde_derive`, no `async`):** Using `csv` directly avoids proc-macro compile times, keeps header/width/field checks in one place, and reuses a single `StringRecord` buffer while trimming borrowed field slices.
- **Synchronous core:** Local file I/O does not benefit from an async runtime. `proptest` is only in `[dev-dependencies]` for stateful property and byte-fuzz tests.

### Type safety

The ledger only accepts validated domain types through [`Ledger::apply`](src/ledger.rs):

- [`ClientId`](src/ledger.rs) (`u16`) and [`TransactionId`](src/ledger.rs) (`u32`) prevent mixing up IDs.
- [`Money`](src/money.rs) (`i128` in `0.0001` units) and [`PositiveAmount`](src/money.rs) (`> 0`) use checked arithmetic, with no floats or rounding.
- [`Command`](src/ledger.rs) only attaches amounts to deposits and withdrawals, and [`Account`](src/ledger.rs) computes `available` from `total - held` instead of storing it separately:

```rust
pub enum Command {
    Deposit    { client: ClientId, tx: TransactionId, amount: PositiveAmount },
    Withdrawal { client: ClientId, tx: TransactionId, amount: PositiveAmount },
    Dispute    { client: ClientId, tx: TransactionId },
    Resolve    { client: ClientId, tx: TransactionId },
    Chargeback { client: ClientId, tx: TransactionId },
}

pub struct Account {
    total: Money,
    held: Money,
    locked: bool,
}
// available(&self) == self.total.checked_sub(self.held)
```

### Correctness and safety

- **Compile-time safety:** `Cargo.toml` sets `unsafe_code = "forbid"` and denies Clippy `unwrap_used`, `expect_used`, `indexing_slicing`, and `panic` in production code (`clippy.toml` keeps `unwrap_used` denied in tests too).
- **Stateful property oracle:** `proptest` runs random multi-step deposit/withdrawal/dispute/resolve/chargeback sessions against an independent reference model, checking balances, lock state, and the rule that declines never mutate ledger state ([`src/ledger.rs`](src/ledger.rs)).
- **CSV byte fuzzing:** `proptest` feeds arbitrary and mutated byte streams into `process` to verify zero panics, bounded `stderr` output, and empty `stdout` on pre-report failures ([`src/stream.rs`](src/stream.rs)).
- **Targeted unit & CLI tests:** Exhaustive 9-case deposit state-machine test, `i128::MIN`/`i128::MAX` and `u16`/`u32` boundary tests, split UTF-8 BOM and injected read/write/flush/`stderr` I/O failure tests, plus end-to-end binary tests against [`fixtures/`](fixtures/) ([`tests/cli.rs`](tests/cli.rs)).

### Error handling

| Severity | Triggers | Behavior |
|---|---|---|
| **Abort batch (before reporting)** | `csv::Reader` or input I/O errors, bad headers, embedded newlines (stray quotes), wrong column counts, invalid `u16`/`u32` IDs, non-numeric amounts, overflow | Nonzero exit, empty `stdout`, error chain written to `stderr`. |
| **Abort batch (writing `stdout`)** | Write or final `flush()` failure on `stdout` | Nonzero exit, error chain on `stderr` (a partial CSV prefix may already have been written). |
| **Decline row** | Unknown `type`, `<= 0` or `> 4`-decimal amount, missing/unexpected amount, insufficient funds, locked account, unknown/wrong-owner reference, invalid transition, duplicate deposit | Row skipped with no state change; bounded, best-effort diagnostics on `stderr`. |

Diagnostics stop after 100 detailed lines plus one summary line and never print raw CSV input:

```text
line 6: client 2, tx 5: insufficient available funds
... and 25 more declined rows
```

### Clearing and settlement rules

1. **Deposit-only, positive-only disputes:** Only accepted deposits (`> 0`) can be disputed. Charging back a withdrawal would debit the client twice, and `<= 0` amounts are declined.
2. **Account creation:** Only an accepted `deposit` creates a client record. Withdrawals for unseen clients, stray `dispute`/`resolve`/`chargeback` rows, duplicate deposits, and invalid rows never create `0.0000` accounts, so a declined command never mutates ledger state.
3. **Negative balances under dispute:** A dispute holds the full original deposit even if the client already spent part of it. `available` and `total` can go negative, while withdrawals still require `available >= amount`.
4. **Re-disputes and post-lock clearing:** `resolve` moves a deposit back to settled so it can be disputed again. `chargeback` locks client-initiated `deposit` and `withdrawal` commands, while still processing partner clearing events (`dispute`, `resolve`, `chargeback`) on the account.

### Efficiency and scaling

- **Memory:** `O(clients + accepted deposits + largest record)`. Withdrawals are not stored and never grow ledger memory.
- **Build profiles:** `[profile.dev]` sets `opt-level = 3` so `cargo run` handles large inputs quickly, and both `[profile.dev]` and `[profile.release]` keep `overflow-checks = true`.
- **Embedding in a server:** Because [`Ledger`](src/ledger.rs) is synchronous and has no I/O, a server handling many concurrent TCP streams can do non-blocking socket I/O and framing at the edge and pass decoded [`Command`](src/ledger.rs) values over bounded channels to `client_id`-sharded ledger workers. See [`docs/architecture.md`](docs/architecture.md) for backpressure and cross-shard caveats.

## More docs

- [`docs/architecture.md`](docs/architecture.md): module layout, `csv`-only and synchronous choices, memory footprint, and server scaling.
- [`docs/ledger-and-safety.md`](docs/ledger-and-safety.md): invariants, clearing and settlement rules, and the fatal-vs-decline error boundary.
