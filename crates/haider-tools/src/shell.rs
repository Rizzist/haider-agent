//! Composer `!` escape parsing and harness-side shell builtins.
//!
//! Builtins mutate only [`ShellSession`] state and never spawn. Other escaped
//! commands become [`ProcessExec`] values which callers execute through
//! [`EffectBroker::process_exec_user`](crate::EffectBroker::process_exec_user),
//! preserving the distinct user-typed authorization source.

use crate::output_text::{JoinOutputText, OutputText};
use crate::process::ProcessExec;
use crate::{ToolError, ToolResult};
use haider_protocol::context::{
    ContextSavingsMeasurement, OutputSavings, elide_text_head_tail,
    provider_request_text_projection_bytes,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};

pub const REDACTED_ENV_VALUE: &str = "•redacted";
/// Hard first-send ceiling, including markers. Rust keeps whole selected
/// bodies and a bounded identity index; remaining identities are pageable.
pub const REDUCED_TOOL_OUTPUT_MAX_BYTES: usize = crate::ORCHESTRATION_PREVIEW_MAX_BYTES;
/// Bounded inline head/tail window guaranteed to survive semantic reduction.
/// An adapter whose selection is empty (for example a fully passing test log
/// in a summary format the reducer does not recognize) must not elide the
/// entire output behind a capture handle: output at or under this size stays
/// whole, and larger output keeps a deterministic head/tail window inline, so
/// only genuinely large output requires a paging round-trip.
pub const PROCESS_INLINE_RETENTION_BYTES: usize = 2 * 1024;

/// Deterministic, first-send-only process output reducers. The raw transcript
/// remains the artifact authority; these values are prompt-facing diet facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputAdapter {
    RustCompiler,
    Test,
    GithubJson,
    Git,
    PackageManager,
    StackTrace,
    Directory,
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReducedToolOutput {
    /// Structural provenance in `text`; generated labels have no source spans.
    pub source: crate::OutputSource,
    pub text: String,
    pub adapter: OutputAdapter,
    pub before_tokens: usize,
    pub after_tokens: usize,
    /// Provider-neutral estimate, never a model-tokenizer count.
    pub saved_tokens_estimate: usize,
    pub measurement: ContextSavingsMeasurement,
    /// Exact byte accounting paired with the estimate whenever bytes were
    /// removed or transformed for the model boundary.
    pub savings: Option<OutputSavings>,
}

/// Approximate provider token charge used by the fixture report. This is a
/// stable byte estimate, not a model-specific tokenizer invocation.
#[must_use]
pub const fn estimated_tokens(bytes: usize) -> usize {
    bytes.saturating_add(3) / 4
}

/// The shared savings estimate for one provider-bound text projection.
#[must_use]
pub fn estimated_text_tokens(text: &str) -> usize {
    estimated_tokens(provider_request_text_projection_bytes(text))
}

/// Marks a head/tail elision within the serialized provider text budget.
/// Measure the actual escaping instead of reserving six bytes for every byte
/// of ordinary output. The search retains only candidates proven to fit.
#[must_use]
pub fn mark_text_elision_with_provider_budget(
    selected: &str,
    max_bytes: usize,
    scope: &str,
    omitted_bytes_at_least: usize,
    omitted_bytes_exact: bool,
) -> haider_protocol::context::ElidedText {
    let render = |limit| {
        crate::mark_text_elision(
            selected,
            limit,
            scope,
            omitted_bytes_at_least,
            omitted_bytes_exact,
        )
    };
    let mut best = render(0);
    if provider_request_text_projection_bytes(&best.text) > max_bytes {
        // A tiny caller budget cannot hold even the disclosure marker.
        best.text.clear();
        best.savings = OutputSavings::from_provider_request_bytes(
            scope,
            provider_request_text_projection_bytes(selected).saturating_add(omitted_bytes_at_least),
            provider_request_text_projection_bytes(""),
            selected.len().saturating_add(omitted_bytes_at_least),
            omitted_bytes_exact,
        );
        best.savings.retained_head_bytes = Some(0);
        best.savings.retained_tail_bytes = Some(0);
        return best;
    }
    let mut low = 0;
    let mut high = max_bytes.saturating_sub(2);
    while low < high {
        let limit = low + (high - low).div_ceil(2);
        let candidate = render(limit);
        if provider_request_text_projection_bytes(&candidate.text) <= max_bytes {
            low = limit;
            best = candidate;
        } else {
            high = limit - 1;
        }
    }
    best
}

/// Adds a machine-readable marker for a semantic reduction. `input` is the
/// original model candidate and `selected` is the adapter-selected content.
/// The omitted byte delta is exact only when `selected` is a verbatim subset.
fn account_elision(
    input: &str,
    input_projection_bytes: usize,
    selected: &str,
    max_bytes: usize,
    scope: &str,
    omitted_bytes_exact: bool,
    split_selected: bool,
) -> haider_protocol::context::ElidedText {
    let mut savings = OutputSavings::from_provider_request_bytes(
        scope,
        input_projection_bytes,
        provider_request_text_projection_bytes(selected),
        input.len().saturating_sub(selected.len()),
        omitted_bytes_exact,
    );
    let mut result = String::new();
    for _ in 0..32 {
        let marker = elision_marker(&savings);
        let content_budget = max_bytes.saturating_sub(marker.len());
        let selected_budget = content_budget.min(selected.len());
        let head_budget = if split_selected || selected.len() > content_budget {
            selected_budget / 4
        } else {
            selected_budget
        };
        let head = utf8_prefix(selected, head_budget);
        let tail_budget = selected_budget.saturating_sub(head.len());
        let tail_start = utf8_suffix_start(selected, tail_budget);
        let tail_start = tail_start.max(head.len());
        let tail = &selected[tail_start..];
        let retained = head.len().saturating_add(tail.len());
        result.clear();
        result.push_str(head);
        result.push_str(&marker);
        result.push_str(tail);
        let mut next = OutputSavings::from_provider_request_bytes(
            scope,
            input_projection_bytes,
            provider_request_text_projection_bytes(&result),
            input.len().saturating_sub(retained),
            omitted_bytes_exact,
        );
        next.retained_head_bytes = Some(u64::try_from(head.len()).unwrap_or(u64::MAX));
        next.retained_tail_bytes = Some(u64::try_from(tail.len()).unwrap_or(u64::MAX));
        let stable = next == savings;
        savings = next;
        if stable {
            break;
        }
    }
    let marker = elision_marker(&savings);
    let content_budget = max_bytes.saturating_sub(marker.len());
    let selected_budget = content_budget.min(selected.len());
    let head_budget = if split_selected || selected.len() > content_budget {
        selected_budget / 4
    } else {
        selected_budget
    };
    let head = utf8_prefix(selected, head_budget);
    let tail_start =
        utf8_suffix_start(selected, selected_budget.saturating_sub(head.len())).max(head.len());
    let tail = &selected[tail_start..];
    result.clear();
    result.push_str(head);
    result.push_str(&marker);
    result.push_str(tail);
    haider_protocol::context::ElidedText {
        text: result,
        savings,
    }
}

