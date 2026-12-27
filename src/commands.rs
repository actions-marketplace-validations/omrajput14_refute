use crate::config::{DEFAULT_CONFIG_FILE, load_config};
use crate::kani::is_kani_available;
use anyhow::{Context, Result};
use serde::Serialize;
use std::fs;
use std::path::Path;
use std::process::Command;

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

pub(crate) fn run_init(repo: &Path, force: bool, dry_run: bool, workflow_only: bool) -> Result<()> {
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
pub(crate) struct DoctorCheck {
    pub(crate) name: &'static str,
    pub(crate) status: &'static str,
    pub(crate) detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DoctorReport {
    pub(crate) repo: String,
    pub(crate) has_errors: bool,
    pub(crate) checks: Vec<DoctorCheck>,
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

pub(crate) fn collect_doctor_report(repo: &Path) -> DoctorReport {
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
            detail: "no root Cargo.toml (nested crates are still discovered per changed file)"
                .to_string(),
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

pub(crate) fn run_doctor(repo: &Path, json: bool) -> Result<bool> {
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
    use crate::config::RefuteConfig;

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
    fn doctor_reports_missing_nested_manifest_and_flags_invalid_config() {
        let tmp = tempfile::tempdir().unwrap();
        let clean = collect_doctor_report(tmp.path());
        assert!(clean.checks.iter().any(|c| c.name == "cargo"));
        assert!(clean.checks.iter().any(|c| {
            c.name == "cargo_manifest"
                && c.status == "info"
                && c.detail.contains("nested crates are still discovered")
        }));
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
