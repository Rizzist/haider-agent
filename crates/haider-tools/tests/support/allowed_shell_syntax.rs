// Independent regular-language oracle for the allowed shell syntax.
#![allow(dead_code, clippy::expect_used)]
use regex::Regex;
use std::sync::OnceLock;

pub fn allowed(command: &str) -> bool {
    static GRAMMAR: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (list, token) = GRAMMAR.get_or_init(|| {
        let word = r#"(?:[A-Za-z0-9_./+:,@%=\-]|'[^']*'|"[^"$`\\!]*")+"#;
        let simple = format!("{word}(?:[ \\t]+{word})*");
        (
            Regex::new(&format!(
                r"\A[ \t]*{simple}(?:[ \t]*(?:&&|\|\||[;|\n])[ \t]*{simple})*[ \t]*[;\n]?[ \t]*\z"
            ))
            .expect("grammar"),
            Regex::new(&format!(r"{word}|&&|\|\||[;|\n]")).expect("tokens"),
        )
    });
    if !list.is_match(command) {
        return false;
    }
    let mut program = true;
    let mut has_program = false;
    for token in token.find_iter(command).map(|m| m.as_str()) {
        if ["&&", "||", ";", "|", "\n"].contains(&token) {
            if !has_program {
                return false;
            }
            program = true;
            has_program = false;
        } else if program {
            let is_assignment = token.split_once('=').is_some_and(|(name, _)| {
                let mut chars = name.chars();
                chars
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if !is_assignment {
                if [
                    "if", "then", "elif", "else", "fi", "while", "until", "for", "select", "do",
                    "done", "case", "in", "esac", "function", "coproc", "repeat", "foreach", "end",
                    "always",
                ]
                .contains(&token)
                {
                    return false;
                }
                program = false;
                has_program = true;
            }
        }
    }
    has_program || command.trim_end_matches([' ', '\t']).ends_with([';', '\n'])
}