fn elision_marker(savings: &OutputSavings) -> String {
    let payload = serde_json::json!({
        "haider_elision_v1": {
            "scope": savings.scope,
            "omitted_bytes": savings.omitted_bytes,
            "omitted_bytes_exact": savings.omitted_bytes_exact,
            "retained_head_bytes": savings.retained_head_bytes,
            "retained_tail_bytes": savings.retained_tail_bytes,
        }
    });
    format!("\n{}\n", payload)
}

/// Detects and reduces bounded process output without a model round trip.
/// Reapplying it to the same bytes always produces byte-identical output.
#[must_use]
pub fn reduce_tool_output(tool: &str, output: &str, failed: bool) -> ReducedToolOutput {
    reduce_tool_output_with_budget(tool, output, failed, REDUCED_TOOL_OUTPUT_MAX_BYTES)
}

/// Uses the same adapters with a caller-owned presentation budget, capped at
/// the foreground limit.
/// Foreground presenters can reserve terminal, paging and truncation metadata
/// before selecting complete Rust bodies; background digests use this path too.
#[must_use]
pub fn reduce_tool_output_with_budget(
    tool: &str,
    output: &str,
    failed: bool,
    max_bytes: usize,
) -> ReducedToolOutput {
    reduce_command_output(tool, "", output, failed, max_bytes)
}

/// Reduce shell output using the wave's output route.
/// The recorded command is display metadata and never selects presentation.
#[must_use]
pub fn reduce_command_output(
    tool: &str,
    _command: &str,
    output: &str,
    failed: bool,
    max_bytes: usize,
) -> ReducedToolOutput {
    reduce_command_output_with_source(tool, _command, output, failed, max_bytes, None)
}

/// Render a retained prefix whose complete safe-source counts were observed
/// before retention. Missing bytes remain in the same source accounting.
#[must_use]
pub fn reduce_command_output_with_source(
    tool: &str,
    _command: &str,
    output: &str,
    failed: bool,
    max_bytes: usize,
    source_totals: Option<(usize, usize)>,
) -> ReducedToolOutput {
    reduce_command_output_with_source_tail(
        tool,
        _command,
        output,
        failed,
        max_bytes,
        source_totals,
        0,
    )
}

