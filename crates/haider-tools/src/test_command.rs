//! Presentation classification only; this never executes or authorizes a command.
//!
//! Allowed shell grammar: a nonempty list of simple commands joined by `&&`,
//! `||`, `;`, `|` or newline, with one optional trailing `;` or newline. Each
//! simple command has zero or more unquoted NAME= assignment prefixes, a program
//! word, and arguments. Words concatenate unquoted ASCII letters/digits and
//! `_./+:,@%=-`, single-quoted strings, or double-quoted strings without `$`,
//! backtick, backslash or `!`. Quote removal is the only word transformation.
//! Reserved words, expansions, redirections, backgrounding, groups, subshells,
//! malformed syntax and every other unquoted character reject the WHOLE list.
//! Rejection is unclassified and uses the wave presentation.

use std::collections::VecDeque;

/// Presentation class of the executed command. Runtime expansion, command
/// substitution and configured aliases are deliberately not resolved. Cargo
/// behind an unmodeled wrapper or in unsupported shell syntax is unclassified
/// and uses the wave presentation.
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
    shell_commands(command)
        .unwrap_or_default()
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
    while let Some(word) = words.pop_front() {
        let executable = word.rsplit(['/', '\\']).next().unwrap_or(&word);
        match executable.to_ascii_lowercase().as_str() {
            "cargo" | "cargo.exe" => {
                return match cargo_test(words.make_contiguous()) {
                    Some(true) => CommandClass::Test,
                    Some(false) => CommandClass::Compiler,
                    None => CommandClass::Unknown,
                };
            }
            "rustc" | "rustc.exe" => return CommandClass::Compiler,
            wrapper => {
                if !wrapper_arguments(wrapper, &mut words) {
                    return CommandClass::Unknown;
                }
            }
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

// Only modeled wrappers expose a program position. Unknown programs and
// unknown options stop classification; their arguments are never programs.
struct WrapperOptions {
    flags: &'static str,
    values: &'static str,
    long_flags: &'static [&'static str],
    long_values: &'static [&'static str],
}

fn wrapper_options(wrapper: &str) -> Option<WrapperOptions> {
    let (flags, values, long_flags, long_values): (_, _, &[_], &[_]) = match wrapper {
        "env" => (
            "iv",
            "uCPSa",
            &["ignore-environment", "debug"],
            &["unset", "chdir", "path", "split-string", "argv0"],
        ),
        "command" => ("p", "", &[], &[]),
        "exec" => ("cl", "a", &[], &[]),
        "nice" => ("", "n", &[], &["adjustment"]),
        "nohup" => ("", "", &[], &[]),
        "time" => (
            "palv",
            "fo",
            &["portability", "append", "verbose"],
            &["format", "output"],
        ),
        "caffeinate" => ("dimsu", "tw", &[], &[]),
        "timeout" | "gtimeout" => (
            "pv",
            "sk",
            &["preserve-status", "foreground", "verbose"],
            &["signal", "kill-after"],
        ),
        "sudo" => (
            "AbEHnPSk",
            "ughpCDRrtT",
            &[
                "askpass",
                "background",
                "set-home",
                "preserve-env",
                "reset-timestamp",
                "non-interactive",
                "stdin",
                "preserve-groups",
            ],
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
            ],
        ),
        "doas" => ("n", "u", &[], &[]),
        "stdbuf" => ("", "ioe", &[], &["input", "output", "error"]),
        "ionice" => ("t", "cn", &["ignore"], &["class", "classdata"]),
        "chrt" => (
            "abdfiorvR",
            "TPD",
            &[
                "all-tasks",
                "batch",
                "deadline",
                "fifo",
                "idle",
                "other",
                "reset-on-fork",
                "rr",
                "verbose",
            ],
            &["sched-runtime", "sched-period", "sched-deadline"],
        ),
        "taskset" => ("a", "c", &["all-tasks"], &["cpu-list"]),
        "unbuffer" => ("p", "", &[], &[]),
        "flock" => (
            "suxonF",
            "wE",
            &[
                "shared",
                "exclusive",
                "unlock",
                "nonblock",
                "close",
                "no-fork",
            ],
            &["timeout", "conflict-exit-code"],
        ),
        _ => return None,
    };
    Some(WrapperOptions {
        flags,
        values,
        long_flags,
        long_values,
    })
}

