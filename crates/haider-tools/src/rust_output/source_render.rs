use super::*;
use crate::output_text::{JoinOutputText, OutputText};
macro_rules! output_format { ($($args:tt)*) => { OutputText::generated(format!($($args)*)) }; }
struct FailureUnit {
    text: OutputText,
    required: bool,
    important: bool,
    location: bool,
}
fn parse_cargo(input: &OutputText) -> Option<crate::test_summary::ParsedTestOutput> {
    let mut parsed = super::parse_cargo(input)?;
    for fragments in [
        &mut parsed.failure_details,
        &mut parsed.failure_statuses,
        &mut parsed.failure_headers,
    ] {
        for fragment in fragments {
            *fragment = input.project(fragment.clone());
        }
    }
    Some(parsed)
}
pub(super) fn bound_view(text: OutputText, budget: usize) -> OutputText {
    if provider_request_text_projection_bytes(&text) <= budget {
        return text;
    }
    // Intermediate selections keep whole source rows or a known line excerpt.
    // The outer presenter owns the one disclosure against the original source.
    let hint = if provider_request_text_projection_bytes(PAGE_HINT) + 2 <= budget {
        PAGE_HINT
    } else if provider_request_text_projection_bytes("task_output") <= budget {
        "task_output"
    } else {
        return OutputText::new();
    };
    let note = "[... context shortened; page with task_output ...]";
    let prefix = if text.starts_with("cargo test:") {
        "cargo test: bounded failure details\n"
    } else {
        ""
    };
    let mut parts = vec![
        OutputText::from(prefix.trim_end()),
        OutputText::from(note),
        OutputText::from(hint),
    ];
    parts.retain(|part| !part.is_empty());
    let reserve = provider_request_text_projection_bytes(&parts.join("\n"));
    if reserve > budget {
        return OutputText::from(hint);
    }
    let rows = text.lines().collect::<Vec<_>>();
    let mut available = budget - reserve;
    let mut selected = vec![None; rows.len()];
    for priority in [true, false] {
        for (n, line) in rows.iter().enumerate() {
            if !prefix.is_empty() && n == 0 {
                continue;
            }
            let required = line.starts_with("test ") && line.ends_with(" ... FAILED")
                || line.contains("panicked at ")
                || line.trim_start().starts_with("-->");
            if required != priority {
                continue;
            }
            let cost = provider_request_text_projection_bytes(line);
            if cost <= available {
                selected[n] = Some(line.clone());
                available -= cost;
            } else if available >= 128
                && !line.contains(" [... failure body shortened ...] ")
                && !line.contains(" [... diagnostic line shortened ...] ")
            {
                let excerpt = failure_line_excerpt(line, available);
                let cost = provider_request_text_projection_bytes(&excerpt);
                if cost <= available {
                    selected[n] = Some(excerpt);
                    available -= cost;
                }
            }
        }
    }
    let mut result = Vec::new();
    if !prefix.is_empty() {
        result.push(OutputText::from(prefix.trim_end()));
    }
    result.extend(selected.into_iter().flatten());
    result.push(OutputText::from(note));
    result.push(OutputText::from(hint));
    result.join("\n")
}

pub(super) fn failure_line_excerpt(line: &OutputText, budget: usize) -> OutputText {
    line_excerpt(line, budget, " [... failure body shortened ...] ")
}

fn line_excerpt(line: &OutputText, budget: usize, marker: &str) -> OutputText {
    if provider_request_text_projection_bytes(line) <= budget {
        return line.clone();
    }
    // A single assertion value can itself exceed the preview. Keep its label
    // and both ends, disclosing the body omission rather than losing a name.
    // Both ends are measured as escaped, so quote- or control-dense values
    // cost the same visible budget as plain ones.
    let quarter = budget / 4;
    let head = escaped_prefix_end(line, quarter);
    let tail = escaped_suffix_start(line, quarter, head);
    let mut result = line.slice(0..head);
    result.push_str(marker);
    result.append(&line.slice(tail..line.len()));
    result
}

