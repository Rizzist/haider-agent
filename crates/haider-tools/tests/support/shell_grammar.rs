// Re-adjudicate historical classes without finding programs or wrappers.
#![allow(dead_code)]
use haider_tools::CommandClass;
#[path = "allowed_shell_syntax.rs"]
mod syntax;
pub use syntax::allowed;

pub fn expected(command: &str, previous: CommandClass) -> CommandClass {
    if allowed(command) {
        previous
    } else {
        CommandClass::Unknown
    }
}

pub fn expected_name(command: &str, previous: &str) -> String {
    if allowed(command) {
        previous.to_owned()
    } else {
        "Unknown".to_owned()
    }
}
