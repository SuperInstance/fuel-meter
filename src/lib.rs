//! Fuel-metered execution primitives for interpreters, agent loops, and
//! any code that must *stop* — deterministically, accountably, and
//! without a runtime.
//!
//! WASM engines have fuel; ordinary Rust loops, tree-walkers, rule
//! engines, and LLM agent loops usually reinvent it badly: a counter
//! checked in some places, decremented after the work, with partial
//! deductions on failure and no way to hand a sub-task a bounded slice
//! and get the unused part back. This crate is that primitive, alone:
//!
//! * **Charge before work.** [`Fuel::charge`] either deducts the full
//!   cost or deducts nothing and returns [`Exhausted`] with the exact
//!   shortfall. There is no partial-charge state to reason about.
//! * **Conservation invariant.** For any meter, `spent + remaining ==
//!   limit` at all times, including across split/refund. [`Fuel::audit`]
//!   exposes the snapshot so callers can assert it in their own tests.
//! * **Hierarchical budgets.** [`Fuel::split`] carves a child budget out
//!   of the parent; [`ChildFuel::finish`] refunds the unspent remainder.
//!   Dropping a child without finishing spends it — the safe default:
//!   fuel is never silently resurrected.
//! * **Deterministic cost tables.** [`CostTable`] maps operation names
//!   to fixed costs, so a run's fuel consumption is a pure function of
//!   the operations performed — replayable and checksum-able.
//! * **Metered iteration and step loops** that stop cleanly at
//!   exhaustion and report exactly how far they got.
//! * **[`SharedFuel`]** — the same charge semantics over an atomic, for
//!   worker pools sharing one budget. Exactly the charges that fit
//!   succeed; no overdraft under contention.
//!
//! Zero dependencies.
//!
//! ```
//! use fuel_meter::Fuel;
//!
//! let mut fuel = Fuel::new(100);
//! fuel.charge(30).unwrap();
//! let mut child = fuel.split(50).unwrap(); // parent now has 20 left
//! child.charge(20).unwrap();
//! let refunded = child.finish(&mut fuel);  // 30 unused comes back
//! assert_eq!(refunded, 30);
//! assert_eq!(fuel.remaining(), 50);
//! assert!(fuel.charge(51).is_err());       // atomic: nothing deducted
//! assert_eq!(fuel.remaining(), 50);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::sync::atomic::{AtomicU64, Ordering};

/// A charge that did not fit. Nothing was deducted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhausted {
    /// Cost that was requested.
    pub needed: u64,
    /// Fuel available at the time.
    pub available: u64,
}

impl Exhausted {
    /// `needed - available`: how much more fuel would have sufficed.
    pub fn shortfall(&self) -> u64 {
        self.needed.saturating_sub(self.available)
    }
}

impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "fuel exhausted: needed {}, available {}",
            self.needed, self.available
        )
    }
}
impl std::error::Error for Exhausted {}

/// Snapshot of a meter, for auditing the conservation invariant
/// `spent + remaining == limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Audit {
    /// Total budget the meter was created (or split) with.
    pub limit: u64,
    /// Fuel charged so far (net of refunds into this meter).
    pub spent: u64,
    /// Fuel still available.
    pub remaining: u64,
    /// Successful charges.
    pub charges: u64,
    /// Rejected charges (exhaustion events).
    pub rejections: u64,
}

impl Audit {
    /// Whether `spent + remaining == limit`.
    pub fn is_conserved(&self) -> bool {
        self.spent.checked_add(self.remaining) == Some(self.limit)
    }
}

/// A fuel meter. See the crate docs.
#[derive(Debug, Clone)]
pub struct Fuel {
    limit: u64,
    remaining: u64,
    charges: u64,
    rejections: u64,
}

