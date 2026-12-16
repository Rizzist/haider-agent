//! Actual terminal backend behavior in isolated NO_COLOR processes.

#[test]
fn no_color_preserves_text_modifiers_and_default_color_behavior()
-> Result<(), Box<dyn std::error::Error>> {
    use ratatui::crossterm::style::{Color, Colored, Stylize};
    const CASE: &str = "HAIDER_TEST_NO_COLOR_CASE";
    if let Ok(case) = std::env::var(CASE) {
        let disabled = case == "disabled";
        assert_eq!(Colored::ansi_color_disabled(), disabled);
        assert_eq!(
            format!("{}", Colored::ForegroundColor(Color::Yellow)).is_empty(),
            disabled
        );
        assert_eq!(
            format!("{}", Colored::BackgroundColor(Color::Blue)).is_empty(),
            disabled
        );
        let text = format!("{}", "Q".yellow().on_blue().bold());
        assert!(text.contains('Q'));
        assert!(text.contains("\x1b[1m"), "bold remains available: {text:?}");
        return Ok(());
    }
    // Fresh test subprocesses isolate Crossterm's memoized color decision.
    // No process-global environment mutation or production hook is needed.
    let filter = "no_color_preserves_text_modifiers_and_default_color_behavior";
    for (setting, disabled) in [
        (None, false),
        (Some(""), false),
        (Some("1"), true),
        (Some("0"), true),
        (Some("false"), true),
        (Some("非表示"), true),
    ] {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(["--exact", filter, "--test-threads=1"])
            .env(CASE, if disabled { "disabled" } else { "enabled" })
            .env_remove("NO_COLOR");
        if let Some(setting) = setting {
            command.env("NO_COLOR", setting);
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{setting:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "the exact child regression must actually execute"
        );
    }
    Ok(())
}
