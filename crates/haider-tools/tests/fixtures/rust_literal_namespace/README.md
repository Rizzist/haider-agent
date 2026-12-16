These are byte-preserved captures and paired inputs from Astra r4's final probe
(f062a3cc11ce7df2aa6641ddf05a1f76556fece916b139f1cfd9ba42c7597020).

The must_use and compile_error message captures use stable rustc. The proc_note
and proc_help captures use a proc-macro diagnostic fixture with RUSTC_BOOTSTRAP=1.
The alias inputs are paired mixtures of human and structured diagnostics, with
progress padding to equalize their lengths. They are structured-interface test
inputs, rather than complete captures from one compiler invocation.

The committed test regenerates fresh real compiler captures too. Source, package,
target, applicability, and unusual child level/code fixtures are explicitly
constructed in the test; they do not claim that ordinary Rust metadata contains
those values.