pub(crate) fn reduce_command_output_with_source_tail(
    tool: &str,
    _command: &str,
    output: &str,
    failed: bool,
    max_bytes: usize,
    source_totals: Option<(usize, usize)>,
    generated_tail_bytes: usize,
) -> ReducedToolOutput {
    let source_totals =
        source_totals.filter(|(bytes, _)| *bytes > output.len() || generated_tail_bytes > 0);
    // Caller reservations can lower the hard ceiling, never raise it.
    let max_bytes = max_bytes.min(REDUCED_TOOL_OUTPUT_MAX_BYTES);
    // Reserve marker/envelope space after budgeting the JSON-escaped content.
    let rust_budget = max_bytes.saturating_sub((max_bytes / 2).min(512));
    let input_projection_bytes = provider_request_text_projection_bytes(output);
    let mut original = OutputText::source(output);
    if generated_tail_bytes > 0 {
        let retained = output.len().saturating_sub(generated_tail_bytes);
        for span in &mut original.spans {
            if span.range.end > retained {
                let cut = span
                    .range
                    .end
                    .saturating_sub(retained.max(span.range.start));
                span.range.end -= cut;
                span.origin.end -= cut;
            }
        }
        original.spans.retain(|span| !span.range.is_empty());
    }
    let stripped_view = original.strip_ansi();
    let stripped = stripped_view.text.clone();
    let adapter = detect_output_adapter(tool, &stripped);
    let attributed_test = (adapter == OutputAdapter::Test)
        .then(|| {
            if stripped.len() <= PROCESS_INLINE_RETENTION_BYTES
                && input_projection_bytes <= rust_budget
            {
                crate::rust_output::reduce_libtest(&stripped, rust_budget)
                    .map(OutputText::generated)
            } else {
                crate::rust_output::source_render::reduce_libtest(&stripped_view, rust_budget)
            }
        })
        .flatten();
    let unknown_test = adapter == OutputAdapter::Test && attributed_test.is_none();
    if unknown_test && input_projection_bytes <= max_bytes && source_totals.is_none() {
        let tokens = estimated_tokens(input_projection_bytes);
        let mut text = output.to_owned();
        if has_test_framing(&stripped) {
            let complete = format!("test output: totals unknown\n{output}");
            if provider_request_text_projection_bytes(&complete) <= max_bytes {
                text = complete;
            }
        }
        let after_tokens = estimated_text_tokens(&text);
        let mut source_view = OutputText::generated(String::new());
        if text.len() > output.len() {
            source_view.push_str("test output: totals unknown\n");
        }
        source_view.append(&original);
        return ReducedToolOutput {
            source: source_view.source_map(output),
            text,
            adapter,
            before_tokens: tokens,
            after_tokens,
            saved_tokens_estimate: 0,
            measurement: ContextSavingsMeasurement::ProviderRequestBytesDivFourV1,
            savings: None,
        };
    }
    let grouped = (adapter == OutputAdapter::RustCompiler
        || adapter != OutputAdapter::Test && crate::rust_output::has_grouping_cues(&stripped))
    .then(|| crate::rust_output::diagnostic_groups(&stripped, rust_budget, max_bytes))
    .flatten();
    let compact_rust = grouped.as_ref().is_some_and(|(_, compact)| *compact);
    let selection = if let Some((grouped, _)) = grouped {
        // Encoded fields and annotations are generated presentation. Only
        // structurally selected source spans may contribute omitted counts.
        OutputText::generated(grouped)
    } else {
        match adapter {
            OutputAdapter::RustCompiler => {
                // The wave can select this route for diagnostics printed by any
                // program. Retain bounded text and
                // never infer compiler counts from arguments or printed examples.
                if provider_request_text_projection_bytes(&stripped) <= rust_budget {
                    // An unclassified compiler view has no authoritative counts.
                    // Keep complete compiler context when it fits, including
                    // snippets, repeated locations, notes and help text.
                    fitting_compiler_context(&stripped_view)
                } else {
                    reduce_shell_compiler(&stripped_view, rust_budget)
                }
            }
            OutputAdapter::Test => attributed_test.unwrap_or_else(|| {
                let header = "test output: totals unknown";
                let body_budget =
                    rust_budget.saturating_sub(provider_request_text_projection_bytes(header) + 2);
                let body = crate::rust_output::source_render::verbatim_cargo_context(
                    &stripped_view,
                    body_budget,
                )
                .unwrap_or_default();
                [OutputText::from(header), body].join("\n")
            }),
            OutputAdapter::GithubJson => reduce_github_json(&stripped_view),
            OutputAdapter::Git => reduce_git_output(&stripped_view),
            OutputAdapter::PackageManager => reduce_package_output(&stripped_view),
            OutputAdapter::StackTrace => reduce_stack_trace(&stripped_view),
            OutputAdapter::Directory => reduce_directory_output(&stripped),
            OutputAdapter::Generic => {
                if stripped
                    .lines()
                    .any(|line| line.starts_with("Diff in ") && line.contains(".rs:"))
                {
                    stripped_view.clone()
                } else {
                    reduce_generic_output(&stripped_view, failed)
                }
            }
        }
    };
    let selected = selection.text.clone();
    // Inline retention floor: an empty semantic selection used to elide the
    // whole output (retained head/tail of zero) and force a paging round-trip
    // even for sub-KiB results. Output within the retention window stays whole
    // inline; larger output keeps a bounded, deterministic head/tail window.
    let retention_window = stripped.len() <= PROCESS_INLINE_RETENTION_BYTES
        && provider_request_text_projection_bytes(&stripped) <= rust_budget;
    // The small-output floor retains every original Rust line while still
    // exposing the accounting header. This additive view omits no source byte.
    let test_presentation = adapter == OutputAdapter::Test;
    let test_header = (!unknown_test && test_presentation)
        .then(|| selected.lines().next())
        .flatten()
        .filter(|line| line.starts_with("cargo test:"))
        .map(str::to_owned);
    let additive_header = retention_window && test_header.is_some();
    let mut selected_view = selection;
    let selected = if additive_header {
        let header = test_header.as_deref().unwrap_or_default();
        selected_view = OutputText::generated(format!("{header}\n"));
        selected_view.append(&stripped_view);
        selected_view.text.clone()
    } else if retention_window && !compact_rust {
        selected_view = stripped_view.clone();
        stripped.clone()
    } else {
        selected
    };
    let recognized_test =
        unknown_test || (test_presentation && selected.starts_with("cargo test:"));
    let semantic_elision =
        (selected != stripped && (!additive_header || output != stripped)).then(|| {
            if selected.trim().is_empty() && !stripped.trim().is_empty() {
                // The window is a verbatim head/tail subset, so the omitted byte
                // count is exact.
                let scope = format!(
                    "process_output_retention_window:{}",
                    output_adapter_name(adapter)
                );
                account_elision(
                    output,
                    input_projection_bytes,
                    &stripped,
                    PROCESS_INLINE_RETENTION_BYTES,
                    &scope,
                    true,
                    true,
                )
            } else {
                let scope = format!("process_output_adapter:{}", output_adapter_name(adapter));
                account_elision(
                    output,
                    input_projection_bytes,
                    &selected,
                    max_bytes,
                    &scope,
                    false,
                    false,
                )
            }
        });
    // A semantic adapter is optional: if its required marker would make the
    // model view no smaller, retain the stripped source instead. ANSI removal
    // is still marked because those bytes really were elided.
    let semantic_elision = semantic_elision.filter(|elided| {
        // Allow for the paging pointer and accounting footer that the process
        // presenter appends. A medium Rust capture stays verbatim when the
        // complete reduced view would be larger than the source.
        if recognized_test && !additive_header && max_bytes == REDUCED_TOOL_OUTPUT_MAX_BYTES {
            // A verbatim fallback is available only when its provider
            // projection fits. Small savings cannot override the hard cap.
            if input_projection_bytes > max_bytes {
                return true;
            }
            provider_request_text_projection_bytes(&elided.text).saturating_add(2048)
                < input_projection_bytes
        } else {
            compact_rust
                || recognized_test
                || output != stripped
                || elided.text.len() < stripped.len()
        }
    });
    let mut selected = if semantic_elision.is_some() || additive_header {
        selected
    } else {
        selected_view = stripped_view.clone();
        stripped.clone()
    };
    let ansi_elision =
        (semantic_elision.is_none() && output != stripped && !additive_header).then(|| {
            account_elision(
                output,
                input_projection_bytes,
                &stripped,
                max_bytes,
                "process_output_ansi_strip",
                true,
                false,
            )
        });
    let mut elided = semantic_elision
        .or(ansi_elision)
        .or_else(|| elide_text_head_tail(&selected, max_bytes, "process_output_byte_cap"));
    if recognized_test
        && !additive_header
        && output.len() <= max_bytes
        && input_projection_bytes <= max_bytes
        && max_bytes == REDUCED_TOOL_OUTPUT_MAX_BYTES
    {
        let rendered = elided
            .as_ref()
            .map_or(selected.as_str(), |elided| elided.text.as_str());
        if rendered.len().saturating_add(2048) >= output.len() {
            // This also covers ANSI-only transformations whose accounting
            // marker and paging footer would outweigh the stripped bytes.
            selected = output.to_owned();
            selected_view = original.clone();
            elided = None;
        }
    }
    // Keeping a medium test capture verbatim must not discard its aggregate
    // counts. Add the header without removing any source byte when it fits.
    if !additive_header
        && elided.is_none()
        && adapter == OutputAdapter::Test
        && let Some(header) = test_header.filter(|header| header.starts_with("cargo test:"))
        && selected.lines().next() != Some(header.as_str())
    {
        let complete = format!("{header}\n{selected}");
        if provider_request_text_projection_bytes(&complete) <= max_bytes {
            let mut with_header = OutputText::generated(format!("{header}\n"));
            with_header.append(&selected_view);
            selected_view = with_header;
            selected = complete;
        }
    }
    if (source_totals.is_some_and(|(bytes, _)| bytes > output.len()) || generated_tail_bytes > 0)
        && elided.is_none()
    {
        elided = Some(crate::mark_text_elision(
            &selected,
            max_bytes,
            "process_output_source_cap",
            0,
            true,
        ));
    }
    if elided.is_none() && provider_request_text_projection_bytes(&selected) > max_bytes {
        elided = Some(crate::mark_text_elision(
            &selected,
            max_bytes,
            "process_output_provider_byte_cap",
            0,
            true,
        ));
    }
    let mut final_source = selected_view.source_map(output);
    if elided.is_some() {
        let use_raw = selected.is_empty() && !output.is_empty()
            || adapter == OutputAdapter::Generic
                && provider_request_text_projection_bytes(&selected) > max_bytes;
        if use_raw {
            selected_view = original.clone();
        }
        let scope = elided.as_ref().map_or("process_output_byte_cap", |value| {
            value.savings.scope.as_str()
        });
        let mut mapped = selected_view.source_map(output);
        if let Some((bytes, lines)) = source_totals {
            mapped.bytes = bytes;
            mapped.lines = lines;
        }
        let budget = if selected.is_empty() {
            max_bytes.min(PROCESS_INLINE_RETENTION_BYTES)
        } else {
            max_bytes
        };
        let mut exact = mapped.cap(&selected_view, budget, scope, use_raw || selected == output);
        final_source = mapped.after_cap(selected_view.len(), &exact);
        let mut costs = OutputSavings::from_provider_request_bytes(
            scope,
            input_projection_bytes,
            provider_request_text_projection_bytes(&exact.text),
            exact.savings.omitted_bytes as usize,
            true,
        );
        costs.retained_head_bytes = exact.savings.retained_head_bytes;
        costs.retained_tail_bytes = exact.savings.retained_tail_bytes;
        exact.savings = costs;
        elided = Some(exact);
    }
    let mut reduced = elided
        .as_ref()
        .map_or_else(|| selected.clone(), |elided| elided.text.clone());
    if adapter == OutputAdapter::RustCompiler
        && !compact_rust
        && source_totals.is_none()
        && input_projection_bytes <= max_bytes
        && provider_request_text_projection_bytes(&reduced) > input_projection_bytes
    {
        reduced = output.to_owned();
        final_source = original.source_map(output);
        elided = None;
    }
    let before_tokens = estimated_tokens(input_projection_bytes);
    let after_tokens = estimated_text_tokens(&reduced);
    ReducedToolOutput {
        source: final_source,
        text: reduced.clone(),
        adapter,
        before_tokens,
        after_tokens,
        saved_tokens_estimate: before_tokens.saturating_sub(after_tokens),
        measurement: ContextSavingsMeasurement::ProviderRequestBytesDivFourV1,
        savings: elided.map(|elided| elided.savings),
    }
}