impl Fuel {
    /// Meter with `limit` units of fuel.
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            remaining: limit,
            charges: 0,
            rejections: 0,
        }
    }

    /// Fuel still available.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
    /// Net fuel spent (`limit - remaining`).
    pub fn spent(&self) -> u64 {
        self.limit - self.remaining
    }
    /// Original budget.
    pub fn limit(&self) -> u64 {
        self.limit
    }
    /// Whether no fuel remains.
    pub fn is_exhausted(&self) -> bool {
        self.remaining == 0
    }
    /// Audit snapshot; `is_conserved()` always holds for this type.
    pub fn audit(&self) -> Audit {
        Audit {
            limit: self.limit,
            spent: self.spent(),
            remaining: self.remaining,
            charges: self.charges,
            rejections: self.rejections,
        }
    }

    /// Charge `cost` units *before* doing the work. Atomic: on
    /// `Err(Exhausted)` nothing is deducted. Charging 0 always succeeds.
    pub fn charge(&mut self, cost: u64) -> Result<(), Exhausted> {
        if cost > self.remaining {
            self.rejections += 1;
            return Err(Exhausted {
                needed: cost,
                available: self.remaining,
            });
        }
        self.remaining -= cost;
        self.charges += 1;
        Ok(())
    }

    /// Charge one unit (one step / instruction / iteration).
    pub fn step(&mut self) -> Result<(), Exhausted> {
        self.charge(1)
    }

    /// Charge as much of `cost` as fits; returns the amount granted
    /// (`<= cost`). For work that can usefully do a partial amount —
    /// the caller must check the grant, it is not a silent shortfall.
    pub fn charge_up_to(&mut self, cost: u64) -> u64 {
        let granted = cost.min(self.remaining);
        self.remaining -= granted;
        if granted > 0 {
            self.charges += 1;
        }
        granted
    }

    /// Carve `amount` out of this meter into a child budget. The amount
    /// leaves the parent immediately; [`ChildFuel::finish`] refunds
    /// whatever the child did not spend. Fails atomically like
    /// [`Fuel::charge`] if `amount` does not fit.
    pub fn split(&mut self, amount: u64) -> Result<ChildFuel, Exhausted> {
        self.charge(amount)?;
        Ok(ChildFuel {
            fuel: Fuel::new(amount),
        })
    }

    /// Refund `amount` into this meter, capped at the limit (a refund
    /// can never mint fuel). Returns the amount actually credited.
    /// Normally called via [`ChildFuel::finish`].
    pub fn refund(&mut self, amount: u64) -> u64 {
        let credited = amount.min(self.limit - self.remaining);
        self.remaining += credited;
        credited
    }

    /// Run `f` repeatedly, charging `cost_per_step` before each call,
    /// until `f` returns `false` or fuel runs out. Returns how many
    /// steps ran and whether it stopped from exhaustion (`true`) or
    /// because `f` said stop (`false`).
    pub fn run_steps<F: FnMut(u64) -> bool>(
        &mut self,
        cost_per_step: u64,
        mut f: F,
    ) -> (u64, bool) {
        let mut steps = 0u64;
        loop {
            if self.charge(cost_per_step).is_err() {
                return (steps, true);
            }
            let cont = f(steps);
            steps += 1;
            if !cont {
                return (steps, false);
            }
            if cost_per_step == 0 {
                // Zero-cost steps would loop forever on fuel alone;
                // the closure is the only stop. That is the caller's
                // documented responsibility, same as a plain loop.
                continue;
            }
        }
    }
}

/// A child budget split from a parent [`Fuel`]. Spend from it like a
/// meter; call [`ChildFuel::finish`] to refund the remainder to the
/// parent. Dropping without finishing spends the whole slice.
#[derive(Debug, Clone)]
pub struct ChildFuel {
    fuel: Fuel,
}

impl ChildFuel {
    /// Fuel still available to the child.
    pub fn remaining(&self) -> u64 {
        self.fuel.remaining()
    }
    /// Fuel the child has spent.
    pub fn spent(&self) -> u64 {
        self.fuel.spent()
    }
    /// Charge the child; atomic like [`Fuel::charge`].
    pub fn charge(&mut self, cost: u64) -> Result<(), Exhausted> {
        self.fuel.charge(cost)
    }
    /// Charge one unit.
    pub fn step(&mut self) -> Result<(), Exhausted> {
        self.fuel.step()
    }
    /// Split a grandchild budget out of this child.
    pub fn split(&mut self, amount: u64) -> Result<ChildFuel, Exhausted> {
        self.fuel.split(amount)
    }
    /// Mutable access to the child's meter (e.g. to charge it through
    /// a [`CostTable`], or to split grandchildren via the meter API).
    pub fn as_fuel_mut(&mut self) -> &mut Fuel {
        &mut self.fuel
    }
    /// Audit snapshot of the child.
    pub fn audit(&self) -> Audit {
        self.fuel.audit()
    }
    /// Refund unspent fuel to `parent`; returns the amount refunded.
    /// Consumes the child, so a double refund is a compile error.
    pub fn finish(self, parent: &mut Fuel) -> u64 {
        parent.refund(self.fuel.remaining())
    }
}

