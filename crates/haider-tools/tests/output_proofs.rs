//! Default samples and opt-in heavy proofs share captures and parsed summaries.
#![allow(clippy::expect_used)]
use haider_tools::{
    OutputAdapter, OutputSegment, OutputSource, RenderedOutput, TestRunRenderContext,
    TestRunSummary, reduce_command_output, render_test_run_output_with_segments,
    summarize_test_output, task_completion_digest_with_segments,
};
#[cfg(test)]
#[path = "output_proofs/rust_output_framing_tests.rs"]
mod rust_output_framing_tests;
#[path = "../src/output_source_test_support.rs"]
mod source_counts;
#[path = "support/subset_wave.rs"]
mod subset_wave;
#[cfg(test)]
#[path = "output_proofs/subset_wave_differential_tests.rs"]
mod subset_wave_differential_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_ambiguity_tests.rs"]
mod test_output_ambiguity_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_ambiguity_view_tests.rs"]
mod test_output_ambiguity_view_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_compiler_ambiguity_tests.rs"]
mod test_output_compiler_ambiguity_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_focused_framing_tests.rs"]
mod test_output_focused_framing_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_libtest_section_tests.rs"]
mod test_output_libtest_section_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_sibling_value_tests.rs"]
mod test_output_sibling_value_tests;
#[cfg(test)]
#[path = "output_proofs/test_output_unclosed_value_tests.rs"]
mod test_output_unclosed_value_tests;

#[cfg(test)]
#[path = "support/rust_output_budget.rs"]
mod budget;
#[cfg(test)]
#[path = "output_proofs/output_source_counts.rs"]
mod output_source_counts;

#[cfg(test)]
#[path = "output_proofs/output_source_collisions.rs"]
mod output_source_collisions;
