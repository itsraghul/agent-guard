//! agentscope (working name): stops what a coding agent leaves running.
//!
//! `run` starts a watcher and then becomes the agent, so the terminal, signals and the exit code
//! are the agent's own. The watcher is outside the agent's session. It records every process
//! that descends from the agent and, when the agent is gone, stops the ones that are left.
//!
//! Rules every module keeps:
//! - a signal is sent only from [`signal::deliver`], only to a process that the kernel's
//!   records trace back to the agent, and only after its pid and start time were checked again.
//!   Names are used to spare processes, never to choose one to stop;
//! - signals go to single processes, never to a process group;
//! - if watching cannot be set up, the agent runs without it, and the person is told;
//! - everything that depends on the operating system is in [`platform`].
//!
//! The design is in `docs/plan.md`, section 5.

pub mod brand;
#[cfg(target_os = "macos")]
pub mod launch;
#[cfg(target_os = "macos")]
pub mod ledger;
#[cfg(target_os = "macos")]
pub mod monitor;
#[cfg(target_os = "macos")]
pub mod platform;
#[cfg(target_os = "macos")]
pub mod signal;
#[cfg(target_os = "macos")]
pub mod sweep;
#[cfg(target_os = "macos")]
pub mod teardown;
#[cfg(target_os = "macos")]
pub mod tracker;
