# `refute`

**Find counterexamples in changed Rust functions using diff-scoped property testing.**

`refute` parses a `git diff`, identifies changed Rust functions with `syn`, generates panic-hunting `proptest` harnesses (via an OpenAI-compatible LLM endpoint or a deterministic offline template), compiles and executes them in isolated temporary Cargo packages with separated build and test timeouts, and reports shrunk counterexamples and standalone `#[test]` regression snippets in text, JSON, GitHub PR comment Markdown, and GitHub Actions job step summaries.

> **Bounded verification:** `refute` runs bounded checks and hunts spec-independent panics (integer overflow, division by zero, out-of-bounds indexing, `unwrap()` on `None`/`Err`). Passing checks never claim code is proven bug-free.

## Requirements

- Rust toolchain supporting `edition = "2024"` (Rust 1.85+) and `cargo`
- `git` (unless using `--diff-file`)

## GitHub Marketplace Action

Scaffold `.github/workflows/refute.yml` and `.refute.toml` in one command:

```bash
refute init
# Preview without writing files, overwrite existing files, or scaffold workflow only:
refute init --dry-run
refute init --force
refute init --workflow-only
```

Or add `omrajput14/refute@v0.2.0` (or `@main` for the latest development branch) manually to `.github/workflows/refute.yml`. On tagged `v*` releases, the action downloads a SHA-256-verified prebuilt binary tarball/zip when available and falls back to `cargo build --release --locked` automatically. It caches Cargo/`proptest` artifacts, emits inline GitHub workflow annotations (`::error` / `::warning`) on PR diff lines, writes a job step summary, and posts or updates a sticky PR comment with counterexamples and copy-pasteable regression tests:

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

      - uses: omrajput14/refute@v0.2.0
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
| `timeout` | No | `""` | Per-function test execution timeout in seconds (overrides `.refute.toml`; CLI default: `60`) |
| `build-timeout` | No | `""` | Harness compilation timeout in seconds (overrides `.refute.toml`; CLI default: `180`) |
| `cases` | No | `""` | Number of `proptest` cases per function (overrides `.refute.toml`; CLI default: `256`) |
| `offline` | No | `false` | Skip LLM calls and use the deterministic panic-hunting template generator |
| `kani` | No | `false` | Also run Kani bounded model checking on eligible changed functions (requires `cargo-kani`; skips gracefully if unavailable) |
| `llm-url` | No | `""` | OpenAI-compatible chat completions API URL |
| `llm-model` | No | `""` | Model name for LLM harness generation |
| `llm-api-key` | No | `""` | API key for LLM harness generation |
| `fail-on-counterexample` | No | `true` | Fail the workflow step when one or more counterexamples are found |
| `fail-on-error` | No | `false` | Fail the workflow step when any function ends in `error` or `timed_out` |
| `sarif-out` | No | `""` | Optional path to write a SARIF 2.1.0 report for GitHub Code Scanning |
| `seed` | No | `""` | Optional `u64` RNG seed for deterministic `proptest` execution |
| `post-comment` | No | `true` | Post or update a sticky PR comment with results on `pull_request` events |
| `github-token` | No | `${{ github.token }}` | GitHub token used to post PR comments |

### Action Outputs

| Output | Description |
| --- | --- |
| `report-json` | Path to the generated JSON report |
| `comment-markdown` | Path to the generated PR comment Markdown |
| `sarif-file` | Path to the generated SARIF 2.1.0 report (empty if `sarif-out` was not set) |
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

> **Note:** Plain `git diff` inspects tracked files; pass `--include-untracked` to scan brand-new untracked `.rs` files without staging them first.

### Local pre-commit & regression workflow

Check staged changes (or untracked `.rs` files) before committing:

```bash
refute --staged --offline
refute --include-untracked --offline
```

Turn any discovered counterexamples on public functions directly into permanent `tests/refute_regressions.rs` regression tests (or pass a custom path):

```bash
refute --base origin/main --offline --save-tests
cargo test --test refute_regressions
```

Emit GitHub Actions workflow annotations (`::error` / `::warning`) directly on PR diff lines (enabled by default in `action.yml`), export SARIF 2.1.0 for GitHub Code Scanning, or pin a deterministic RNG seed:

```bash
refute --base origin/main --offline --annotations
refute --base origin/main --offline --sarif-out refute.sarif --seed 42
```

Use with [`pre-commit`](https://pre-commit.com/) via `.pre-commit-hooks.yaml`:

```yaml
repos:
  - repo: https://github.com/omrajput14/refute
    rev: v0.2.0
    hooks:
      - id: refute
```

### Configuration (`.refute.toml`)

`refute` automatically loads `.refute.toml` from the repository root (or an explicit path via `--config <PATH>`). Precedence is **CLI flags > `.refute.toml` > built-in defaults**. Boolean flags accept `=false` to override config values (for example, `--offline=false`, `--kani=false`, `--fail-on-error=false`, `--annotations=false`):

```toml
cases = 256
timeout = 60
build_timeout = 180
offline = false
kani = false
fail_on_error = false
annotations = false
seed = 42
exclude = ["src/generated/**", "**/fixtures/*.rs"]
exclude_functions = ["*::parse_cli", "legacy_*"]
```

### Environment Diagnostics (`refute doctor`)

Verify your local toolchain (`cargo`, `rustc`, `git`), repository manifest, `.refute.toml` syntax, optional `cargo-kani` availability, and LLM env var configuration (without printing secret values):

```bash
refute doctor
refute doctor --json
```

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

- **Supported targets (`proptest`):** Free functions (including functions in `src/main.rs` and `src/bin/*.rs` of dual `lib+bin` crates), inherent `impl` associated functions and `self`/`&self` methods (for non-generic path types implementing `Default` or enums with a unit variant), and basic unconstrained or simple-bound (`Copy`, `Clone`, `PartialEq`, `Eq`, `Debug`, `Default`, `Ord`, `PartialOrd`, `Hash`) generic functions (monomorphized with `i32`).
- **Offline parameter strategies:** Primitives, `String`/`&str`, `Option`, `Vec`, slices (`&[T]`, `&[&str]`), `&Path`/`PathBuf`, `Result<T, E>`, `BTreeSet`/`HashSet`, `BTreeMap`/`HashMap`, fixed arrays `[T; 0..=16]`, shared `&T` references to supported types, and `impl Into<String>`/`AsRef<str>`/`AsRef<Path>`. Non-`std::path::Path` mismatches (such as `syn::Path`) and 0-arg CLI entrypoints reading process arguments are skipped cleanly.
- **Opt-in Kani backend (`--kani` / `kani: "true"`):** Generates `#[kani::proof]` harnesses for eligible non-generic, non-`impl` pure functions with supported input types when `cargo-kani` is installed, and skips cleanly otherwise.
- **Skipped constructs:** `async`, `unsafe`, `&mut self` methods, trait `impl`s, generic `impl` types, unsupported generic/const bounds, and private functions nested inside inline `mod` blocks are recorded as `skipped` in the report.
- **Safety policy:** LLM-generated harnesses are AST-checked via `syn` to reject `unsafe`, `#[should_panic]`, `catch_unwind`, `std::{fs,net,process,env,os,ffi,thread}`, and compile-time/file macros (`include_str!`, `env!`, etc.), and compiled test binaries run with scrubbed environment variables.

## Contributing & License

Contributions are welcome—see [CONTRIBUTING.md](CONTRIBUTING.md). Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
