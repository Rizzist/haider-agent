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
    let mut cache = Some(PromptCacheSummaryV1::default());
    let filter = filter.unwrap_or_default().to_ascii_lowercase();
    for group in &report.attribution {
        if !group.provider.to_ascii_lowercase().starts_with(&filter) {
            continue;
        }
        for item in &group.origins {
            origins.entry(&item.origin).or_default().add(&item.tokens);
        }
        cache = cache.and_then(|mut summary| {
            summary.merge(&group.cache)?;
            Some(summary)
        });
    }
    // The usage screen paints a scroll marker in column zero on edge rows.
    let mut lines = vec![row(
        Tone::Heading,
        "  TOKEN ORIGINS · this device · provider reports only",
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
        let compact = token_row("TOTAL", &total, false).len() > width
            || origins
                .values()
                .any(|tokens| token_row("", tokens, false).len() > width);
        let mut skills = false;
        lines.push(row(
            Tone::Note,
            if compact {
                "  total     origin"
            } else {
                "  origin                              input      output     extra       total"
            },
        ));
        // The map orders full origin identities, independently of provider
        // order. Number only labels which actually collide after shortening.
        let mut labels = BTreeMap::new();
        for origin in origins.keys() {
            *labels.entry(origin_label(origin, chips)).or_insert(0_usize) += 1;
        }
        // Making room for a suffix can erase the difference between two
        // groups. Assign each suffix once, in full origin order, and avoid
        // any name that already includes that suffix.
        let mut rank = 0_usize;
        for (origin, tokens) in origins {
            skills |= matches!(origin, Origin::SkillRead { .. });
            let mut label = origin_label(origin, chips);
            if labels[&label] > 1 {
                label = loop {
                    rank += 1;
                    let suffix = format!("#{rank}");
                    let mut candidate: String = label
                        .chars()
                        .take(29_usize.saturating_sub(suffix.len()))
                        .collect();
                    candidate.push_str(&suffix);
                    if !labels.contains_key(&candidate) {
                        break candidate;
                    }
                };
            }
            lines.push(row(Tone::Value, token_row(&label, &tokens, compact)));
            if let Some(raw) = tokens.partial {
                lines.push(row(
                    Tone::Note,
                    format!(
                        "    Partial · raw input {} · cached {} · reasoning {}",
                        count(raw.input),
                        count(raw.cached),
                        count(raw.reasoning)
                    ),
                ));
            }
        }
        lines.push(row(Tone::Heading, token_row("TOTAL", &total, compact)));
        lines.push(row(
            Tone::Note,
            if total.partial.is_some() {
                "  Partial · n/a where cache or reasoning overlap is unknown"
            } else if total.total().is_none() {
                "  n/a · token counts exceed the reporting range"
            } else {
                "  Input includes cache reads · extra = separately billed reasoning"
            },
        ));
        if skills {
            lines.push(row(
                Tone::Note,
                "  Skill = requests after its SKILL.md read until next skill or run end",
            ));
        }
        lines.push(row(
            Tone::Note,
            "  Hosted tool split n/a · Accounts recounts fork copies. Origins skips them.",
        ));
    }
    if let Some(cache) = &cache
        && cache.non_provider > 0
    {
        lines.push(row(
            Tone::Note,
            format!(
                "  {} local or unverified records excluded",
                cache.non_provider
            ),
        ));
    }
    lines.push(row(Tone::Heading, "  PROMPT CACHE"));
    cache_lines(&mut lines, cache.as_ref());
    lines
}

fn count(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |n| n.to_string())
}

fn token_row(label: &str, tokens: &OriginTokensV1, compact: bool) -> String {
    if compact {
        return format!("  {:<9} {label}", count(tokens.total()));
    }
    format!(
        "  {label:<29} {:>11} {:>11} {:>9} {:>11}",
        count(tokens.input),
        count(tokens.output),
        count(tokens.additional_reasoning),
        count(tokens.total())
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

fn cache_lines(lines: &mut Vec<Row>, cache: Option<&PromptCacheSummaryV1>) {
    let Some((cache, read, covered)) = cache
        .and_then(|c| Some((c, c.read_input?, c.covered_input?)))
        .filter(|(_, read, covered)| *covered > 0 && read <= covered)
    else {
        lines.push(row(
            Tone::Note,
            "  Hit n/a · misses n/a · expected rebuilds n/a · TTL n/a",
        ));
        return;
    };
    let hit = if cache.unavailable == 0 {
        let bp = (u128::from(read) * 10_000 + u128::from(covered) / 2) / u128::from(covered);
        format!("{}.{:02}%", bp / 100, bp % 100)
    } else {
        "n/a".into()
    };
    let misses = count(
        cache
            .misses
            .values()
            .copied()
            .try_fold(0_u64, |sum, n| sum.checked_add(n?)),
    );
    let expected = count(
        cache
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
            .try_fold(0_u64, |sum, n| sum.checked_add(n?)),
    );
    lines.push(row(
        Tone::Value,
        format!(
            "  Hit {hit} · {} / {} covered input tokens read from cache",
            read, covered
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
    for (reason, n) in &cache.misses {
        let count = count(*n);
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