fn value_block_excerpt(lines: &[OutputText], budget: usize) -> OutputText {
    let whole = lines.join("\n");
    if lines.len() == 1 || joined_cost(&whole) <= budget {
        return failure_line_excerpt(&whole, budget);
    }
    let quarter = budget / 4;
    let first = failure_line_excerpt(&lines[0], quarter);
    let mut used = joined_cost(&first);
    let mut head = vec![first];
    let mut next = 1;
    while next < lines.len() {
        let cost = joined_cost(&lines[next]);
        if used + cost > quarter {
            break;
        }
        used += cost;
        head.push(lines[next].to_owned());
        next += 1;
    }
    let mut tail = Vec::new();
    let mut used = 0;
    let mut end = lines.len();
    while end > next {
        let cost = joined_cost(&lines[end - 1]);
        if used + cost > quarter {
            break;
        }
        used += cost;
        end -= 1;
        tail.push(lines[end].to_owned());
    }
    if tail.is_empty() && end > next {
        end -= 1;
        tail.push(failure_line_excerpt(&lines[end], quarter));
    }
    tail.reverse();
    let omitted = end - next;
    if omitted > 0 {
        head.push(output_format!(
            "    [... failure body shortened: {omitted} value lines omitted ...]"
        ));
    }
    head.extend(tail);
    head.join("\n")
}

fn failure_units(detail: &OutputText) -> Vec<FailureUnit> {
    fn push_value(value: &mut Vec<OutputText>, units: &mut Vec<FailureUnit>) {
        if !value.is_empty() {
            units.push(FailureUnit {
                text: value_block_excerpt(value, VALUE_BLOCK_BYTES),
                required: true,
                important: true,
                location: false,
            });
            value.clear();
        }
    }
    let mut units = Vec::new();
    let mut value = Vec::new();
    let mut in_cause = false;
    let mut in_panic_message = false;
    let mut quoted_value = AssertionValueState::default();
    let mut in_diagnostic = false;
    let lines: Vec<_> = detail.lines().collect();
    let (value_data, _) =
        closed_value_lines(&lines.iter().map(OutputText::as_str).collect::<Vec<_>>());
    for (n, line) in lines.iter().cloned().enumerate() {
        if !value_data[n] {
            quoted_value = AssertionValueState::default();
        }
        let diagnostic = failure_diagnostic_line(&line, &mut in_diagnostic);
        if line.trim().is_empty() {
            continue;
        }
        let trimmed = line.trim_start();
        let starts_value = quoted_value.value_label(&line).is_some();
        in_cause = trimmed == "Caused by:" || (in_cause && line.starts_with(char::is_whitespace));
        let panic_message = in_panic_message;
        in_panic_message = line.contains("panicked at ");
        // An empty label or open container owns continuation value rows.
        let pending_value = quoted_value.has_pending_value();
        let was_quoted = quoted_value.quoted;
        assertion_value_state(&line, &mut quoted_value);
        let opens_quote = !was_quoted && quoted_value.quoted;
        if was_quoted
            || opens_quote
            || starts_value
            || pending_value
            || (!value.is_empty() && line.starts_with(char::is_whitespace))
        {
            if starts_value && !was_quoted {
                push_value(&mut value, &mut units);
            }
            value.push(line);
            continue;
        }
        push_value(&mut value, &mut units);
        let location = line.contains("panicked at ")
            || line.contains("test did not panic as expected")
            || trimmed.starts_with("Error:");
        let required = location
            || panic_message
            || in_cause
            || line.contains("panic message:")
            || line.contains("expected substring:");
        units.push(FailureUnit {
            text: failure_line_excerpt(&line, VALUE_BLOCK_BYTES),
            required,
            important: important_test_line(&line) || diagnostic,
            location,
        });
    }
    push_value(&mut value, &mut units);
    units
}

pub(super) fn failure_index(
    identity: &[OutputText],
    context: &[OutputText],
    cap: usize,
) -> OutputText {
    let mut lines = identity.to_vec();
    let costs: Vec<_> = context.iter().map(|unit| joined_cost(unit)).collect();
    if costs.iter().sum::<usize>() <= cap {
        lines.extend(context.iter().cloned());
        return lines.join("\n");
    }
    // The identity has already earned its space. If disclosure cannot fit
    // in the context allowance, the compact view's shared paging hint covers
    // it; never charge the marker to the identity's reserved bytes.
    let marker_cost = joined_cost(&omitted_repair_lines(context.len()));
    if marker_cost > cap {
        return lines.join("\n");
    }
    let mut available = cap - marker_cost;
    let mut omitted = 0;
    for (unit, cost) in context.iter().zip(costs) {
        if cost <= available {
            available -= cost;
            lines.push(unit.clone());
        } else {
            omitted += 1;
        }
    }
    lines.push(omitted_repair_lines(omitted).into());
    lines.join("\n")
}