const fn output_adapter_name(adapter: OutputAdapter) -> &'static str {
    match adapter {
        OutputAdapter::RustCompiler => "rust_compiler",
        OutputAdapter::Test => "test",
        OutputAdapter::GithubJson => "github_json",
        OutputAdapter::Git => "git",
        OutputAdapter::PackageManager => "package_manager",
        OutputAdapter::StackTrace => "stack_trace",
        OutputAdapter::Directory => "directory",
        OutputAdapter::Generic => "generic",
    }
}

// This only labels already selected test output; it never selects a route.
pub(crate) fn has_test_framing(output: &str) -> bool {
    output.lines().any(|line| {
        line.starts_with("running ") && (line.ends_with(" test") || line.ends_with(" tests"))
                || line.starts_with("Doc-tests ")
                || line.starts_with("   Doc-tests ")
                || line.starts_with("test result:")
                // Output-only callers cannot know custom target paths. A
                // Cargo runner banner is framing, independent of its path.
                || line.strip_prefix("     Running ").or_else(|| line.strip_prefix("Running "))
                    .is_some_and(|runner| !runner.starts_with('`'))
                || (line.starts_with("Starting ") || line.starts_with("    Starting "))
                    && (line.contains(" tests across ") || line.contains(" test across "))
    })
}

fn detect_output_adapter(tool: &str, output: &str) -> OutputAdapter {
    // test_run is typed. Every shell command follows the wave's output route,
    // including output that contains both compiler diagnostics and test text.
    if tool == "test_run" {
        return OutputAdapter::Test;
    }
    let lower = output.to_ascii_lowercase();
    if lower.contains("error[")
        || lower.contains("could not compile")
        || (lower.contains("error:") && output.contains(" --> "))
    {
        OutputAdapter::RustCompiler
    } else if lower.contains("test result:")
        || lower.contains("failures:")
        || lower.lines().any(|line| line.ends_with(" ... ok"))
    {
        OutputAdapter::Test
    } else if (tool == "process_exec" || tool == "gh")
        && (lower.contains("\"node_id\"")
            || lower.contains("\"avatar_url\"")
            || (lower.contains("\"title\"") && lower.contains("\"url\"")))
    {
        OutputAdapter::GithubJson
    } else if output.contains("diff --git ")
        || output.lines().any(|line| line.starts_with("commit "))
    {
        OutputAdapter::Git
    } else if lower.contains("downloading ")
        || lower.contains("npm warn")
        || lower.contains("collecting ")
        || lower.contains("gradle") && lower.contains("build failed")
    {
        OutputAdapter::PackageManager
    } else if lower.contains("caused by:")
        || output
            .lines()
            .filter(|line| is_stack_frame(line))
            .take(3)
            .count()
            >= 3
    {
        OutputAdapter::StackTrace
    } else if output.lines().count() >= 40
        && output.lines().filter(|line| looks_like_path(line)).count() * 4
            >= output.lines().count() * 3
    {
        OutputAdapter::Directory
    } else {
        OutputAdapter::Generic
    }
}

