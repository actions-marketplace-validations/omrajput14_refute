use crate::ast::extract_changed_functions;
use crate::config::{DEFAULT_CONFIG_FILE, RefuteConfig, load_config};
use crate::diff::{
    collect_untracked_rust_files, merge_file_diffs, parse_unified_diff, read_git_index_file,
    run_git_diff, run_git_diff_staged,
};
use crate::generator::{
    GeneratorConfig, HarnessPlan, HarnessTargetMode, generate_harness, generate_via_template,
    sanitize_test_name,
};
use crate::kani::{KaniPlan, generate_kani_harness, is_kani_available, run_kani_harness};
use crate::model::{
    FunctionResult, GeneratorKind, RefuteReport, VerificationBackend, VerificationStatus,
};
use crate::report::{
    RegressionCandidate, save_regression_tests, to_github_annotations, to_json_pretty,
    to_markdown_comment, to_sarif_json, to_text_summary,
};
use crate::runner::{
    CrateInfo, PendingProptest, RunConfig, discover_crate_for_file, run_proptest_batch,
    run_proptest_harness, select_target_mode,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
    Markdown,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scaffold `.github/workflows/refute.yml` and `.refute.toml`
    Init {
        /// Path to the repository root
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Overwrite existing files
        #[arg(long)]
        force: bool,
        /// Show what would be written without creating files
        #[arg(long)]
        dry_run: bool,
        /// Only generate `.github/workflows/refute.yml` (skip `.refute.toml`)
        #[arg(long)]
        workflow_only: bool,
    },
    /// Check local toolchain, git repository, `.refute.toml`, LLM, and Kani setup
    Doctor {
        /// Path to the repository root
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Output diagnostic report as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "refute",
    version,
    about = "Find counterexamples in changed Rust functions using diff-scoped property testing"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Path to the Rust repository root
    #[arg(long, default_value = ".")]
    repo: PathBuf,

    /// Base git ref to diff from (e.g. origin/main or HEAD~1)
    #[arg(long)]
    base: Option<String>,

    /// Head git ref to diff to (defaults to working tree when --base is set, or HEAD)
    #[arg(long)]
    head: Option<String>,

    /// Read a unified diff from a file instead of invoking `git diff`
    #[arg(long)]
    diff_file: Option<PathBuf>,

    /// Check only staged git changes (`git diff --cached`), ideal for pre-commit hooks
    #[arg(long, conflicts_with_all = ["base", "head", "diff_file"])]
    staged: bool,

    /// Also check untracked, non-gitignored `.rs` files in the working tree
    #[arg(long, conflicts_with = "diff_file")]
    include_untracked: bool,

    /// Output format
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Optional file path to also write a GitHub PR comment in Markdown
    #[arg(long)]
    markdown_out: Option<PathBuf>,

    /// Optional file path to also write a SARIF 2.1.0 report
    #[arg(long)]
    sarif_out: Option<PathBuf>,

    /// Path to a `.refute.toml` configuration file (auto-detected at `<repo>/.refute.toml`)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Per-function test execution timeout in seconds (excludes compilation) [default: 60]
    #[arg(long)]
    timeout: Option<u64>,

    /// Harness compilation timeout in seconds [default: 180]
    #[arg(long)]
    build_timeout: Option<u64>,

    /// Number of proptest cases per function [default: 256]
    #[arg(long)]
    cases: Option<u32>,

    /// Fixed RNG seed for deterministic `proptest` execution
    #[arg(long)]
    seed: Option<u64>,

    /// Skip LLM calls and use the deterministic panic-hunting template generator
    #[arg(long)]
    offline: bool,

    /// OpenAI-compatible chat completions API URL
    #[arg(long, env = "REFUTE_LLM_URL")]
    llm_url: Option<String>,

    /// Model name for LLM harness generation
    #[arg(long, env = "REFUTE_LLM_MODEL")]
    llm_model: Option<String>,

    /// API key for LLM harness generation
    #[arg(long, env = "REFUTE_API_KEY")]
    llm_api_key: Option<String>,

    /// Shared Cargo target directory (defaults to $CARGO_TARGET_DIR or OS temp cache)
    #[arg(long)]
    target_dir: Option<PathBuf>,

    /// Exit with code 1 if any function ends in `error` or `timed_out`
    #[arg(long)]
    fail_on_error: bool,

    /// Only list changed functions without generating or running harnesses
    #[arg(long)]
    list_only: bool,

    /// Also run Kani bounded model checking on eligible changed functions
    #[arg(long)]
    kani: bool,

    /// Emit GitHub Actions workflow annotations (`::error` / `::warning`) to stderr
    #[arg(long)]
    annotations: bool,

    /// Save compilable counterexample regression tests (defaults to <crate>/tests/refute_regressions.rs)
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "tests/refute_regressions.rs",
        value_name = "PATH"
    )]
    save_tests: Option<PathBuf>,
}