pub(crate) fn compact_failures(
    parsed: &crate::test_summary::ParsedTestOutput,
    prior: &[OutputText],
    parsed_failed: usize,
    budget: usize,
) -> OutputText {
    if budget < 1024 {
        let mut lines = vec![OutputText::from("cargo test: 0 failing names indexed")];
        let mut used = 0;
        let mut shown = 0;
        for (n, _) in parsed.failures.iter().enumerate() {
            let next_shown = n + 1;
            let header = output_format!("cargo test: {next_shown} failing names indexed");
            let remaining = parsed_failed.saturating_sub(next_shown);
            let reserve = joined_cost(&header)
                + joined_cost(PAGE_HINT)
                + if remaining > 0 {
                    joined_cost(&omitted_line(remaining))
                } else {
                    0
                };
            let available = budget.saturating_sub(used + reserve);
            let mut line = parsed.failure_statuses[n].clone();
            if joined_cost(&line) > available {
                break;
            }
            if let Some(location) = failure_units(&parsed.failure_details[n])
                .into_iter()
                .find(|unit| unit.location)
            {
                let identity = [line.clone(), location.text].join("\n");
                if joined_cost(&identity) <= available {
                    line = identity;
                }
            }
            let cost = joined_cost(&line);
            used += cost;
            shown = next_shown;
            lines[0] = header;
            lines.push(line);
        }
        if shown < parsed_failed {
            lines.push(omitted_line(parsed_failed - shown).into());
        }
        lines.push(OutputText::from(PAGE_HINT));
        return bound_view(lines.join("\n"), budget);
    }
    let mut seen = HashSet::new();
    let mut in_cause = false;
    let common = prior
        .iter()
        .filter(|line| {
            in_cause = line.trim_start() == "Caused by:"
                || (in_cause && line.starts_with(char::is_whitespace));
            in_cause
                || line.starts_with("test result:")
                || line.trim_start().starts_with("Running ")
                || line.trim_start().starts_with("Doc-tests ")
                || line.starts_with("error: ")
                || line.contains("has been running for over ")
                || line.trim_start().starts_with('`')
        })
        .filter(|line| seen.insert((*line).clone()))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let common = bound_view(common, (budget / 4).min(4096));
    let mut bodies = Vec::new();
    let mut identities = Vec::new();
    let mut contexts = Vec::new();
    let mut priority_contexts = Vec::new();
    for (n, failure) in parsed.failures.iter().enumerate() {
        let mut body = Vec::new();
        let binary = parsed.failure_binaries.get(n).and_then(Option::as_ref);
        if let Some(binary) = binary {
            body.push(OutputText::from(binary.clone()));
        }
        body.push(parsed.failure_statuses[n].clone());
        let mut identity = body.clone();
        let mut context = Vec::new();
        let mut priority_context = Vec::new();
        let compiler_body = has_compiler_output(&failure.detail);
        let mut optional_available = FAILURE_BODY_BYTES;
        let mut required_available = FAILURE_BODY_BYTES;
        let mut body_omitted = 0;
        let mut optional_omitted = 0;
        let units = failure_units(&parsed.failure_details[n]);
        // The wave exposes the first report in this owner's verbatim block.
        let primary = units.iter().position(|unit| unit.location);
        if let Some(primary) = primary {
            identity.push(units[primary].text.clone());
            body.push(units[primary].text.clone());
        }
        // Reserve the wave report's leading message and values before optional text.
        let repair_start = primary.map_or(0, |n| n + 1);
        let mut required_selected = vec![false; units.len()];
        for n in (repair_start..units.len()).chain(0..repair_start) {
            let unit = &units[n];
            if Some(n) != primary && unit.required {
                priority_context.push(unit.text.clone());
                let cost = joined_cost(&unit.text);
                if cost <= required_available {
                    required_available -= cost;
                    required_selected[n] = true;
                }
            }
        }
        // Keep ordinary bodies in their original order after choosing which
        // required lines earned space. Small and ordinary controls stay stable.
        for (n, unit) in units.into_iter().enumerate() {
            if Some(n) == primary {
                continue;
            }
            let cost = joined_cost(&unit.text);
            if unit.required {
                context.push(unit.text.clone());
                if required_selected[n] {
                    body.push(unit.text);
                } else {
                    body_omitted += 1;
                }
            } else if cost <= optional_available && (!compiler_body || unit.important) {
                optional_available -= cost;
                body.push(unit.text);
            } else {
                optional_omitted += 1;
            }
        }
        if body_omitted > 0 {
            body.push(omitted_repair_lines(body_omitted).into());
        }
        if optional_omitted > 0 {
            body.push(output_format!("[... {optional_omitted} more failure output lines omitted; page with task_output ...]"));
        }
        bodies.push(body.join("\n"));
        identities.push(identity);
        contexts.push(context);
        priority_contexts.push(priority_context);
    }
    let header = prior.first().map_or("cargo test:", OutputText::as_str);
    let header = header.split(" — ").next().unwrap_or(header);
    let max_header = output_format!(
        "{header} — {parsed_failed} failing names indexed; bodies shown for {parsed_failed} of {parsed_failed} (other bodies indexed or omitted; long assertion values excerpted)"
    );
    let reserve = joined_cost(&max_header)
        + joined_cost(&common)
        + joined_cost(&omitted_line(parsed_failed))
        + joined_cost(PAGE_HINT);
    let mut available = budget.saturating_sub(reserve);
    let mut views = vec![None; bodies.len()];
    let mut complete = 0;
    let costs: Vec<_> = bodies.iter().map(|body| joined_cost(body)).collect();
    // A short should_panic explanation must not depend on the residual
    // space after thousands of ordinary bodies. Both passes select whole
    // bodies within the same ceiling, before considering any identity index.
    for should_panic in [true, false] {
        for (n, body) in bodies.iter().enumerate() {
            if parsed.failures[n].name.ends_with(" - should panic") != should_panic {
                continue;
            }
            if !parsed.failures[n].detail.trim().is_empty() && costs[n] <= available {
                available -= costs[n];
                views[n] = Some(body.clone());
                complete += 1;
            }
        }
    }
    // Remaining failures keep a prefix of complete indexes (identity plus
    // repair context up to its per-failure cap). The first index may shrink
    // its context to the remaining budget, so a fitting identity is never
    // crowded out by its own context; the rest are counted, never partially
    // named.
    let mut omitted = 0;
    let mut index_full = false;
    let mut first_index = true;
    for (n, view) in views.iter_mut().enumerate() {
        if view.is_some() {
            continue;
        }
        let identity_cost = joined_cost(&identities[n].join("\n"));
        if !index_full && identity_cost <= available {
            let cap = if first_index {
                INDEX_CONTEXT_BYTES.min(available - identity_cost)
            } else {
                INDEX_CONTEXT_BYTES
            };
            // Keep source order when all repair context fits. Only trimmed
            // context needs to put the real panic's message ahead of printed text.
            let context = if contexts[n]
                .iter()
                .map(|unit| joined_cost(unit))
                .sum::<usize>()
                <= cap
            {
                &contexts[n]
            } else {
                &priority_contexts[n]
            };
            let context_cost = context.iter().map(|unit| joined_cost(unit)).sum::<usize>();
            if context_cost <= INDEX_CONTEXT_BYTES && context_cost > cap {
                index_full = true;
                omitted += 1;
                continue;
            }
            let index = failure_index(&identities[n], context, cap);
            let cost = joined_cost(&index);
            if cost <= available {
                available -= cost;
                *view = Some(index);
                first_index = false;
                continue;
            }
        }
        index_full = true;
        omitted += 1;
    }
    let indexed = views.iter().filter(|view| view.is_some()).count();
    let mut result = vec![output_format!(
        "{header} — {indexed} failing names indexed; bodies shown for {complete} of {} (other bodies indexed or omitted; long assertion values excerpted)",
        parsed.failures.len()
    )];
    result.extend(views.into_iter().flatten());
    if !common.is_empty() {
        result.push(common);
    }
    if omitted > 0 {
        result.push(omitted_line(omitted).into());
    }
    if omitted > 0 || complete < indexed {
        result.push(OutputText::from(PAGE_HINT));
    }
    bound_view(result.join("\n"), budget)
}

