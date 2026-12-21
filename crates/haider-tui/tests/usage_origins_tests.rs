#![allow(clippy::expect_used)]

mod common;

use common::{key, launcher_model, run_slash};
use haider_protocol::usage::{
    CacheMissReasonV1 as Reason, OriginTokensV1, PromptCacheSummaryV1, UsageAttributionV1,
    UsageOriginRowV1, UsageOriginV1 as Origin, UsageReportV1,
};
use haider_tui::app::{AppModel, Hit, Screen, UsageScope};
use haider_tui::plain::usage_plain;
use haider_tui::render::render;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::KeyCode;

fn group(provider: &str, origin: Origin, read: u64) -> UsageAttributionV1 {
    UsageAttributionV1 {
        provider: provider.into(),
        origins: vec![UsageOriginRowV1 {
            origin,
            tokens: OriginTokensV1 {
                input: Some(100),
                output: Some(7),
                additional_reasoning: Some(3),
                partial: None,
            },
        }],
        cache: PromptCacheSummaryV1 {
            covered_input: Some(100),
            read_input: Some(read),
            hits: u64::from(read > 0),
            ..Default::default()
        },
    }
}

fn model(command: &str, attribution: Vec<UsageAttributionV1>) -> AppModel {
    let mut model = launcher_model();
    run_slash(&mut model, command);
    assert_eq!(model.screen, Screen::Usage);
    model.usage.apply_report(UsageReportV1 {
        generated_at_ms: 0,
        accounts: vec![],
        attribution,
        orchestration: Default::default(),
    });
    model
}

