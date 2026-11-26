//! Presentation classification only; this never executes or authorizes a command.

use std::collections::VecDeque;

/// Presentation class of the executed command. Runtime expansion, command
/// substitution and configured aliases are deliberately not resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandClass {
    Unknown,
    Compiler,
    Test,
}

/// Inspect every simple command. A test invocation takes precedence over a
/// compiler invocation, which takes precedence over an unclassified script.
#[must_use]
pub fn classify_command(command: &str) -> CommandClass {
    shell_commands(command, true)
        .into_iter()
        .map(|words| classify_invocation(words.into()))
        .max()
        .unwrap_or(CommandClass::Unknown)
}

#[must_use]
pub fn is_test_command(command: &str) -> bool {
    classify_command(command) == CommandClass::Test
}

fn classify_invocation(mut words: VecDeque<String>) -> CommandClass {
    let mut program = true;
    while let Some(word) = words.pop_front() {
        let executable = word.rsplit(['/', '\\']).next().unwrap_or(&word);
        match executable.to_ascii_lowercase().as_str() {
            "cargo" | "cargo.exe" => {
                return if cargo_test(words.make_contiguous()) {
                    CommandClass::Test
                } else {
                    CommandClass::Compiler
                };
            }
            "rustc" | "rustc.exe" if program => return CommandClass::Compiler,
            "sh" | "bash" | "zsh" | "dash" => return shell_class(words.make_contiguous()),
            // These programs consume command text as data or have query modes.
            // Skip their option values before looking for a Cargo invocation.
            wrapper @ ("env" | "command" | "exec" | "sudo" | "time" | "timeout" | "gtimeout") => {
                if !wrapper_arguments(wrapper, &mut words) {
                    return CommandClass::Unknown;
                }
            }
            "echo" | "printf" | "cat" | "" => return CommandClass::Unknown,
            "if" | "then" | "elif" | "while" | "until" | "do" | "!" => {}
            _ if assignment(&word) => {}
            _ => program = false,
        }
        // Any other words may precede Cargo: wrapper names, flags and values
        // need no allowlist (nice, rustup run, xargs, or future wrappers).
    }
    CommandClass::Unknown
}

fn shell_class(words: &[String]) -> CommandClass {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--help" | "--version" | "--" => return CommandClass::Unknown,
            "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file" => {
                words.next();
            }
            _ if word.starts_with('-') || word.starts_with('+') => {
                if word.starts_with('-') && !word.starts_with("--") && word.contains('c') {
                    return words
                        .next()
                        .map_or(CommandClass::Unknown, |script| classify_command(script));
                }
            }
            _ => return CommandClass::Unknown,
        }
    }
    CommandClass::Unknown
}

fn assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

