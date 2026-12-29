# 0002 — Declare a configuration once, retain its source

**Decision for the first slice.** Keep the [migration contract](0001-migration.md). Use a root Cargo package and two internal workspace members: `hdb-config` (typed decoding, diagnostics and YAML input) and `hdb-config-derive` (compile-time generation only). Neither knows HomeDataBroker types. Only the application understands sections, includes and the source/output type registry. This is not a public plugin ABI.

## Developer contract

```rust
#[derive(Config)]
struct DummyMetric {
    #[config(non_empty)]
    id: String,
    unit: Option<String>,
    #[config(default = 0.0)]
    min_value: f64,
    #[config(default = 10000.0)]
    max_value: f64,
}
```

Named fields are required by default, use lower camel case externally (`minValue`), and allow `#[config(rename = "...")]`. `Option<T>` accepts absence. Defaults are typed Rust expressions used only for absent keys. Nonempty strings and lists reject explicit emptiness. Unknown attributes, duplicate external names and incompatible declarations must fail at compile time. Use native named structs; enums and additional constraints can follow when a real component needs them. Keep documentation/schema generation possible, not implemented yet.

A derive expands to ordinary typed field reads and assembly, not its own parser. The library owns missing/duplicate/unknown handling, external paths, type conversions and diagnostics. Attempt every independent field and list element before construction. Failed conversions never become default values or trigger a second missing-field error. No usable plan escapes if any error occurred. Input errors identify the original file, 1-based line and column and external path (`sources[0].metrics[1].minValue`); highlight an unknown key, a bad value or the parent of an absent field. Never dump raw input, parser snippets, credential values or the plan. Syntax errors may stop the affected file. Bound input size, nesting, include expansion and diagnostic count.

## Alternatives and costs

- **Saphyr-parser 0.5** (MIT OR Apache-2.0) gives ordered events, marks and original scalar text. Build a small marked tree, not a string-keyed root map: repeated sections and exact positions matter. Resolve ordinary anchors/aliases with bounded expansion. No YAML emitter, custom YAML grammar or conversion through JSON. Revisit for new scalar kinds. No public backend-specific attributes.
- Serde derives are mature, but typed binding alone does not preserve spans for subsequent multiple independent failures. Avoid a parallel schema and avoid implementing a complete Serde deserializer. A builder duplicates names/types; `macro_rules!` requires declaring the struct in a private DSL. A derive instead keeps ordinary Rust fields and compiler checking. Its additional crate and build-time parsing/code generation (`syn`, `quote`, `proc-macro2`, MIT OR Apache-2.0) are justified by the shared contract. No native libraries needed. Keep macros small and test invalid declarations, not just generated successes.

## Acceptance: `homedatabroker validate --config FILE`

- Offline, no application startup, no credential output. Exit 0 for valid input with counts, 1 for invalid input, 2 for usage. Only one YAML mapping document per file. Neither section mandatory. Process repeated `sources`/`outputs` and relative `includes` in order. Resolve relative to the file containing each include. Detect cycles on the active path, not previously visited files. Preserve included-file locations.
- Read scalar `type` and `id` even on disabled entries. `enabled` defaults to true; explicit lowercase `false` skips unknown types and payload validation. Reject invalid activation flags rather than silently disabling. Reject duplicate active IDs per namespace and duplicate fields, not repeated root sections. Active unsupported types fail explicitly.
- `dummy`: nonempty ID, six-field Spring cron preserved as a nonempty string, nonempty metrics of the shape above. `console`: nonempty ID and nonempty metrics with required nonempty `source`. Reject unknown fields and empty required values (including present-but-empty violations ignored by Java). Bind explicit finite decimal bounds as numbers, including zero and negatives, despite missing primitive-double conversion in the old binder. No scheduling, range relationship, reference lookup, network, schema export or hot reload. Structural success is not a claim of runtime readiness.
- Verify with independent CLI fixtures (including multiple simultaneous failures and redaction), typed default and alias tests, macro compile failures, Clippy and locked workspace tests. Do not copy the throwaway comparison or depend on a sibling checkout.
