//! Legacy two-member-archive entrypoint. The embedded executables are data,
//! not linked TUI code. New installations use the separate split archive.
#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
// The reviewed macro embeds the two build-selected executable payloads as data.
macro_rules! embedded_members {
    () => {
        haider_compat::run(
            include_bytes!(env!("HAIDER_THIN_EXE")),
            include_bytes!(env!("HAIDER_TUI_EXE")),
        )
    };
}

fn main() -> std::process::ExitCode {
    embedded_members!()
}
