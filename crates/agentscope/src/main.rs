//! agentscope (working name): session containment and ledger.
//!
//! Planning stage. It is built after wt-guard; the outline is in `docs/plan.md`, section 5.

use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!(
        "agentscope {}: not implemented yet (see docs/plan.md)",
        env!("CARGO_PKG_VERSION")
    );
    ExitCode::from(2)
}