fn screen(model: &AppModel, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            let hits = render(model, frame);
            if model.usage.scroll.get() == 0 {
                assert!(
                    hits.iter()
                        .any(|(_, hit)| matches!(hit, Hit::UsageScope(UsageScope::Origins)))
                );
            }
        })
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn usage_origins_open_without_fetching_and_render_identically_in_plain_and_styled() {
    let mut child = group(
        "fake",
        Origin::Subagent {
            id: "worker".into(),
        },
        0,
    );
    child.cache.misses.insert(Reason::ModelSwitch, Some(1));
    child.cache.cold = 1;
    let mut root = group("fake-b", Origin::Main, 60);
    root.cache.warm = 1;
    let mut model = model("/usage", vec![root, child]);
    assert!(screen(&model, 80, 24).contains("origins"));
    let pending = model.requests.len();
    model.handle(key(KeyCode::Char('o')));
    assert_eq!(model.requests.len(), pending);
    assert_eq!(model.usage.scope, UsageScope::Origins);
    for text in [
        usage_plain(&model),
        screen(&model, 80, 24),
        screen(&model, 118, 36),
    ] {
        for expected in [
            "Main thread",
            "Subagent worker",
            "TOTAL",
            "220",
            "Hit 30.00%",
            "1 zero-read misses",
            "model switch",
            "1 warm",
            "1 cold",
            "inferred",
            "tool split n/a",
            "Accounts recounts fork copies. Origins skips them.",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
        assert!(!text.contains("no accounts known"));
    }
    model.handle(key(KeyCode::Char('o')));
    assert_eq!(model.usage.scope, UsageScope::Accounts);
}

#[test]
fn usage_origins_partial_coverage_and_legacy_absence_are_explicit() {
    let mut unknown = group("fake", Origin::Unattributed, 0);
    unknown.cache = PromptCacheSummaryV1 {
        unavailable: 1,
        ..Default::default()
    };
    let known = group("other", Origin::Main, 50);
    let filtered = model("/usage OrIgInS FaK", vec![unknown.clone(), known.clone()]);
    assert_eq!(filtered.usage.scope, UsageScope::Origins);
    let text = usage_plain(&filtered);
    assert!(text.contains("Unattributed") && !text.contains("Main thread"));
    assert!(text.contains("Hit n/a · misses n/a · expected rebuilds n/a · TTL n/a"));
    let mixed = usage_plain(&model("/usage origins", vec![unknown, known]));
    assert!(mixed.contains("Hit n/a") && mixed.contains("Partial coverage"));
    assert!(!mixed.contains("50.00%"));
    let legacy = usage_plain(&model("/usage origins", vec![]));
    assert!(legacy.contains("n/a") && !legacy.contains("TOTAL"));
}

#[test]
fn usage_origins_scroll_to_last_row_and_guard_narrow_and_large_totals() {
    let mut rows = group("fake", Origin::Compaction, 100);
    for i in 0..50 {
        rows.origins.push(UsageOriginRowV1 {
            origin: Origin::Workflow {
                id: format!("graph-{i}"),
            },
            tokens: OriginTokensV1 {
                input: Some(1_000_000),
                ..Default::default()
            },
        });
    }
    let mut model = model("/usage origins", vec![rows]);
    let top = screen(&model, 60, 14);
    assert!(top.contains("Compaction"), "{top}");
    model.handle(key(KeyCode::Down));
    assert_eq!(model.usage.scroll.get(), 1);
    model.handle(key(KeyCode::End));
    let end = screen(&model, 60, 14);
    assert!(
        end.contains("50000110") && end.contains("Hit 100.00%"),
        "{end}"
    );
}

#[test]
fn origins_cannot_reveal_or_select_a_hidden_account() {
    use haider_protocol::credential::AuthMethod;
    use haider_protocol::ids::CredentialAlias;
    use haider_protocol::usage::{AccountMeterStateV1, AccountUsageReportV1};
    let mut m = model("/usage origins", vec![group("fake", Origin::Main, 0)]);
    let mut report = m.usage.report.take().expect("held report");
    for alias in ["one", "two"] {
        report.accounts.push(AccountUsageReportV1 {
            alias: CredentialAlias::new(alias),
            identity: Some(format!("{alias}@example.invalid")),
            provider: "fake".into(),
            auth_method: AuthMethod::ApiKey,
            plan: None,
            meter: AccountMeterStateV1::LocalOnly,
            reset_credits: None,
            previous_resets: vec![],
            local: Default::default(),
        });
    }
    m.usage.apply_report(report);
    let tabs = m.usage.tabs.clone();
    let _ = screen(&m, 80, 14);
    m.handle(key(KeyCode::Down));
    let scroll = m.usage.scroll.get();
    for code in [
        KeyCode::Char('r'),
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Char('<'),
        KeyCode::Char('>'),
    ] {
        m.handle(key(code));
        let _ = screen(&m, 80, 14);
        assert_eq!(m.usage.tabs, tabs);
        assert_eq!(m.usage.scroll.get(), scroll);
    }
    m.handle(key(KeyCode::Char('o')));
    assert!(!m.usage.revealed);
    assert!(!screen(&m, 118, 36).contains("one@example.invalid"));
    m.handle(key(KeyCode::Char('r')));
    assert!(m.usage.revealed);
}

fn project_labels(text: &str) -> std::collections::BTreeSet<String> {
    text.lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once("Skill project")?;
            Some(rest.split_whitespace().next()?.to_owned())
        })
        .collect()
}

#[test]
fn colliding_skill_names_stay_distinct_in_both_renderers_and_tool_changes_rebuild() {
    let mut parts = ["alpha", "beta"].map(|part| {
        group(
            "p",
            Origin::SkillRead {
                name: format!("project-template-{part}-format"),
            },
            0,
        )
    });
    parts[0].cache.misses.insert(Reason::ToolList, Some(2));
    let m = model("/usage origins", parts.to_vec());
    let plain = usage_plain(&m);
    assert_eq!(project_labels(&plain).len(), 2, "{plain}");
    for text in [plain.clone(), screen(&m, 118, 36), screen(&m, 80, 24)] {
        assert_eq!(project_labels(&text), project_labels(&plain), "{text}");
        assert!(text.contains("2 expected rebuilds (inferred)"), "{text}");
    }

    // The tenth origin puts the cache heading on the bottom scroll marker.
    let mut ten = parts.to_vec();
    for i in 0..8 {
        ten.push(group("p", Origin::Workflow { id: i.to_string() }, 0));
    }
    let mut live = model("/usage origins", ten.clone());
    live.mode = haider_tui::app::RuntimeMode::Live;
    let narrow = screen(&live, 80, 24);
    assert!(narrow.contains("PROMPT CACHE"), "{narrow}");

    // The demo banner takes one extra row. Scroll it out of the way.
    let mut demo = model("/usage origins", ten);
    assert!(screen(&demo, 80, 24).contains("demo — usage"));
    demo.handle(key(KeyCode::Down));
    let scrolled = screen(&demo, 80, 24);
    assert!(scrolled.contains("PROMPT CACHE"), "{scrolled}");
}

