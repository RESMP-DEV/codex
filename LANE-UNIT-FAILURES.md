# Unit-failure triage: the eight pre-existing `codex-core --lib` failures

Scope: read-only triage lane. No source file was changed and no snapshot was accepted; the only writes in this lane are this report and cargo artifacts under `codex-rs/target`, plus one temporary rename of a build artifact (restored).

## Headline finding

All eight failures were already triaged and fixed at the branch tip by commit `8dad861f91` ("fix(session): keep retained-context blocks out of guardian and sub-agent sessions; make the core suite whole", 2026-12-13 18:21), which is an ancestor of the current HEAD (`c65342a63b`) but is not contained in the base (`git merge-base HEAD origin/main` = `2c8b08b2f0`). Every command below was run against the tip. The operator-reported failure set matches the base, not the tip.

## Verification state at the tip

Each of the eight was run alone with `--nocapture`:

```
cd codex-rs
RUST_MIN_STACK=16777216 cargo test -p codex-core --lib <test> -- --nocapture
```

Results (all exit 0, all ok):

- `code_mode_host::tests::default_host_serves_grpc_and_exits_when_stdin_closes`: ok, 0.07s
- `code_mode_host::tests::grpc_stdio_sessions_share_a_host_and_isolate_state`: ok, 0.05s
- `code_mode_host::tests::hung_grpc_stdio_host_is_reaped_and_the_session_recovers`: ok, 40.13s
- `code_mode_host::tests::lifecycle::child_exit_during_initial_connection_retries_admission`: ok, 0.04s
- `code_mode_host::tests::lifecycle::child_exit_after_channel_selection_does_not_replay_execution`: ok, 0.08s
- `code_mode_host::tests::lifecycle::idle_host_is_reused_then_reaped_after_last_session_closes`: ok, 0.08s
- `guardian::tests::guardian_review_request_layout_matches_model_visible_request_snapshot`: ok, 0.62s (also re-run with `INSTA_UPDATE=always`; no `.snap.new` appeared and `git status` stayed clean, so the committed snapshot equals the current output)
- `guardian::tests::guardian_reuses_prompt_cache_key_and_appends_prior_reviews`: ok, 1.77s

Running `code_mode_host::tests` as a group (7 tests) also passes: `test result: ok. 7 passed`, 40.10s.

Caveat on this lane's sandbox: plain `cargo test -p codex-core --lib` (full suite, default thread count) in this restricted sandbox produced a variable set of other failures (114 then 152, none of the eight named) across two runs, e.g. `thread_manager::tests::resumed_analytics_validates_openai_destination::ordinary_openai` panicking `assertion failed: (left == right)` with `0 != 1` at `core/src/thread_manager_tests.rs:665`, plus blocks of `agent::control`, `agents_md`, and `shell_snapshot` tests that differ between runs. Those full-suite failures are this lane's environment (restricted spawn/PATH-alias: the harness prints `could not create PATH aliases: Operation not permitted`) and load sensitivity, and are outside the eight under triage. The sanctioned recipe (`just test-core`, which raises the fd soft limit) exists at the tip precisely to avoid judging those as code failures (`scripts/test_core.py:1-45`).

## 1. `code_mode_host::tests::default_host_serves_grpc_and_exits_when_stdin_closes`

- Exact failure mode (reproduced at the tip by hiding the artifact, see experiment): the test aborts before any assertion with `Error: could not locate binary "codex-code-mode-host"; tried env vars ["CARGO_BIN_EXE_codex-code-mode-host", "CARGO_BIN_EXE_codex_code_mode_host"]; assert_cmd fallback failed: Cause: Cargo command not found: .../target/debug/codex-code-mode-host` followed by FAILED (test binary exit nonzero).
- Category: environment limit (missing build artifact). Not a sandbox restriction and not a snapshot drift.
- Evidence:
  - The helper builds a wrapper around the real host: `core/tests/common/code_mode_host.rs` calls `codex_utils_cargo_bin::cargo_bin("codex-code-mode-host")`; `utils/cargo-bin/src/lib.rs:44-74` resolves env vars set only for same-package integration tests, then falls back to an existing `target/debug` binary, and errors if neither exists.
  - `cargo test -p codex-core --lib` does not build that binary: `codex-core` has no dependency on the `codex-code-mode-host` package (fix-commit message, and `scripts/test_core.py:23-30` states the same for three helper bins).
  - Experiment (exit codes observed, not inferred): rename `target/debug/codex-code-mode-host` away, run the single test -> FAILED with the `could not locate binary` message above; rename back, the same test -> ok in 0.07s.
  - `target/debug/codex-code-mode-host` exists on this machine (built 2026-12-13 19:23), which is why the tip passes.
- Correct fix (already shipped at the tip): build the host binary before the suite; `just test-core` -> `scripts/test_core.py` builds `codex-code-mode-host`, `test_stdio_server`, and `codex` with the assembler's V8 resolution, raises the fd soft limit (`scripts/test_core.py:32-45`), then runs cargo. Use that recipe instead of bare `cargo test -p codex-core --lib`. No test or source change.

## 2. `code_mode_host::tests::grpc_stdio_sessions_share_a_host_and_isolate_state`

