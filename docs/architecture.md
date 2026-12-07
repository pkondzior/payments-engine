# Architecture, Streaming and Scaling

## Module layout

The crate splits CLI handling, CSV streaming, ledger state, and fixed-point math into small modules:

| File | Responsibility |
|---|---|
| [`src/main.rs`](../src/main.rs) | CLI args, `File::open`, buffered `stdout`/`stderr`, and exit status |
| [`src/lib.rs`](../src/lib.rs) | Public modules, crate-root re-exports, and doctest |
| [`src/stream.rs`](../src/stream.rs) | Streaming CSV decoder, bounded `stderr` diagnostics, and CSV report writer |
| [`src/ledger.rs`](../src/ledger.rs) | I/O-free account and dispute state machine |
| [`src/money.rs`](../src/money.rs) | Checked `0.0001` fixed-point arithmetic and formatting |

```mermaid
flowchart LR
    In["CSV input"] --> Reader["CommandReader"]
    Reader -->|Command| Ledger["Ledger"]
    Reader -->|RowDecline| Err["stderr (bounded)"]
    Ledger -->|Declined| Err
    Ledger -->|accounts| Writer["write_report"]
    Writer --> Out["stdout (CSV)"]
```

For batch runs, [`process`](../src/stream.rs) connects [`CommandReader`](../src/stream.rs), [`Ledger`](../src/ledger.rs), and [`write_report`](../src/stream.rs) into one pipeline. Callers that want more control can use those types directly, and because `Ledger` does no I/O and holds no global state, it is straightforward to test or embed in another service.

## Why `csv` without `serde`

- **Faster cold builds:** Skipping `serde_derive` avoids proc-macro compilation and keeps `csv` as the only direct runtime dependency.
- **Validation in one place:** Checking exact headers, 3-column reference rows (only when `amount` is the last column), embedded newlines, and deterministic field error ordering requires working with the raw `StringRecord` anyway.
- **No per-row record reallocation:** `csv::ReaderBuilder`'s `Trim::All` allocates a new `StringRecord` for every row. Leaving trimming off and calling `str::trim()` on borrowed slices from one reused `StringRecord` avoids that allocation; the buffer only grows when a wider row appears.
- **BOM and line endings:** `CommandReader` strips a leading UTF-8 BOM across arbitrary chunk boundaries before passing bytes to `csv::Reader` (which handles both LF and CRLF). The decoder tracks a 1-based record counter (`header = 1`, non-empty records `2, 3, ...`; empty lines are skipped by `csv::Reader`) so diagnostics match across platforms.

## Why synchronous (no `async` runtime)

The CLI reads one local file from start to finish. On Unix and macOS, async runtimes dispatch local file I/O to a blocking thread pool anyway, which would add runtime overhead and extra dependencies for no real gain. Inside a server, parsing CSV records and running `Ledger::apply` are CPU-bound steps; async I/O belongs at the socket layer, not inside the ledger.

## Memory footprint and layout

Rows are streamed rather than loaded upfront. In steady state the engine holds:

1. `BTreeMap<ClientId, Account>`: bounded by `u16` (at most 65,536 clients) and kept sorted by client ID for deterministic output.
2. `HashMap<TransactionId, DepositRecord>`: stores only accepted deposits. Withdrawals (for existing or unseen clients) and declined commands are never stored and never create accounts, so millions of withdrawals do not grow memory.
3. One reused `csv::StringRecord`: sized to the largest row seen so far.

Total memory is `O(clients + accepted deposits + largest record)`.

**`i128` alignment trade-off:** Storing `PositiveAmount(i128)` inside `DepositRecord` keeps one 128-bit monetary type everywhere with plenty of overflow headroom, at the cost of 16-byte alignment (`size_of::<(TransactionId, DepositRecord)>()` is 48 bytes instead of 24 bytes with `i64`). If RAM for tens of millions of stored deposits ever became a bottleneck, individual deposit amounts could be stored as `i64` (still up to ~922 trillion at 4 decimal places) while keeping `i128` for account totals.

## Build profiles

Because the CLI is invoked with `cargo run -- transactions.csv > accounts.csv`, it builds under Cargo's `dev` profile by default. `Cargo.toml` sets `opt-level = 3` under `[profile.dev]` so large CSV inputs run at optimized speed, while keeping `overflow-checks = true` in both `[profile.dev]` and `[profile.release]`.

For local throughput and reconciliation testing on 2 million streamed rows, see [`tests/stress.rs`](../tests/stress.rs).

## Running inside a server with many TCP streams

`std::io::Read` blocks the calling thread, which works well for a local file but does not scale to thousands of concurrent TCP connections using one thread per socket. To embed this crate in a server:

```mermaid
flowchart LR
    TCP["Concurrent TCP streams"] --> Edge["Async I/O, framing & decode"]
    Edge --> Router["Route by hash(client_id) % N"]
    Router -->|"bounded channel"| W0["Shard 0: sync Ledger"]
    Router -->|"bounded channel"| W1["Shard 1: sync Ledger"]
    Router -->|"bounded channel"| WN["Shard N-1: sync Ledger"]
    W0 --> WAL["WAL / snapshots"]
    W1 --> WAL
    WN --> WAL
```

1. **Non-blocking network edge:** The host service owns async socket I/O, frames CSV records per connection in a reusable buffer, and decodes them into [`Command`](../src/ledger.rs) values, reusing [`PositiveAmount::parse`](../src/money.rs) and [`Ledger::apply`](../src/ledger.rs) directly.
2. **Sharding and backpressure:** Route commands by `ClientId` through bounded channels into single-writer synchronous `Ledger` workers (`hash(client_id) % N`). Bounded channels apply TCP backpressure when workers fall behind, and single-writer shards preserve per-stream ordering for each client without a global lock.
3. **Cross-client duplicate `tx` caveat:** Deposit IDs (`TransactionId`) are globally unique across clients. Sharding only by `ClientId` catches duplicate deposit IDs within the same shard, so cross-shard deduplication requires either upstream uniqueness guarantees or a shared dedup store.
4. **Durability:** A production service would persist accepted commands or postings to an append-only journal (WAL) with periodic snapshots rather than keeping state only in memory.
