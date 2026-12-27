# fuel-meter

Fuel-metered execution primitives for interpreters, agent loops, and
any code that must *stop* — deterministically, accountably, and
without a runtime. Zero dependencies, MIT.

WASM engines have fuel; ordinary loops, tree-walkers, rule engines,
and LLM agent loops usually reinvent it badly: a counter checked in
some places, decremented after the work, partial deductions on
failure, no way to hand a sub-task a bounded slice and get the unused
part back. This crate is that primitive, alone:

- **Charge before work, atomically.** `charge` deducts the full cost
  or nothing, returning `Exhausted { needed, available }`.
- **Conservation invariant.** `spent + remaining == limit` always,
  across split/refund; `audit()` exposes the snapshot.
- **Hierarchical budgets.** `split` carves a child budget;
  `ChildFuel::finish` refunds the unspent remainder (consuming the
  child, so double-refund is a compile error). Dropping a child
  without finishing spends the slice — fuel is never silently
  resurrected.
- **Deterministic cost tables.** Named operation costs; `price` a
  plan before running it; unknown operations are errors, never
  silent zeros. Same operations, same fuel, every platform.
- **Metered iteration / step loops** that distinguish "input ended"
  from "fuel ended".
- **`SharedFuel`** — same semantics over an atomic for worker pools;
  no overdraft under contention (tested with 8 threads racing for
  exactly 1000 units).

```rust
use fuel_meter::Fuel;

let mut fuel = Fuel::new(100);
fuel.charge(30).unwrap();
let mut child = fuel.split(50).unwrap();
child.charge(20).unwrap();
assert_eq!(child.finish(&mut fuel), 30); // unused comes back
assert!(fuel.charge(51).is_err());       // atomic: nothing deducted
assert_eq!(fuel.remaining(), 50);
```

## Why this exists (crates.io uniqueness check, 2026-12-27)

Searched the crates.io API for `fuel metered`, and checked the exact
names `fuel-meter`, `fuel-budget`, `metered-fuel` (all unregistered
at search time; `fuel` itself is an ML framework). What exists:

| Crate | What it is | Gap |
|---|---|---|
| `fsm-guards` | Fuel-metered JSONLogic guard evaluation | Fuel is internal to one evaluator |
| `chio-wasm-guards`, `amparo-sandbox`, `athanor-alembic`, `clawbox-sandbox`, `mielin-wasm` | WASM sandboxes with fuel metering | You must adopt a WASM runtime to get the meter |
| `nephis-aletheia` | In-memory fuel-metered verification engine | One system's engine, not a reusable primitive |

Every existing fuel meter is welded inside a specific runtime or
evaluator. The standalone primitive — hierarchical, refundable,
auditable, deterministic, runtime-free — did not exist. That is this
crate.

## Limitations (honest)

- Fuel is cooperative: it stops code that charges. It cannot preempt
  a loop that never charges, and it is not a sandbox.
- Costs are caller-chosen integers. Choosing costs that track real
  resource use (time, tokens, money) is policy above this primitive;
  the crate guarantees accounting, not calibration.
- `SharedFuel` charges are linearizable, but a multi-charge
  transaction across workers is not atomic — split per-worker budgets
  if you need transactional semantics.
- `run_steps` with `cost_per_step = 0` relies on the closure to stop,
  exactly like a plain loop.

## Proving ground

`examples/proving_ground.rs` runs a fixed-seed 100k-operation stream
with splits/refunds and prints the audit plus an FNV-1a checksum.

Measured 2026-12-27 on Thor (aarch64) and ProArt (x86_64), identical output:

```text
done=19513 rejected=80487 spent=1000000 remaining=0 conserved=true
checksum=d752361c9afaf2e1
```

100k fixed-seed operations against a 1,000,000-unit budget: every unit
accounted for, exhaustion rejected atomically, invariant held throughout.

## License

MIT