#[test]
fn origins_aggregate_overflow_never_displays_a_clamped_total_or_rate() {
    let parts = [Origin::Main, Origin::Compaction, Origin::Unattributed]
        .into_iter()
        .enumerate()
        .map(|(i, origin)| {
            let n = u64::MAX / 2;
            let mut part = group(&format!("p{i}"), origin, if i == 0 { n } else { 0 });
            part.cache.covered_input = Some(n);
            part.origins[0].tokens = OriginTokensV1 {
                input: Some(n),
                ..Default::default()
            };
            part
        })
        .collect();
    let m = model("/usage origins", parts);
    for text in [usage_plain(&m), screen(&m, 118, 36), screen(&m, 80, 24)] {
        assert!(
            text.lines()
                .any(|line| line.contains("TOTAL") && line.contains("n/a")),
            "{text}"
        );
        assert!(
            text.contains("Hit n/a") && !text.contains("50.00%"),
            "{text}"
        );
        assert!(!text.contains(&u64::MAX.to_string()));
    }
}

#[test]
fn legacy_overlap_keeps_raw_fields_but_marks_unknown_totals_in_both_views() {
    let mut part = group("legacy", Origin::Unattributed, 0);
    part.cache = PromptCacheSummaryV1 {
        unavailable: 1,
        ..Default::default()
    };
    part.origins[0].tokens = serde_json::from_value(serde_json::json!({
        "input":null,"output":7,"additional_reasoning":null,
        "partial":{"input":60,"cached":40,"reasoning":3}
    }))
    .expect("partial wire row");
    let m = model(
        "/usage origins",
        vec![part, group("another", Origin::Main, 50)],
    );
    for text in [usage_plain(&m), screen(&m, 118, 36), screen(&m, 80, 24)] {
        assert!(
            text.contains("Partial · raw input 60 · cached 40 · reasoning 3"),
            "{text}"
        );
        for label in ["Unattributed", "TOTAL"] {
            assert!(
                text.lines().any(|l| l.contains(label) && l.contains("n/a")),
                "{text}"
            );
        }
        assert!(!text.contains("Input includes cache reads"));
    }
}

#[test]
fn suffixes_stay_unique_when_different_shortened_names_lose_their_last_letters() {
    let mut parts = Vec::new();
    for tail in ["format", "formal"] {
        for middle in ["alpha", "beta"] {
            let name = format!("project-template-{middle}-{tail}");
            parts.push(group("p", Origin::SkillRead { name }, 0));
        }
    }
    parts.push(group(
        "p",
        Origin::SkillRead {
            name: "short".into(),
        },
        0,
    ));
    let m = model("/usage origins", parts.clone());
    let plain = usage_plain(&m);
    let expected = project_labels(&plain);
    assert_eq!(expected.len(), 4, "{plain}");
    parts.reverse();
    let reversed = model("/usage origins", parts.clone());
    assert_eq!(usage_plain(&reversed), plain);
    for text in [screen(&m, 118, 36), screen(&reversed, 80, 24)] {
        assert_eq!(project_labels(&text), expected, "{text}");
        assert!(text.contains("Skill short "), "{text}");
        assert!(!text.contains("Skill short#"), "{text}");
    }

    // A name supplied on the wire may already include a numbered suffix.
    parts.push(group(
        "p",
        Origin::SkillRead {
            name: "project-template…form#1".into(),
        },
        0,
    ));
    let reserved = usage_plain(&model("/usage origins", parts));
    assert_eq!(project_labels(&reserved).len(), 5, "{reserved}");
    assert!(reserved.contains("Skill project-template…form#1 "));
}
