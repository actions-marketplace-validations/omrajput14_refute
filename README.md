# `refute`

**Find counterexamples in eligible changed Rust functions using diff-scoped property testing.**

`refute` parses a `git diff`, identifies changed Rust functions with `syn`, generates panic-hunting `proptest` harnesses (via an OpenAI-compatible LLM endpoint or a deterministic offline template), compiles and executes them in isolated temporary Cargo packages with separated build and test timeouts, and reports shrunk counterexamples and standalone `#[test]` regression snippets in text or JSON form.

> **Bounded verification:** `refute` runs bounded checks and hunts spec-independent panics (integer overflow, division by zero, out-of-bounds indexing, `unwrap()` on `None`/`Err`). Passing checks never claim code is proven bug-free.

## Requirements

- Rust toolchain supporting `edition = "2024"` (Rust 1.85+) and `cargo`
- `git` (unless using `--diff-file`)

## Installation

```bash
cargo build --release
# Optional: install `refute` and `cargo-refute` into ~/.cargo/bin
cargo install --path .
```

## Running Locally

Check tracked uncommitted changes in the current repository (defaults to `--format text` and uses the deterministic offline template generator if no LLM API key is set):

```bash
refute
# Or as a Cargo subcommand:
cargo refute
```

> **Note:** `git diff` inspects tracked files; stage brand-new files with `git add -N <file>` if you want them included before committing.

Diff against a base branch and emit agent-consumable JSON:

```bash
refute --base origin/main --head HEAD --format json
```

Use an OpenAI-compatible LLM endpoint to synthesize custom `proptest` harnesses for complex parameter types (on API or validation/compile error, `refute` falls back to the deterministic template when parameter types are supported):

```bash
# OpenAI
OPENAI_API_KEY=sk-... refute --base origin/main --format json

# Gemini (OpenAI-compatible endpoint)
GEMINI_API_KEY=... refute --base origin/main

# Custom OpenAI-compatible endpoint (e.g. proxy or local model)
REFUTE_LLM_URL=https://api.example.com/v1/chat/completions \
REFUTE_API_KEY=... \
REFUTE_LLM_MODEL=gpt-4o-mini \
refute --base origin/main
```

Force deterministic offline mode, adjust build/execution timeouts, or inspect detected changed functions without running tests:

```bash
refute --offline --base HEAD~1 --timeout 60 --build-timeout 180
refute --list-only --base origin/main --format json
```

### Exit Codes

- `0`: No counterexamples found (or if `--fail-on-error` is omitted, functions ended only in `passed_bounded`, `skipped`, `error`, or `timed_out`).
- `1`: One or more counterexamples were found (or any function ended in `error`/`timed_out` when `--fail-on-error` is passed).
- `2`: Fatal CLI, git, or IO error.

### Current Scope & Limits

- **Skipped constructs:** `async`, `unsafe`, generic functions, and inherent/trait `impl` methods are recorded as `skipped` in the report.
- **Safety policy:** LLM-generated harnesses are AST-checked via `syn` to reject `unsafe`, `#[should_panic]`, `catch_unwind`, and `std::fs`/`std::net`/`std::process`/`std::env`, and compiled test binaries run with scrubbed environment variables.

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
        run: cargo install --git https://github.com/omrajput14/refute

      - name: Check changed functions
        env:
          OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
        run: |
          refute \
            --base "origin/${{ github.base_ref }}" \
            --head HEAD \
            --format json \
            --fail-on-error \
            --timeout 60 > refute-report.json
```

## What Is Next

- **Kani backend:** Opt-in bounded model checking harnesses for small, pure, dependency-light functions.
- **GitHub Action wrapper:** Packaged Docker action that formats `refute-report.json` into PR comments with `sccache` caching.
- **Richer Rust targets:** Support for `impl` methods and generic monomorphization hints.
