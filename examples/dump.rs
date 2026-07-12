//! Solves the full game and writes the value table to stdout as a raw
//! little-endian `f64` array (`1 << 20` entries) for `Solver::from_table`.
//! The browser front end ships this so it need not solve on every page load.
//!
//! ```sh
//! cargo run --release --features parallel --example dump > web/solver.bin
//! ```

use std::io::Write as _;
use yahtzee_engine::Solver;

fn main() {
    let mut solver = Solver::new();
    solver.solve();
    let mut bytes = Vec::with_capacity(solver.table().len() * 8);
    for &value in solver.table() {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::io::stdout()
        .write_all(&bytes)
        .expect("stdout is writable");
}
