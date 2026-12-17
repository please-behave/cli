pub mod adapter;
pub mod change_set;
pub mod check_command;
pub mod checks;
pub mod cli;
pub mod config;
pub mod context;
pub mod discovery;
mod environment;
pub mod external;
mod gateway;
pub mod git_snapshot;
pub mod init;
pub mod limits;
pub mod parameters;
pub mod planner;
pub mod process;
pub mod publish;
pub mod reconciliation;
pub mod record;
pub mod register;
pub mod report;
mod repository_identity;
pub mod review_context;
pub mod review_contract;
pub mod review_input;
pub mod reviews;
pub mod rule_digest;
pub mod rules;
mod run;
mod scheduling;
pub mod terminal;
pub mod trigger;

pub use run::{
    Progress, VerificationMode, verify, verify_project, verify_project_at,
    verify_project_with_context, verify_project_with_fail_fast, verify_project_with_mode,
    verify_project_with_progress,
};

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}
