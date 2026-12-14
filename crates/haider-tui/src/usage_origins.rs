//! Shared plain/styled rendering of the daemon's exclusive device totals.
//! This detail view never fetches a meter, the clock or a second snapshot.

use haider_protocol::usage::{
    CacheMissReasonV1 as Reason, OriginTokensV1, PromptCacheSummaryV1, UsageOriginV1 as Origin,
    UsageReportV1,
};
use std::collections::BTreeMap;

pub(crate) enum Tone {
    Heading,
    Value,
    Note,
}

pub(crate) struct Row {
    pub tone: Tone,
    pub text: String,
}

fn row(tone: Tone, text: impl Into<String>) -> Row {
    Row {
        tone,
        text: text.into(),
    }
}

pub(crate) fn rows(
    report: &UsageReportV1,
    filter: Option<&str>,
    chips: &[crate::app::ChipModel],
    width: usize,
) -> Vec<Row> {
    let mut origins = BTreeMap::<&Origin, OriginTokensV1>::new();
    let mut cache = PromptCacheSummaryV1::default();
    let filter = filter.unwrap_or_default().to_ascii_lowercase();
    for group in &report.attribution {
        if !group.provider.to_ascii_lowercase().starts_with(&filter) {
            continue;
        }
        for item in &group.origins {
            origins.entry(&item.origin).or_default().add(&item.tokens);
        }
        let source = &group.cache;
        cache.covered_input = cache.covered_input.saturating_add(source.covered_input);
        cache.read_input = cache.read_input.saturating_add(source.read_input);
        cache.hits = cache.hits.saturating_add(source.hits);
        cache.unavailable = cache.unavailable.saturating_add(source.unavailable);
        cache.warm = cache.warm.saturating_add(source.warm);
        cache.cold = cache.cold.saturating_add(source.cold);
        cache.non_provider = cache.non_provider.saturating_add(source.non_provider);
        for (&reason, &count) in &source.misses {
            let sum = cache.misses.entry(reason).or_default();
            *sum = sum.saturating_add(count);
        }
    }
    let mut lines = vec![row(
        Tone::Heading,
        "TOKEN ORIGINS · this device · provider reports only",
    )];
    if origins.is_empty() {
        lines.push(row(
            Tone::Note,
            "  n/a · no matching provider usage with attribution",
        ));
    } else {
        // Prefer the exact total over a clipped rightmost column.
        let mut total = OriginTokensV1::default();
        for tokens in origins.values() {
            total.add(tokens);
        }
        let compact = token_row("TOTAL", &total, false).len() > width;
        let mut skills = false;
        lines.push(row(
            Tone::Note,
            if compact {
                "  total     origin"
            } else {
                "  origin                              input      output     extra       total"
            },
        ));
        for (origin, tokens) in origins {
            skills |= matches!(origin, Origin::SkillRead { .. });
            lines.push(row(
                Tone::Value,
                token_row(&origin_label(origin, chips), &tokens, compact),
            ));
        }
        lines.push(row(Tone::Heading, token_row("TOTAL", &total, compact)));
        lines.push(row(
            Tone::Note,
            "  Input includes cache reads · extra = separately billed reasoning",
        ));
        if skills {
            lines.push(row(
                Tone::Note,
                "  Skill = requests after its SKILL.md read until next skill or run end",
            ));
        }
        lines.push(row(
            Tone::Note,
            "  Provider-hosted tool split n/a · no separate token counters",
        ));
    }
    if cache.non_provider > 0 {
        lines.push(row(
            Tone::Note,
            format!(
                "  {} local or unverified records excluded",
                cache.non_provider
            ),
        ));
    }
    lines.push(row(Tone::Heading, "PROMPT CACHE"));
    cache_lines(&mut lines, &cache);
    lines
}

fn token_row(label: &str, tokens: &OriginTokensV1, compact: bool) -> String {
    if compact {
        return format!("  {:<9} {label}", tokens.total());
    }
    format!(
        "  {label:<29} {:>11} {:>11} {:>9} {:>11}",
        tokens.input,
        tokens.output,
        tokens.additional_reasoning,
        tokens.total()
    )
}

