//! Presentation classification only; this never executes or authorizes a command.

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
        // Only literal split strings are modeled. Escapes have env-specific
        // transformations; incomplete quoting does not expose a program.
        if value.contains('\\') {
            return false;
        }
        let mut quote = None;
        for ch in value.chars() {
            if ch == '$' && quote != Some('\'') {
                return false;
            }
            if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() && matches!(ch, '\'' | '"') {
                quote = Some(ch);
            }
        }
        if quote.is_some() {
            return false;
        }
        // env -S splits arguments, not shell commands.
        for word in shell_commands(&value, false).into_iter().flatten().rev() {
            words.push_front(word);
        }
    }
    true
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
    quoted_name: bool,
    shell: bool,
    unsupported: bool,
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
            None => {
                // An unsupported compound invalidates the whole script. Its
                // patterns, declarations and bodies never expose programs.
                if self.shell && self.words.is_empty() && !self.quoted {
                    self.unsupported |= matches!(
                        word.as_str(),
                        "case"
                            | "esac"
                            | "function"
                            | "coproc"
                            | "repeat"
                            | "foreach"
                            | "end"
                            | "always"
                            | "if"
                            | "then"
                            | "elif"
                            | "else"
                            | "fi"
                            | "while"
                            | "until"
                            | "for"
                            | "select"
                            | "do"
                            | "done"
                            | "[["
                            | "]]"
                    );
                }
                // Only unquoted shell prefixes are syntax. Quoted lookalikes
                // are programs; their arguments remain unclassified.
                let prefix = self.shell
                    && self.words.is_empty()
                    && ((!self.quoted_name && assignment(&word)) || (!self.quoted && word == "!"));
                if !prefix {
                    self.words.push(word);
                }
            }
        }
        self.started = false;
        self.quoted = false;
        self.quoted_name = false;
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
// Shell blanks and newlines separate words; env -S additionally splits ASCII
// control whitespace. Other whitespace remains part of an argument/program.
fn shell_commands(command: &str, shell: bool) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = ShellWords {
        shell,
        ..ShellWords::default()
    };
    let mut quote = None;
    let mut escaped = false;
    let mut comment = false;
    let mut groups = Vec::new();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if comment && ch != '\n' {
            continue;
        }
        comment = false;
        if escaped {
            if ch != '\n' {
                words.quoted = true;
                words.quoted_name |= !words.word.contains('=');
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
        } else if shell
            && quote != Some('\'')
            && (ch == '`'
                || ch == '$'
                    && chars
                        .peek()
                        .is_some_and(|next| matches!(next, '(' | '{' | '[')))
        {
            return Vec::new();
        } else if quote.is_some() {
            words.push(ch);
        } else if ch == '\'' || ch == '"' {
            words.started = true;
            words.quoted = true;
            words.quoted_name |= !words.word.contains('=');
            quote = Some(ch);
        } else if ch == '#' && !words.started {
            if !shell {
                break;
            }
            comment = true;
        } else if shell && (matches!(ch, '<' | '>') || ch == '&' && chars.peek() == Some(&'>')) {
            if chars.peek() == Some(&'(') {
                return Vec::new();
            }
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
        } else if shell
            && matches!(ch, '{' | '}')
            && !words.started
            && words.words.is_empty()
            && words.redirect.is_none()
            && chars.peek().is_none_or(|next| {
                matches!(
                    next,
                    ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'
                )
            })
        {
            if ch == '{' {
                groups.push('}');
            } else if groups.pop() != Some('}') {
                return Vec::new();
            }
        } else if shell && ch == '(' {
            // Only a subshell can open here. A preceding word is a function
            // declaration (or unsupported syntax), and (( is arithmetic.
            if words.started
                || !words.words.is_empty()
                || words.redirect.is_some()
                || chars.peek() == Some(&'(')
            {
                return Vec::new();
            }
            groups.push(')');
        } else if shell && ch == ')' {
            if groups.pop() != Some(')') {
                return Vec::new();
            }
            words.finish_command(&mut commands);
        } else if shell && matches!(ch, ';' | '&' | '|' | '\n') {
            words.finish_command(&mut commands);
            if ch == '\n' {
                for (delimiter, strip_tabs) in std::mem::take(&mut words.heredocs) {
                    skip_heredoc(&mut chars, &delimiter, strip_tabs);
                }
            }
        } else if matches!(ch, ' ' | '\t' | '\n') || !shell && matches!(ch, '\r' | '\x0b' | '\x0c')
        {
            words.finish_word();
        } else {
            words.push(ch);
        }
    }
    words.finish_command(&mut commands);
    if words.unsupported || quote.is_some() || escaped || !groups.is_empty() {
        Vec::new()
    } else {
        commands
    }
}
