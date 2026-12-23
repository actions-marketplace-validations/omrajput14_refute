# `refute`

**Find counterexamples in changed Rust functions using diff-scoped property testing.**

`refute` parses a `git diff`, identifies changed Rust functions with `syn`, generates panic-hunting `proptest` harnesses (via an OpenAI-compatible LLM endpoint or a deterministic offline template), compiles and executes them in isolated temporary Cargo packages with separated build and test timeouts, and reports shrunk counterexamples and standalone `#[test]` regression snippets in text, JSON, GitHub PR comment Markdown, and GitHub Actions job step summaries.

> **Bounded verification:** `refute` runs bounded checks and hunts spec-independent panics (integer overflow, division by zero, out-of-bounds indexing, `unwrap()` on `None`/`Err`). Passing checks never claim code is proven bug-free.

## Requirements

- Rust toolchain supporting `edition = "2024"` (Rust 1.85+) and `cargo`
- `git` (unless using `--diff-file`)

## GitHub Marketplace Action

Add `omrajput14/refute@v0.1.0` (or `@main` for the latest development branch) to `.github/workflows/refute.yml` to check changed Rust functions on every pull request, cache Cargo/`proptest` build artifacts, write a job step summary, and post or update a sticky PR comment with counterexamples and copy-pasteable regression tests:

```yaml
name: refute

on:
  pull_request:

permissions:
  contents: read
  pull-requests: write

jobs:
  refute:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - uses: dtolnay/rust-toolchain@stable

      - uses: omrajput14/refute@v0.1.0
        with:
          offline: "true" # or omit and pass llm-api-key: ${{ secrets.OPENAI_API_KEY }}
```

### Required `permissions`

| Permission | Level | Why it is needed |
| --- | --- | --- |
| `contents` | `read` | Check out the repository and compute `git diff` against the base ref |
| `pull-requests` | `write` | Post or update the sticky `<!-- refute-pr-comment -->` comment on `pull_request` events (only needed when `post-comment: "true"`) |

### Fork PR & Shallow Checkout Behavior

- **Fork pull requests:** GitHub Actions downgrades `GITHUB_TOKEN` to read-only on `pull_request` events from forks, so creating or updating a PR comment returns HTTP `403 Resource not accessible by integration`. `refute` catches `403` comment errors, emits a `core.warning` instead of failing the workflow step, and always writes the full Markdown results to the workflow's **Job Summary** (`$GITHUB_STEP_SUMMARY`).
- **Shallow checkouts / initial commits:** `fetch-depth: 0` is recommended so the base ref is available locally. If an auto-detected base ref (such as `origin/<base>` or `HEAD~1`) is missing locally, the action performs a best-effort shallow fetch of the PR base branch and, if the ref still cannot be resolved, warns and skips cleanly rather than failing the run.

### Action Inputs

| Input | Required | Default | Description |
| --- | --- | --- | --- |
| `repo` | No | `.` | Path to the Rust repository root |
| `base-ref` | No | `""` | Base git ref to diff from (defaults to `origin/<PR base>` on `pull_request`, event `before` SHA on `push`, or `HEAD~1`) |
| `head-ref` | No | `HEAD` | Head git ref to diff to |
| `timeout` | No | `60` | Per-function test execution timeout in seconds (excludes compilation) |
| `build-timeout` | No | `180` | Harness compilation timeout in seconds |
| `cases` | No | `256` | Number of `proptest` cases per function |
| `offline` | No | `false` | Skip LLM calls and use the deterministic panic-hunting template generator |
| `kani` | No | `false` | Also run Kani bounded model checking on eligible changed functions (requires `cargo-kani`; skips gracefully if unavailable) |
| `llm-url` | No | `""` | OpenAI-compatible chat completions API URL |
| `llm-model` | No | `""` | Model name for LLM harness generation |
| `llm-api-key` | No | `""` | API key for LLM harness generation |
| `fail-on-counterexample` | No | `true` | Fail the workflow step when one or more counterexamples are found |
| `fail-on-error` | No | `false` | Fail the workflow step when any function ends in `error` or `timed_out` |
| `post-comment` | No | `true` | Post or update a sticky PR comment with results on `pull_request` events |
| `github-token` | No | `${{ github.token }}` | GitHub token used to post PR comments |

### Action Outputs

| Output | Description |
| --- | --- |
| `report-json` | Path to the generated JSON report |
| `comment-markdown` | Path to the generated PR comment Markdown |
| `counterexamples-found` | Number of counterexamples found |

## Installation (CLI)

```bash
cargo install --git https://github.com/omrajput14/refute
# Or from a local checkout:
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

Diff against a base branch and emit agent-consumable JSON (and optionally write PR comment Markdown at the same time):

```bash
refute --base origin/main --head HEAD --format json --markdown-out refute-comment.md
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

Force deterministic offline mode, opt into Kani bounded model checking, adjust build/execution timeouts, or inspect detected changed functions without running tests:

```bash
refute --offline --base HEAD~1 --timeout 60 --build-timeout 180
refute --offline --kani --base origin/main
refute --list-only --base origin/main --format json
```

> **Kani (`--kani`):** When enabled, `refute` runs `cargo kani` bounded verification alongside `proptest` on eligible pure functions. `cargo-kani` must be installed and on `PATH`; if it is missing, Kani checks are recorded as `skipped` cleanly rather than failing the run.

### Exit Codes

- `0`: No counterexamples found (or if `--fail-on-error` is omitted, functions ended only in `passed_bounded`, `skipped`, `error`, or `timed_out`).
- `1`: One or more counterexamples were found (or any function ended in `error`/`timed_out` when `--fail-on-error` is passed).
- `2`: Fatal CLI, git, or IO error.

### Current Scope & Limits

- **Supported targets (`proptest`):** Free functions, inherent `impl` associated functions and `self`/`&self` methods (for non-generic path types implementing `Default`), and basic unconstrained or simple-bound (`Copy`, `Clone`, `PartialEq`, `Eq`, `Debug`, `Default`, `Ord`, `PartialOrd`, `Hash`) generic functions (monomorphized with `i32`).
- **Opt-in Kani backend (`--kani` / `kani: "true"`):** Generates `#[kani::proof]` harnesses for eligible non-generic, non-`impl` pure functions with supported input types when `cargo-kani` is installed, and skips cleanly otherwise.
- **Skipped constructs:** `async`, `unsafe`, `&mut self` methods, trait `impl`s, generic `impl` types, unsupported generic/const bounds, and private functions nested inside inline `mod` blocks are recorded as `skipped` in the report.
- **Safety policy:** LLM-generated harnesses are AST-checked via `syn` to reject `unsafe`, `#[should_panic]`, `catch_unwind`, `std::{fs,net,process,env,os,ffi,thread}`, and compile-time/file macros (`include_str!`, `env!`, etc.), and compiled test binaries run with scrubbed environment variables.

## Contributing & License

Contributions are welcome—see [CONTRIBUTING.md](CONTRIBUTING.md). Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