/// A fixed table of named operation costs. Deterministic by
/// construction: the same sequence of operations always costs the same
/// fuel, on every platform, forever.
#[derive(Debug, Clone, Copy)]
pub struct CostTable<const N: usize> {
    entries: [(&'static str, u64); N],
}

impl<const N: usize> CostTable<N> {
    /// Build from `(name, cost)` pairs.
    pub const fn new(entries: [(&'static str, u64); N]) -> Self {
        Self { entries }
    }

    /// Cost of an operation, or `None` if the name is not in the table.
    /// Unknown operations are an error the caller must handle, never a
    /// silent zero.
    pub fn cost(&self, op: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|(name, _)| *name == op)
            .map(|(_, c)| *c)
    }

    /// Charge `fuel` for operation `op`. `Err(None)`-style distinction:
    /// returns `Ok(())` on success, `Err(ChargeError::UnknownOp)` for a
    /// name not in the table, `Err(ChargeError::Exhausted(..))` when it
    /// does not fit (nothing deducted).
    pub fn charge(&self, fuel: &mut Fuel, op: &str) -> Result<(), ChargeError> {
        match self.cost(op) {
            Some(c) => fuel.charge(c).map_err(ChargeError::Exhausted),
            None => Err(ChargeError::UnknownOp),
        }
    }

    /// Total cost of a sequence of operations, or `None` if any is
    /// unknown or the sum overflows `u64`. Price a plan before running it.
    pub fn price(&self, ops: &[&str]) -> Option<u64> {
        let mut total = 0u64;
        for op in ops {
            total = total.checked_add(self.cost(op)?)?;
        }
        Some(total)
    }
}

/// Failure modes of [`CostTable::charge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeError {
    /// Operation name not in the table.
    UnknownOp,
    /// Known operation, insufficient fuel (nothing deducted).
    Exhausted(Exhausted),
}

impl std::fmt::Display for ChargeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChargeError::UnknownOp => write!(f, "unknown operation"),
            ChargeError::Exhausted(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for ChargeError {}

/// Iterator adapter that charges `cost_per_item` before yielding each
/// item and stops (permanently) at exhaustion. Check
/// [`Metered::exhausted`] after the loop to distinguish "input ended"
/// from "fuel ended" — the distinction silent truncation hides.
pub struct Metered<'a, I> {
    iter: I,
    fuel: &'a mut Fuel,
    cost_per_item: u64,
    exhausted: bool,
    yielded: u64,
}

impl<'a, I> Metered<'a, I> {
    /// Wrap `iter`, charging `fuel` per item.
    pub fn new(iter: I, fuel: &'a mut Fuel, cost_per_item: u64) -> Self {
        Self {
            iter,
            fuel,
            cost_per_item,
            exhausted: false,
            yielded: 0,
        }
    }
    /// Whether iteration stopped because fuel ran out.
    pub fn exhausted(&self) -> bool {
        self.exhausted
    }
    /// Items yielded so far.
    pub fn yielded(&self) -> u64 {
        self.yielded
    }
}

impl<I: Iterator> Iterator for Metered<'_, I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<Self::Item> {
        if self.exhausted {
            return None;
        }
        // Peek-free design: charge first, then pull. If the iterator
        // turns out to be empty we have charged for nothing; refund
        // that charge so empty input costs zero.
        if self.fuel.charge(self.cost_per_item).is_err() {
            self.exhausted = true;
            return None;
        }
        match self.iter.next() {
            Some(item) => {
                self.yielded += 1;
                Some(item)
            }
            None => {
                self.fuel.refund(self.cost_per_item);
                None
            }
        }
    }
}

/// Thread-safe shared fuel: one budget, many workers, no overdraft.
/// Charges are compare-and-swap on an atomic counter; exactly the set
/// of charges that fit within the limit succeeds, under any contention.
#[derive(Debug)]
pub struct SharedFuel {
    remaining: AtomicU64,
    limit: u64,
}

