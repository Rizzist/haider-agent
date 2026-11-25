//! Presentation classification only; this never executes or authorizes a command.

/// Whether a shell command contains a Cargo test invocation. Inspect every
/// simple command, including commands in pipelines and conditional lists.
/// Cargo's built-in `t` alias and toolchain/global options are accepted. Shell
/// aliases and Cargo configuration are not expanded by process_exec itself.
#[must_use]
pub fn is_test_command(command: &str) -> bool {
    shell_commands(command)
        .iter()
        .any(|words| test_invocation(words))
}

fn test_invocation(words: &[String]) -> bool {
    let mut index = 0;
    while let Some(word) = words.get(index) {
        let executable = word.rsplit(['/', '\\']).next().unwrap_or(word);
        match executable.to_ascii_lowercase().as_str() {
            "cargo" | "cargo.exe" => return cargo_test(&words[index + 1..]),
            "sh" | "bash" | "zsh" | "dash" => {
                return words[index + 1..].windows(2).any(|pair| {
                    pair[0].starts_with('-') && pair[0].contains('c') && is_test_command(&pair[1])
                });
            }
            "env" | "command" | "exec" | "sudo" | "time" | "timeout" | "if" | "then" | "elif"
            | "while" | "until" | "do" | "!" => {}
            _ if word.contains('=') || word.starts_with('-') || word.parse::<u64>().is_ok() => {}
            _ => return false,
        }
        index += 1;
    }
    false
}

fn cargo_test(words: &[String]) -> bool {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "test" | "t" | "bench" => return true,
            "nextest" => return nextest_run(words),
            // These global options consume a separate value. Other global
            // flags and --option=value spellings occupy only one word.
            "--color" | "--config" | "--manifest-path" | "--target-dir" | "--lockfile-path"
            | "-C" | "-Z" => {
                words.next();
            }
            _ if word.starts_with('-') || word.starts_with('+') => {}
            _ => return false,
        }
    }
    false
}

fn nextest_run<'a>(mut words: impl Iterator<Item = &'a String>) -> bool {
    while let Some(word) = words.next() {
        match word.as_str() {
            // Nextest global options can precede the subcommand. A later
            // argument named `run` cannot change `list` or `help` into tests.
            "--color" | "--manifest-path" | "--config-file" | "--user-config-file"
            | "--tool-config-file" | "--profile" | "-P" => {
                words.next();
            }
            _ if word.starts_with('-') => {}
            _ => return word == "run",
        }
    }
    false
}

// Keep quoted arguments together so `echo 'cargo test'` cannot change the
// presentation. Separators delimit simple commands regardless of whitespace.
fn shell_commands(command: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut comment = false;
    let finish_word = |word: &mut String, words: &mut Vec<String>| {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
    };
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if comment && ch != '\n' {
            continue;
        }
        comment = false;
        if escaped {
            if ch != '\n' {
                word.push(ch);
            }
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            // In double quotes POSIX shells preserve a backslash unless it
            // escapes a shell metacharacter. This also preserves quoted
            // Windows executable paths for the presentation classifier.
            if quote.is_none()
                || chars
                    .peek()
                    .is_some_and(|next| matches!(next, '$' | '`' | '"' | '\\' | '\n'))
            {
                escaped = true;
            } else {
                word.push(ch);
            }
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            word.push(ch);
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '#' && word.is_empty() {
            comment = true;
        } else if matches!(ch, ';' | '&' | '|' | '\n' | '(' | ')' | '`' | '{' | '}') {
            finish_word(&mut word, &mut words);
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
        } else if ch.is_whitespace() {
            finish_word(&mut word, &mut words);
        } else {
            word.push(ch);
        }
    }
    finish_word(&mut word, &mut words);
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}
