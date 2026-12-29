# HomeDataBroker development

Read [the roadmap](docs/roadmap.md), [decisions](docs/adr/0001-migration.md), [Rust style](docs/development/rust-style.md) and [local review rules](docs/development/review.md) before changing code. Apply later ADRs relevant to your task.

- Work locally on one `rust/task/NNN-topic` branch per reviewable unit. Start from the assigned base, not necessarily `master`. Record the original request, acceptance criteria, exclusions, base and head in the handoff. Do not merge, publish, push, deploy or change integration settings without explicit owner approval.
- The owner decides architectural tradeoffs, public contracts and exceptions. Stop for unresolved semantic choices. Independently fix confirmed defects within the approved scope; never weaken the oracle to make a test pass.
- Run `./check` before handing off. Report checks not run. Use only synthetic inputs and loopback test services. Do not stage local credentials, machine-specific configs, build artifacts or throwaway experiments (`poc/`). Stage only intended paths.
- The Java worktree is a read-only reference, not a build dependency. No real device connections in offline commands or tests.
