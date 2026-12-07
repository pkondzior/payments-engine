# Ledger Invariants, Type Safety and Error Handling

## Invariants and safety

### Domain types and state

- **Typed IDs:** `ClientId(u16)` and `TransactionId(u32)` prevent swapping client and transaction IDs.
- **Typed commands:** Only `Deposit` and `Withdrawal` hold `PositiveAmount` (`> 0`), so `Dispute`, `Resolve`, and `Chargeback` cannot carry an amount.
- **Derived `available`:** `Account` stores only `total` and `held`; `available` is computed via `total.checked_sub(held)` so `available + held == total`.
- **Check before mutate:** `Ledger::apply` validates guards and computes candidate balances (`total`, `held >= 0`, `available`) before writing; declines and faults leave state untouched.

### Fixed-point arithmetic

- **Checked `0.0001` math:** `Money(i128)` and `PositiveAmount(i128)` scale values by `10_000`; decimal parsing (`checked_mul`, `checked_add`) and balance updates (`checked_add`, `checked_sub`) avoid floats and rounding.
- **Safe negative formatting:** `Money::fmt` checks `self.0 < 0` and divides `self.0.unsigned_abs()`, avoiding `i128::MIN.abs()` overflow and preserving `-0.5000` / `-0.0001`.

### Compiler and Clippy lints

- **No `unsafe` code:** `Cargo.toml` sets `unsafe_code = "forbid"` crate-wide.
- **No-panic lints:** `Cargo.toml` denies `unwrap_used`, `expect_used`, `indexing_slicing`, and `panic` in production code (`clippy.toml` allows test helpers except `unwrap_used`).

## Deposit state machine

Accepted deposits follow a three-state machine (`DepositStatus::transition` in [`src/ledger.rs`](../src/ledger.rs)):

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Settled : Deposit
    Settled --> Disputed : Dispute
    Disputed --> Settled : Resolve
    Disputed --> ChargedBack : Chargeback
    ChargedBack --> [*]
```

- **`Dispute` (`Settled` -> `Disputed`):** adds the deposit amount to `held` (reducing derived `available`).
- **`Resolve` (`Disputed` -> `Settled`):** subtracts the deposit amount from `held` (restoring derived `available`).
- **`Chargeback` (`Disputed` -> `ChargedBack`):** subtracts the deposit amount from both `total` and `held`, and sets `locked = true`.
- **Other transitions:** declined without mutating state (`DepositNotSettled` for `Dispute` outside `Settled`; `DepositNotDisputed` for `Resolve` or `Chargeback` outside `Disputed`).

## Clearing and settlement rules

Where requirements are open to interpretation, the engine applies four domain rules:

1. **Deposit-only, positive-only disputes**
   Only accepted `Deposit` transactions (`> 0`) are stored and disputable. Charging back a withdrawal with the same formula would debit the client twice, and rejecting `<= 0` deposits prevents zero-value rows from consuming index memory or locking an account.
2. **Account creation**
   Only an accepted `Deposit` creates a client record. Withdrawals for unseen clients, stray `Dispute`/`Resolve`/`Chargeback` rows, duplicate deposit IDs, and declined invalid rows never create a `0.0000` account, keeping the invariant that no declined command ever mutates ledger state.
3. **Negative balances under dispute**
   A dispute holds the full original deposit even if the client already spent part or all of it, so `available` (and after a chargeback, `total`) can go negative. Withdrawals still require `available >= amount` and cannot spend held funds.
4. **Re-disputes and post-lock clearing**
   `Resolve` returns a deposit to `Settled` so it can be disputed again. A valid `Chargeback` locks client-initiated `Deposit` and `Withdrawal` commands while still honoring partner clearing (`Dispute`, `Resolve`, `Chargeback`), including a new dispute on another earlier deposit. Freezing all five operations would strand open holds and drop subsequent bank reversals.

## Row validation order

Each non-header record goes through five checks in order:

```mermaid
flowchart TD
    R["CSV record"] --> NL{"Embedded newline?"}
    NL -- Yes --> Abort["Abort batch"]
    NL -- No --> Blank{"Single blank field?"}
    Blank -- Yes --> Skip["Skip row"]
    Blank -- No --> Cols{"Valid column count?"}
    Cols -- No --> Abort
    Cols -- Yes --> IDs{"Valid client & tx IDs?"}
    IDs -- No --> Abort
    IDs -- Yes --> Inst{"Valid type & amount?"}
    Inst -- "Syntax / overflow" --> Abort
    Inst -- "Rule violation" --> Decline["Decline row, continue"]
    Inst -- Ok --> Apply["Apply to Ledger"]
```

- **Embedded newlines:** rejects `\n` or `\r` inside any field, catching stray opening quotes (like `dispute,1,1,"`) before they swallow later rows.
- **Blank lines:** skips single-field empty lines (`"   \n"`), while multi-field empty rows (`,,,`) proceed to column and ID checks and fail.
- **Column count:** requires 4 fields, or 3 fields when `amount` is the last column and `type` is `dispute`, `resolve`, or `chargeback`.
- **ID parsing:** parses trimmed `client` (`u16`) and `tx` (`u32`) before inspecting `type`, so rows like `refund,7,x,1` always fail on `tx`.
- **Type & amount:** unknown `type`, missing amount on `deposit`/`withdrawal`, non-empty amount on references, valid decimal `<= 0`, and `> 4` fractional digits are declined; non-numeric syntax (`"abc"`, `"."`, `"1.2.3"`), `i128` overflow, `csv::Reader` / I/O errors, and ledger invariant faults abort the batch.

## Output and diagnostics

| Outcome | Exit code | `stdout` | `stderr` |
|---|---|---|---|
| **Batch succeeds** | `0` | Complete CSV report (`flush()` checked) | Up to `100` decline lines + overflow summary (best-effort) |
| **Error before reporting** | Nonzero | Empty | Error chain with 1-based line/field context (never raw CSV rows) |
| **Error writing `stdout`** | Nonzero | May contain a partial prefix | Write or flush error chain |

If writing or flushing `stderr` fails (such as on a closed pipe), diagnostic logging stops quietly without failing a valid batch.

```text
# Decline diagnostics (capped at 100 lines + summary)
line 6: client 2, tx 5: insufficient available funds
... and 25 more declined rows

# Fatal error (walks Error::source())
error: line 4: invalid value in field 'amount'
```
