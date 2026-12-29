# 0001 — Replace Java incrementally, keep the configuration contract

Accepted by the owner. Rust lives at the repository root on `rust/implementation`. The original Java reference is commit `3ad894482670010d761ce59085c2ddd6fc4edebf`; `master` may evolve independently. Use a separate worktree for comparison. No orphan history, subdirectory migration, simultaneous production cutover or dependence on a local prototype.

Every intentionally supported valid Java configuration must work unchanged once the corresponding component type is supported. Preserve external names, defaults, value semantics and source locations. Bugs are not required behavior. Record intentional corrections with tests; escalate ambiguous differences rather than silently normalizing them. Explicitly reject unsupported active components. Compare with sanitized fixtures, not production credentials.

Each increment must be testable locally. Runtime parity, packaging and release are separate milestones. Do not ship the Rust binary in place of Java until the owner accepts the operational comparison and rollback path.
