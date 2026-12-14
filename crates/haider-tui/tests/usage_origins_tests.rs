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
                input: 100,
                output: 7,
                additional_reasoning: 3,
            },
        }],
        cache: PromptCacheSummaryV1 {
            covered_input: 100,
            read_input: read,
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
    child.cache.misses.insert(Reason::ModelSwitch, 1);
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
                input: 1_000_000,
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