// Shell commands use the wave's diagnostic selection without
// generating counts. Keeping this selection also preserves a later real
// diagnostic when an earlier test printed many example diagnostics.
fn fitting_compiler_context(input: &OutputText) -> OutputText {
    let preamble_bytes: usize = input
        .split_inclusive('\n')
        .take_while(|line| crate::rust_output::progress(line))
        .map(str::len)
        .sum();
    let context = &input[preamble_bytes..];
    if context.is_empty() {
        input.clone()
    } else {
        input.part(context)
    }
}

// Select source lines only. Shell output can contain compiler examples, so
// neither diagnostic counts nor test totals are inferred on this route.
fn reduce_shell_compiler(input: &OutputText, budget: usize) -> OutputText {
    let lines: Vec<_> = input.lines().collect();
    let mut keep = vec![false; lines.len()];
    let costs: Vec<_> = lines
        .iter()
        .map(|line| provider_request_text_projection_bytes(line) + 1)
        .collect();
    let footer = format!(
        "{} more compiler output lines omitted; page with task_output\n{}\n",
        lines.len(),
        crate::rust_output::PAGE_HINT
    );
    let mut remaining = budget.saturating_sub(provider_request_text_projection_bytes(&footer));
    // A diagnostic and its locations form one selection unit. Secondary
    // spans, panic locations and long-running-test notices are source text,
    // independent of any interpretation of the command or test ownership.
    let anchor = |line: &str| {
        let line = line.trim_start();
        line.starts_with("error[")
            || line.starts_with("error:")
            || line.starts_with("warning[")
            || line.starts_with("warning:")
            || line.starts_with("thread '")
            || line.contains("has been running for over")
    };
    if !lines.iter().any(|line| anchor(line)) {
        return input.clone();
    }
    let mut units = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !anchor(line) {
            continue;
        }
        let mut unit = vec![index];
        if line.trim_start().starts_with("thread '")
            && index + 1 < lines.len()
            && costs[index + 1] <= 512
            && !lines[index + 1].trim().is_empty()
        {
            unit.push(index + 1);
        }
        let mut source_context = false;
        let mut end = lines.len();
        for (next, line) in lines.iter().enumerate().skip(index + 1) {
            if anchor(line) {
                end = next;
                break;
            }
            let trimmed = line.trim_start();
            source_context |= line.contains('|') && line.contains('^')
                || trimmed.starts_with("help:")
                || trimmed.starts_with("= note:");
            if trimmed.starts_with("-->") || trimmed.starts_with(":::") {
                unit.push(next);
            }
        }
        unit.dedup();
        units.push((unit, source_context, index..end));
    }
    // Select units with source repair context first. This keeps a later
    // diagnostic visible when earlier output contains many bare examples,
    // without declaring which lines came from a compiler or a test.
    for contextual in [true, false] {
        for (unit, source_context, _) in &units {
            if *source_context != contextual {
                continue;
            }
            let cost: usize = unit.iter().filter(|&&n| !keep[n]).map(|&n| costs[n]).sum();
            if cost <= remaining {
                for &n in unit {
                    keep[n] = true;
                }
                remaining -= cost;
            }
        }
    }
    // Repair context has priority over ordinary output. Keep complete lines;
    // never synthesize compiler summaries or rewrite a source location.
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let repair = trimmed.starts_with("-->")
            || trimmed.starts_with(":::")
            || trimmed.starts_with("help:")
            || trimmed.starts_with("note:")
            || trimmed.starts_with("= ")
            || trimmed.contains('|')
            || trimmed.starts_with("Caused by:")
            || trimmed.contains("process didn't exit")
            || trimmed.starts_with("test ") && trimmed.ends_with(" ... FAILED")
            || trimmed.starts_with("Couldn't compile the test.");
        if repair && !keep[index] && costs[index] <= remaining {
            keep[index] = true;
            remaining -= costs[index];
        }
    }
    // A real location/caret connects its preceding continuation across blank
    // rows. Add that whole context after every fitting identity and repair row.
    for (unit, contextual, range) in &units {
        if !*contextual || !unit.iter().all(|&n| keep[n]) {
            continue;
        }
        let missing = range
            .clone()
            .filter(|&n| !keep[n] && !lines[n].trim().is_empty())
            .collect::<Vec<_>>();
        let cost = missing.iter().map(|&n| costs[n]).sum::<usize>();
        if cost <= remaining {
            for n in missing {
                keep[n] = true;
            }
            remaining -= cost;
        }
    }
    // Keep continuations in diagnostic and panic blocks before considering
    // unrelated output. Blank lines delimit these source blocks; no test
    // section boundary or owner is inferred here.
    for compiler_context in [true, false] {
        let mut in_context = false;
        for index in 0..lines.len() {
            let line = lines[index].trim_start();
            if anchor(line) {
                let diagnostic = line.starts_with("error") || line.starts_with("warning");
                in_context = compiler_context == diagnostic;
            } else if line.is_empty() {
                in_context = false;
            }
            if in_context && !keep[index] && costs[index] <= remaining {
                keep[index] = true;
                remaining -= costs[index];
            }
        }
    }
    let omitted = keep.iter().filter(|&&kept| !kept).count();
    let mut selected = lines
        .iter()
        .zip(keep)
        .filter_map(|(line, keep)| keep.then_some(line.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    if !selected.is_empty() {
        selected.newline();
    }
    if omitted > 0 {
        selected.push_str(&format!(
            "{omitted} more compiler output lines omitted; page with task_output\n{}\n",
            crate::rust_output::PAGE_HINT
        ));
    }
    selected
}

pub(crate) fn strip_ansi(input: &str) -> String {
    if !input.as_bytes().contains(&b'\x1b') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            output.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        match bytes.get(index).copied() {
            Some(b'[') => {
                index += 1;
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            Some(b']') => {
                index += 1;
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if byte == 0x07 || (byte == 0x1b && bytes.get(index).copied() == Some(b'\\')) {
                        index += usize::from(byte == 0x1b);
                        break;
                    }
                }
            }
            Some(_) => index += 1,
            None => {}
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn reduce_github_json(input: &OutputText) -> OutputText {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(input) else {
        return reduce_generic_output(input, false);
    };
    let rows = match value {
        serde_json::Value::Array(rows) => rows,
        row @ serde_json::Value::Object(_) => vec![row],
        _ => return reduce_generic_output(input, false),
    };
    let mut output = vec!["id\tnumber\ttitle\tstate\tauthor\turl".to_owned()];
    for row in rows {
        let serde_json::Value::Object(row) = row else {
            continue;
        };
        let field = |name: &str| row.get(name).map(json_scalar).unwrap_or_default();
        let author = row
            .get("author")
            .or_else(|| row.get("user"))
            .and_then(|value| match value {
                serde_json::Value::Object(author) => author
                    .get("login")
                    .or_else(|| author.get("name"))
                    .map(json_scalar),
                _ => Some(json_scalar(value)),
            })
            .unwrap_or_default();
        output.push(format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            field("id"),
            field("number"),
            field("title"),
            field("state"),
            author,
            row.get("url")
                .or_else(|| row.get("html_url"))
                .map(json_scalar)
                .unwrap_or_default(),
        ));
    }
    OutputText::generated(output.join("\n") + "\n")
}

fn json_scalar(value: &serde_json::Value) -> String {
    let scalar = match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        _ => String::new(),
    };
    scalar.replace(['\t', '\r', '\n'], " ")
}

fn reduce_git_output(input: &OutputText) -> OutputText {
    if !input.contains("diff --git ") && input.lines().any(|line| line.starts_with("commit ")) {
        let mut kept = Vec::new();
        for line in input.lines() {
            let trimmed = line.trim_start();
            if line.starts_with("commit ")
                || line.starts_with("Author:")
                || (!line.is_empty()
                    && line.starts_with("    ")
                    && !trimmed.starts_with("Signed-off-by:"))
            {
                kept.push(line.clone());
            }
        }
        return collapse_repeated_lines(&kept);
    }
    let lines = input.lines().collect::<Vec<_>>();
    let mut keep = vec![false; lines.len()];
    let mut capped_files = 0usize;
    let mut starts = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.starts_with("diff --git ").then_some(index))
        .collect::<Vec<_>>();
    if starts.first().copied() != Some(0) {
        starts.insert(0, 0);
    }
    starts.push(lines.len());
    for bounds in starts.windows(2) {
        let file_start = bounds[0];
        let file_end = bounds[1];
        for index in file_start..file_end {
            let line = &lines[index];
            if line.starts_with("diff --git ")
                || line.starts_with("commit ")
                || line.starts_with("@@")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
            {
                keep[index] = true;
            }
        }
        let changed = (file_start..file_end)
            .filter(|index| {
                let line = &lines[*index];
                (line.starts_with('+') && !line.starts_with("+++"))
                    || (line.starts_with('-') && !line.starts_with("---"))
            })
            .collect::<Vec<_>>();
        let selected = if changed.len() > 200 {
            capped_files = capped_files.saturating_add(1);
            changed
                .iter()
                .take(50)
                .chain(changed.iter().rev().take(150))
                .copied()
                .collect::<Vec<_>>()
        } else {
            changed
        };
        for index in selected {
            let context_start = index.saturating_sub(3).max(file_start);
            let context_end = index.saturating_add(3).min(file_end.saturating_sub(1));
            keep[context_start..=context_end].fill(true);
        }
    }
    let mut output = lines
        .iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(line, _)| line.clone())
        .collect::<Vec<_>>();
    if capped_files > 0 {
        output.push(OutputText::generated(format!(
            "[… diff changes capped after 200 lines in {capped_files} file(s) …]"
        )));
    }
    join_output_lines(output)
}

