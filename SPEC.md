# Rust coding harness

Build the agent loop in Rust and compare it with stock Pi. A run succeeds when a trusted grader accepts the resulting patch.

## First slice

- OpenAI-compatible streaming, one agent, one workspace, and explicit model, reasoning effort, and endpoint.
- Bounded workspace tools for listing, reading, and editing files. A user-configured argument vector enables a single verification command.
- Record request start, first content or tool delta, stream end, tool intent, tool result, and actual response usage. Preserve tool call IDs and provider reasoning required for subsequent turns.
- Write a versioned JSONL trace outside the workspace. Flush intent before carrying out a tool. An interrupted action is left for inspection on a fresh run.

Astra reviewed the plan before implementation and recommended making the first slice one independently graded patch. Session resume, compaction, and multiple workers follow that milestone. Worker activity and per-role model settings are candidates for those later experiments.

## Measure time to a passing patch

Freeze the starting tree, prompt, permissions, deadline, and trusted grader before testing. Time from launch through the grader. Compare runners on configurations that support the same model, endpoint, effort, and budgets. Label unmatched product defaults as a separate comparison. Counterbalance run order and label observed cache state.

Report verified solves at fixed deadlines and total wall time, tokens, and spend per solve, including failed attempts. Report local GPU time with explicit assumptions for any estimated cost. Break out measured client request time, tool time, and grading time. Use server telemetry to attribute client request time to inference, queueing, or transport.

The first paired run is a smoke test. Claims about speed or quality require repeated runs on a frozen suite with short edits, navigation-heavy tasks, and harder repairs.
