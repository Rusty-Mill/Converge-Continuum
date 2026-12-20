//! M4 vertical slice demo (Mill Board #918): runs the main scenario and prints
//! its report.
//!
//! ```sh
//! cargo run --locked -p continuum-slice --example m4_slice
//! ```
//!
//! Every fixture lives in its own temporary directory and is removed
//! afterwards. The same run is asserted in CI by `tests/m4_slice.rs`. See
//! `docs/m4-slice-v1.md`.

#[path = "../tests/slice/mod.rs"]
mod slice;

fn main() {
    let run = slice::run();
    println!("{}", slice::markdown(&run));
}
