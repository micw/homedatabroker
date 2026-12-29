# Rust style

- Stable Rust, edition 2024, standard rustfmt and warning-free Clippy. Inherit workspace lints in each crate. Keep Cargo.lock versioned.
- Use English and idiomatic Rust names. External YAML fields use camelCase unless explicitly renamed. Document invariants and decisions rather than restating the code.
- Prefer concrete types and small interfaces. Keep generated code simple; avoid abstractions for hypothetical backends. Justify direct dependencies, especially runtime dependencies, and disclose native or licensing implications.
- No unsafe code in project crates. External data and recoverable failures must not panic. Prefer typed errors with useful context, never raw credential values. Avoid unbounded resource growth.
