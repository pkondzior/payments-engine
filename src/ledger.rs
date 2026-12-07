//! Pure, I/O-free payments ledger state machine.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::btree_map;
use std::collections::hash_map;
use std::error::Error;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use crate::money::Money;
use crate::money::PositiveAmount;

/// Unique 16-bit client identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(u16);

impl ClientId {
    /// Wraps a raw 16-bit client identifier.
    #[must_use]
    pub const fn new(id: u16) -> Self {
        Self(id)
    }

    /// Returns the underlying `u16` client identifier.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl From<u16> for ClientId {
    fn from(id: u16) -> Self {
        Self::new(id)
    }
}

impl Display for ClientId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Globally unique 32-bit transaction identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionId(u32);

impl TransactionId {
    /// Wraps a raw 32-bit transaction identifier.
    #[must_use]
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Returns the underlying `u32` transaction identifier.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl From<u32> for TransactionId {
    fn from(id: u32) -> Self {
        Self::new(id)
    }
}

impl Display for TransactionId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Validated domain command submitted to [`Ledger::apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Credit a client account with a strictly positive deposit.
    Deposit {
        client: ClientId,
        tx: TransactionId,
        amount: PositiveAmount,
    },
    /// Debit available funds from a client account.
    Withdrawal {
        client: ClientId,
        tx: TransactionId,
        amount: PositiveAmount,
    },
    /// Place an existing settled deposit under dispute.
    Dispute { client: ClientId, tx: TransactionId },
    /// Release held funds for an open dispute back to available.
    Resolve { client: ClientId, tx: TransactionId },
    /// Reverse a disputed deposit and lock the client account.
    Chargeback { client: ClientId, tx: TransactionId },
}

impl Command {
    /// Returns the client targeted by this command.
    #[must_use]
    pub const fn client(&self) -> ClientId {
        match *self {
            Self::Deposit { client, .. }
            | Self::Withdrawal { client, .. }
            | Self::Dispute { client, .. }
            | Self::Resolve { client, .. }
            | Self::Chargeback { client, .. } => client,
        }
    }

    /// Returns the transaction identifier carried or referenced by this command.
    #[must_use]
    pub const fn tx(&self) -> TransactionId {
        match *self {
            Self::Deposit { tx, .. }
            | Self::Withdrawal { tx, .. }
            | Self::Dispute { tx, .. }
            | Self::Resolve { tx, .. }
            | Self::Chargeback { tx, .. } => tx,
        }
    }
}

/// Client asset account state.
///
/// Only `total` and `held` are stored; `available` is derived as `total - held`
/// so the invariant `available + held == total` holds by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Account {
    total: Money,
    held: Money,
    locked: bool,
}

impl Account {
    /// Returns total funds (`available + held`).
    #[must_use]
    pub const fn total(&self) -> Money {
        self.total
    }

    /// Returns funds currently held for open disputes.
    #[must_use]
    pub const fn held(&self) -> Money {
        self.held
    }

    /// Returns whether client-initiated operations are frozen due to a chargeback.
    #[must_use]
    pub const fn is_locked(&self) -> bool {
        self.locked
    }

    /// Derives available funds (`total - held`), returning `None` on overflow.
    #[must_use]
    pub const fn available(&self) -> Option<Money> {
        self.total.checked_sub(self.held)
    }
}

/// Lifecycle state of an accepted deposit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DepositStatus {
    Settled,
    Disputed,
    ChargedBack,
}

/// Partner clearing action applied to an existing deposit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClearingAction {
    Dispute,
    Resolve,
    Chargeback,
}

impl DepositStatus {
    const fn transition(self, action: ClearingAction) -> Result<Self, DeclineReason> {
        match (self, action) {
            (Self::Settled, ClearingAction::Dispute) => Ok(Self::Disputed),
            (Self::Disputed, ClearingAction::Resolve) => Ok(Self::Settled),
            (Self::Disputed, ClearingAction::Chargeback) => Ok(Self::ChargedBack),
            (Self::Disputed | Self::ChargedBack, ClearingAction::Dispute) => {
                Err(DeclineReason::DepositNotSettled)
            }
            (
                Self::Settled | Self::ChargedBack,
                ClearingAction::Resolve | ClearingAction::Chargeback,
            ) => Err(DeclineReason::DepositNotDisputed),
        }
    }
}

/// Stored metadata for an accepted deposit eligible for dispute lifecycle events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DepositRecord {
    owner: ClientId,
    amount: PositiveAmount,
    status: DepositStatus,
}

/// Business-rule reason a command was declined without modifying balances or status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclineReason {
    DuplicateDeposit,
    AccountLocked,
    InsufficientFunds,
    UnknownDeposit,
    DepositOwnerMismatch,
    DepositNotSettled,
    DepositNotDisputed,
}

impl Display for DeclineReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateDeposit => f.write_str("duplicate deposit transaction id"),
            Self::AccountLocked => f.write_str("account is locked"),
            Self::InsufficientFunds => f.write_str("insufficient available funds"),
            Self::UnknownDeposit => f.write_str("referenced deposit does not exist"),
            Self::DepositOwnerMismatch => {
                f.write_str("referenced deposit belongs to another client")
            }
            Self::DepositNotSettled => f.write_str("deposit is not in settled state"),
            Self::DepositNotDisputed => f.write_str("deposit is not under dispute"),
        }
    }
}

/// Outcome of applying a valid command to a [`Ledger`].
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Applied,
    Declined(DeclineReason),
}

/// Fatal ledger invariant or arithmetic fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LedgerFault {
    BalanceOverflow,
    NegativeHeldInvariant,
    MissingAccountForDeposit,
}

impl Display for LedgerFault {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::BalanceOverflow => f.write_str("account balance overflow"),
            Self::NegativeHeldInvariant => {
                f.write_str("held balance invariant violated (negative)")
            }
            Self::MissingAccountForDeposit => f.write_str("missing account for recorded deposit"),
        }
    }
}

impl Error for LedgerFault {}

/// Deterministic in-memory payments ledger.
///
/// Accounts are stored in a `BTreeMap` for reproducible sorted reporting.
/// Only accepted deposits are indexed so withdrawals do not grow storage.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    accounts: BTreeMap<ClientId, Account>,
    deposits: HashMap<TransactionId, DepositRecord>,
}

impl Ledger {
    /// Creates an empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns all recorded client accounts ordered by [`ClientId`].
    pub fn accounts(&self) -> impl Iterator<Item = (ClientId, &Account)> {
        self.accounts
            .iter()
            .map(|(&client, account)| (client, account))
    }

    /// Returns the account for `client`, if recorded.
    #[must_use]
    pub fn account(&self, client: ClientId) -> Option<&Account> {
        self.accounts.get(&client)
    }

    /// Returns the number of accepted deposits currently indexed.
    #[must_use]
    pub fn deposit_count(&self) -> usize {
        self.deposits.len()
    }

    /// Applies one [`Command`] atomically after validating all guards and candidate balances.
    ///
    /// # Errors
    ///
    /// Returns [`LedgerFault::BalanceOverflow`] if any candidate balance (`total`, `held`, or
    /// derived `available`) would overflow `i128`, or returns an invariant fault if internal
    /// account/deposit consistency is violated. On decline or error, ledger state is left
    /// unchanged.
    pub fn apply(&mut self, command: Command) -> Result<Outcome, LedgerFault> {
        match command {
            Command::Deposit { client, tx, amount } => self.apply_deposit(client, tx, amount),
            Command::Withdrawal { client, amount, .. } => self.apply_withdrawal(client, amount),
            Command::Dispute { client, tx } => {
                self.apply_clearing(client, tx, ClearingAction::Dispute)
            }
            Command::Resolve { client, tx } => {
                self.apply_clearing(client, tx, ClearingAction::Resolve)
            }
            Command::Chargeback { client, tx } => {
                self.apply_clearing(client, tx, ClearingAction::Chargeback)
            }
        }
    }

    fn apply_deposit(
        &mut self,
        client: ClientId,
        tx: TransactionId,
        amount: PositiveAmount,
    ) -> Result<Outcome, LedgerFault> {
        let deposit_slot = match self.deposits.entry(tx) {
            hash_map::Entry::Occupied(_) => {
                return Ok(Outcome::Declined(DeclineReason::DuplicateDeposit));
            }
            hash_map::Entry::Vacant(slot) => slot,
        };

        match self.accounts.entry(client) {
            btree_map::Entry::Occupied(mut account_slot) => {
                let account = account_slot.get();
                if account.locked {
                    return Ok(Outcome::Declined(DeclineReason::AccountLocked));
                }
                let new_total = account
                    .total
                    .checked_add(amount.as_money())
                    .ok_or(LedgerFault::BalanceOverflow)?;
                let _new_available = new_total
                    .checked_sub(account.held)
                    .ok_or(LedgerFault::BalanceOverflow)?;
                account_slot.get_mut().total = new_total;
            }
            btree_map::Entry::Vacant(account_slot) => {
                account_slot.insert(Account {
                    total: amount.as_money(),
                    held: Money::ZERO,
                    locked: false,
                });
            }
        }

        deposit_slot.insert(DepositRecord {
            owner: client,
            amount,
            status: DepositStatus::Settled,
        });
        Ok(Outcome::Applied)
    }

    fn apply_withdrawal(
        &mut self,
        client: ClientId,
        amount: PositiveAmount,
    ) -> Result<Outcome, LedgerFault> {
        let Some(account) = self.accounts.get_mut(&client) else {
            return Ok(Outcome::Declined(DeclineReason::InsufficientFunds));
        };
        if account.locked {
            return Ok(Outcome::Declined(DeclineReason::AccountLocked));
        }

        let available = account.available().ok_or(LedgerFault::BalanceOverflow)?;
        if available < amount.as_money() {
            return Ok(Outcome::Declined(DeclineReason::InsufficientFunds));
        }

        let new_total = account
            .total
            .checked_sub(amount.as_money())
            .ok_or(LedgerFault::BalanceOverflow)?;
        let _new_available = new_total
            .checked_sub(account.held)
            .ok_or(LedgerFault::BalanceOverflow)?;

        account.total = new_total;
        Ok(Outcome::Applied)
    }

    fn apply_clearing(
        &mut self,
        client: ClientId,
        tx: TransactionId,
        action: ClearingAction,
    ) -> Result<Outcome, LedgerFault> {
        let Some(deposit) = self.deposits.get_mut(&tx) else {
            return Ok(Outcome::Declined(DeclineReason::UnknownDeposit));
        };
        if deposit.owner != client {
            return Ok(Outcome::Declined(DeclineReason::DepositOwnerMismatch));
        }
        let next_status = match deposit.status.transition(action) {
            Ok(status) => status,
            Err(reason) => return Ok(Outcome::Declined(reason)),
        };

        let account = self
            .accounts
            .get_mut(&client)
            .ok_or(LedgerFault::MissingAccountForDeposit)?;
        let amount = deposit.amount.as_money();
        let next_account = match action {
            ClearingAction::Dispute => Account {
                held: account
                    .held
                    .checked_add(amount)
                    .ok_or(LedgerFault::BalanceOverflow)?,
                ..*account
            },
            ClearingAction::Resolve => Account {
                held: account
                    .held
                    .checked_sub(amount)
                    .ok_or(LedgerFault::BalanceOverflow)?,
                ..*account
            },
            ClearingAction::Chargeback => Account {
                total: account
                    .total
                    .checked_sub(amount)
                    .ok_or(LedgerFault::BalanceOverflow)?,
                held: account
                    .held
                    .checked_sub(amount)
                    .ok_or(LedgerFault::BalanceOverflow)?,
                locked: true,
            },
        };
        if next_account.held.is_negative() {
            return Err(LedgerFault::NegativeHeldInvariant);
        }
        let _new_available = next_account
            .available()
            .ok_or(LedgerFault::BalanceOverflow)?;

        *account = next_account;
        deposit.status = next_status;
        Ok(Outcome::Applied)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::collections::HashMap;
    use std::collections::HashSet;
    use std::mem;

    use proptest::collection;
    use proptest::prop_assert;
    use proptest::prop_assert_eq;
    use proptest::prop_oneof;
    use proptest::strategy::Just;
    use proptest::strategy::Strategy;
    use proptest::test_runner::Config as ProptestConfig;
    use proptest::test_runner::TestRunner;

    use super::ClearingAction;
    use super::ClientId;
    use super::Command;
    use super::DeclineReason;
    use super::DepositRecord;
    use super::DepositStatus;
    use super::Ledger;
    use super::LedgerFault;
    use super::Outcome;
    use super::TransactionId;
    use crate::money::Money;
    use crate::money::PositiveAmount;

    fn amount(input: &str) -> PositiveAmount {
        PositiveAmount::parse(input).expect("valid positive test amount")
    }

    #[test]
    fn deposit_status_transition_table_is_exhaustive() {
        let cases = [
            (
                DepositStatus::Settled,
                ClearingAction::Dispute,
                Ok(DepositStatus::Disputed),
            ),
            (
                DepositStatus::Settled,
                ClearingAction::Resolve,
                Err(DeclineReason::DepositNotDisputed),
            ),
            (
                DepositStatus::Settled,
                ClearingAction::Chargeback,
                Err(DeclineReason::DepositNotDisputed),
            ),
            (
                DepositStatus::Disputed,
                ClearingAction::Dispute,
                Err(DeclineReason::DepositNotSettled),
            ),
            (
                DepositStatus::Disputed,
                ClearingAction::Resolve,
                Ok(DepositStatus::Settled),
            ),
            (
                DepositStatus::Disputed,
                ClearingAction::Chargeback,
                Ok(DepositStatus::ChargedBack),
            ),
            (
                DepositStatus::ChargedBack,
                ClearingAction::Dispute,
                Err(DeclineReason::DepositNotSettled),
            ),
            (
                DepositStatus::ChargedBack,
                ClearingAction::Resolve,
                Err(DeclineReason::DepositNotDisputed),
            ),
            (
                DepositStatus::ChargedBack,
                ClearingAction::Chargeback,
                Err(DeclineReason::DepositNotDisputed),
            ),
        ];

        for (status, action, expected) in cases {
            assert_eq!(
                status.transition(action),
                expected,
                "unexpected transition for ({status:?}, {action:?})"
            );
        }
    }

    #[test]
    fn refused_chargeback_does_not_lock_account() {
        let mut ledger = Ledger::new();
        let client = ClientId::new(7);
        let tx = TransactionId::new(42);

        assert_eq!(
            ledger.apply(Command::Deposit {
                client,
                tx,
                amount: amount("10"),
            }),
            Ok(Outcome::Applied)
        );
        assert_eq!(
            ledger.apply(Command::Chargeback { client, tx }),
            Ok(Outcome::Declined(DeclineReason::DepositNotDisputed))
        );
        assert_eq!(
            ledger.apply(Command::Withdrawal {
                client,
                tx: TransactionId::new(43),
                amount: amount("4"),
            }),
            Ok(Outcome::Applied)
        );

        let account = ledger.account(client).expect("client 7 must exist");
        assert_eq!(account.available(), Some(Money::from_units(60_000)));
        assert_eq!(account.held(), Money::ZERO);
        assert_eq!(account.total(), Money::from_units(60_000));
        assert!(!account.is_locked());
    }

    #[test]
    fn declines_duplicate_dispute_and_allows_re_dispute_after_resolve() {
        let mut ledger = Ledger::new();
        let client = ClientId::new(1);
        let tx = TransactionId::new(10);

        assert_eq!(
            ledger.apply(Command::Deposit {
                client,
                tx,
                amount: amount("10"),
            }),
            Ok(Outcome::Applied)
        );
        assert_eq!(
            ledger.apply(Command::Dispute { client, tx }),
            Ok(Outcome::Applied)
        );
        assert_eq!(
            ledger.apply(Command::Dispute { client, tx }),
            Ok(Outcome::Declined(DeclineReason::DepositNotSettled))
        );
        let account = ledger
            .account(client)
            .expect("client 1 must exist after accepted deposit");
        assert_eq!(account.held().to_string(), "10.0000");

        assert_eq!(
            ledger.apply(Command::Resolve { client, tx }),
            Ok(Outcome::Applied)
        );
        let account = ledger
            .account(client)
            .expect("client 1 must exist after resolve");
        assert_eq!(account.held().to_string(), "0.0000");

        assert_eq!(
            ledger.apply(Command::Dispute { client, tx }),
            Ok(Outcome::Applied)
        );
        let account = ledger
            .account(client)
            .expect("client 1 must exist after re-dispute");
        assert_eq!(account.held().to_string(), "10.0000");
    }

    #[test]
    fn overflow_fault_leaves_state_unchanged() {
        let mut ledger = Ledger::new();
        let client = ClientId::new(1);
        let huge = PositiveAmount::from_units(i128::MAX).expect("i128::MAX is strictly positive");
        let one = PositiveAmount::from_units(1).expect("1 unit is strictly positive");

        assert_eq!(
            ledger.apply(Command::Deposit {
                client,
                tx: TransactionId::new(1),
                amount: huge,
            }),
            Ok(Outcome::Applied)
        );
        assert_eq!(
            ledger.apply(Command::Deposit {
                client,
                tx: TransactionId::new(2),
                amount: one,
            }),
            Err(LedgerFault::BalanceOverflow)
        );

        let account = ledger
            .account(client)
            .expect("client 1 must remain recorded after overflow fault");
        assert_eq!(account.total(), Money::from_units(i128::MAX));
        assert_eq!(ledger.deposit_count(), 1);
    }

    #[test]
    fn withdrawals_do_not_grow_deposit_index() {
        let mut ledger = Ledger::new();
        let client = ClientId::new(1);

        assert_eq!(
            ledger.apply(Command::Deposit {
                client,
                tx: TransactionId::new(1),
                amount: amount("100"),
            }),
            Ok(Outcome::Applied)
        );
        for tx_id in 2..=1_000 {
            let _ = ledger.apply(Command::Withdrawal {
                client,
                tx: TransactionId::new(tx_id),
                amount: amount("0.01"),
            });
        }
        assert_eq!(ledger.deposit_count(), 1);
    }

    #[test]
    fn declined_commands_do_not_create_accounts() {
        let mut ledger = Ledger::new();
        let client1 = ClientId::new(1);
        let client2 = ClientId::new(2);
        let unseen_withdrawal_client = ClientId::new(10);
        let tx1 = TransactionId::new(1);

        assert_eq!(
            ledger.apply(Command::Deposit {
                client: client1,
                tx: tx1,
                amount: amount("5"),
            }),
            Ok(Outcome::Applied)
        );
        assert_eq!(
            ledger.apply(Command::Withdrawal {
                client: unseen_withdrawal_client,
                tx: TransactionId::new(2),
                amount: amount("1"),
            }),
            Ok(Outcome::Declined(DeclineReason::InsufficientFunds))
        );
        assert_eq!(
            ledger.apply(Command::Deposit {
                client: client2,
                tx: tx1,
                amount: amount("5"),
            }),
            Ok(Outcome::Declined(DeclineReason::DuplicateDeposit))
        );
        assert_eq!(
            ledger.apply(Command::Dispute {
                client: client2,
                tx: tx1
            }),
            Ok(Outcome::Declined(DeclineReason::DepositOwnerMismatch))
        );
        assert_eq!(
            ledger.apply(Command::Resolve {
                client: ClientId::new(9),
                tx: TransactionId::new(99),
            }),
            Ok(Outcome::Declined(DeclineReason::UnknownDeposit))
        );
        assert!(ledger.account(unseen_withdrawal_client).is_none());
        assert!(ledger.account(client2).is_none());
        assert!(ledger.account(ClientId::new(9)).is_none());
    }

    #[test]
    fn deposit_record_layout_matches_documented_size() {
        assert_eq!(
            mem::size_of::<DepositRecord>(),
            32,
            "DepositRecord size changed; update memory layout trade-off in docs/architecture.md"
        );
        assert_eq!(
            mem::size_of::<(TransactionId, DepositRecord)>(),
            48,
            "HashMap entry pair size changed; update docs/architecture.md"
        );
    }

    // Symbolic target resolved against deposits accepted so far, allowing
    // proptest to drop earlier steps during shrinking without invalidating IDs.
    #[derive(Debug, Clone, Copy)]
    enum ReferenceTarget {
        Preferred {
            index: usize,
            wrong_owner: Option<u16>,
        },
        AnyDeposit {
            index: usize,
            wrong_owner: Option<u16>,
        },
        Unknown {
            client: u16,
            tx_offset: u32,
        },
    }

    // Shrinkable symbolic command materialized into a concrete `Command` at replay time.
    #[derive(Debug, Clone, Copy)]
    enum Operation {
        Deposit {
            client: u16,
            reuse_tx_index: Option<usize>,
            units: i128,
        },
        Withdrawal {
            client: u16,
            units: i128,
        },
        Dispute(ReferenceTarget),
        Resolve(ReferenceTarget),
        Chargeback(ReferenceTarget),
    }

    fn reference_target_strategy() -> impl Strategy<Value = ReferenceTarget> {
        let wrong_owner = prop_oneof![
            5 => Just(None),
            1 => (1_u16..=6).prop_map(Some),
        ];
        prop_oneof![
            6 => (0_usize..256, wrong_owner.clone())
                .prop_map(|(index, wrong_owner)| ReferenceTarget::Preferred { index, wrong_owner }),
            3 => (0_usize..256, wrong_owner)
                .prop_map(|(index, wrong_owner)| ReferenceTarget::AnyDeposit { index, wrong_owner }),
            1 => (1_u16..=6, 0_u32..1_000)
                .prop_map(|(client, tx_offset)| ReferenceTarget::Unknown { client, tx_offset }),
        ]
    }

    fn operation_strategy() -> impl Strategy<Value = Operation> {
        let reuse_tx = prop_oneof![
            9 => Just(None),
            1 => (0_usize..256).prop_map(Some),
        ];
        prop_oneof![
            7 => (1_u16..=6, reuse_tx, 1_i128..=50_000).prop_map(
                |(client, reuse_tx_index, units)| Operation::Deposit {
                    client,
                    reuse_tx_index,
                    units,
                }
            ),
            5 => (1_u16..=6, 1_i128..=40_000)
                .prop_map(|(client, units)| Operation::Withdrawal { client, units }),
            4 => reference_target_strategy().prop_map(Operation::Dispute),
            3 => reference_target_strategy().prop_map(Operation::Resolve),
            2 => reference_target_strategy().prop_map(Operation::Chargeback),
        ]
    }

    const ALL_DECLINE_REASONS: [DeclineReason; 7] = [
        DeclineReason::DuplicateDeposit,
        DeclineReason::AccountLocked,
        DeclineReason::InsufficientFunds,
        DeclineReason::UnknownDeposit,
        DeclineReason::DepositOwnerMismatch,
        DeclineReason::DepositNotSettled,
        DeclineReason::DepositNotDisputed,
    ];

    #[derive(Default)]
    struct Coverage {
        applied_deposits: usize,
        applied_withdrawals: usize,
        applied_disputes: usize,
        applied_resolves: usize,
        applied_chargebacks: usize,
        re_disputes_after_resolve: usize,
        post_lock_clearing: usize,
        declines: HashMap<DeclineReason, usize>,
    }

    #[derive(Clone, Copy)]
    struct ReferenceDeposit {
        owner: ClientId,
        units: i128,
        status: DepositStatus,
    }

    // Independent differential oracle for `Ledger`. Recomputes held funds from
    // open disputes on every query and predicts the exact `Outcome` per step.
    #[derive(Default)]
    struct ReferenceModel {
        totals: BTreeMap<ClientId, i128>,
        locked: BTreeMap<ClientId, bool>,
        deposits: HashMap<TransactionId, ReferenceDeposit>,
        deposit_ids: Vec<TransactionId>,
        ever_resolved: HashSet<TransactionId>,
    }

    impl ReferenceModel {
        fn held_for(&self, client: ClientId) -> i128 {
            self.deposits
                .values()
                .filter(|deposit| {
                    deposit.owner == client && deposit.status == DepositStatus::Disputed
                })
                .map(|deposit| deposit.units)
                .sum()
        }

        fn expected_clients(&self) -> BTreeSet<ClientId> {
            self.totals.keys().copied().collect()
        }

        fn resolve_target(
            &self,
            target: ReferenceTarget,
            preferred_status: DepositStatus,
        ) -> (ClientId, TransactionId) {
            match target {
                ReferenceTarget::Unknown { client, tx_offset } => (
                    ClientId::new(client),
                    TransactionId::new(900_000 + tx_offset),
                ),
                ReferenceTarget::Preferred { index, wrong_owner } => {
                    if self.deposit_ids.is_empty() {
                        return (ClientId::new(1), TransactionId::new(900_000));
                    }
                    let preferred: Vec<TransactionId> = self
                        .deposit_ids
                        .iter()
                        .copied()
                        .filter(|tx| self.deposits[tx].status == preferred_status)
                        .collect();
                    let tx = if preferred.is_empty() {
                        self.deposit_ids[index % self.deposit_ids.len()]
                    } else {
                        preferred[index % preferred.len()]
                    };
                    let client = wrong_owner.map_or(self.deposits[&tx].owner, ClientId::new);
                    (client, tx)
                }
                ReferenceTarget::AnyDeposit { index, wrong_owner } => {
                    if self.deposit_ids.is_empty() {
                        return (ClientId::new(1), TransactionId::new(900_000));
                    }
                    let tx = self.deposit_ids[index % self.deposit_ids.len()];
                    let client = wrong_owner.map_or(self.deposits[&tx].owner, ClientId::new);
                    (client, tx)
                }
            }
        }

        fn materialize(&self, operation: Operation, next_tx: &mut u32) -> Command {
            match operation {
                Operation::Deposit {
                    client,
                    reuse_tx_index,
                    units,
                } => {
                    let tx = match reuse_tx_index {
                        Some(index) if !self.deposit_ids.is_empty() => {
                            self.deposit_ids[index % self.deposit_ids.len()]
                        }
                        _ => {
                            let id = TransactionId::new(*next_tx);
                            *next_tx += 1;
                            id
                        }
                    };
                    Command::Deposit {
                        client: ClientId::new(client),
                        tx,
                        amount: PositiveAmount::from_units(units)
                            .expect("strategy generates strictly positive deposit units"),
                    }
                }
                Operation::Withdrawal { client, units } => {
                    let tx = TransactionId::new(*next_tx);
                    *next_tx += 1;
                    Command::Withdrawal {
                        client: ClientId::new(client),
                        tx,
                        amount: PositiveAmount::from_units(units)
                            .expect("strategy generates strictly positive withdrawal units"),
                    }
                }
                Operation::Dispute(target) => {
                    let (client, tx) = self.resolve_target(target, DepositStatus::Settled);
                    Command::Dispute { client, tx }
                }
                Operation::Resolve(target) => {
                    let (client, tx) = self.resolve_target(target, DepositStatus::Disputed);
                    Command::Resolve { client, tx }
                }
                Operation::Chargeback(target) => {
                    let (client, tx) = self.resolve_target(target, DepositStatus::Disputed);
                    Command::Chargeback { client, tx }
                }
            }
        }

        fn apply(&mut self, command: Command, coverage: &mut Coverage) -> Outcome {
            let outcome = match command {
                Command::Deposit { client, tx, amount } => {
                    if self.deposits.contains_key(&tx) {
                        Outcome::Declined(DeclineReason::DuplicateDeposit)
                    } else if self.locked.get(&client).copied().unwrap_or(false) {
                        Outcome::Declined(DeclineReason::AccountLocked)
                    } else {
                        let units = amount.as_money().units();
                        coverage.applied_deposits += 1;
                        *self.totals.entry(client).or_insert(0) += units;
                        self.locked.entry(client).or_insert(false);
                        self.deposits.insert(
                            tx,
                            ReferenceDeposit {
                                owner: client,
                                units,
                                status: DepositStatus::Settled,
                            },
                        );
                        self.deposit_ids.push(tx);
                        Outcome::Applied
                    }
                }
                Command::Withdrawal { client, amount, .. } => {
                    let held = self.held_for(client);
                    let is_locked = self.locked.get(&client).copied().unwrap_or(false);
                    match self.totals.get_mut(&client) {
                        None => Outcome::Declined(DeclineReason::InsufficientFunds),
                        Some(_) if is_locked => Outcome::Declined(DeclineReason::AccountLocked),
                        Some(total) => {
                            let units = amount.as_money().units();
                            if *total - held < units {
                                Outcome::Declined(DeclineReason::InsufficientFunds)
                            } else {
                                coverage.applied_withdrawals += 1;
                                *total -= units;
                                Outcome::Applied
                            }
                        }
                    }
                }
                Command::Dispute { client, tx } => match self.deposits.get_mut(&tx) {
                    None => Outcome::Declined(DeclineReason::UnknownDeposit),
                    Some(record) if record.owner != client => {
                        Outcome::Declined(DeclineReason::DepositOwnerMismatch)
                    }
                    Some(record) if record.status != DepositStatus::Settled => {
                        Outcome::Declined(DeclineReason::DepositNotSettled)
                    }
                    Some(record) => {
                        record.status = DepositStatus::Disputed;
                        coverage.applied_disputes += 1;
                        if self.ever_resolved.contains(&tx) {
                            coverage.re_disputes_after_resolve += 1;
                        }
                        if self.locked.get(&client).copied().unwrap_or(false) {
                            coverage.post_lock_clearing += 1;
                        }
                        Outcome::Applied
                    }
                },
                Command::Resolve { client, tx } => match self.deposits.get_mut(&tx) {
                    None => Outcome::Declined(DeclineReason::UnknownDeposit),
                    Some(record) if record.owner != client => {
                        Outcome::Declined(DeclineReason::DepositOwnerMismatch)
                    }
                    Some(record) if record.status != DepositStatus::Disputed => {
                        Outcome::Declined(DeclineReason::DepositNotDisputed)
                    }
                    Some(record) => {
                        record.status = DepositStatus::Settled;
                        self.ever_resolved.insert(tx);
                        coverage.applied_resolves += 1;
                        if self.locked.get(&client).copied().unwrap_or(false) {
                            coverage.post_lock_clearing += 1;
                        }
                        Outcome::Applied
                    }
                },
                Command::Chargeback { client, tx } => match self.deposits.get_mut(&tx) {
                    None => Outcome::Declined(DeclineReason::UnknownDeposit),
                    Some(record) if record.owner != client => {
                        Outcome::Declined(DeclineReason::DepositOwnerMismatch)
                    }
                    Some(record) if record.status != DepositStatus::Disputed => {
                        Outcome::Declined(DeclineReason::DepositNotDisputed)
                    }
                    Some(record) => {
                        let was_locked = self.locked.get(&client).copied().unwrap_or(false);
                        let units = record.units;
                        record.status = DepositStatus::ChargedBack;
                        *self
                            .totals
                            .get_mut(&client)
                            .expect("deposit owner must exist in totals") -= units;
                        *self
                            .locked
                            .get_mut(&client)
                            .expect("deposit owner must exist in locked map") = true;
                        coverage.applied_chargebacks += 1;
                        if was_locked {
                            coverage.post_lock_clearing += 1;
                        }
                        Outcome::Applied
                    }
                },
            };

            if let Outcome::Declined(reason) = outcome {
                *coverage.declines.entry(reason).or_insert(0) += 1;
            }
            outcome
        }
    }

    #[test]
    fn stateful_property_sessions_match_reference_oracle() {
        let coverage = RefCell::new(Coverage::default());
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        });

        runner
            .run(
                &collection::vec(operation_strategy(), 1..=120),
                |operations| {
                    let mut ledger = Ledger::new();
                    let mut model = ReferenceModel::default();
                    let mut next_tx = 1_u32;

                    for (step, operation) in operations.into_iter().enumerate() {
                        let command = model.materialize(operation, &mut next_tx);
                        let target_client = command.client();
                        let previous_account = ledger.account(target_client).copied();
                        let previous_deposit_count = ledger.deposit_count();

                        let actual = ledger
                            .apply(command)
                            .expect("small generated amounts must not trigger arithmetic faults");
                        let expected = model.apply(command, &mut coverage.borrow_mut());

                        prop_assert_eq!(
                            actual,
                            expected,
                            "step {}: outcome mismatch for {:?}",
                            step,
                            command
                        );

                        if matches!(actual, Outcome::Declined(_)) {
                            prop_assert_eq!(
                                ledger.deposit_count(),
                                previous_deposit_count,
                                "step {}: declined command must not alter deposit index",
                                step
                            );
                            prop_assert_eq!(
                                ledger.account(target_client).copied(),
                                previous_account,
                                "step {}: declined command must leave account unchanged",
                                step
                            );
                        }

                        let actual_clients: BTreeSet<ClientId> =
                            ledger.accounts().map(|(client, _)| client).collect();
                        prop_assert_eq!(
                            actual_clients,
                            model.expected_clients(),
                            "step {}: account existence set drifted",
                            step
                        );
                        prop_assert_eq!(
                            ledger.deposit_count(),
                            model.deposits.len(),
                            "step {}: deposit index count drifted",
                            step
                        );

                        for (client, account) in ledger.accounts() {
                            let expected_held = model.held_for(client);
                            let expected_total = model.totals[&client];
                            let expected_locked = model.locked[&client];

                            prop_assert!(
                                !account.held().is_negative(),
                                "step {}: client {} held became negative",
                                step,
                                client
                            );
                            prop_assert_eq!(
                                account.held(),
                                Money::from_units(expected_held),
                                "step {}: client {} held mismatch",
                                step,
                                client
                            );
                            prop_assert_eq!(
                                account.total(),
                                Money::from_units(expected_total),
                                "step {}: client {} total mismatch",
                                step,
                                client
                            );
                            let available = account
                                .available()
                                .expect("small randomized balances cannot overflow available");
                            prop_assert_eq!(
                                available,
                                Money::from_units(expected_total - expected_held),
                                "step {}: client {} available mismatch",
                                step,
                                client
                            );
                            prop_assert_eq!(
                                available.checked_add(account.held()),
                                Some(account.total()),
                                "step {}: client {} violated available + held == total",
                                step,
                                client
                            );
                            prop_assert_eq!(
                                account.is_locked(),
                                expected_locked,
                                "step {}: client {} lock state mismatch",
                                step,
                                client
                            );
                        }
                    }

                    Ok(())
                },
            )
            .unwrap_or_else(|err| panic!("{err}"));

        let coverage = coverage.into_inner();
        assert!(
            coverage.applied_deposits > 0,
            "property strategy must exercise accepted deposits"
        );
        assert!(
            coverage.applied_withdrawals > 0,
            "property strategy must exercise accepted withdrawals"
        );
        assert!(
            coverage.applied_disputes > 0,
            "property strategy must exercise accepted disputes"
        );
        assert!(
            coverage.applied_resolves > 0,
            "property strategy must exercise accepted resolves"
        );
        assert!(
            coverage.applied_chargebacks > 0,
            "property strategy must exercise accepted chargebacks"
        );
        assert!(
            coverage.re_disputes_after_resolve > 0,
            "property strategy must exercise re-disputing a previously resolved deposit"
        );
        assert!(
            coverage.post_lock_clearing > 0,
            "property strategy must exercise partner clearing on already-locked accounts"
        );
        for reason in ALL_DECLINE_REASONS {
            assert!(
                coverage.declines.get(&reason).copied().unwrap_or(0) > 0,
                "every DeclineReason variant must be exercised, missing: {reason:?} (observed: {:?})",
                coverage.declines
            );
        }
    }
}