pub fn run_cli() -> ExitCode {
    match run() {
        Ok(should_fail) => {
            if should_fail {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("refute error: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn is_cargo_subcommand_invocation(raw_args: &[String]) -> bool {
    let Some(argv0) = raw_args.first() else {
        return false;
    };
    let stem = Path::new(argv0)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    stem == "cargo-refute" && raw_args.get(1).is_some_and(|arg| arg == "refute")
}

fn run() -> Result<bool> {
    let mut raw_args: Vec<String> = std::env::args().collect();
    if is_cargo_subcommand_invocation(&raw_args) {
        raw_args.remove(1);
    }
    let cli = Cli::parse_from(raw_args);

    if let Some(command) = cli.command {
        return match command {
            Commands::Init {
                repo,
                force,
                dry_run,
                workflow_only,
            } => {
                run_init(&repo, force, dry_run, workflow_only)?;
                Ok(false)
            }
            Commands::Doctor { repo, json } => run_doctor(&repo, json),
        };
    }

    let repo_root = cli
        .repo
        .canonicalize()
        .with_context(|| format!("repository path `{}` does not exist", cli.repo.display()))?;

    let loaded_config = load_config(&repo_root, cli.config.as_deref())?;
    let cfg = loaded_config
        .as_ref()
        .map(|(_, c)| c.clone())
        .unwrap_or_else(RefuteConfig::default);

    let effective_timeout = cli.timeout.or(cfg.timeout).unwrap_or(60);
    let effective_build_timeout = cli.build_timeout.or(cfg.build_timeout).unwrap_or(180);
    let effective_cases = cli.cases.or(cfg.cases).unwrap_or(256);
    let effective_offline = cli.offline || cfg.offline.unwrap_or(false);
    let effective_kani = cli.kani || cfg.kani.unwrap_or(false);
    let effective_fail_on_error = cli.fail_on_error || cfg.fail_on_error.unwrap_or(false);
    let effective_annotations = cli.annotations || cfg.annotations.unwrap_or(false);
    let effective_seed = cli.seed.or(cfg.seed);

    let diff_text = match (&cli.diff_file, cli.staged) {
        (Some(path), _) => fs::read_to_string(path)
            .with_context(|| format!("failed to read diff file `{}`", path.display()))?,
        (None, true) => run_git_diff_staged(&repo_root)?,
        (None, false) => run_git_diff(&repo_root, cli.base.as_deref(), cli.head.as_deref())?,
    };

    let mut file_diffs = parse_unified_diff(&diff_text);
    if cli.include_untracked {
        let untracked = collect_untracked_rust_files(&repo_root)?;
        file_diffs = merge_file_diffs(file_diffs, untracked);
    }
    let gen_config = GeneratorConfig {
        offline: effective_offline,
        api_url: cli.llm_url.clone(),
        api_key: cli.llm_api_key.clone(),
        model: cli.llm_model.clone(),
        cases: effective_cases,
    };
    let run_config = RunConfig {
        timeout_secs: effective_timeout,
        build_timeout_secs: effective_build_timeout,
        target_dir: cli.target_dir.clone(),
        seed: effective_seed,
    };

    let scratch = tempfile::tempdir().context("failed to create temporary scratch directory")?;
    let mut crate_cache: HashMap<PathBuf, Option<CrateInfo>> = HashMap::new();
    let mut results: Vec<Option<FunctionResult>> = Vec::new();
    let mut pending_proptests: Vec<PendingProptest> = Vec::new();
    let mut pending_indices: Vec<usize> = Vec::new();

    for file_diff in &file_diffs {
        if cfg.is_file_excluded(&file_diff.path) {
            continue;
        }
        let abs_path = repo_root.join(&file_diff.path);
        if !abs_path.is_file() {
            continue;
        }
        let source = if cli.staged {
            read_git_index_file(&repo_root, &file_diff.path)
                .or_else(|_| fs::read_to_string(&abs_path))
                .with_context(|| format!("failed to read `{}`", abs_path.display()))?
        } else {
            fs::read_to_string(&abs_path)
                .with_context(|| format!("failed to read `{}`", abs_path.display()))?
        };
        let cache_key = abs_path.parent().unwrap_or(&repo_root).to_path_buf();
        let crate_info = match crate_cache.get(&cache_key) {
            Some(cached) => cached.clone(),
            None => {
                let discovered = discover_crate_for_file(&repo_root, &file_diff.path)?;
                crate_cache.insert(cache_key, discovered.clone());
                discovered
            }
        };
        let crate_name = crate_info.as_ref().map(|c| c.package_name.as_str());

        let changed_fns = extract_changed_functions(
            crate_name,
            &file_diff.path,
            &source,
            &file_diff.changed_lines,
        )?;

        for func in changed_fns {
            if cfg.is_function_excluded(&func.name, &func.qualified_path) {
                results.push(Some(FunctionResult {
                    function: func,
                    status: VerificationStatus::Skipped,
                    backend: VerificationBackend::Proptest,
                    harness: None,
                    counterexample: None,
                    duration_ms: 0,
                    message: Some("excluded by .refute.toml".to_string()),
                }));
                continue;
            }
            if cli.list_only {
                results.push(Some(FunctionResult {
                    function: func,
                    status: VerificationStatus::Skipped,
                    backend: VerificationBackend::Proptest,
                    harness: None,
                    counterexample: None,
                    duration_ms: 0,
                    message: Some("skipped execution (--list-only)".to_string()),
                }));
                continue;
            }

            let target_mode = select_target_mode(&func, crate_info.as_ref());
            match generate_harness(&func, target_mode, &gen_config) {
                Ok(HarnessPlan::Ready(harness)) => {
                    let slot = results.len();
                    results.push(None);
                    pending_indices.push(slot);
                    pending_proptests.push(PendingProptest {
                        func: func.clone(),
                        harness,
                        crate_info: crate_info.clone(),
                        target_mode,
                    });
                }
                Ok(HarnessPlan::Skip(reason)) => {
                    results.push(Some(FunctionResult {
                        function: func.clone(),
                        status: VerificationStatus::Skipped,
                        backend: VerificationBackend::Proptest,
                        harness: None,
                        counterexample: None,
                        duration_ms: 0,
                        message: Some(reason),
                    }));
                }
                Err(err) => {
                    results.push(Some(FunctionResult {
                        function: func.clone(),
                        status: VerificationStatus::Error,
                        backend: VerificationBackend::Proptest,
                        harness: None,
                        counterexample: None,
                        duration_ms: 0,
                        message: Some(format!("harness generation failed: {err:#}")),
                    }));
                }
            }

            if effective_kani {
                match generate_kani_harness(&func, target_mode) {
                    KaniPlan::Ready(kani_harness) => {
                        let kani_res = run_kani_harness(
                            &func,
                            &kani_harness,
                            crate_info.as_ref(),
                            target_mode,
                            &repo_root,
                            scratch.path(),
                            &run_config,
                        )?;
                        results.push(Some(kani_res));
                    }
                    KaniPlan::Skip(reason) => {
                        results.push(Some(FunctionResult {
                            function: func,
                            status: VerificationStatus::Skipped,
                            backend: VerificationBackend::Kani,
                            harness: None,
                            counterexample: None,
                            duration_ms: 0,
                            message: Some(reason),
                        }));
                    }
                }
            }
        }
    }

    if !pending_proptests.is_empty() {
        let batch_results =
            run_proptest_batch(&pending_proptests, &repo_root, scratch.path(), &run_config)?;
        for ((slot, item), mut res) in pending_indices
            .into_iter()
            .zip(pending_proptests)
            .zip(batch_results)
        {
            // If an LLM-generated harness errored (e.g. failed to compile),
            // fall back once to the deterministic template generator.
            if res.status == VerificationStatus::Error
                && matches!(item.harness.generator, GeneratorKind::Llm { .. })
            {
                let test_name = sanitize_test_name(&item.func);
                if let Ok(HarnessPlan::Ready(mut fallback)) = generate_via_template(
                    &item.func,
                    &test_name,
                    item.target_mode,
                    gen_config.cases,
                ) {
                    let llm_err = res.message.clone().unwrap_or_default();
                    fallback.notes.push(format!(
                        "LLM harness failed execution/build ({llm_err}); fell back to template."
                    ));
                    let fallback_scratch = scratch.path().join("fallback");
                    res = run_proptest_harness(
                        &item.func,
                        &fallback,
                        item.crate_info.as_ref(),
                        item.target_mode,
                        &repo_root,
                        &fallback_scratch,
                        &run_config,
                    )?;
                }
            }
            results[slot] = Some(res);
        }
    }

    let final_results: Vec<FunctionResult> = results.into_iter().flatten().collect();
    let report =
        RefuteReport::from_results(cli.base, cli.head, final_results).with_seed(effective_seed);
    if let Some(md_path) = &cli.markdown_out {
        if let Some(parent) = md_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::write(md_path, to_markdown_comment(&report))
            .with_context(|| format!("failed to write markdown output `{}`", md_path.display()))?;
    }
    if let Some(sarif_path) = &cli.sarif_out {
        if let Some(parent) = sarif_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::write(sarif_path, to_sarif_json(&report)?)
            .with_context(|| format!("failed to write SARIF output `{}`", sarif_path.display()))?;
    }

    match cli.format {
        OutputFormat::Json => println!("{}", to_json_pretty(&report)?),
        OutputFormat::Text => print!("{}", to_text_summary(&report)),
        OutputFormat::Markdown => print!("{}", to_markdown_comment(&report)),
    }

    if effective_annotations {
        eprint!("{}", to_github_annotations(&report));
    }

    if let Some(save_path) = &cli.save_tests {
        let candidates: Vec<RegressionCandidate<'_>> = report
            .results
            .iter()
            .map(|result| {
                let abs_path = repo_root.join(&result.function.file_path);
                let cache_key = abs_path.parent().unwrap_or(&repo_root).to_path_buf();
                let crate_info = crate_cache.get(&cache_key).and_then(|c| c.as_ref());
                let is_external_crate = select_target_mode(&result.function, crate_info)
                    == HarnessTargetMode::ExternalCrate;
                RegressionCandidate {
                    result,
                    crate_manifest_dir: crate_info.map(|c| c.manifest_dir.clone()),
                    is_external_crate,
                }
            })
            .collect();
        let saved = save_regression_tests(&candidates, &repo_root, save_path)?;
        if saved.tests_added > 0 {
            let paths: Vec<String> = saved
                .files_written
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            eprintln!(
                "refute: saved {} regression test(s) to {}",
                saved.tests_added,
                paths.join(", ")
            );
        } else if saved.tests_skipped_existing > 0 {
            eprintln!(
                "refute: {} regression test(s) already present",
                saved.tests_skipped_existing
            );
        } else if saved.tests_skipped_non_external > 0 {
            eprintln!(
                "refute: skipped {} non-public or shrunk counterexample(s) that cannot be saved automatically",
                saved.tests_skipped_non_external
            );
        }
    }

    let should_fail =
        report.has_failures() || (effective_fail_on_error && report.has_errors_or_timeouts());
    Ok(should_fail)
}

fn default_workflow_yaml() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        "\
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

      - uses: omrajput14/refute@v{version}
        with:
          offline: \"true\" # or omit and pass llm-api-key: ${{{{ secrets.OPENAI_API_KEY }}}}
"
    )
}

fn default_config_toml() -> &'static str {
    "\
# Repository defaults for `refute` (CLI flags override these values).
# cases = 256
# timeout = 60
# build_timeout = 180
# offline = false
# kani = false
# fail_on_error = false
# annotations = false
# seed = 42
exclude = []
exclude_functions = []
"
}

fn run_init(repo: &Path, force: bool, dry_run: bool, workflow_only: bool) -> Result<()> {
    let mut targets = vec![(
        repo.join(".github").join("workflows").join("refute.yml"),
        default_workflow_yaml(),
    )];
    if !workflow_only {
        targets.push((
            repo.join(DEFAULT_CONFIG_FILE),
            default_config_toml().to_string(),
        ));
    }

    for (path, content) in targets {
        if path.exists() && !force {
            println!(
                "skipped {} (already exists; pass --force to overwrite)",
                path.display()
            );
            continue;
        }
        let (verb, past) = if path.exists() {
            ("overwrite", "overwrote")
        } else {
            ("create", "created")
        };
        if dry_run {
            println!("would {verb} {}", path.display());
            continue;
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory `{}`", parent.display()))?;
        }
        fs::write(&path, content)
            .with_context(|| format!("failed to write `{}`", path.display()))?;
        println!("{past} {}", path.display());
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DoctorCheck {
    name: &'static str,
    status: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DoctorReport {
    repo: String,
    has_errors: bool,
    checks: Vec<DoctorCheck>,
}

fn command_version(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

fn collect_doctor_report(repo: &Path) -> DoctorReport {
    let mut checks = Vec::new();
    let mut has_errors = false;

    match command_version("cargo", &["--version"]) {
        Some(ver) => checks.push(DoctorCheck {
            name: "cargo",
            status: "ok",
            detail: ver,
            hint: None,
        }),
        None => {
            has_errors = true;
            checks.push(DoctorCheck {
                name: "cargo",
                status: "error",
                detail: "cargo not found on PATH".to_string(),
                hint: Some("Install Rust via https://rustup.rs".to_string()),
            });
        }
    }

    match command_version("rustc", &["--version"]) {
        Some(ver) => checks.push(DoctorCheck {
            name: "rustc",
            status: "ok",
            detail: ver,
            hint: None,
        }),
        None => {
            has_errors = true;
            checks.push(DoctorCheck {
                name: "rustc",
                status: "error",
                detail: "rustc not found on PATH".to_string(),
                hint: Some("Install Rust via https://rustup.rs".to_string()),
            });
        }
    }

    let git_ver = command_version("git", &["--version"]);
    match &git_ver {
        Some(ver) => checks.push(DoctorCheck {
            name: "git",
            status: "ok",
            detail: ver.clone(),
            hint: None,
        }),
        None => checks.push(DoctorCheck {
            name: "git",
            status: "warn",
            detail: "git not found on PATH".to_string(),
            hint: Some("Install git or pass --diff-file when running refute".to_string()),
        }),
    }

    let is_git_repo = git_ver.is_some()
        && Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .is_ok_and(|o| o.status.success());
    checks.push(if is_git_repo {
        DoctorCheck {
            name: "git_repo",
            status: "ok",
            detail: "repository is a git work tree".to_string(),
            hint: None,
        }
    } else {
        DoctorCheck {
            name: "git_repo",
            status: "warn",
            detail: format!("`{}` is not inside a git work tree", repo.display()),
            hint: Some("Run inside a git repository or pass --diff-file".to_string()),
        }
    });

    if repo.join("Cargo.toml").is_file() {
        checks.push(DoctorCheck {
            name: "cargo_manifest",
            status: "ok",
            detail: "found Cargo.toml".to_string(),
            hint: None,
        });
    } else {
        checks.push(DoctorCheck {
            name: "cargo_manifest",
            status: "info",
            detail: "no Cargo.toml at repository root (standalone mode will be used)".to_string(),
            hint: None,
        });
    }

    match load_config(repo, None) {
        Ok(Some((path, _))) => checks.push(DoctorCheck {
            name: "config",
            status: "ok",
            detail: format!("loaded {}", path.display()),
            hint: None,
        }),
        Ok(None) => checks.push(DoctorCheck {
            name: "config",
            status: "info",
            detail: format!("no {DEFAULT_CONFIG_FILE} found (using built-in defaults)"),
            hint: Some("Run `refute init` to scaffold `.refute.toml`".to_string()),
        }),
        Err(err) => {
            has_errors = true;
            checks.push(DoctorCheck {
                name: "config",
                status: "error",
                detail: format!("{err:#}"),
                hint: Some(format!(
                    "Fix syntax or unknown keys in {DEFAULT_CONFIG_FILE}"
                )),
            });
        }
    }

    if is_kani_available() {
        checks.push(DoctorCheck {
            name: "kani",
            status: "ok",
            detail: "cargo-kani is installed".to_string(),
            hint: None,
        });
    } else {
        checks.push(DoctorCheck {
            name: "kani",
            status: "info",
            detail: "cargo-kani is not installed (optional --kani backend)".to_string(),
            hint: Some(
                "Install via `cargo install --locked kani-verifier && cargo kani setup`"
                    .to_string(),
            ),
        });
    }

    let key_source = ["REFUTE_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"]
        .into_iter()
        .find(|var| std::env::var(var).is_ok_and(|v| !v.trim().is_empty()));
    let has_custom_url = std::env::var("REFUTE_LLM_URL").is_ok_and(|v| !v.trim().is_empty());
    match (key_source, has_custom_url) {
        (Some(var), true) => checks.push(DoctorCheck {
            name: "llm",
            status: "ok",
            detail: format!("configured via {var} with REFUTE_LLM_URL"),
            hint: None,
        }),
        (Some(var), false) => checks.push(DoctorCheck {
            name: "llm",
            status: "ok",
            detail: format!("configured via {var}"),
            hint: None,
        }),
        (None, true) => checks.push(DoctorCheck {
            name: "llm",
            status: "warn",
            detail: "REFUTE_LLM_URL is set without an API key env var".to_string(),
            hint: Some("Set REFUTE_API_KEY (or pass --offline)".to_string()),
        }),
        (None, false) => checks.push(DoctorCheck {
            name: "llm",
            status: "info",
            detail: "no LLM API key configured (deterministic offline template mode will be used)"
                .to_string(),
            hint: Some(
                "Set REFUTE_API_KEY, OPENAI_API_KEY, or GEMINI_API_KEY to enable LLM synthesis"
                    .to_string(),
            ),
        }),
    }

    DoctorReport {
        repo: repo.display().to_string(),
        has_errors,
        checks,
    }
}

fn run_doctor(repo: &Path, json: bool) -> Result<bool> {
    let report = collect_doctor_report(repo);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("refute doctor ({})", report.repo);
        for check in &report.checks {
            let tag = match check.status {
                "ok" => "OK",
                "warn" => "WARN",
                "error" => "ERROR",
                _ => "INFO",
            };
            println!("  [{tag:<5}] {:<15} {}", check.name, check.detail);
            if let Some(hint) = &check.hint {
                println!("          hint: {hint}");
            }
        }
    }
    Ok(report.has_errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_subcommand_only_for_cargo_refute() {
        assert!(is_cargo_subcommand_invocation(&[
            "/usr/local/bin/cargo-refute".to_string(),
            "refute".to_string(),
            "--offline".to_string(),
        ]));
        assert!(!is_cargo_subcommand_invocation(&[
            "/usr/local/bin/refute".to_string(),
            "refute".to_string(),
        ]));
    }

    #[test]
    fn parses_top_level_flags_and_init_subcommand() {
        let top = Cli::try_parse_from(["refute", "--offline", "--cases", "64", "--seed", "7"])
            .expect("top-level flags should parse");
        assert!(top.command.is_none());
        assert!(top.offline);
        assert_eq!(top.cases, Some(64));
        assert_eq!(top.seed, Some(7));

        let init = Cli::try_parse_from(["refute", "init", "--dry-run", "--workflow-only"])
            .expect("init subcommand should parse");
        assert!(matches!(
            init.command,
            Some(Commands::Init {
                dry_run: true,
                workflow_only: true,
                ..
            })
        ));
    }

    #[test]
    fn init_scaffolds_respects_dry_run_skip_existing_force_and_workflow_only() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let wf = repo.join(".github/workflows/refute.yml");
        let cfg = repo.join(DEFAULT_CONFIG_FILE);

        run_init(repo, false, true, false).unwrap();
        assert!(!wf.exists());
        assert!(!cfg.exists());

        run_init(repo, false, false, false).unwrap();
        assert!(wf.exists());
        assert!(cfg.exists());
        let wf_text = fs::read_to_string(&wf).unwrap();
        assert!(wf_text.contains(&format!("omrajput14/refute@v{}", env!("CARGO_PKG_VERSION"))));
        let cfg_text = fs::read_to_string(&cfg).unwrap();
        assert!(toml::from_str::<RefuteConfig>(&cfg_text).is_ok());

        fs::write(&cfg, "# custom\n").unwrap();
        run_init(repo, false, false, false).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "# custom\n");

        run_init(repo, true, false, false).unwrap();
        assert!(fs::read_to_string(&cfg).unwrap().contains("exclude = []"));

        let tmp2 = tempfile::tempdir().unwrap();
        run_init(tmp2.path(), false, false, true).unwrap();
        assert!(tmp2.path().join(".github/workflows/refute.yml").exists());
        assert!(!tmp2.path().join(DEFAULT_CONFIG_FILE).exists());
    }

    #[test]
    fn parses_doctor_subcommand_and_flags_invalid_config() {
        let parsed =
            Cli::try_parse_from(["refute", "doctor", "--json"]).expect("doctor should parse");
        assert!(matches!(
            parsed.command,
            Some(Commands::Doctor { json: true, .. })
        ));

        let tmp = tempfile::tempdir().unwrap();
        let clean = collect_doctor_report(tmp.path());
        assert!(clean.checks.iter().any(|c| c.name == "cargo"));
        assert!(
            clean
                .checks
                .iter()
                .any(|c| c.name == "config" && c.status == "info")
        );

        fs::write(tmp.path().join(DEFAULT_CONFIG_FILE), "bogus_key = 1\n").unwrap();
        let invalid = collect_doctor_report(tmp.path());
        assert!(invalid.has_errors);
        assert!(
            invalid
                .checks
                .iter()
                .any(|c| c.name == "config" && c.status == "error")
        );
    }
}
