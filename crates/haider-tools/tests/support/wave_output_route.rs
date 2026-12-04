#![allow(dead_code)]
use super::OutputAdapter;
use std::path::Path;

pub fn output_adapter(tool: &str, output: &str) -> OutputAdapter {
    let stripped = strip_ansi(output);
    let output = stripped.as_str();
    let lower = output.to_ascii_lowercase();
    if lower.contains("error[")
        || lower.contains("could not compile")
        || (lower.contains("error:") && output.contains(" --> "))
    {
        OutputAdapter::RustCompiler
    } else if lower.contains("test result:")
        || lower.contains("failures:")
        || lower.lines().any(|line| line.ends_with(" ... ok"))
    {
        OutputAdapter::Test
    } else if (tool == "process_exec" || tool == "gh")
        && (lower.contains("\"node_id\"")
            || lower.contains("\"avatar_url\"")
            || (lower.contains("\"title\"") && lower.contains("\"url\"")))
    {
        OutputAdapter::GithubJson
    } else if output.contains("diff --git ")
        || output.lines().any(|line| line.starts_with("commit "))
    {
        OutputAdapter::Git
    } else if lower.contains("downloading ")
        || lower.contains("npm warn")
        || lower.contains("collecting ")
        || lower.contains("gradle") && lower.contains("build failed")
    {
        OutputAdapter::PackageManager
    } else if lower.contains("caused by:")
        || output
            .lines()
            .filter(|line| is_stack_frame(line))
            .take(3)
            .count()
            >= 3
    {
        OutputAdapter::StackTrace
    } else if output.lines().count() >= 40
        && output.lines().filter(|line| looks_like_path(line)).count() * 4
            >= output.lines().count() * 3
    {
        OutputAdapter::Directory
    } else {
        OutputAdapter::Generic
    }
}

fn is_stack_frame(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("at ")
        || trimmed.starts_with("File \"")
        || trimmed
            .split_once(':')
            .is_some_and(|(prefix, _)| prefix.trim().chars().all(|value| value.is_ascii_digit()))
}

fn looks_like_path(line: &str) -> bool {
    line.matches(':').count() < 2
        && !line.contains(char::is_whitespace)
        && (line.contains('/') || Path::new(line).extension().is_some())
}

pub(super) fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            output.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        match bytes.get(index).copied() {
            Some(b'[') => {
                index += 1;
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            Some(b']') => {
                index += 1;
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if byte == 0x07 || (byte == 0x1b && bytes.get(index).copied() == Some(b'\\')) {
                        index += usize::from(byte == 0x1b);
                        break;
                    }
                }
            }
            Some(_) => index += 1,
            None => {}
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}