fn wrapper_arguments(wrapper: &str, words: &mut VecDeque<String>) -> bool {
    if wrapper == "rustup" {
        return words.pop_front().as_deref() == Some("run")
            && words
                .pop_front()
                .is_some_and(|word| !word.is_empty() && !word.starts_with('-'));
    }
    let Some(options) = wrapper_options(wrapper) else {
        return false;
    };
    let mut cpu_list = false;
    while let Some(word) = words.front() {
        if word == "--" {
            words.pop_front();
            break;
        }
        if wrapper == "env" && word == "-" {
            words.pop_front();
            break;
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        let word = words.pop_front().unwrap_or_default();
        if let Some(long) = word.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            if options.long_flags.contains(&name) && attached.is_none() {
                continue;
            }
            if !options.long_values.contains(&name) {
                return false;
            }
            let value = attached.map(str::to_owned).or_else(|| words.pop_front());
            if !wrapper_value(wrapper, name, value, words) {
                return false;
            }
            cpu_list |= name == "cpu-list";
        } else {
            let flags = &word[1..];
            for (index, flag) in flags.char_indices() {
                if options.values.contains(flag) {
                    let end = index + flag.len_utf8();
                    let value = if end < flags.len() {
                        Some(flags[end..].to_owned())
                    } else {
                        words.pop_front()
                    };
                    if !wrapper_value(wrapper, &flags[index..end], value, words) {
                        return false;
                    }
                    cpu_list |= flag == 'c';
                    break;
                }
                if !options.flags.contains(flag) {
                    return false;
                }
            }
        }
    }
    if wrapper == "env" || wrapper == "sudo" {
        while words.front().is_some_and(|word| assignment(word)) {
            words.pop_front();
        }
    }
    // These wrappers consume one positional argument before the program:
    // duration, scheduling priority, CPU mask (unless -c supplied it), lock file.
    if matches!(wrapper, "timeout" | "gtimeout" | "chrt" | "flock")
        || wrapper == "taskset" && !cpu_list
    {
        return words.pop_front().is_some();
    }
    true
}

fn wrapper_value(
    wrapper: &str,
    option: &str,
    value: Option<String>,
    words: &mut VecDeque<String>,
) -> bool {
    let Some(value) = value else {
        return false;
    };
    if wrapper == "env" && matches!(option, "S" | "split-string") {
        // env -S has its own expansion rules. Model only the same literal
        // words, separated by env's ASCII whitespace; never shell operators.
        let Some(split) = split_words(&value) else {
            return false;
        };
        for word in split.into_iter().rev() {
            words.push_front(word.value);
        }
    }
    true
}

// Only Cargo's global options may precede the literal subcommand. Unknown
// options cannot expose a later argument as a subcommand.
fn cargo_test(words: &[String]) -> Option<bool> {
    let mut words = words.iter().peekable();
    if words.peek().is_some_and(|word| word.starts_with('+')) && words.next()?.len() == 1 {
        return None;
    }
    while let Some(word) = words.next() {
        match word.as_str() {
            "test" | "t" | "bench" => return Some(true),
            "nextest" => return nextest_run(words),
            "--help" | "--version" | "--list" | "--explain" | "-h" | "-V" => return Some(false),
            "--locked" | "--offline" | "--frozen" | "--quiet" | "--verbose" => {}
            "--color" | "--config" | "--manifest-path" | "--target-dir" | "--lockfile-path"
            | "-C" | "-Z" => {
                words.next()?;
            }
            _ if word.starts_with("--explain=") => return Some(false),
            _ if word.starts_with("--") => {
                let (name, _) = word.split_once('=')?;
                if !matches!(
                    name,
                    "--color" | "--config" | "--manifest-path" | "--target-dir" | "--lockfile-path"
                ) {
                    return None;
                }
            }
            _ if word.starts_with("-Z") || word.starts_with("-C") => {}
            _ if word.starts_with('-') => {
                if word.len() == 1 || !word[1..].chars().all(|ch| matches!(ch, 'v' | 'q')) {
                    return None;
                }
            }
            _ => return Some(false),
        }
    }
    None
}

