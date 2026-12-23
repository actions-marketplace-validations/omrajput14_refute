# `refute`

**Find counterexamples in changed Rust functions using diff-scoped property testing.**

`refute` parses a `git diff`, identifies changed Rust functions with `syn`, generates panic-hunting `proptest` harnesses (via an LLM API or a deterministic offline template), executes them with a strict timeout, and reports shrunk counterexamples and copy-pasteable regression tests in human-readable or JSON form.

> **Honest verification:** `refute` runs bounded checks and hunts universal panics (integer overflow, division by zero, out-of-bounds indexing, `unwrap()` on `None`/`Err`). Passing checks never claim code is "proven bug-free."

## Installation

Build locally with Cargo:

```bash
cargo build --release
# Optional: install `refute` and `cargo-refute` into ~/.cargo/bin
cargo install --path .
```

## Running Locally

Check uncommitted changes in the current repository (defaults to `--format text` and falls back to the offline template generator if no LLM API key is set):

```bash
refute
# Or as a Cargo subcommand:
cargo refute
```

Diff against a base branch and emit agent-consumable JSON:

```bash
refute --base origin/main --head HEAD --format json
```

Use an LLM API to synthesize custom `proptest` harnesses for complex parameter types:

```bash
# OpenAI-compatible (default)
OPENAI_API_KEY=sk-... refute --base origin/main --format json

# Custom OpenAI-compatible endpoint
REFUTE_LLM_URL=https://api.example.com/v1/chat/completions \
REFUTE_API_KEY=... \
REFUTE_LLM_MODEL=gpt-4o-mini \
refute --base origin/main

# Anthropic or Gemini
ANTHROPIC_API_KEY=... refute --llm-provider anthropic --base origin/main
GEMINI_API_KEY=... refute --llm-provider gemini --base origin/main
```

Force deterministic offline mode (no network calls) or inspect detected changed functions without running tests:

```bash
refute --offline --base HEAD~1
refute --list-only --base origin/main --format json
```

### Exit Codes

- `0`: No counterexamples found (all checked functions passed bounded runs or were skipped).
- `1`: One or more counterexamples were found.
- `2`: Fatal CLI, git, or IO error.

## GitHub Actions Usage

Add a workflow step that runs `refute` against the PR base branch and caches Cargo artifacts:

```yaml
name: refute
on:
  pull_request:

jobs:
  refute:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - uses: dtolnay/rust-toolchain@stable

      - uses: Swatinem/rust-cache@v2

      - name: Install refute
        run: cargo install --git https://github.com/<your-org>/refute

      - name: Check changed functions
        env:
          OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
        run: |
          refute \
            --base "origin/${{ github.base_ref }}" \
            --head HEAD \
            --format json \
            --timeout 60 > refute-report.json
```

## What Is Next

- **Kani backend:** Opt-in bounded model checking harnesses for small, pure, dependency-light functions.
- **GitHub Action wrapper:** Packaged Docker action that formats `refute-report.json` into PR comments with copy-pasteable regression tests.
- **Richer Rust targets:** Support for `impl` methods, generic monomorphization hints, and `sccache` CI caching.
