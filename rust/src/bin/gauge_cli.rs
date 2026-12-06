//! Fast native Windows console CLI (`gauge-cli.exe`) for strictly read-only multi-agent
//! Token / Cost / Budget / Active Session Avalanche Guard queries & exports.
//!
//! Zero Direct2D, zero DirectWrite, zero GUI subsystem overhead — preserves synchronous
//! terminal execution, stdout piping, and exact `--check-budget` exit codes (`0`/`10`/`20`).

fn main() {
    let code = gauge::cli_report::run_cli_from_env();
    std::process::exit(code);
}
