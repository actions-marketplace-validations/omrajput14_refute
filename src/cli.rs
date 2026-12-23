use crate::ast::extract_changed_functions;
use crate::diff::{parse_unified_diff, run_git_diff};
use crate::generator::{GeneratorConfig, HarnessPlan, LlmProvider, generate_harness};
use crate::model::{FunctionResult, RefuteReport, VerificationStatus};
use crate::report::{to_json_pretty, to_text_summary};
use crate::runner::{RunConfig, discover_crate_for_file, run_proptest_harness};
use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProviderArg {
    Openai,
    Anthropic,
    Gemini,
}

impl From<ProviderArg> for LlmProvider {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Openai => LlmProvider::OpenAiCompatible,
            ProviderArg::Anthropic => LlmProvider::Anthropic,
            ProviderArg::Gemini => LlmProvider::Gemini,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "refute",
    version,
    about = "Find counterexamples in changed Rust functions using diff-scoped property testing"
)]
struct Cli {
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

    /// Output format
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Per-function verification timeout in seconds
    #[arg(long, default_value_t = 60)]
    timeout: u64,

    /// Number of proptest cases per function
    #[arg(long, default_value_t = 256)]
    cases: u32,

    /// Skip LLM calls and use the deterministic panic-hunting template generator
    #[arg(long)]
    offline: bool,

    /// LLM provider override
    #[arg(long, value_enum)]
    llm_provider: Option<ProviderArg>,

    /// Custom OpenAI-compatible or provider API URL
    #[arg(long, env = "REFUTE_LLM_URL")]
    llm_url: Option<String>,

    /// Model name for LLM harness generation
    #[arg(long, env = "REFUTE_LLM_MODEL")]
    llm_model: Option<String>,

    /// API key for LLM harness generation
    #[arg(long, env = "REFUTE_API_KEY")]
    llm_api_key: Option<String>,

    /// Optional shared Cargo target dir for harness compilation
    #[arg(long)]
    target_dir: Option<PathBuf>,

    /// Only list changed functions without generating or running harnesses
    #[arg(long)]
    list_only: bool,
}

pub fn run_cli() -> ExitCode {
    match run() {
        Ok(has_failures) => {
            if has_failures {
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

fn run() -> Result<bool> {
    let mut raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).is_some_and(|arg| arg == "refute") {
        raw_args.remove(1);
    }
    let cli = Cli::parse_from(raw_args);

    let repo_root = cli
        .repo
        .canonicalize()
        .with_context(|| format!("repository path `{}` does not exist", cli.repo.display()))?;

    let diff_text = match &cli.diff_file {
        Some(path) => fs::read_to_string(path)
            .with_context(|| format!("failed to read diff file `{}`", path.display()))?,
        None => run_git_diff(&repo_root, cli.base.as_deref(), cli.head.as_deref())?,
    };

    let file_diffs = parse_unified_diff(&diff_text);
    let gen_config = GeneratorConfig {
        offline: cli.offline,
        provider: cli.llm_provider.map(Into::into),
        api_url: cli.llm_url.clone(),
        api_key: cli.llm_api_key.clone(),
        model: cli.llm_model.clone(),
        cases: cli.cases,
    };
    let run_config = RunConfig {
        timeout_secs: cli.timeout,
        target_dir: cli.target_dir.clone(),
    };

    let scratch = tempfile::tempdir().context("failed to create temporary scratch directory")?;
    let mut results = Vec::new();

    for file_diff in &file_diffs {
        let abs_path = repo_root.join(&file_diff.path);
        if !abs_path.is_file() {
            continue;
        }
        let source = fs::read_to_string(&abs_path)
            .with_context(|| format!("failed to read `{}`", abs_path.display()))?;
        let crate_info = discover_crate_for_file(&repo_root, &file_diff.path)?;
        let crate_name = crate_info.as_ref().map(|c| c.package_name.as_str());
        let crate_has_lib = crate_info.as_ref().is_some_and(|c| c.has_lib);

        let changed_fns = extract_changed_functions(
            crate_name,
            &file_diff.path,
            &source,
            &file_diff.changed_lines,
        )?;

        for func in changed_fns {
            if cli.list_only {
                results.push(FunctionResult {
                    function: func,
                    status: VerificationStatus::Skipped,
                    harness: None,
                    counterexample: None,
                    duration_ms: 0,
                    message: Some("skipped execution (--list-only)".to_string()),
                });
                continue;
            }

            match generate_harness(&func, crate_has_lib, &gen_config) {
                Ok(HarnessPlan::Ready(harness)) => {
                    let res = run_proptest_harness(
                        &func,
                        &harness,
                        crate_info.as_ref(),
                        scratch.path(),
                        &run_config,
                    )?;
                    results.push(res);
                }
                Ok(HarnessPlan::Skip(reason)) => {
                    results.push(FunctionResult {
                        function: func,
                        status: VerificationStatus::Skipped,
                        harness: None,
                        counterexample: None,
                        duration_ms: 0,
                        message: Some(reason),
                    });
                }
                Err(err) => {
                    results.push(FunctionResult {
                        function: func,
                        status: VerificationStatus::Error,
                        harness: None,
                        counterexample: None,
                        duration_ms: 0,
                        message: Some(format!("harness generation failed: {err:#}")),
                    });
                }
            }
        }
    }

    let report = RefuteReport::from_results(cli.base, cli.head, results);
    match cli.format {
        OutputFormat::Json => println!("{}", to_json_pretty(&report)?),
        OutputFormat::Text => print!("{}", to_text_summary(&report)),
    }

    Ok(report.has_failures())
}
