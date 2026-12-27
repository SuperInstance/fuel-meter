//! An agent loop with a hard budget: sub-tasks get slices, unused fuel
//! comes back, and exhaustion is a value, not a hang.
use fuel_meter::{CostTable, Fuel};
fn main() {
    let costs = CostTable::new([("think", 10), ("tool", 25), ("spawn", 100)]);
    let mut fuel = Fuel::new(300);
    for round in 0.. {
        if costs.charge(&mut fuel, "think").is_err() {
            println!("round {round}: out of fuel, stopping cleanly");
            break;
        }
        if round % 3 == 2 {
            if let Ok(mut child) = fuel.split(100) {
                let _ = child.charge(60); // sub-agent work
                println!(
                    "round {round}: sub-agent refunded {}",
                    child.finish(&mut fuel)
                );
            }
        } else {
            let _ = costs.charge(&mut fuel, "tool");
        }
        println!("round {round}: {} fuel left", fuel.remaining());
    }
}
