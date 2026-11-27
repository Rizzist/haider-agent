#![allow(clippy::expect_used)]
use super::*;
#[path = "../tests/support/allowed_shell_syntax.rs"]
mod grammar_oracle;

#[test]
fn allowed_words_remove_only_quotes() {
    for (command, expected) in [
        ("A='value data' cargo 'test'", vec!["cargo", "test"]),
        ("ca'rg'o \"te\"st ''", vec!["cargo", "test", ""]),
        (
            "cargo 'a$`\\!*?[]{}~#()<>&'",
            vec!["cargo", "a$`\\!*?[]{}~#()<>&"],
        ),
        (
            "cargo \"a b\t;|&<>*?{}()#~\"",
            vec!["cargo", "a b\t;|&<>*?{}()#~"],
        ),
        ("'A=x' cargo test", vec!["A=x", "cargo", "test"]),
        ("A''=x cargo test", vec!["A=x", "cargo", "test"]),
    ] {
        assert_eq!(
            shell_commands(command),
            Some(vec![expected.into_iter().map(str::to_owned).collect()]),
            "{command}"
        );
    }
    for command in [
        "cargo test",
        "A=x B='y z' nice -n 5 cargo test",
        "cargo check&&cargo t",
        "cargo check||cargo t",
        "cargo check;cargo t",
        "cargo check|cargo t",
        "cargo check\ncargo t",
        "cargo test;",
        "cargo test\n",
    ] {
        assert_eq!(classify_command(command), CommandClass::Test, "{command}");
    }
}

#[test]
fn rejected_words_invalidate_the_whole_command() {
    for special in "$`\\!*?[]{}~#()<>&\r\x0b\x0c\0é".chars() {
        for command in [
            format!("cargo {special}test"),
            format!("A={special} cargo test"),
            format!("cargo check; printf {special}; cargo test"),
        ] {
            assert!(shell_commands(&command).is_none(), "accepted {command:?}");
            assert_eq!(
                classify_command(&command),
                CommandClass::Unknown,
                "{command:?}"
            );
        }
    }
    for special in ['$', '`', '\\', '!'] {
        let command = format!("cargo \"{special}test\"");
        assert!(shell_commands(&command).is_none(), "{command}");
        assert_eq!(
            classify_command(&command),
            CommandClass::Unknown,
            "{command}"
        );
    }
    for command in [
        "cargo {test,}",
        "cargo $'test'",
        "cargo \"$SUB\"",
        "cargo te?t",
        "cargo [t]est",
        "cargo test >out",
        "cargo test 2>&1",
        "A=x ! cargo test",
        ">out ! cargo test",
        "! cargo test",
        "cargo test &",
        "cargo test # comment",
        "(cargo test)",
        "{ cargo test; }",
        "if true; then cargo test; fi",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Unknown,
            "{command}"
        );
    }
}

#[test]
fn every_operator_requires_a_program_on_each_side() {
    for operator in ["&&", "||", ";", "|", "\n"] {
        for command in [
            format!("{operator} cargo test"),
            format!("cargo test {operator} {operator} cargo check"),
            format!("A=x {operator} cargo test"),
            format!("cargo test {operator} A=x"),
        ] {
            assert!(shell_commands(&command).is_none(), "{command:?}");
            assert_eq!(
                classify_command(&command),
                CommandClass::Unknown,
                "{command:?}"
            );
        }
    }
    for suffix in ["&&", "||", "|", ";;", "\n\n", ";\n", "&& ;", "| ||"] {
        let command = format!("cargo test {suffix} \t");
        assert!(shell_commands(&command).is_none(), "{command:?}");
        assert_eq!(
            classify_command(&command),
            CommandClass::Unknown,
            "{command:?}"
        );
    }
    for command in ["", " \t", "A=x", "A=x B=y", "cargo 'test", "cargo \"test"] {
        assert!(shell_commands(command).is_none(), "{command:?}");
        assert_eq!(classify_command(command), CommandClass::Unknown);
    }
}