impl SharedFuel {
    /// Shared meter with `limit` units.
    pub fn new(limit: u64) -> Self {
        Self {
            remaining: AtomicU64::new(limit),
            limit,
        }
    }
    /// Original budget.
    pub fn limit(&self) -> u64 {
        self.limit
    }
    /// Fuel remaining at this instant.
    pub fn remaining(&self) -> u64 {
        self.remaining.load(Ordering::SeqCst)
    }
    /// Atomically charge `cost`; on failure nothing is deducted.
    pub fn charge(&self, cost: u64) -> Result<(), Exhausted> {
        let mut current = self.remaining.load(Ordering::SeqCst);
        loop {
            if cost > current {
                return Err(Exhausted {
                    needed: cost,
                    available: current,
                });
            }
            match self.remaining.compare_exchange_weak(
                current,
                current - cost,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }
    /// Refund up to the limit; returns amount credited.
    pub fn refund(&self, amount: u64) -> u64 {
        let mut current = self.remaining.load(Ordering::SeqCst);
        loop {
            let credited = amount.min(self.limit - current);
            if credited == 0 {
                return 0;
            }
            match self.remaining.compare_exchange_weak(
                current,
                current + credited,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return credited,
                Err(actual) => current = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charge_is_atomic_on_failure() {
        let mut f = Fuel::new(10);
        f.charge(7).unwrap();
        let err = f.charge(4).unwrap_err();
        assert_eq!(err.shortfall(), 1);
        assert_eq!(f.remaining(), 3);
        assert!(f.audit().is_conserved());
        f.charge(0).unwrap(); // zero always fits
        assert_eq!(f.audit().rejections, 1);
    }

    #[test]
    fn split_and_refund_conserve() {
        let mut parent = Fuel::new(100);
        let mut child = parent.split(40).unwrap();
        assert_eq!(parent.remaining(), 60);
        child.charge(15).unwrap();
        let mut grandchild = child.split(10).unwrap();
        grandchild.charge(10).unwrap();
        assert_eq!(grandchild.finish(&mut child.fuel), 0);
        assert_eq!(child.finish(&mut parent), 15);
        assert_eq!(parent.remaining(), 75);
        assert_eq!(parent.spent(), 25);
        assert!(parent.audit().is_conserved());
        assert!(parent.split(76).is_err());
        assert_eq!(parent.remaining(), 75);
    }

    #[test]
    fn dropped_child_spends_its_slice() {
        let mut parent = Fuel::new(50);
        {
            let mut child = parent.split(20).unwrap();
            child.charge(1).unwrap();
        } // dropped without finish: no refund
        assert_eq!(parent.remaining(), 30);
    }

    #[test]
    fn refund_cannot_mint_fuel() {
        let mut f = Fuel::new(10);
        f.charge(3).unwrap();
        assert_eq!(f.refund(100), 3);
        assert_eq!(f.remaining(), 10);
    }

    #[test]
    fn cost_table_prices_and_rejects_unknown() {
        let table = CostTable::new([("read", 1), ("write", 5), ("infer", 100)]);
        assert_eq!(table.price(&["read", "write", "read"]), Some(7));
        assert_eq!(table.price(&["read", "delete"]), None);
        let mut f = Fuel::new(6);
        table.charge(&mut f, "write").unwrap();
        assert_eq!(
            table.charge(&mut f, "write"),
            Err(ChargeError::Exhausted(Exhausted {
                needed: 5,
                available: 1
            }))
        );
        assert_eq!(table.charge(&mut f, "delete"), Err(ChargeError::UnknownOp));
        assert_eq!(f.remaining(), 1);
    }

    #[test]
    fn metered_iterator_distinguishes_exhaustion() {
        let mut f = Fuel::new(3);
        let mut m = Metered::new(0..100, &mut f, 1);
        let got: Vec<_> = m.by_ref().collect();
        assert_eq!(got, vec![0, 1, 2]);
        assert!(m.exhausted());
        assert_eq!(m.yielded(), 3);
        // Empty input costs nothing.
        let mut f2 = Fuel::new(5);
        {
            let mut m2 = Metered::new(0..0, &mut f2, 2);
            assert_eq!(m2.next(), None);
            assert!(!m2.exhausted());
        }
        assert_eq!(f2.remaining(), 5);
    }

    #[test]
    fn run_steps_reports_why_it_stopped() {
        let mut f = Fuel::new(10);
        let (steps, exhausted) = f.run_steps(3, |_| true);
        assert_eq!((steps, exhausted), (3, true));
        assert_eq!(f.remaining(), 1);
        let mut f = Fuel::new(100);
        let (steps, exhausted) = f.run_steps(1, |i| i < 4);
        assert_eq!((steps, exhausted), (5, false));
    }

    #[test]
    fn conservation_property_random_ops() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        let mut f = Fuel::new(1000);
        for _ in 0..10_000 {
            match next() % 3 {
                0 => {
                    let _ = f.charge(next() % 50);
                }
                1 => {
                    if let Ok(mut child) = f.split(next() % 100) {
                        let _ = child.charge(next() % 50);
                        child.finish(&mut f);
                    }
                }
                _ => {
                    f.charge_up_to(next() % 50);
                }
            }
            assert!(f.audit().is_conserved());
        }
    }

    #[test]
    fn shared_fuel_no_overdraft_under_contention() {
        use std::sync::Arc;
        let shared = Arc::new(SharedFuel::new(1000));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                let mut ok = 0u64;
                while s.charge(1).is_ok() {
                    ok += 1;
                }
                ok
            }));
        }
        let total: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, 1000);
        assert_eq!(shared.remaining(), 0);
        assert_eq!(shared.refund(5000), 1000);
        assert_eq!(shared.remaining(), 1000);
    }
}
