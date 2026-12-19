<!-- openrabbit:review-template v1 -->
# Review rules for RESMP-DEV/codex

## What matters

- `RESMP-DEV/codex` is the source of truth for the lightweight coding agent that runs in your terminal.
- Preserve CLI, protocol, file-format, and configuration compatibility unless the change explicitly migrates every supported caller.
- Audit unsafe code, FFI, subprocess, filesystem, network, and concurrency boundaries for ownership, lifetime, race, deadlock, injection, traversal, and resource-leak defects.
- New or changed behavior needs a focused test that asserts the observable result and at least one material failure or edge case.
- Configuration or documentation is not proof that a runtime path is active; require a live probe of the implemented interface when practical.
- Never commit secrets, credentials, tokens, private operational data, model access keys, production payloads, or raw user data.

## Blocking

- A change that breaks CLI, protocol, file-format, or configuration compatibility without migrating every supported caller.
- A change that adds or changes behavior without a focused test asserting the observable result and at least one material failure or edge case.
- A change that commits secrets, credentials, tokens, private operational data, model access keys, production payloads, or raw user data.

## Accepted

- Do not flag formatting-only differences already owned by tooling, personal style preferences, generated-file churn without a concrete consequence, or speculative performance concerns without a hot path and mechanism; `REVIEW.md` owns those exclusions.
- Do not flag missing tests on untouched code; missing tests are a finding only when they leave changed behavior unverified, and `REVIEW.md` owns that boundary.

## Severity calibration

- **critical:** A credential leaks, or data loss, corruption, privilege bypass, or remote code execution is reachable.
- **high:** A CLI, protocol, file-format, configuration, or concurrency contract is broken.
- **medium:** A missing test or missing co-change that does not break the contract.
- **low:** Clarity and maintainability with no behavioral defect.

## Verification

- The repository's checked-in build and test command, named in the PR body, passes on the change with its exit code.
- A focused test or receipt that the change must add or update.
