//! Deterministic proving ground: fixed-seed operation stream against a
//! cost table with splits/refunds; FNV-1a checksum of the audit trail.
use fuel_meter::{CostTable, Fuel};

fn fnv(mut h: u64, v: i64) -> u64 {
    for b in v.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn main() {
    let table = CostTable::new([("read", 1), ("write", 5), ("infer", 100), ("spawn", 50)]);
    let ops = ["read", "write", "infer", "spawn"];
    let mut fuel = Fuel::new(1_000_000);
    let mut state = 0x9e3779b97f4a7c15u64;
    let mut h = 0xcbf29ce484222325u64;
    let (mut done, mut rejected) = (0u64, 0u64);
    for _ in 0..100_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let op = ops[((state >> 33) % 4) as usize];
        if op == "spawn" {
            if let Ok(mut child) = fuel.split(500) {
                let _ = table.charge(child.as_fuel_mut(), "infer");
                h = fnv(h, child.finish(&mut fuel) as i64);
                done += 1;
            } else {
                rejected += 1;
            }
        } else if table.charge(&mut fuel, op).is_ok() {
            done += 1;
        } else {
            rejected += 1;
        }
        h = fnv(h, fuel.remaining() as i64);
    }
    let a = fuel.audit();
    println!(
        "done={done} rejected={rejected} spent={} remaining={} conserved={}",
        a.spent,
        a.remaining,
        a.is_conserved()
    );
    println!("checksum={h:016x}");
}