#[test]
fn cargo_options_require_literal_subcommands_and_known_options() {
    for command in [
        "cargo --unknown test",
        "cargo --unknown=value test",
        "cargo -X test",
        "cargo --config",
        "cargo + test",
        "cargo nextest --unknown run",
        "cargo nextest --profile",
        "env -S 'cargo $SUB'",
        "env -S 'cargo test; cargo check'",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Unknown,
            "{command}"
        );
    }
    for command in [
        "cargo +nightly -Zunstable-options --config=build.jobs=2 test",
        "cargo -vvq --color never test",
        "cargo nextest --profile=ci run",
        "env -S 'nice -n 5 cargo test'",
    ] {
        assert_eq!(classify_command(command), CommandClass::Test, "{command}");
    }
    for command in [
        "cargo 'te?t'",
        "cargo '$SUB'",
        "cargo \"{test,}\"",
        "cargo --help test",
        "cargo --explain E0308 test",
        "cargo --explain=E0308 test",
        "cargo nextest list",
        "rustc src/lib.rs",
    ] {
        assert_eq!(
            classify_command(command),
            CommandClass::Compiler,
            "{command}"
        );
    }
}

// Independent lexical audit: inspect source bytes, not the parser's returned
// words. Operators are audited separately from allowed unquoted word bytes.
fn audit_source(source: &str) {
    let mut quote = None;
    for ch in source.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some('"') => assert!(!['$', '`', '\\', '!'].contains(&ch), "{source:?}"),
            Some(_) => {}
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None => assert!(
                ch.is_ascii_alphanumeric() || "_./+:,@%=- \t\n;|&".contains(ch),
                "{source:?}"
            ),
        }
    }
    assert!(quote.is_none());
}

#[test]
fn random_shell_strings_obey_the_allowed_grammar_100000_cases() {
    let fragments = [
        "cargo",
        "test",
        "check",
        "A=x",
        "nice -n 5",
        "env -S 'cargo test'",
        "a",
        "_./+:,@%=-",
        " ",
        "\t",
        "\n",
        "&&",
        "||",
        ";",
        "|",
        "&",
        "$",
        "`",
        "\\",
        "!",
        "*",
        "?",
        "[",
        "]",
        "{",
        "}",
        "~",
        "#",
        "(",
        ")",
        "<",
        ">",
        "'",
        "\"",
        "''",
        "'test'",
        "\"test\"",
        "'$`\\!*?[]{}~#()<>&'",
        "\r",
        "\0",
        "é",
    ];
    let mut state = 0x0973_3316_u64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as usize
    };
    let mut accepted = 0;
    let mut rejected = 0;
    for index in 0..100_000 {
        let mut command = String::new();
        for _ in 0..1 + random() % 12 {
            command.push_str(fragments[random() % fragments.len()]);
        }
        // Keep a substantial accepted population in addition to arbitrary
        // strings, with every operator and both quote forms in program/argv.
        if index % 4 == 0 {
            let op = ["&&", "||", ";", "|", "\n"][random() % 5];
            command =
                format!("A='x y' nice -n 5 ca'rg'o \"test\" {op} cargo check --config 'a=$b;*'");
        }
        if let Some(commands) = shell_commands(&command) {
            audit_source(&command);
            assert!(
                grammar_oracle::allowed(&command),
                "accepted outside grammar: {command:?}"
            );
            assert!(!commands.is_empty());
            assert!(commands.iter().all(|words| !words.is_empty()));
            accepted += 1;
        } else {
            assert_eq!(
                classify_command(&command),
                CommandClass::Unknown,
                "{command:?}"
            );
            rejected += 1;
        }
    }
    assert!(accepted >= 25_000 && rejected > 50_000);
    println!("shell grammar: 100000 cases, {accepted} accepted, {rejected} rejected");
}
