# Local reviews

A PR here means a local branch plus the base and head commit IDs. No GitHub service is required. Review a small diff against its own base. Keep the primary decision, scope and non-goals explicit. An author self-check does not replace independent review.

1. Before architecture changes, ask fresh reviewers for correctness/compatibility and simplicity/alternatives. Record the decision, tradeoffs and executable verification in an ADR. The owner resolves disputed decisions.
2. Implement and run `./check`. On the committed head ask a fresh read-only reviewer to follow changed behavior through callers, tests and external effects. For public behavior also ask an independent tester to find counterexamples without using implementation details as the oracle.
3. For each confirmed finding give a stable ID, severity, trigger, impact, precise location, evidence and minimal fix. Check counterevidence, distinguish pre-existing issues, separate questions from defects. Limit nonblocking style advice to three items.
4. P0 (serious loss or unsafe effects) and P1 (incorrect behavior or compatibility breaks) block integration. P2 (bounded robustness or diagnostic defects) needs a fix or explicit owner acceptance. Escalate architecture questions. Record fixed, disproved, accepted or open with evidence. Re-review every changed head, not just the author's reply. After three nonconverging rounds ask the owner; never declare unresolved findings green.
5. Report base, reviewed head, tests, remaining limits and open findings. The owner authorizes integration. If a parent changes, check the resulting stack again before integration.
