//! Sandboxed verification: checks run as argv lists against a jailed worktree
//! inside a hard sandbox (Darwin Seatbelt, Linux bwrap-or-netns).

pub mod apply;
pub mod manifest;
pub mod prepared;
pub mod runner;
pub mod sandbox;

#[cfg(any(test, feature = "test-support"))]
pub use runner::TOOLCHAIN_PROBE_SEC;
pub use runner::{probe_toolchain, run_verification, Check, VerificationReport, DEFAULT_CHECK_TIMEOUT_SEC};
#[cfg(any(test, feature = "test-support"))]
pub use sandbox::ArgvListSandbox;
pub use sandbox::{production_sandbox, HardSandbox};