pub(crate) fn cargo_context_for_test_output(
    input: &OutputText,
    budget: usize,
) -> Option<OutputText> {
    let stripped = input.strip_ansi();
    let context = parse_cargo(&stripped).map_or_else(
        || stripped.clone(),
        |parsed| cargo_outside_test_reports(&stripped, &parsed),
    );
    verbatim_cargo_context(&context, budget.min(TEST_CARGO_CONTEXT_BYTES))
}

pub(super) fn cargo_outside_test_reports(
    input: &OutputText,
    parsed: &crate::test_summary::ParsedTestOutput,
) -> OutputText {
    input
        .lines()
        .zip(&parsed.detail_lines)
        .zip(&parsed.failure_name_lines)
        .filter_map(|((line, report), name)| {
            let test_framing = line.starts_with("test ")
                || line.starts_with("test result:")
                || line == "failures:"
                || line.starts_with("running ")
                    && (line.ends_with(" test") || line.ends_with(" tests"));
            (!report && !name && !test_framing).then_some(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn verbatim_cargo_context(input: &OutputText, budget: usize) -> Option<OutputText> {
    // A separate context ceiling keeps Cargo chatter from dominating a test
    // view. Excluded source lines are counted exactly and remain pageable.
    if input.trim().is_empty() {
        return None;
    }
    if joined_cost(input) <= budget {
        return Some(input.clone());
    }
    let lines: Vec<_> = input.lines().collect();
    if budget < 256 {
        return Some(bound_view(
            output_format!("{} Cargo lines omitted; task_output", lines.len()),
            budget,
        ));
    }
    let header = "Cargo output (verbatim):\n```text";
    let omission = |n| output_format!("{n} more Cargo output lines omitted; page with task_output");
    let reserve = joined_cost(header)
        + joined_cost("```")
        + joined_cost(PAGE_HINT)
        + joined_cost(&omission(lines.len()))
        + 8;
    let mut available = budget.saturating_sub(reserve);
    let mut selected = vec![false; lines.len()];
    // Prioritize repair text and indented context over ordinary Cargo
    // chatter. This selects whole verbatim lines; it never parses counts or
    // promotes a compiler-looking message into a diagnostic summary.
    let mut after_panic = false;
    let ranks: Vec<_> = lines
        .iter()
        .map(|line| {
            let trimmed = line.trim_start();
            let message = after_panic;
            after_panic = line.contains("panicked at ");
            let source_row = trimmed.split_once('|').is_some_and(|(number, _)| {
                !number.trim().is_empty() && number.trim().bytes().all(|byte| byte.is_ascii_digit())
            });
            if progress(line) {
                3
            } else if message
                || important_test_line(line)
                || source_row
                || [
                    "error:", "error[", "warning:", "warning[", "-->", ":::", "|", "help:", "note:",
                ]
                .iter()
                .any(|prefix| trimmed.starts_with(*prefix))
            {
                0
            } else if line.starts_with(char::is_whitespace) {
                1
            } else {
                2
            }
        })
        .collect();
    let costs: Vec<_> = lines.iter().map(|line| joined_cost(line)).collect();
    for rank in 0..4 {
        for n in 0..lines.len() {
            if ranks[n] == rank && costs[n] <= available {
                selected[n] = true;
                available -= costs[n];
            }
        }
    }
    let omitted = selected.iter().filter(|shown| !**shown).count();
    let mut result = vec![OutputText::from(header)];
    result.extend(
        lines
            .iter()
            .zip(selected)
            .filter(|(_, shown)| *shown)
            .map(|(line, _)| line.clone()),
    );
    result.push(OutputText::from("```"));
    if omitted > 0 {
        result.push(omission(omitted));
        result.push(OutputText::from(PAGE_HINT));
    }
    Some(bound_view(result.join("\n"), budget))
}

fn raw_test_context(input: &OutputText, rendered: &OutputText, budget: usize) -> OutputText {
    if budget < 256 {
        return OutputText::new();
    }
    let mut existing = HashMap::new();
    for line in rendered.lines() {
        *existing.entry(line).or_insert(0_usize) += 1;
    }
    let mut missing_lines = 0;
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    let mut after_panic = false;
    for line in input.lines() {
        let remaining = existing.entry(line.clone()).or_default();
        let present = *remaining > 0;
        *remaining = remaining.saturating_sub(1);
        missing_lines += usize::from(!present);
        let status =
            rendered.is_empty() && line.starts_with("test ") && line.ends_with(" ... FAILED");
        let priority = line.contains("panicked at ")
            || line.contains("test did not panic as expected")
            || line.trim_start().starts_with("Error:")
            || line.contains("panic message:")
            || line.contains("expected substring:")
            || line.contains("panic did not contain expected string")
            || status;
        if (priority || important_test_line(&line) || after_panic)
            && !line.trim().is_empty()
            && !present
            && seen.insert(line.clone())
        {
            rows.push((line.clone(), priority));
        }
        after_panic = line.contains("panicked at ");
    }
    if rows.is_empty() {
        return OutputText::new();
    }
    let header = "test output (verbatim excerpts):\n```text";
    let omission =
        |count| output_format!("{count} more test output lines omitted; page with task_output");
    let reserve = joined_cost(header)
        + joined_cost("```")
        + joined_cost(PAGE_HINT)
        + joined_cost(&omission(missing_lines))
        + 8;
    let mut available = budget.saturating_sub(reserve);
    let mut selected = vec![None; rows.len()];
    for priority in [true, false] {
        for (n, (line, required)) in rows.iter().enumerate() {
            if *required != priority {
                continue;
            }
            let text = failure_line_excerpt(line, VALUE_BLOCK_BYTES);
            let cost = joined_cost(&text);
            if cost <= available {
                available -= cost;
                selected[n] = Some(text);
            }
        }
    }
    let omitted = missing_lines - selected.iter().filter(|line| line.is_some()).count();
    let mut result = vec![OutputText::from(header)];
    result.extend(selected.into_iter().flatten());
    result.push(OutputText::from("```"));
    if omitted > 0 {
        result.push(omission(omitted));
    }
    result.push(OutputText::from(PAGE_HINT));
    bound_view(result.join("\n"), budget)
}

pub(crate) fn reduce_libtest(input: &OutputText, budget: usize) -> Option<OutputText> {
    let parsed = parse_cargo(input)?;
    let context_budget = if budget >= 2048 {
        (budget / 4).min(4096)
    } else {
        0
    };
    let budget = budget.saturating_sub(context_budget);
    let cargo_output = cargo_outside_test_reports(input, &parsed);
    let cargo_budget = if parsed.failures.is_empty() {
        budget.saturating_sub(512).max(budget / 2)
    } else {
        budget / 4
    };
    let cargo = verbatim_cargo_context(&cargo_output, cargo_budget.min(TEST_CARGO_CONTEXT_BYTES));
    let counts = parsed.counts;
    let mut failed_lines = Vec::new();
    let mut important = Vec::new();
    let mut summary_lines = Vec::new();
    let mut rerun = Vec::new();
    let mut cargo_errors: Vec<OutputText> = Vec::new();
    let mut in_target_failures = false;
    let mut running = Vec::new();
    let mut current_binary = None;
    let mut binary_failed = false;
    let mut failure_names = Vec::new();
    let mut in_panic_message = false;
    let mut cause_lines = Vec::new();
    let mut in_cause = false;
    let has_report_detail = parsed
        .failures
        .iter()
        .any(|failure| !failure.detail.is_empty());
    for ((line, in_detail), in_failure_name) in input
        .lines()
        .zip(&parsed.detail_lines)
        .zip(&parsed.failure_name_lines)
    {
        // The parser owns the whole test section. Keep the wave's status
        // rows for presentation; report bodies are rendered from its failures.
        let status = (line.starts_with("test ") && line.ends_with(" ... FAILED"))
            || line.starts_with("test result:")
            || line.starts_with("error: test failed, to rerun pass")
            || line.starts_with("error: doctest failed, to rerun pass")
            || line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ");
        if *in_failure_name {
            failure_names.push(line.clone());
            continue;
        }
        // Compact/truncated output can contain a panic without a named report.
        // Keep that context in the test presentation when the wave has no body
        // to render. It remains excluded from cargo accounting above.
        if *in_detail && !status && has_report_detail {
            continue;
        }
        let trimmed = line.trim_start();
        in_cause = trimmed == "Caused by:" || (in_cause && line.starts_with(char::is_whitespace));
        if in_cause {
            cause_lines.push(line.clone());
        }
        let panic_message = in_panic_message && !line.trim().is_empty();
        if line.trim().is_empty() {
            in_panic_message = false;
        } else if line.contains("panicked at ") {
            in_panic_message = true;
        }
        if trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests ") {
            if binary_failed && let Some(header) = current_binary.take() {
                running.push(header);
            }
            current_binary = Some(line.clone());
            binary_failed = false;
        }
        if line.starts_with("test ") && line.ends_with(" ... FAILED") {
            failed_lines.push(line.clone());
            binary_failed = true;
        }
        if line.starts_with("test result: FAILED") {
            summary_lines.push(line.clone());
            binary_failed = true;
        }
        if line.starts_with("error: test failed, to rerun pass")
            || line.starts_with("error: doctest failed, to rerun pass")
        {
            // Cargo-level verdicts are already retained in the verbatim
            // context. Only report-owned text needs the test control copy.
            if *in_detail {
                rerun.push(line.clone());
            }
        } else {
            in_target_failures = cargo_targets_failed(&line)
                || (in_target_failures
                    && (line.trim_start().starts_with('`') || line.trim().is_empty()));
            if in_target_failures && !line.trim().is_empty() && *in_detail {
                cargo_errors.push(line.clone());
            }
        }
        if (important_test_line(&line)
            && !progress(&line)
            && !trimmed.starts_with("Doc-tests ")
            && trimmed != "Caused by:")
            || panic_message
        {
            important.push(line.clone());
        }
    }
    if binary_failed && let Some(header) = current_binary {
        running.push(header);
    }
    let parsed_failed = parsed.failures.len();
    let summary = if let Some(counts) = counts {
        let accounting = if u64::try_from(parsed_failed).ok() == Some(counts.failed) {
            output_format!("all {} failing names shown", counts.failed)
        } else {
            output_format!(
                "parsed {parsed_failed} failing names; test result reported {} failed",
                counts.failed
            )
        };
        output_format!(
            "cargo test: {} failed, {} passed, {} ignored — {accounting}",
            counts.failed,
            counts.passed,
            counts.ignored
        )
    } else {
        output_format!(
            "cargo test: parsed {parsed_failed} failing names; failed, passed and ignored totals unknown"
        )
    };
    let mut lines = vec![summary];
    let cargo_cost = cargo.as_ref().map_or(0, |text| joined_cost(text));
    let test_budget = budget.saturating_sub(cargo_cost);
    let mut controls = lines.clone();
    controls.extend(running.clone());
    controls.extend(summary_lines.clone());
    controls.extend(rerun.clone());
    controls.extend(cargo_errors.clone());
    controls.extend(cause_lines.clone());
    controls.extend(
        important
            .iter()
            .filter(|line| line.contains("has been running for over "))
            .cloned(),
    );
    let detail_bytes: usize = parsed
        .failures
        .iter()
        .map(|failure| joined_cost(&failure.detail) + joined_cost(&failure.name))
        .sum();
    if detail_bytes > test_budget {
        let compact = compact_failures(&parsed, &controls, parsed_failed, test_budget);
        return Some(finish_libtest(
            compact,
            &cargo_output,
            cargo,
            cargo_budget,
            budget,
            input,
            context_budget,
        ));
    }

    lines.extend(running);
    lines.extend(failed_lines);
    if failure_names.is_empty() && input.lines().any(|line| line == "failures:") {
        lines.push(OutputText::from("failures:"));
    }
    for (failure_number, failure) in parsed.failures.iter().enumerate() {
        if failure.detail.is_empty() {
            continue;
        }
        let compiler_body = has_compiler_output(&failure.detail);
        let mut body_budget = FAILURE_BODY_BYTES;
        let mut in_panic_message = false;
        let mut in_cause = false;
        let mut in_diagnostic = false;
        if let Some(binary) = parsed
            .failure_binaries
            .get(failure_number)
            .and_then(Option::as_ref)
        {
            lines.push(OutputText::from(binary.clone()));
        }
        lines.push(parsed.failure_headers[failure_number].clone());
        for line in parsed.failure_details[failure_number].lines() {
            let diagnostic = failure_diagnostic_line(&line, &mut in_diagnostic);
            if line.trim().is_empty() {
                in_panic_message = false;
                continue;
            }
            let panic_message = in_panic_message;
            in_panic_message |= line.contains("panicked at ");
            in_cause = line.trim_start() == "Caused by:"
                || (in_cause && line.starts_with(char::is_whitespace));
            if important_test_line(&line)
                || diagnostic
                || in_cause
                || panic_message
                || (!compiler_body && line.len() <= body_budget)
            {
                lines.push(line.clone());
                body_budget = body_budget.saturating_sub(line.len() + 1);
            }
        }
    }
    let mut seen_lines: HashSet<OutputText> = lines.iter().cloned().collect();
    for line in &important {
        if seen_lines.insert(line.clone()) {
            lines.push(line.clone());
        }
    }
    if !failure_names.is_empty() {
        lines.push(OutputText::from("failures:"));
        lines.extend(failure_names.iter().cloned());
    }
    lines.extend(summary_lines);
    lines.extend(rerun);
    lines.extend(cargo_errors);
    if cargo.is_none() {
        let mut seen: HashSet<OutputText> = lines.iter().cloned().collect();
        for line in cause_lines {
            if seen.insert(line.clone()) {
                lines.push(line);
            }
        }
    }
    let output = lines.join("\n");
    let output = if joined_cost(&output) > test_budget {
        compact_failures(&parsed, &controls, parsed_failed, test_budget)
    } else {
        output
    };
    Some(finish_libtest(
        output,
        &cargo_output,
        cargo,
        cargo_budget,
        budget,
        input,
        context_budget,
    ))
}

fn finish_libtest(
    test: OutputText,
    cargo_output: &OutputText,
    cargo: Option<OutputText>,
    cargo_budget: usize,
    budget: usize,
    input: &OutputText,
    context_budget: usize,
) -> OutputText {
    // A small test section must not leave most of a mixed capture's budget
    // idle. Reclaim its unused reservation for verbatim Cargo text in
    // one further linear pass, rather than repeatedly shrinking/rejoining.
    let available = budget.saturating_sub(joined_cost(&test));
    let mut cargo = cargo.map(|previous| {
        if available > cargo_budget && joined_cost(cargo_output) > cargo_budget {
            verbatim_cargo_context(cargo_output, available.min(TEST_CARGO_CONTEXT_BYTES))
                .unwrap_or(previous)
        } else {
            previous
        }
    });
    let rendered = bound_view(combine_test_cargo(test.clone(), cargo.as_ref()), budget);
    let context = raw_test_context(input, &rendered, context_budget);
    let context_cost = if context.is_empty() {
        0
    } else {
        joined_cost(&context)
    };
    let available = (budget + context_budget).saturating_sub(joined_cost(&test) + context_cost);
    if let Some(previous) = cargo.as_ref()
        && available > joined_cost(previous)
        && joined_cost(cargo_output) > joined_cost(previous)
    {
        cargo = verbatim_cargo_context(cargo_output, available.min(TEST_CARGO_CONTEXT_BYTES));
    }
    let rendered = bound_view(
        combine_test_cargo(test, cargo.as_ref()),
        (budget + context_budget).saturating_sub(context_cost),
    );
    if context.is_empty() {
        rendered
    } else {
        bound_view([rendered, context].join("\n"), budget + context_budget)
    }
}

fn combine_test_cargo(test: OutputText, cargo: Option<&OutputText>) -> OutputText {
    let Some(cargo) = cargo else {
        return test;
    };
    let split = test.find('\n').unwrap_or(test.len());
    let header = test.slice(0..split);
    if split == test.len() {
        [header, cargo.clone()].join("\n")
    } else {
        [header, cargo.clone(), test.slice(split + 1..test.len())].join("\n")
    }
}
