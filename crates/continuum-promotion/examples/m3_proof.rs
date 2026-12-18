//! M3 proof demo (Mill Board #912): runs the six v1.0 recovery cases across
//! several agents' changes against a real bare Git remote and prints the report.
//!
//! ```sh
//! cargo run --locked -p continuum-promotion --example m3_proof
//! ```
//!
//! Every fixture lives in its own temporary directory and is removed afterwards.
//! The same scenarios run in CI as `tests/m3_proof.rs`. See `docs/m3-proof-v1.md`.

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/m3/mod.rs"]
mod m3;

fn main() {
    // Injected crashes are panics caught by the scenario; keep their noise out
    // of the report.
    std::panic::set_hook(Box::new(|_| {}));
    let cases = m3::all();
    println!("{}", m3::markdown(&cases));
    for case in &cases {
        case.assert_sound();
    }
    println!(
        "All invariants held: no false Confirmed, no false failure, no duplicate \
         promotion, every divergence explicit, every source change unchanged."
    );
}