fn reduce_package_output(input: &OutputText) -> OutputText {
    let mut kept = Vec::new();
    let mut error_tail = 0usize;
    for line in input.lines() {
        let lower = line.to_ascii_lowercase();
        let error =
            lower.contains("error") || lower.contains("failed") || lower.contains("failure");
        let warning =
            lower.contains("warning") || lower.split_ascii_whitespace().any(|word| word == "warn");
        let warning_with_anchor = warning && (line.contains(':') || lower.contains(" at "));
        if error || warning_with_anchor {
            kept.push(line.clone());
            error_tail = usize::from(error) * 8;
            continue;
        }
        if error_tail > 0
            && !lower.contains("downloading")
            && !lower.contains("progress")
            && !line.trim().is_empty()
        {
            kept.push(line.clone());
            error_tail = error_tail.saturating_sub(1);
        }
    }
    collapse_repeated_lines(&kept)
}

fn reduce_stack_trace(input: &OutputText) -> OutputText {
    let lines = input.lines().collect::<Vec<_>>();
    let frames = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| is_stack_frame(line).then_some(index))
        .collect::<Vec<_>>();
    let mut keep = vec![false; lines.len()];
    let mut cause_continuation = false;
    for (index, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("caused by:") {
            cause_continuation = true;
            keep[index] = true;
        } else if line.trim().is_empty() || is_stack_frame(line) {
            cause_continuation = false;
        } else if cause_continuation {
            keep[index] = true;
        }
        if lower.contains("exception") || lower.contains("error") {
            keep[index] = true;
        }
    }
    if frames.len() <= 12 {
        for index in frames {
            keep[index] = true;
        }
    } else {
        for index in frames.iter().take(4).chain(frames.iter().rev().take(8)) {
            keep[*index] = true;
        }
    }
    let kept = lines
        .into_iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(line, _)| line.clone())
        .collect();
    join_output_lines(kept)
}

