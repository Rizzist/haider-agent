#![allow(clippy::unwrap_used)]
use haider_tools::{reduce_tool_output, task_completion_digest};

#[test]
fn policy_sharing_preserves_each_child_position() {
    let first = "   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#order_detail\n";
    let second = "   = note: `-D order_detail` implied by `-D warnings`\n";
    let other = "help: user-supplied child detail\n";
    let input = "Checking dependency\n".repeat(200)
        + &format!(
            "error: seed\n  --> src/seed.rs:1:1\n{first}{second}\nerror: same\n  --> src/one.rs:1:1\n{first}{other}{second}\nerror: same\n  --> src/two.rs:1:1\n{first}{second}{other}\n"
        );
    let mut identical = Vec::new();
    for tool in ["process_exec", "shell", "user_command", "background"] {
        let view = if tool == "background" {
            task_completion_digest(input.as_bytes(), true).unwrap().0
        } else {
            reduce_tool_output(tool, &input, true).text
        };
        if let Some(path) = std::env::var_os("HAIDER_CHILD_ORDER_DIR") {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                std::path::Path::new(&path).join(format!("{tool}.view")),
                &view,
            )
            .unwrap();
            std::fs::write(std::path::Path::new(&path).join("input.log"), &input).unwrap();
        }
        let children: Vec<_> = view
            .split("error: same\n")
            .skip(1)
            .map(|cause| {
                cause
                    .lines()
                    .take_while(|line| !line.trim_start().starts_with("error:"))
                    .filter(|line| {
                        let row = line.trim_start();
                        row.starts_with("= ")
                            || row.starts_with("help:")
                            || row.starts_with("[same policy")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        assert_eq!(children.len(), 2, "{tool}: {view}");
        if children[0] == children[1] {
            identical.push(format!("{tool}: {view}"));
        }
    }
    assert!(
        identical.is_empty(),
        "distinct child ordering rendered identically: {}",
        identical.join("\n")
    );
}