fn nextest_run<'a>(mut words: impl Iterator<Item = &'a String>) -> Option<bool> {
    while let Some(word) = words.next() {
        match word.as_str() {
            "--color" | "--manifest-path" | "--config-file" | "--user-config-file"
            | "--tool-config-file" | "--profile" | "-P" => {
                words.next()?;
            }
            "--locked" | "--offline" | "--frozen" | "--quiet" | "--verbose" | "-v" | "-q" => {}
            "--help" | "--version" | "-h" | "-V" => return Some(false),
            _ if word.starts_with("--") => {
                let (name, _) = word.split_once('=')?;
                if !matches!(
                    name,
                    "--color"
                        | "--manifest-path"
                        | "--config-file"
                        | "--user-config-file"
                        | "--tool-config-file"
                        | "--profile"
                ) {
                    return None;
                }
            }
            _ if word.starts_with("-P") && word.len() > 2 => {}
            _ if word.starts_with('-') => return None,
            _ => return Some(word == "run"),
        }
    }
    Some(false)
}

#[derive(Default)]
struct Word {
    value: String,
    started: bool,
    quoted_name: bool,
    quoted: bool,
}

// A quoted name (even an empty quote before NAME=) is a program, not an
// assignment. A quoted value after the literal '=' remains an assignment.
fn finish_word(word: &mut Word, words: &mut Vec<Word>) {
    if word.started {
        words.push(std::mem::take(word));
    }
}

fn allowed_unquoted(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || "_./+:,@%=-".contains(ch)
}

fn reserved(word: &Word) -> bool {
    !word.quoted
        && matches!(
            word.value.as_str(),
            "if" | "then"
                | "elif"
                | "else"
                | "fi"
                | "while"
                | "until"
                | "for"
                | "select"
                | "do"
                | "done"
                | "case"
                | "in"
                | "esac"
                | "function"
                | "coproc"
                | "repeat"
                | "foreach"
                | "end"
                | "always"
        )
}

fn finish_command(words: &mut Vec<Word>, commands: &mut Vec<Vec<String>>) -> Option<()> {
    let program = words
        .iter()
        .position(|word| word.quoted_name || !assignment(&word.value))?;
    if reserved(&words[program]) {
        return None;
    }
    commands.push(words.drain(program..).map(|word| word.value).collect());
    words.clear();
    Some(())
}

// A single scanner validates the entire input before exposing any invocation.
// In env split-string mode, only words and ASCII whitespace are accepted.
fn literal_words(command: &str, shell: bool) -> Option<Vec<Vec<Word>>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = Word::default();
    let mut quote = None;
    let mut trailing_allowed = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            if quote == Some('"') && matches!(ch, '$' | '`' | '\\' | '!') {
                return None;
            }
            word.value.push(ch);
        } else if matches!(ch, '\'' | '"') {
            word.started = true;
            word.quoted = true;
            word.quoted_name |= !word.value.contains('=');
            quote = Some(ch);
        } else if matches!(ch, ' ' | '\t') || !shell && matches!(ch, '\n' | '\r' | '\x0b' | '\x0c')
        {
            finish_word(&mut word, &mut words);
        } else if shell && matches!(ch, '&' | '|' | ';' | '\n') {
            finish_word(&mut word, &mut words);
            if words.is_empty() {
                return None;
            }
            trailing_allowed = matches!(ch, ';' | '\n');
            if (ch == '&' || ch == '|' && chars.peek() == Some(&'|')) && chars.next() != Some(ch) {
                return None;
            }
            commands.push(std::mem::take(&mut words));
        } else if allowed_unquoted(ch) {
            word.started = true;
            word.value.push(ch);
        } else {
            return None;
        }
    }
    if quote.is_some() {
        return None;
    }
    finish_word(&mut word, &mut words);
    if !words.is_empty() {
        commands.push(words);
    } else if !commands.is_empty() && !trailing_allowed {
        return None;
    }
    Some(commands)
}

fn shell_commands(command: &str) -> Option<Vec<Vec<String>>> {
    let mut commands = Vec::new();
    for mut words in literal_words(command, true)? {
        finish_command(&mut words, &mut commands)?;
    }
    if commands.is_empty() {
        return None;
    }
    Some(commands)
}

fn split_words(value: &str) -> Option<Vec<Word>> {
    Some(literal_words(value, false)?.into_iter().flatten().collect())
}

#[cfg(test)]
#[path = "test_command_grammar_tests.rs"]
mod grammar_tests;