fn is_stack_frame(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("at ")
        || trimmed.starts_with("File \"")
        || trimmed
            .split_once(':')
            .is_some_and(|(prefix, _)| prefix.trim().chars().all(|value| value.is_ascii_digit()))
}

fn reduce_directory_output(input: &str) -> OutputText {
    let mut extensions = HashMap::<String, usize>::new();
    let mut vendor = HashMap::<String, usize>::new();
    let mut directories = BTreeMap::<String, Vec<String>>::new();
    for line in input.lines() {
        let normalized = line.replace('\\', "/");
        let lower = normalized.to_ascii_lowercase();
        if let Some(name) = ["node_modules", "target", "vendor", ".venv"]
            .into_iter()
            .find(|name| lower.split(['/', '\\']).any(|part| part == *name))
        {
            *vendor.entry(name.to_owned()).or_insert(0) += 1;
            continue;
        }
        let extension = Path::new(&normalized)
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("[none]")
            .to_ascii_lowercase();
        *extensions.entry(extension).or_insert(0) += 1;
        let (directory, name) = normalized
            .rsplit_once('/')
            .map_or((".", normalized.as_str()), |(directory, name)| {
                (directory, name)
            });
        directories
            .entry(directory.to_owned())
            .or_default()
            .push(name.to_owned());
    }
    let mut first = Vec::new();
    for (directory, mut entries) in directories {
        entries.sort();
        entries.dedup();
        first.push(format!("{directory}/ ({})", entries.len()));
        first.extend(entries.iter().take(8).map(|name| format!("  {name}")));
        if entries.len() > 8 {
            first.push(format!("  [… {} more …]", entries.len().saturating_sub(8)));
        }
    }
    first.push("-- counts --".to_owned());
    let mut counts = extensions.into_iter().collect::<Vec<_>>();
    counts.sort_by(|left, right| left.0.cmp(&right.0));
    first.extend(
        counts
            .into_iter()
            .map(|(extension, count)| format!(".{extension}: {count}")),
    );
    let mut vendor = vendor.into_iter().collect::<Vec<_>>();
    vendor.sort_by(|left, right| left.0.cmp(&right.0));
    first.extend(
        vendor
            .into_iter()
            .map(|(name, count)| format!("{name}/: {count} paths collapsed")),
    );
    OutputText::generated(first.join("\n") + "\n")
}