// Parse options before looking for the wrapped program. Values such as a user,
// directory or duration are arguments to the wrapper, never executable names.
fn wrapper_arguments(wrapper: &str, words: &mut VecDeque<String>) -> bool {
    while let Some(word) = words.front().cloned() {
        if word == "--" {
            words.pop_front();
            break;
        }
        if wrapper == "env" && assignment(&word) {
            words.pop_front();
            continue;
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        words.pop_front();
        if wrapper_query(wrapper, &word) {
            return false;
        }
        if let Some((option, attached)) = wrapper_value_option(wrapper, &word) {
            let value = match attached {
                Some(value) => value.to_owned(),
                None => {
                    let Some(value) = words.pop_front() else {
                        return false;
                    };
                    value
                }
            };
            if wrapper == "env" && matches!(option, "S" | "split-string") {
                // env -S splits arguments; it does not execute shell operators.
                for word in shell_commands(&value, false).into_iter().flatten().rev() {
                    words.push_front(word);
                }
            }
        }
    }
    // timeout's first non-option argument is its duration.
    !matches!(wrapper, "timeout" | "gtimeout") || words.pop_front().is_some()
}

fn wrapper_value_options(wrapper: &str) -> (&'static str, &'static [&'static str]) {
    match wrapper {
        "env" => (
            "uCPSa",
            &["unset", "chdir", "split-string", "argv0", "path"],
        ),
        "exec" => ("a", &[]),
        "sudo" => (
            "ughpCDRrtTU",
            &[
                "user",
                "group",
                "host",
                "prompt",
                "close-from",
                "chdir",
                "chroot",
                "role",
                "type",
                "command-timeout",
                "other-user",
            ],
        ),
        "time" => ("fo", &["format", "output"]),
        "timeout" | "gtimeout" => ("sk", &["signal", "kill-after"]),
        _ => ("", &[]),
    }
}

fn wrapper_value_option<'a>(wrapper: &str, word: &'a str) -> Option<(&'a str, Option<&'a str>)> {
    let (short, long) = wrapper_value_options(wrapper);
    if let Some(option) = word.strip_prefix("--") {
        let (name, value) = option
            .split_once('=')
            .map_or((option, None), |(name, value)| (name, Some(value)));
        return long.contains(&name).then_some((name, value));
    }
    let flags = word.strip_prefix('-')?;
    let (start, flag) = flags
        .char_indices()
        .find(|(_, flag)| short.contains(*flag))?;
    let end = start + flag.len_utf8();
    Some((
        &flags[start..end],
        (end < flags.len()).then_some(&flags[end..]),
    ))
}

fn wrapper_query(wrapper: &str, word: &str) -> bool {
    if let Some(option) = word.strip_prefix("--") {
        let name = option.split('=').next().unwrap_or(option);
        return matches!(name, "help" | "version")
            || wrapper == "sudo" && matches!(name, "list" | "edit" | "validate");
    }
    let flags = word.strip_prefix('-').unwrap_or(word);
    let (value_options, _) = wrapper_value_options(wrapper);
    let end = flags
        .char_indices()
        .find(|(_, flag)| value_options.contains(*flag))
        .map_or(flags.len(), |(index, _)| index);
    let queries = match wrapper {
        "command" => "vV",
        "sudo" => "elvV",
        "time" => "V",
        _ => "",
    };
    flags[..end].chars().any(|flag| queries.contains(flag))
}

fn cargo_test(words: &[String]) -> bool {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "test" | "t" | "bench" => return true,
            "nextest" => return nextest_run(words),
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

enum Redirect {
    File,
    HereDoc { strip_tabs: bool },
}

#[derive(Default)]
struct ShellWords {
    word: String,
    started: bool,
    quoted: bool,
    words: Vec<String>,
    redirect: Option<Redirect>,
    heredocs: Vec<(String, bool)>,
}

impl ShellWords {
    fn push(&mut self, ch: char) {
        self.word.push(ch);
        self.started = true;
    }

    fn finish_word(&mut self) {
        if !self.started {
            return;
        }
        let word = std::mem::take(&mut self.word);
        match self.redirect.take() {
            Some(Redirect::HereDoc { strip_tabs }) => self.heredocs.push((word, strip_tabs)),
            Some(Redirect::File) => {}
            None => self.words.push(word),
        }
        self.started = false;
        self.quoted = false;
    }

    fn finish_command(&mut self, commands: &mut Vec<Vec<String>>) {
        self.finish_word();
        self.redirect = None;
        if !self.words.is_empty() {
            commands.push(std::mem::take(&mut self.words));
        }
    }
}

fn skip_heredoc(chars: &mut impl Iterator<Item = char>, delimiter: &str, strip_tabs: bool) {
    let mut line = String::new();
    for ch in chars {
        if ch == '\n' {
            let candidate = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if candidate == delimiter || candidate.strip_suffix('\r') == Some(delimiter) {
                break;
            }
            line.clear();
        } else {
            line.push(ch);
        }
    }
}

// Quoted arguments remain words, including empty words. Shell operators split
// commands only outside quotes; redirection operands and heredoc data do not
// turn printed command text into an invocation.
fn shell_commands(command: &str, shell: bool) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = ShellWords::default();
    let mut quote = None;
    let mut escaped = false;
    let mut comment = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if comment && ch != '\n' {
            continue;
        }
        comment = false;
        if escaped {
            if ch != '\n' {
                words.push(ch);
            }
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            if quote.is_none()
                || chars
                    .peek()
                    .is_some_and(|next| matches!(next, '$' | '`' | '"' | '\\' | '\n'))
            {
                escaped = true;
            } else {
                words.push(ch);
            }
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            words.push(ch);
        } else if ch == '\'' || ch == '"' {
            words.started = true;
            words.quoted = true;
            quote = Some(ch);
        } else if ch == '#' && !words.started {
            if !shell {
                break;
            }
            comment = true;
        } else if shell && (matches!(ch, '<' | '>') || ch == '&' && chars.peek() == Some(&'>')) {
            if ch != '&'
                && words.started
                && !words.quoted
                && words.redirect.is_none()
                && words.word.bytes().all(|byte| byte.is_ascii_digit())
            {
                words.word.clear();
                words.started = false;
            } else {
                words.finish_word();
            }
            let operator = if ch == '&' {
                chars.next();
                '>'
            } else {
                ch
            };
            let mut width = 1;
            while chars.peek() == Some(&operator) {
                chars.next();
                width += 1;
            }
            if chars.peek().is_some_and(|next| matches!(next, '&' | '|')) {
                chars.next();
            }
            let heredoc = if operator == '<' && width == 2 {
                let strip_tabs = chars.peek() == Some(&'-');
                if strip_tabs {
                    chars.next();
                }
                Redirect::HereDoc { strip_tabs }
            } else {
                Redirect::File
            };
            words.redirect = Some(heredoc);
        } else if shell && matches!(ch, ';' | '&' | '|' | '\n' | '(' | ')' | '`' | '{' | '}') {
            words.finish_command(&mut commands);
            if ch == '\n' {
                for (delimiter, strip_tabs) in std::mem::take(&mut words.heredocs) {
                    skip_heredoc(&mut chars, &delimiter, strip_tabs);
                }
            }
        } else if ch.is_whitespace() {
            words.finish_word();
        } else {
            words.push(ch);
        }
    }
    words.finish_command(&mut commands);
    commands
}
