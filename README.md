<div align="center">

# `refute`

**Find panic counterexamples in changed Rust functions before you merge.**

Diff-scoped property testing (`proptest`), optional Kani bounded model checking, copy-pasteable `#[test]` regressions, SARIF 2.1.0, and a zero-config GitHub Action.

[![GitHub stars](https://img.shields.io/github/stars/omrajput14/refute?style=social)](https://github.com/omrajput14/refute)
[![Release](https://img.shields.io/github/v/release/omrajput14/refute?color=blue)](https://github.com/omrajput14/refute/releases/latest)
[![CI](https://github.com/omrajput14/refute/actions/workflows/ci.yml/badge.svg)](https://github.com/omrajput14/refute/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange.svg)
![SARIF 2.1.0](https://img.shields.io/badge/SARIF-2.1.0-green.svg)

[See It Catch a Bug](#see-it-catch-a-bug) · [How It Works](#how-it-works) · [GitHub Action](#30-second-github-action-setup) · [Local & Pre-commit](#local--pre-commit-workflows) · [Config](#configuration-refutetoml) · [LLM & Kani](#llm-synthesis--kani) · [Scope & Safety](#scope-limits--safety)

<br/>

<img src="https://raw.githubusercontent.com/omrajput14/refute/main/assets/demo.gif" alt="refute terminal demo catching a division-by-zero panic from a git diff and saving a failing regression test" width="880" />

</div>

---

## Why `refute`?

Happy-path unit tests miss edge inputs. Writing property tests for every PR takes time nobody has.

**`refute` tests only the Rust functions your diff touched.** It parses `git diff`, locates changed functions with `syn`, generates panic-hunting `proptest` harnesses (deterministically offline or via any OpenAI-compatible LLM), compiles them in batched isolated Cargo sandboxes, shrinks any crash down to a minimal input, and hands you a ready-to-run `#[test]`.

> **Honest framing:** `refute` runs bounded checks and hunts spec-independent panics (integer overflow, division by zero, out-of-bounds indexing, `unwrap()` on `None`/`Err`). Passing checks never claim code is proven bug-free.

---

## See It Catch a Bug

Change one line in `src/math.rs`:

```diff
-pub fn average_ratio(total: i32, count: i32) -> i32 {
-    if count == 0 { 0 } else { total.saturating_div(count) }
-}
+pub fn average_ratio(total: i32, count: i32) -> i32 {
+    total / count
+}
```

Run `refute --offline` (no API keys, no manual harness):

```text
refute summary: 1 changed function(s) — 1 counterexample(s), 0 passed (bounded), 0 timed out, 0 skipped, 0 error(s)
Note: Bounded property checks only; passing checks do not prove the absence of bugs.

[COUNTEREXAMPLE] demo::math::average_ratio [proptest] (src/math.rs:1-3) [412ms]
  failing input: total = 0, count = 0
  panic: attempt to divide by zero
  reproduction test:
    #[test]
    fn refute_regression_average_ratio() {
        let total: i32 = 0;
        let count: i32 = 0;
        let _ = demo::math::average_ratio(total, count);
    }
```

Turn public counterexamples directly into permanent integration tests in one flag:

```bash
refute --base origin/main --offline --save-tests
cargo test --test refute_regressions
```

---

## How It Works

```mermaid
flowchart LR
    Diff["git diff / --staged"] --> AST["syn AST Extraction"]
    AST --> Filter["Skip unchanged & excluded fns"]
    Filter --> Gen["Harness Generator<br/>(Offline / LLM / Kani)"]
    Gen --> Sandbox["Batched Isolated<br/>Cargo Sandbox"]
    Sandbox --> Out["Counterexample + #[test]<br/>PR Comment · Annotations · SARIF 2.1.0"]
```

---

## How `refute` Compares

| Workflow | Scoped to `git diff` | Zero-Config Offline Mode | Shrunk Counterexample + `#[test]` | Pre-commit (`--staged`) | PR Comments + Annotations + SARIF |
| --- | :---: | :---: | :---: | :---: | :---: |
| **Manual unit tests** | No | Yes | Manual | Slow | No |
| **`clippy` / linters** | File/crate | Yes | No | Yes | Annotations / SARIF |
| **Hand-written `proptest` / fuzzing** | No | Yes | Yes | Manual setup | Manual setup |
| **`refute`** | **Yes (per fn)** | **Yes (built in)** | **Yes (`--save-tests`)** | **Yes (staged index snapshot)** | **Yes (out of the box)** |

---

## 30-Second GitHub Action Setup

Scaffold `.github/workflows/refute.yml` and `.refute.toml` in one command:

```bash
refute init
# Options: --dry-run, --force, --workflow-only
```

Or add `omrajput14/refute@v0.2.1` manually to `.github/workflows/refute.yml`:

```yaml
name: refute

on:
  pull_request:

permissions:
  contents: read
  pull-requests: write
  # security-events: write # uncomment when uploading SARIF

jobs:
  refute:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - uses: dtolnay/rust-toolchain@stable

      - uses: omrajput14/refute@v0.2.1
        with:
          offline: "true" # or pass llm-api-key: ${{ secrets.OPENAI_API_KEY }}
          # sarif-out: refute.sarif
          # seed: "42"

      # - name: Upload SARIF to GitHub Code Scanning
      #   uses: github/codeql-action/upload-sarif@v3
      #   if: always()
      #   with:
      #     sarif_file: refute.sarif
```

**Built for real CI runners:**
- **Fast cold starts:** On tagged `v*` releases, the action downloads a **SHA-256-verified prebuilt binary** (Linux x86_64/aarch64 musl, macOS x86_64/aarch64, Windows x86_64) and falls back cleanly to `cargo build --release --locked` otherwise.
- **Batched compilation & caching:** Compiles changed harnesses together per crate/target (with automatic isolated fallback if one harness fails to compile) and caches both the CLI binary and `proptest` build artifacts.
- **Works on fork PRs & shallow checkouts:** Inline `::error` / `::warning` workflow annotations and `$GITHUB_STEP_SUMMARY` always render even when fork `GITHUB_TOKEN` permissions return HTTP `403` on PR comments. Missing auto-detected base refs warn and skip cleanly (writing an empty SARIF 2.1.0 file when `sarif-out` is set).

### Required `permissions`

| Permission | Level | Why it is needed |
| --- | --- | --- |
| `contents` | `read` | Check out the repository and compute `git diff` against the base ref |
| `pull-requests` | `write` | Post or update the sticky `<!-- refute-pr-comment -->` comment on `pull_request` events (when `post-comment: "true"`) |
| `security-events` | `write` | Only needed if you upload `sarif-out` to GitHub Code Scanning |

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
| `kani` | No | `false` | Also run Kani bounded model checking on eligible changed functions (skips cleanly if `cargo-kani` is missing) |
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

---

## Installation (CLI)

Requirements: Rust `edition = "2024"` (1.85+), `cargo`, and `git` (unless passing `--diff-file`).

```bash
cargo install --git https://github.com/omrajput14/refute
# Or from a local checkout:
cargo install --path .
```

Prebuilt release binaries (`refute` and `cargo-refute`) are also attached to every tagged release on the [Releases page](https://github.com/omrajput14/refute/releases/latest) with `checksums.txt`.

---

## Local & Pre-commit Workflows

```bash
# Check tracked working-tree changes (runs as `refute` or `cargo refute`)
refute
cargo refute

# Check only staged changes (compiles the actual staged git index snapshot)
refute --staged --offline

# Include brand-new untracked .rs files without running `git add`
refute --include-untracked --offline

# Save compilable regression tests for public counterexamples
refute --base origin/main --offline --save-tests
refute --base origin/main --offline --save-tests tests/my_regressions.rs

# Emit GitHub annotations, SARIF 2.1.0, PR comment Markdown, and reproducible seeds
refute --base origin/main --offline --annotations --sarif-out refute.sarif --markdown-out refute.md --seed 42

# Inspect detected changed functions without compiling or executing harnesses
refute --list-only --base origin/main --format json
```

### Use with [`pre-commit`](https://pre-commit.com/)

Add to `.pre-commit-config.yaml`:

```yaml
repos:
  - repo: https://github.com/omrajput14/refute
    rev: v0.2.1
    hooks:
      - id: refute
```

---

## Configuration (`.refute.toml`)

`refute` automatically loads `.refute.toml` from the repository root (or pass `--config <PATH>`). Precedence is **CLI flags > `.refute.toml` > built-in defaults**. Boolean flags accept `=false` to override config values (e.g. `--offline=false`, `--kani=false`, `--fail-on-error=false`, `--annotations=false`):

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

Check your local `cargo`, `rustc`, `git`, git work-tree, manifest, `.refute.toml` syntax, optional `cargo-kani` availability, and LLM env var setup (without printing secret values):

```bash
refute doctor
refute doctor --json
```

---

## LLM Synthesis & Kani

### Custom Strategies via OpenAI-Compatible LLM

For complex domain types outside the offline template generator, point `refute` at any OpenAI-compatible endpoint. If an API call, safety check, or compile fails, `refute` falls back once to the deterministic template generator when parameter types are supported:

```bash
# OpenAI
OPENAI_API_KEY=sk-... refute --base origin/main --format json

# Gemini (OpenAI-compatible endpoint)
GEMINI_API_KEY=... refute --base origin/main

# Custom endpoint (proxy or local model)
REFUTE_LLM_URL=https://api.example.com/v1/chat/completions \
REFUTE_API_KEY=... \
REFUTE_LLM_MODEL=gpt-4o-mini \
refute --base origin/main
```

### Opt-in Kani Bounded Model Checking

```bash
refute --offline --kani --base origin/main
```

Runs `cargo kani` alongside `proptest` on eligible pure functions (including dual `lib+bin` targets) when `cargo-kani` is installed on `PATH`, and records Kani checks as `skipped` cleanly otherwise.

---

## Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | No counterexamples found (and no `error`/`timed_out` when `--fail-on-error` is off) |
| `1` | One or more counterexamples found (or `error`/`timed_out` with `--fail-on-error`) |
| `2` | Fatal CLI, git, config, or IO error |

---

## Scope, Limits & Safety

- **Supported targets (`proptest`):** Free functions (including `src/main.rs` and `src/bin/*.rs` in dual `lib+bin` crates), inherent `impl` associated functions and `self`/`&self` methods (for non-generic path types implementing `Default` or enums with a unit variant), and basic unconstrained or simple-bound (`Copy`, `Clone`, `PartialEq`, `Eq`, `Debug`, `Default`, `Ord`, `PartialOrd`, `Hash`) generic functions (monomorphized with `i32`).
- **Offline parameter strategies:** Primitives, `String`/`&str`, `Option`, `Vec`, slices (`&[T]`, `&[&str]`), `&Path`/`PathBuf`, `Result<T, E>`, `BTreeSet`/`HashSet`, `BTreeMap`/`HashMap`, fixed arrays `[T; 0..=16]`, shared `&T` references to supported types, and `impl Into<String>`/`AsRef<str>`/`AsRef<Path>`. Non-`std::path::Path` mismatches (such as `syn::Path`) and 0-arg CLI entrypoints reading process arguments are skipped cleanly.
- **Opt-in Kani backend:** Eligible non-generic, non-`impl` pure functions with supported input types when `cargo-kani` is installed.
- **Skipped constructs:** `async`, `unsafe`, `&mut self` methods, trait `impl`s, generic `impl` types, unsupported generic/const bounds, and private functions nested inside inline `mod` blocks.
- **Safety policy:** LLM-generated harnesses are AST- and token-checked via `syn` to reject `unsafe`, `extern crate`, `#[should_panic]`, `catch_unwind`, `std`/`core` aliasing or glob imports, grouped/direct `std::{fs,net,process,env,os,ffi,thread}` access, and compile-time/file macros (`include_str!`, `env!`, etc.). Compiled test binaries run with scrubbed/allowlisted environment variables and process-tree timeout cleanup (Unix process groups and Windows `taskkill /F /T /PID`).

---

## Contributing & License

If `refute` caught a panic before code review, consider leaving a star — it helps other Rust devs find it.

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