fn utf8_prefix(input: &str, max_bytes: usize) -> &str {
    let mut end = input.len().min(max_bytes);
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn utf8_suffix_start(input: &str, max_bytes: usize) -> usize {
    let mut start = input.len().saturating_sub(max_bytes);
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn looks_like_path(line: &str) -> bool {
    line.matches(':').count() < 2
        && !line.contains(char::is_whitespace)
        && (line.contains('/') || Path::new(line).extension().is_some())
}

fn reduce_generic_output(input: &OutputText, failed: bool) -> OutputText {
    let mut offset = 0;
    let lines = input
        .split_inclusive('\n')
        .map(|line| {
            let value = input.slice(offset..offset + line.len());
            offset += line.len();
            value
        })
        .collect::<Vec<_>>();
    if !failed || lines.len() <= 20 {
        return collapse_source_lines(&lines);
    }
    let split = lines.len().saturating_sub(20);
    let mut reduced = collapse_source_lines(&lines[..split]);
    if !reduced.is_empty() && !reduced.ends_with('\n') {
        reduced.push('\n');
    }
    reduced.push_str("-- failure tail (verbatim) --\n");
    for line in &lines[split..] {
        reduced.append(line);
    }
    reduced
}

fn collapse_source_lines(lines: &[OutputText]) -> OutputText {
    let mut result = OutputText::new();
    let mut index = 0;
    while index < lines.len() {
        let mut end = index + 1;
        while end < lines.len() && lines[end] == lines[index] {
            end += 1;
        }
        let row = &lines[index];
        if end - index > 1 {
            let ending = if row.ends_with("\r\n") {
                2
            } else {
                usize::from(row.ends_with('\n'))
            };
            result.append(&row.slice(0..row.len() - ending));
            result.repeat_annotation(&lines[index..end]);
            result.append(&row.slice(row.len() - ending..row.len()));
        } else {
            result.append(row);
        }
        index = end;
    }
    result
}

fn collapse_repeated_lines(lines: &[OutputText]) -> OutputText {
    let mut output = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let mut end = index + 1;
        while end < lines.len() && lines[end] == lines[index] {
            end += 1;
        }
        let mut row = lines[index].clone();
        if end - index > 1 {
            row.repeat_annotation(&lines[index..end]);
        }
        output.push(row);
        index = end;
    }
    join_output_lines(output)
}

fn join_output_lines(lines: Vec<OutputText>) -> OutputText {
    let mut output = lines.join("\n");
    if !lines.is_empty() {
        output.newline();
    }
    output
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerSubmission {
    Message(String),
    Builtin(BuiltinResult),
    UserProcess(UserProcessExec),
}

/// A process command carrying unforgeable direct-composer provenance.
///
/// Public callers may receive this value from [`ShellSession::submit`], but
/// cannot construct one or turn a model-created [`ProcessExec`] into one.
///
/// ```compile_fail
/// use haider_tools::{ProcessExec, UserProcessExec};
///
/// let forged = UserProcessExec {
///     operation: ProcessExec::new("model-call", "echo forged"),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProcessExec {
    operation: ProcessExec,
    provenance: UserTypedProvenance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UserTypedProvenance(());

impl UserProcessExec {
    fn new(operation: ProcessExec) -> Self {
        Self {
            operation,
            provenance: UserTypedProvenance(()),
        }
    }

    pub(crate) fn operation(&self) -> &ProcessExec {
        &self.operation
    }

    pub(crate) fn provenance(&self) -> UserTypedProvenance {
        self.provenance
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinResult {
    ChangedDirectory { cwd: PathBuf },
    Environment { entries: Vec<EnvViewEntry> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvViewEntry {
    pub name: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ShellSession {
    workspace_root: PathBuf,
    cwd: PathBuf,
    env_allowlist: Vec<String>,
    next_call: u64,
}

impl ShellSession {
    pub fn new(workspace_root: impl AsRef<Path>, env_allowlist: Vec<String>) -> ToolResult<Self> {
        let requested = workspace_root.as_ref();
        let workspace_root = std::fs::canonicalize(requested)
            .map_err(|error| ToolError::io("canonicalize shell workspace", requested, error))?;
        if !workspace_root.is_dir() {
            return Err(ToolError::invalid_argument(format!(
                "shell workspace is not a directory: {}",
                workspace_root.display()
            )));
        }
        let mut env_allowlist = env_allowlist;
        env_allowlist.sort();
        env_allowlist.dedup();
        if env_allowlist.iter().any(|name| name.is_empty()) {
            return Err(ToolError::invalid_argument(
                "shell env_allowlist names must not be empty",
            ));
        }
        Ok(Self {
            cwd: workspace_root.clone(),
            workspace_root,
            env_allowlist,
            next_call: 0,
        })
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Prepares one daemon-received user command without trimming or
    /// re-quoting its shell program. The caller-provided id becomes the
    /// process call id, which binds output/item receipts to the durable RPC
    /// command id. An optional cwd is workspace-relative and applies only to
    /// this invocation; it does not mutate shell or session state.
    pub fn prepare_user_process(
        &self,
        call_id: impl Into<String>,
        command: impl Into<String>,
        cwd: Option<&Path>,
    ) -> ToolResult<UserProcessExec> {
        let call_id = call_id.into();
        let command = command.into();
        if call_id.trim().is_empty() {
            return Err(ToolError::invalid_argument(
                "direct shell command id must not be empty",
            ));
        }
        if command.trim().is_empty() {
            return Err(ToolError::invalid_argument(
                "direct shell command must not be empty",
            ));
        }
        let cwd = match cwd {
            Some(cwd) => {
                if cwd.as_os_str().is_empty() || cwd.is_absolute() {
                    return Err(ToolError::invalid_argument(
                        "direct shell cwd must be a non-empty workspace-relative path",
                    ));
                }
                self.workspace_root.join(cwd)
            }
            None => self.cwd.clone(),
        };
        Ok(UserProcessExec::new(
            ProcessExec::new(call_id, command)
                .with_cwd(cwd)
                .with_env_allowlist(self.env_allowlist.clone()),
        ))
    }

    pub fn submit(&mut self, text: impl Into<String>) -> ToolResult<ComposerSubmission> {
        let text = text.into();
        let Some(escaped) = text.strip_prefix('!') else {
            return Ok(ComposerSubmission::Message(text));
        };
        let command = escaped.trim();
        if command.is_empty() {
            return Err(ToolError::invalid_argument(
                "shell escape requires a command after `!`",
            ));
        }
        if command == "cd" {
            return self.change_directory_to(self.workspace_root.clone(), ".");
        }
        if let Some(path) = command.strip_prefix("cd ") {
            return self.change_directory(path.trim());
        }
        if command == "env-view" {
            return Ok(ComposerSubmission::Builtin(BuiltinResult::Environment {
                entries: self
                    .env_allowlist
                    .iter()
                    .map(|name| EnvViewEntry {
                        name: name.clone(),
                        value: display_env_value(name, env::var(name).ok()),
                    })
                    .collect(),
            }));
        }

        self.next_call += 1;
        Ok(ComposerSubmission::UserProcess(UserProcessExec::new(
            ProcessExec::new(format!("shell-{}", self.next_call), command)
                .with_cwd(self.cwd.clone())
                .with_env_allowlist(self.env_allowlist.clone()),
        )))
    }

    fn change_directory(&mut self, path: &str) -> ToolResult<ComposerSubmission> {
        let path_buf = PathBuf::from(path);
        let requested = if path_buf.is_absolute() {
            path_buf
        } else {
            self.cwd.join(path_buf)
        };
        self.change_directory_to(requested, path)
    }

    fn change_directory_to(
        &mut self,
        requested: PathBuf,
        display_path: &str,
    ) -> ToolResult<ComposerSubmission> {
        let resolved = std::fs::canonicalize(&requested)
            .map_err(|error| ToolError::io("change shell directory", &requested, error))?;
        if !resolved.starts_with(&self.workspace_root) {
            return Err(ToolError::WorkspaceBoundary {
                workspace_root: self.workspace_root.clone(),
                requested_path: PathBuf::from(display_path),
                resolved_path: Some(resolved),
            });
        }
        if !resolved.is_dir() {
            return Err(ToolError::invalid_argument(format!(
                "shell cwd is not a directory: {}",
                resolved.display()
            )));
        }
        self.cwd = resolved.clone();
        Ok(ComposerSubmission::Builtin(
            BuiltinResult::ChangedDirectory { cwd: resolved },
        ))
    }
}

fn is_secret_env_name(name: &str) -> bool {
    const KNOWN_SECRET_NAMES: &[&str] = &[
        "PGPASSWORD",
        "MYSQL_PWD",
        "AWS_SECRET_ACCESS_KEY",
        "GITHUB_TOKEN",
        "NPM_TOKEN",
    ];
    const SECRET_SUBSTRINGS: &[&str] = &["PASSWORD", "PASSWD", "PWD", "PASSPHRASE"];
    const SECRET_WORDS: &[&str] = &[
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "CREDENTIALS",
        "BEARER",
    ];
    let uppercase = name.to_ascii_uppercase();
    KNOWN_SECRET_NAMES.contains(&uppercase.as_str())
        || SECRET_SUBSTRINGS
            .iter()
            .any(|secret| uppercase.contains(secret))
        || uppercase
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|word| SECRET_WORDS.contains(&word))
}

fn display_env_value(name: &str, value: Option<String>) -> Option<String> {
    value.map(|value| {
        if is_secret_env_name(name) {
            REDACTED_ENV_VALUE.to_owned()
        } else {
            value
        }
    })
}

#[cfg(test)]
#[path = "shell_output_route_tests.rs"]
mod shell_output_route_tests;
