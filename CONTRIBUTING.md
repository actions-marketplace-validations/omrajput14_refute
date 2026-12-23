# Contributing to `refute`

Thanks for helping make `refute` useful across more Rust codebases!

## Prerequisites

- Rust `1.85+` (`edition = "2024"`)
- `git`

## Local Development Checks

Run formatting, clippy, unit tests, and the end-to-end integration test before opening a PR:

```bash
cargo clippy --all-targets -- -D warnings
cargo test
```

You can also run `refute` against your own changes:

```bash
cargo run -- --offline --base origin/main --format markdown
```

## Architecture Overview

- `src/diff.rs` — Runs `git diff` and parses unified diff line ranges for `.rs` files.
- `src/ast.rs` — Parses Rust files with `syn` to locate changed functions and enclosing visibility.
- `src/generator.rs` — Synthesizes panic-hunting `proptest!` harnesses via OpenAI-compatible LLM endpoints (with `syn` AST safety validation) or the deterministic template generator.
- `src/runner.rs` — Discovers Cargo crates via `cargo metadata`, compiles test binaries in isolated scratch directories (`ExternalCrate`, `InCrateModule`, or `StandaloneInline`), and enforces build/execution timeouts.
- `src/report.rs` & `src/cli.rs` — Formats `text`, `json`, and `markdown` PR comments and drives CLI execution.

## Contribution Principles

1. **Panic-hunting before specs:** Avoid generating unverified business-logic assertions by default.
2. **Honest status framing:** Never claim passing bounded checks prove absence of bugs.
3. **Safety first:** Any changes to LLM harness validation or test execution must preserve AST restrictions and environment variable scrubbing.

## License

By contributing, you agree that your contributions will be dual-licensed under `MIT OR Apache-2.0`.