fn origin_label(origin: &Origin, chips: &[crate::app::ChipModel]) -> String {
    let (kind, id) = match origin {
        Origin::Main => return "Main thread".into(),
        Origin::Compaction => return "Compaction".into(),
        Origin::Subagent { id } => {
            // Callsigns are local display labels, never report coordinates.
            let name = chips
                .iter()
                .find(|c| c.agent == *id && !c.callsign.is_empty())
                .map_or_else(
                    || id.strip_prefix("agent-").unwrap_or(id),
                    |c| c.callsign.as_str(),
                );
            ("Subagent", name)
        }
        Origin::Workflow { id } => ("Workflow", id.as_str()),
        Origin::Automation { id } => ("Automation", id.as_str()),
        Origin::Monitor { id } => ("Monitor", id.as_str()),
        Origin::SkillRead { name } => ("Skill", name.as_str()),
        _ => return "Unattributed".into(),
    };
    let id = id.chars().filter(|c| !c.is_control()).collect::<String>();
    let room = 28 - kind.len();
    if id.chars().count() > room {
        let head = id.chars().take(room - 7).collect::<String>();
        let tail = id.chars().skip(id.chars().count() - 6).collect::<String>();
        format!("{kind} {head}…{tail}")
    } else {
        format!("{kind} {id}")
    }
}

fn cache_lines(lines: &mut Vec<Row>, cache: &PromptCacheSummaryV1) {
    if cache.covered_input == 0 || cache.read_input > cache.covered_input {
        lines.push(row(
            Tone::Note,
            "  Hit n/a · misses n/a · expected rebuilds n/a · TTL n/a",
        ));
        return;
    }
    let hit = if cache.unavailable == 0 {
        let bp = (u128::from(cache.read_input) * 10_000 + u128::from(cache.covered_input) / 2)
            / u128::from(cache.covered_input);
        format!("{}.{:02}%", bp / 100, bp % 100)
    } else {
        "n/a".into()
    };
    let misses = cache
        .misses
        .values()
        .copied()
        .fold(0_u64, u64::saturating_add);
    let expected = cache
        .misses
        .iter()
        .filter(|(reason, _)| {
            matches!(
                reason,
                Reason::ModelSwitch
                    | Reason::Compaction
                    | Reason::ToolList
                    | Reason::Configuration
                    | Reason::System
                    | Reason::History
                    | Reason::TtlElapsed
            )
        })
        .map(|(_, n)| *n)
        .fold(0_u64, u64::saturating_add);
    lines.push(row(
        Tone::Value,
        format!(
            "  Hit {hit} · {} / {} covered input tokens read from cache",
            cache.read_input, cache.covered_input
        ),
    ));
    if cache.unavailable > 0 {
        lines.push(row(
            Tone::Note,
            format!(
                "  Partial coverage · {} records n/a · counts below cover known requests",
                cache.unavailable
            ),
        ));
    }
    lines.push(row(
        Tone::Value,
        format!(
            "  {} hits · {misses} zero-read misses · {expected} expected rebuilds (inferred)",
            cache.hits
        ),
    ));
    if cache.warm > 0 || cache.cold > 0 {
        lines.push(row(
            Tone::Note,
            format!(
                "  TTL (inferred from gaps) · {} warm · {} cold",
                cache.warm, cache.cold
            ),
        ));
    } else {
        lines.push(row(
            Tone::Note,
            "  TTL n/a · no comparable gap and lifetime",
        ));
    }
    for (reason, count) in &cache.misses {
        let label = match reason {
            Reason::ModelSwitch => "model switch",
            Reason::Compaction => "planned compaction",
            Reason::ToolList => "tool list changed",
            Reason::Configuration => "configuration changed",
            Reason::System => "system prefix changed",
            Reason::History => "history prefix changed",
            Reason::TtlElapsed => "TTL elapsed",
            Reason::WithinTtl => "n/a · same prefix within TTL",
            Reason::BelowMinimum => "below cache minimum",
            Reason::NoControl => "cache control omitted",
            _ => "n/a",
        };
        lines.push(row(
            Tone::Note,
            format!("  {count:>4} · inferred miss cause · {label}"),
        ));
    }
}
