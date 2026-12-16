//! Thin public executable.
#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
fn main() -> std::process::ExitCode {
    haider_cli::main()
}