Same mechanism as test 1. It creates a `CodeModeHostRecorder` in its first lines (`core/src/code_mode_host_tests.rs:87-91`), which resolves the same missing binary before any assertion. At the tip it passes alone (0.05s). Category: environment limit (missing build artifact). Fix: run via `just test-core`.

## 3. `code_mode_host::tests::hung_grpc_stdio_host_is_reaped_and_the_session_recovers`

Same mechanism (recorder resolves the host binary first, `core/src/code_mode_host_tests.rs:200` and helper). Additionally note it is the slow test of the group: alone at the tip it takes 40.13s against a 20s `TEST_TIMEOUT` for individual execute calls (`core/src/code_mode_host_tests.rs:30`), so under a loaded machine a bare full-suite run can additionally turn it into a timeout flake. Root cause of the reported failure remains the missing artifact; fix: `just test-core` on an otherwise idle machine.

## 4. `code_mode_host::tests::lifecycle::child_exit_during_initial_connection_retries_admission`

Same mechanism: `CodeModeHostRecorder::new()?` at `core/src/code_mode_host_lifecycle_tests.rs:40` fails first when the binary is absent. At the tip it passes alone (0.04s). Category: environment limit (missing build artifact). Fix: `just test-core`.

## 5. `code_mode_host::tests::lifecycle::child_exit_after_channel_selection_does_not_replay_execution`

Same mechanism (`CodeModeHostRecorder::new()?` at `core/src/code_mode_host_lifecycle_tests.rs:68-69`). At the tip it passes alone (0.08s). Category: environment limit (missing build artifact). Fix: `just test-core`.

## 6. `code_mode_host::tests::lifecycle::idle_host_is_reused_then_reaped_after_last_session_closes`

Same mechanism (lifecycle module uses the recorder; `core/src/code_mode_host_lifecycle_tests.rs:194`). At the tip it passes alone (0.08s). Category: environment limit (missing build artifact). Fix: `just test-core`.

## 7. `guardian::tests::guardian_review_request_layout_matches_model_visible_request_snapshot`

- Exact failure at the base (per the fix commit that removed it): insta snapshot mismatch between the committed `codex_core__guardian__tests__guardian_review_request_layout.snap` and the request the code actually produced. No panic could be captured at the tip because the test passes.
- Category: real defect in fork code, surfaced by snapshot drift; already fixed at the tip. Two distinct deltas existed at the base:
  1. A fork defect: the intent anchor harvested the thread's user messages, and a guardian review runs on a copy of another thread's history, so the guardian's own approval-request prompt leaked into its request as an "outstanding operator ask" (fix-commit message; the change lives in `codex-rs/core/src/session/mod.rs`, `turn.rs`, `plan_continuation.rs` in `8dad861f91`, which now record retained-context blocks only for operator-driven sessions, with a regression test in `codex-rs/core/src/session/intent_context_tests.rs`).
  2. Legitimate upstream drift: the functions-namespace description changed upstream (`78ce61c78e`). Verified diff between the base snapshot and the tip snapshot (`git diff 2c8b08b2f0 HEAD -- codex-rs/core/src/guardian/snapshots/codex_core__guardian__tests__guardian_review_request_layout.snap`, exit 0):
     - `- namespace/functions; hash=c1bd2726c30217fa` -> `+ namespace/functions: Tools in the functions namespace.; hash=636ba6edc68dbf93` (plus the enclosing item hash and an `assertion_line` header field).
  The new output is correct: it reflects the upstream prompt-render change plus the fork defect removal; the old snapshot encoded the leaked-anchor behavior.
- Evidence at the tip: passes alone (0.62s); re-run with `INSTA_UPDATE=always` produced no `.snap.new` and `git status --short codex-rs` stayed clean, i.e. committed snapshot equals current model-visible output.
- Recommended action: none; fixed and snapshot re-recorded in `8dad861f91`. The operator context ("same eight fail") describes the base commit; at the tip only the run recipe matters.

## 8. `guardian::tests::guardian_reuses_prompt_cache_key_and_appends_prior_reviews`

Same two-part cause as test 7 (the same retained-context anchor leak appears in the prior-review window this test renders, plus the same upstream namespace-description drift in the re-recorded `guardian_followup_review_request_layout.snap` sibling changed in `8dad861f91`). The new output is correct for the same reasons. At the tip it passes alone with `--nocapture` (1.77s). Category: real defect already fixed (fork-side) plus accepted upstream snapshot drift; no further action.

## What the parent should act on

1. Re-point CI/verification at `just test-core` (`justfile:93-99`); bare `cargo test -p codex-core --lib` structurally cannot pass on a clean machine because cargo never builds `codex-code-mode-host` (this is the environment limit, proven by the hide-and-rerun experiment).
2. Do not re-run triage against the base commit's expectations; the defect half (retained-context leak into guardian requests) is fixed and regression-tested at the tip (`codex-rs/core/src/session/intent_context_tests.rs`), and the snapshot halves match live output.
3. The variable full-suite failures seen in this restricted lane (thread_manager/agent/agents_md/shell_snapshot blocks) are lane-environment noise, not the eight reported failures, and are untriaged here; if the operator wants them chased, run `just test-core` outside the sandbox restriction first.

LANE-COMPLETE
