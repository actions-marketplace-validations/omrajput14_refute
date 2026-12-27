use crate::generator::HarnessTargetMode;
use crate::model::{
    ChangedFunction, Counterexample, FnParam, FunctionResult, GeneratedHarness,
    VerificationBackend, VerificationStatus,
};
use crate::sandbox::{
    ProcessOutput, apply_strict_test_env, copy_dir_filtered, escape_toml_str,
    resolve_and_absolutize_deps, resolve_workspace_package_fields, run_with_timeout,
    scrub_secret_env,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ResolvedDep {
    pub name: String,
    pub rename: Option<String>,
    pub req: String,
    pub path: Option<PathBuf>,
    pub kind: Option<String>,
    pub optional: bool,
    pub uses_default_features: bool,
    pub features: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BinTarget {
    pub name: String,
    pub src_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CrateInfo {
    pub manifest_dir: PathBuf,
    pub package_name: String,
    pub version: String,
    pub edition: String,
    pub has_lib: bool,
    pub bin_targets: Vec<BinTarget>,
    pub dependencies: Vec<ResolvedDep>,
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub timeout_secs: u64,
    pub build_timeout_secs: u64,
    pub target_dir: Option<PathBuf>,
    pub seed: Option<u64>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 60,
            build_timeout_secs: 180,
            target_dir: None,
            seed: None,
        }
    }
}

/// Discovers the Cargo package enclosing `file_path` using `cargo metadata`.
pub fn discover_crate_for_file(repo_root: &Path, file_path: &str) -> Result<Option<CrateInfo>> {
    let abs_file = repo_root.join(file_path);
    let mut dir = abs_file.parent().unwrap_or(repo_root);
    let canon_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());

    let mut found_manifest: Option<PathBuf> = None;
    loop {
        let candidate = dir.join("Cargo.toml");
        if candidate.is_file() {
            let content = fs::read_to_string(&candidate)
                .with_context(|| format!("failed to read `{}`", candidate.display()))?;
            let parsed: toml::Value = toml::from_str(&content)
                .with_context(|| format!("failed to parse `{}`", candidate.display()))?;
            if parsed.get("package").is_some() {
                found_manifest = Some(candidate);
                break;
            }
        }

        let canon_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        if canon_dir == canon_root {
            break;
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }

    let Some(manifest_path) = found_manifest else {
        return Ok(None);
    };

    let output = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(&manifest_path)
        .output()
        .context("failed to execute `cargo metadata`")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("`cargo metadata` failed: {}", stderr.trim());
    }

    let meta: Value =
        serde_json::from_slice(&output.stdout).context("invalid JSON from `cargo metadata`")?;
    let canon_manifest = manifest_path
        .canonicalize()
        .unwrap_or_else(|_| manifest_path.clone());

    let packages = meta["packages"]
        .as_array()
        .context("missing `packages` in `cargo metadata`")?;

    for pkg in packages {
        let Some(pkg_manifest_str) = pkg["manifest_path"].as_str() else {
            continue;
        };
        let pkg_manifest = PathBuf::from(pkg_manifest_str);
        let canon_pkg_manifest = pkg_manifest.canonicalize().unwrap_or(pkg_manifest);
        if canon_pkg_manifest == canon_manifest {
            let package_name = pkg["name"]
                .as_str()
                .context("missing package name in `cargo metadata`")?
                .to_string();
            let version = pkg["version"].as_str().unwrap_or("0.1.0").to_string();
            let edition = pkg["edition"].as_str().unwrap_or("2021").to_string();
            let has_lib = pkg["targets"].as_array().is_some_and(|targets| {
                targets.iter().any(|t| {
                    t["kind"].as_array().is_some_and(|kinds| {
                        kinds.iter().any(|k| {
                            matches!(
                                k.as_str(),
                                Some(
                                    "lib"
                                        | "rlib"
                                        | "dylib"
                                        | "staticlib"
                                        | "cdylib"
                                        | "proc-macro"
                                )
                            )
                        })
                    })
                })
            });
            let bin_targets: Vec<BinTarget> = pkg["targets"]
                .as_array()
                .map(|targets| {
                    targets
                        .iter()
                        .filter_map(|t| {
                            let is_bin = t["kind"].as_array().is_some_and(|kinds| {
                                kinds.iter().any(|k| k.as_str() == Some("bin"))
                            });
                            if !is_bin {
                                return None;
                            }
                            let name = t["name"].as_str()?.to_string();
                            let src_path = PathBuf::from(t["src_path"].as_str()?);
                            Some(BinTarget {
                                name,
                                src_path: src_path.canonicalize().unwrap_or(src_path),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let dependencies = pkg["dependencies"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|d| {
                            Some(ResolvedDep {
                                name: d["name"].as_str()?.to_string(),
                                rename: d["rename"].as_str().map(ToOwned::to_owned),
                                req: d["req"].as_str().unwrap_or("*").to_string(),
                                path: d["path"].as_str().map(PathBuf::from),
                                kind: d["kind"].as_str().map(ToOwned::to_owned),
                                optional: d["optional"].as_bool().unwrap_or(false),
                                uses_default_features: d["uses_default_features"]
                                    .as_bool()
                                    .unwrap_or(true),
                                features: d["features"]
                                    .as_array()
                                    .map(|f| {
                                        f.iter()
                                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let manifest_dir = manifest_path.parent().unwrap_or(repo_root).to_path_buf();

            return Ok(Some(CrateInfo {
                manifest_dir,
                package_name,
                version,
                edition,
                has_lib,
                bin_targets,
                dependencies,
            }));
        }
    }

    Ok(None)
}

fn is_binary_file_path(file_path: &str, info: &CrateInfo) -> bool {
    let normalized = file_path.replace('\\', "/");
    if normalized == "src/main.rs"
        || normalized.ends_with("/src/main.rs")
        || normalized.starts_with("src/bin/")
        || normalized.contains("/src/bin/")
    {
        return true;
    }
    info.bin_targets.iter().any(|b| {
        b.src_path
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with(&normalized)
    })
}

/// Determines how a changed function should be compiled and invoked.
pub fn select_target_mode(
    func: &ChangedFunction,
    crate_info: Option<&CrateInfo>,
) -> HarnessTargetMode {
    match crate_info {
        Some(info)
            if info.has_lib && func.is_pub && !is_binary_file_path(&func.file_path, info) =>
        {
            HarnessTargetMode::ExternalCrate
        }
        Some(_) => HarnessTargetMode::InCrateModule,
        None => HarnessTargetMode::StandaloneInline,
    }
}

#[derive(Debug, Clone)]
pub struct PendingProptest {
    pub func: ChangedFunction,
    pub harness: GeneratedHarness,
    pub crate_info: Option<CrateInfo>,
    pub target_mode: HarnessTargetMode,
}

fn default_target_dir(config: &RunConfig) -> PathBuf {
    config
        .target_dir
        .clone()
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| std::env::temp_dir().join("refute-target-cache"))
}

/// Compiles `proptest` harnesses in batches grouped by crate and target mode,
/// falling back to isolated per-function compilation if a batch build fails.
pub fn run_proptest_batch(
    items: &[PendingProptest],
    repo_root: &Path,
    scratch_root: &Path,
    config: &RunConfig,
) -> Result<Vec<FunctionResult>> {
    let mut ordered: Vec<Option<FunctionResult>> = vec![None; items.len()];

    type BatchKey = (u8, Option<PathBuf>, Vec<String>);
    let mut groups: BTreeMap<BatchKey, Vec<usize>> = BTreeMap::new();

    for (idx, item) in items.iter().enumerate() {
        let mode_tag = match item.target_mode {
            HarnessTargetMode::ExternalCrate => 0,
            HarnessTargetMode::InCrateModule => 1,
            HarnessTargetMode::StandaloneInline => 2,
        };
        let manifest_dir = item.crate_info.as_ref().map(|c| c.manifest_dir.clone());
        let target_args = match (&item.target_mode, &item.crate_info) {
            (HarnessTargetMode::InCrateModule, Some(info)) => {
                let abs_target = repo_root.join(&item.func.file_path);
                let rel = abs_target
                    .strip_prefix(&info.manifest_dir)
                    .unwrap_or(&abs_target);
                select_cargo_target_args(info, &abs_target, rel)
            }
            _ => Vec::new(),
        };
        groups
            .entry((mode_tag, manifest_dir, target_args))
            .or_default()
            .push(idx);
    }

    for (group_idx, ((mode_tag, _, target_args), indices)) in groups.into_iter().enumerate() {
        if indices.len() == 1 {
            let idx = indices[0];
            let item = &items[idx];
            let res = run_proptest_harness(
                &item.func,
                &item.harness,
                item.crate_info.as_ref(),
                item.target_mode,
                repo_root,
                scratch_root,
                config,
            )?;
            ordered[idx] = Some(res);
            continue;
        }

        let batch_dir = scratch_root.join(format!("batch_{group_idx}"));
        fs::create_dir_all(&batch_dir)?;
        let target_dir = default_target_dir(config);
        let first_item = &items[indices[0]];

        let (manifest_path, build_args, lock_cache_path) = if mode_tag == 1 {
            let info = first_item
                .crate_info
                .as_ref()
                .context("InCrateModule batch requires CrateInfo")?;
            let crate_copy = prepare_in_crate_copy(info, &batch_dir)?;
            let mut by_file: BTreeMap<String, Vec<&PendingProptest>> = BTreeMap::new();
            for &idx in &indices {
                let item = &items[idx];
                by_file
                    .entry(item.func.file_path.clone())
                    .or_default()
                    .push(item);
            }
            for (file_path, file_items) in by_file {
                let abs_target = repo_root.join(&file_path);
                let rel = abs_target
                    .strip_prefix(&info.manifest_dir)
                    .with_context(|| {
                        format!(
                            "file `{}` is outside crate `{}`",
                            abs_target.display(),
                            info.manifest_dir.display()
                        )
                    })?;
                let copied_file = crate_copy.join(rel);
                let mut content = fs::read_to_string(&copied_file)?;
                for (i, item) in file_items.iter().enumerate() {
                    content.push_str(&format!(
                        "\n\n#[cfg(test)]\nmod __refute_tests_b{i} {{\n    use super::*;\n{}\n}}\n",
                        item.harness.code
                    ));
                }
                fs::write(&copied_file, content)?;
            }
            (crate_copy.join("Cargo.toml"), target_args, None)
        } else {
            let manifest_path = build_external_manifest(
                first_item.crate_info.as_ref(),
                first_item.target_mode,
                &batch_dir,
            )?;
            let tests_dir = batch_dir.join("tests");
            fs::create_dir_all(&tests_dir)?;
            for &idx in &indices {
                let item = &items[idx];
                fs::write(
                    tests_dir.join(format!("{}.rs", item.harness.test_name)),
                    &item.harness.code,
                )?;
            }
            let lock_cache = if first_item.target_mode == HarnessTargetMode::StandaloneInline {
                let cache = target_dir.join("refute-standalone.lock");
                if cache.is_file() {
                    let _ = fs::copy(&cache, batch_dir.join("Cargo.lock"));
                }
                Some(cache)
            } else {
                None
            };
            (manifest_path, vec!["--tests".to_string()], lock_cache)
        };

        let build_out = compile_harness_package(
            &manifest_path,
            &build_args,
            &target_dir,
            &batch_dir,
            config.build_timeout_secs,
        )?;

        if build_out.timed_out || !build_out.status.is_some_and(|s| s.success()) {
            // Fall back to isolated per-function compilation so one failing harness
            // does not block sibling functions in the same crate.
            let fallback_root = batch_dir.join("isolated");
            for &idx in &indices {
                let item = &items[idx];
                let res = run_proptest_harness(
                    &item.func,
                    &item.harness,
                    item.crate_info.as_ref(),
                    item.target_mode,
                    repo_root,
                    &fallback_root,
                    config,
                )?;
                ordered[idx] = Some(res);
            }
            continue;
        }

        if let Some(lock_cache) = lock_cache_path {
            let generated_lock = batch_dir.join("Cargo.lock");
            if generated_lock.is_file() {
                let _ = fs::create_dir_all(&target_dir);
                let _ = fs::copy(&generated_lock, &lock_cache);
            }
        }

        let by_name = extract_test_executables_by_name(&build_out.stdout);
        let all_exes = extract_test_executables(&build_out.stdout);

        for &idx in &indices {
            let item = &items[idx];
            let case_dir = batch_dir.join(&item.harness.test_name);
            fs::create_dir_all(&case_dir)?;
            let fn_start = Instant::now();

            let selected_exes: Vec<PathBuf> =
                if item.target_mode == HarnessTargetMode::InCrateModule {
                    all_exes.clone()
                } else if let Some(exe) = by_name.get(&item.harness.test_name) {
                    vec![exe.clone()]
                } else {
                    all_exes.clone()
                };

            let res = execute_test_executables(
                &item.func,
                &item.harness,
                item.target_mode,
                &case_dir,
                &selected_exes,
                config,
                fn_start,
            )?;
            ordered[idx] = Some(res);
        }
    }

    Ok(ordered
        .into_iter()
        .map(|opt| opt.expect("every batch item must produce a result"))
        .collect())
}

/// Executes a generated `proptest` harness with separated build/test timeouts,
/// deadlock-free log redirection, process-group cleanup, and env scrubbing.
pub fn run_proptest_harness(
    func: &ChangedFunction,
    harness: &GeneratedHarness,
    crate_info: Option<&CrateInfo>,
    target_mode: HarnessTargetMode,
    repo_root: &Path,
    scratch_root: &Path,
    config: &RunConfig,
) -> Result<FunctionResult> {
    let start = Instant::now();
    let case_dir = scratch_root.join(&harness.test_name);
    fs::create_dir_all(&case_dir)?;

    let (manifest_path, build_args) =
        prepare_harness_package(func, harness, crate_info, target_mode, repo_root, &case_dir)?;

    let target_dir = default_target_dir(config);
    let lock_cache = if target_mode == HarnessTargetMode::StandaloneInline {
        let cache = target_dir.join("refute-standalone.lock");
        if cache.is_file() {
            let _ = fs::copy(&cache, case_dir.join("Cargo.lock"));
        }
        Some(cache)
    } else {
        None
    };

    let build_out = compile_harness_package(
        &manifest_path,
        &build_args,
        &target_dir,
        &case_dir,
        config.build_timeout_secs,
    )?;

    if build_out.timed_out {
        return Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::TimedOut,
            backend: VerificationBackend::Proptest,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some(format!(
                "harness compilation exceeded {}s build timeout",
                config.build_timeout_secs
            )),
        });
    }

    if !build_out.status.is_some_and(|s| s.success()) {
        let combined_build = format!("{}\n{}", build_out.stdout, build_out.stderr);
        if crate::generator::validate_impl_context(func)
            .ok()
            .flatten()
            .is_some()
            && is_missing_default_error(&combined_build)
        {
            return Ok(FunctionResult {
                function: func.clone(),
                status: VerificationStatus::Skipped,
                backend: VerificationBackend::Proptest,
                harness: Some(harness.clone()),
                counterexample: None,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(format!(
                    "impl receiver `{}` does not implement `Default`",
                    func.impl_type.as_deref().unwrap_or("Self")
                )),
            });
        }
        if is_non_std_path_error(func, &combined_build) {
            return Ok(FunctionResult {
                function: func.clone(),
                status: VerificationStatus::Skipped,
                backend: VerificationBackend::Proptest,
                harness: Some(harness.clone()),
                counterexample: None,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(
                    "parameter `Path` is not `std::path::Path`; set an LLM API key to synthesize a custom strategy".to_string(),
                ),
            });
        }
        return Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::Error,
            backend: VerificationBackend::Proptest,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some(summarize_failure(&combined_build)),
        });
    }

    if let Some(lock_cache) = lock_cache {
        let generated_lock = case_dir.join("Cargo.lock");
        if generated_lock.is_file() {
            let _ = fs::create_dir_all(&target_dir);
            let _ = fs::copy(&generated_lock, &lock_cache);
        }
    }

    let test_exes = extract_test_executables(&build_out.stdout);
    execute_test_executables(
        func,
        harness,
        target_mode,
        &case_dir,
        &test_exes,
        config,
        start,
    )
}

fn compile_harness_package(
    manifest_path: &Path,
    build_args: &[String],
    target_dir: &Path,
    log_dir: &Path,
    build_timeout_secs: u64,
) -> Result<ProcessOutput> {
    let mut build_cmd = Command::new("cargo");
    build_cmd
        .arg("test")
        .arg("--no-run")
        .arg("--message-format=json")
        .arg("--manifest-path")
        .arg(manifest_path)
        .arg("--target-dir")
        .arg(target_dir);
    for arg in build_args {
        build_cmd.arg(arg);
    }
    scrub_secret_env(&mut build_cmd);

    run_with_timeout(
        build_cmd,
        &log_dir.join("build.stdout.log"),
        &log_dir.join("build.stderr.log"),
        Duration::from_secs(build_timeout_secs.max(1)),
    )
    .context("failed to compile test harness with `cargo test --no-run`")
}

fn execute_test_executables(
    func: &ChangedFunction,
    harness: &GeneratedHarness,
    target_mode: HarnessTargetMode,
    case_dir: &Path,
    test_exes: &[PathBuf],
    config: &RunConfig,
    start: Instant,
) -> Result<FunctionResult> {
    if test_exes.is_empty() {
        return Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::Error,
            backend: VerificationBackend::Proptest,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some("cargo build succeeded but produced no test executable".to_string()),
        });
    }

    let mut executed_any_test = false;
    for (idx, exe) in test_exes.iter().enumerate() {
        let mut run_cmd = Command::new(exe);
        run_cmd.current_dir(case_dir);
        run_cmd.arg(&harness.test_name);
        if target_mode != HarnessTargetMode::InCrateModule {
            run_cmd.arg("--exact");
        }
        run_cmd.arg("--nocapture");
        apply_strict_test_env(&mut run_cmd);
        if let Some(seed) = config.seed {
            run_cmd.env("PROPTEST_RNG_SEED", seed.to_string());
        }

        let run_out = run_with_timeout(
            run_cmd,
            &case_dir.join(format!("run_{idx}.stdout.log")),
            &case_dir.join(format!("run_{idx}.stderr.log")),
            Duration::from_secs(config.timeout_secs.max(1)),
        )
        .with_context(|| format!("failed to execute test binary `{}`", exe.display()))?;

        if run_out.timed_out {
            return Ok(FunctionResult {
                function: func.clone(),
                status: VerificationStatus::TimedOut,
                backend: VerificationBackend::Proptest,
                harness: Some(harness.clone()),
                counterexample: None,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(format!(
                    "test execution exceeded {}s timeout",
                    config.timeout_secs
                )),
            });
        }

        let combined = format!("{}\n{}", run_out.stdout, run_out.stderr);
        if !combined.contains("running 0 tests") {
            executed_any_test = true;
        }
        if !run_out.status.is_some_and(|s| s.success()) {
            if let Some(ce) = parse_proptest_counterexample(func, target_mode, &combined) {
                return Ok(FunctionResult {
                    function: func.clone(),
                    status: VerificationStatus::CounterexampleFound,
                    backend: VerificationBackend::Proptest,
                    harness: Some(harness.clone()),
                    counterexample: Some(ce),
                    duration_ms: start.elapsed().as_millis() as u64,
                    message: None,
                });
            }

            return Ok(FunctionResult {
                function: func.clone(),
                status: VerificationStatus::Error,
                backend: VerificationBackend::Proptest,
                harness: Some(harness.clone()),
                counterexample: None,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(summarize_failure(&combined)),
            });
        }
    }

    if !executed_any_test {
        return Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::Error,
            backend: VerificationBackend::Proptest,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some(format!(
                "test binary matched 0 tests for filter `{}`",
                harness.test_name
            )),
        });
    }

    Ok(FunctionResult {
        function: func.clone(),
        status: VerificationStatus::PassedBounded,
        backend: VerificationBackend::Proptest,
        harness: Some(harness.clone()),
        counterexample: None,
        duration_ms: start.elapsed().as_millis() as u64,
        message: None,
    })
}

fn build_external_manifest(
    crate_info: Option<&CrateInfo>,
    target_mode: HarnessTargetMode,
    case_dir: &Path,
) -> Result<PathBuf> {
    let edition = crate_info.map(|c| c.edition.as_str()).unwrap_or("2021");
    let mut manifest = format!(
        "[package]\nname = \"refute-harness\"\nversion = \"0.1.0\"\nedition = \"{edition}\"\n\n[workspace]\n\n[dependencies]\nproptest = \"1\"\n"
    );

    if target_mode == HarnessTargetMode::ExternalCrate
        && let Some(info) = crate_info
    {
        let dep_name = info.package_name.replace('-', "_");
        let path_escaped = escape_toml_str(&info.manifest_dir.to_string_lossy());
        if dep_name == info.package_name {
            manifest.push_str(&format!("{dep_name} = {{ path = \"{path_escaped}\" }}\n"));
        } else {
            manifest.push_str(&format!(
                "{dep_name} = {{ package = \"{}\", path = \"{path_escaped}\" }}\n",
                info.package_name
            ));
        }
        let orig_lock = info.manifest_dir.join("Cargo.lock");
        if orig_lock.is_file() {
            let _ = fs::copy(&orig_lock, case_dir.join("Cargo.lock"));
        }
    }

    let manifest_path = case_dir.join("Cargo.toml");
    fs::write(&manifest_path, manifest)?;
    Ok(manifest_path)
}

fn prepare_in_crate_copy(info: &CrateInfo, case_dir: &Path) -> Result<PathBuf> {
    let crate_copy = case_dir.join("crate");
    copy_dir_filtered(&info.manifest_dir, &crate_copy)?;

    let manifest_path = crate_copy.join("Cargo.toml");
    let raw_toml = fs::read_to_string(&manifest_path)?;
    let mut doc: toml::Value = toml::from_str(&raw_toml)?;
    if let Some(table) = doc.as_table_mut() {
        table
            .entry("workspace")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        resolve_workspace_package_fields(table, info);
        resolve_and_absolutize_deps(table, info);
        let dev_deps = table
            .entry("dev-dependencies")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(dev_table) = dev_deps.as_table_mut() {
            dev_table
                .entry("proptest")
                .or_insert_with(|| toml::Value::String("1".to_string()));
        }
    }
    fs::write(&manifest_path, toml::to_string_pretty(&doc)?)?;
    Ok(crate_copy)
}

fn prepare_harness_package(
    func: &ChangedFunction,
    harness: &GeneratedHarness,
    crate_info: Option<&CrateInfo>,
    target_mode: HarnessTargetMode,
    repo_root: &Path,
    case_dir: &Path,
) -> Result<(PathBuf, Vec<String>)> {
    match target_mode {
        HarnessTargetMode::ExternalCrate | HarnessTargetMode::StandaloneInline => {
            let tests_dir = case_dir.join("tests");
            fs::create_dir_all(&tests_dir)?;
            let manifest_path = build_external_manifest(crate_info, target_mode, case_dir)?;
            fs::write(tests_dir.join("harness.rs"), &harness.code)?;
            Ok((
                manifest_path,
                vec!["--test".to_string(), "harness".to_string()],
            ))
        }
        HarnessTargetMode::InCrateModule => {
            let info = crate_info.context("InCrateModule mode requires CrateInfo")?;
            let crate_copy = prepare_in_crate_copy(info, case_dir)?;
            let manifest_path = crate_copy.join("Cargo.toml");

            let abs_target = repo_root.join(&func.file_path);
            let rel_inside_crate =
                abs_target
                    .strip_prefix(&info.manifest_dir)
                    .with_context(|| {
                        format!(
                            "file `{}` is outside crate `{}`",
                            abs_target.display(),
                            info.manifest_dir.display()
                        )
                    })?;
            let copied_source_file = crate_copy.join(rel_inside_crate);
            let existing = fs::read_to_string(&copied_source_file)?;
            let injected = format!(
                "{existing}\n\n#[cfg(test)]\nmod __refute_tests {{\n    use super::*;\n{}\n}}\n",
                harness.code
            );
            fs::write(&copied_source_file, injected)?;

            let args = select_cargo_target_args(info, &abs_target, rel_inside_crate);
            Ok((manifest_path, args))
        }
    }
}

pub(crate) fn select_cargo_target_args(
    info: &CrateInfo,
    abs_target: &Path,
    rel_inside_crate: &Path,
) -> Vec<String> {
    let canon_target = abs_target
        .canonicalize()
        .unwrap_or_else(|_| abs_target.to_path_buf());
    if let Some(bin) = info.bin_targets.iter().find(|b| b.src_path == canon_target) {
        return vec!["--bin".to_string(), bin.name.clone()];
    }
    if rel_inside_crate == Path::new("src/main.rs") || rel_inside_crate.starts_with("src/bin") {
        return vec!["--bins".to_string()];
    }
    if info.has_lib {
        vec!["--lib".to_string()]
    } else {
        vec!["--bins".to_string()]
    }
}

fn extract_test_executables(cargo_json_stdout: &str) -> Vec<PathBuf> {
    let mut exes = Vec::new();
    for line in cargo_json_stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val["reason"].as_str() == Some("compiler-artifact")
            && val["profile"]["test"].as_bool() == Some(true)
            && let Some(exe) = val["executable"].as_str()
        {
            exes.push(PathBuf::from(exe));
        }
    }
    exes
}

fn extract_test_executables_by_name(cargo_json_stdout: &str) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    for line in cargo_json_stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val["reason"].as_str() == Some("compiler-artifact")
            && val["profile"]["test"].as_bool() == Some(true)
            && let (Some(name), Some(exe)) =
                (val["target"]["name"].as_str(), val["executable"].as_str())
        {
            map.insert(name.to_string(), PathBuf::from(exe));
        }
    }
    map
}

/// Extracts a shrunk counterexample and panic message from `proptest` test output.
pub fn parse_proptest_counterexample(
    func: &ChangedFunction,
    target_mode: HarnessTargetMode,
    output: &str,
) -> Option<Counterexample> {
    let failing_input = extract_minimal_failing_input(output)?;
    let panic_message = extract_panic_message(output);
    let reproduction_test = build_reproduction_test(func, &failing_input, target_mode);

    Some(Counterexample {
        failing_input,
        panic_message,
        reproduction_test,
    })
}

fn extract_minimal_failing_input(output: &str) -> Option<String> {
    let marker = "minimal failing input:";
    let idx = output.find(marker)?;
    let after = &output[idx + marker.len()..];

    let mut lines = Vec::new();
    for line in after.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("successes:")
            || trimmed.starts_with("local rejects:")
            || trimmed.starts_with("global rejects:")
            || trimmed.starts_with("note:")
            || trimmed.starts_with("failures:")
        {
            if !lines.is_empty() {
                break;
            }
            continue;
        }
        lines.push(trimmed);
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" "))
    }
}

fn extract_panic_message(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Test failed:") {
            let clean = rest.trim().trim_end_matches('.').trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }

    let mut lines = output.lines();
    while let Some(line) = lines.next() {
        if line.contains("panicked at ")
            && let Some(next_line) = lines.next()
        {
            let msg = next_line.trim();
            if !msg.is_empty() {
                return Some(msg.to_string());
            }
        }
    }

    None
}

fn build_reproduction_test(
    func: &ChangedFunction,
    failing_input: &str,
    target_mode: HarnessTargetMode,
) -> String {
    let call_target = crate::generator::call_target_for_mode(func, target_mode);
    let has_receiver = crate::generator::validate_impl_context(func)
        .ok()
        .flatten()
        .is_some();
    let type_params = crate::generator::analyze_generics(func).unwrap_or_default();

    let non_self_params: Vec<&FnParam> = func
        .params
        .iter()
        .enumerate()
        .filter(|(idx, p)| !(has_receiver && *idx == 0 && p.name == "self"))
        .map(|(_, p)| p)
        .collect();

    let mut bindings = Vec::new();
    let mut args = Vec::new();
    let assignments = split_top_level_assignments(failing_input);

    if assignments.len() == non_self_params.len() && !non_self_params.is_empty() {
        let mut all_ok = true;
        for (param, (_, val)) in non_self_params.iter().zip(assignments.iter()) {
            if !append_repro_binding(&mut bindings, &mut args, param, val, &type_params) {
                all_ok = false;
                break;
            }
        }

        if all_ok {
            let call_expr =
                if let Some(init) = crate::generator::receiver_init_expr(func, target_mode) {
                    let turbofish = crate::generator::generic_turbofish(func);
                    bindings.push(format!("    let __self = {init};"));
                    format!("__self.{}{turbofish}({})", func.name, args.join(", "))
                } else {
                    format!("{call_target}({})", args.join(", "))
                };

            let body = format!("{}\n    let _ = {call_expr};", bindings.join("\n"));
            let candidate = format!(
                "#[test]\nfn refute_regression_{}() {{\n{body}\n}}",
                func.name
            );
            if syn::parse_file(&candidate).is_ok() {
                return candidate;
            }
        }
    }

    format!(
        "#[test]\n#[ignore = \"shrunk input requires manual binding\"]\nfn refute_regression_{}() {{\n    // Shrunk counterexample for `{call_target}`: {failing_input}\n    panic!(\"reproduce `{call_target}` with: {failing_input}\");\n}}",
        func.name
    )
}

fn append_repro_binding(
    bindings: &mut Vec<String>,
    args: &mut Vec<String>,
    param: &FnParam,
    val: &str,
    type_params: &[String],
) -> bool {
    let parsed = syn::parse_str::<syn::Type>(param.ty.trim())
        .ok()
        .map(|mut t| {
            crate::generator::substitute_type_params(&mut t, type_params);
            t
        });

    if let Some(syn::Type::ImplTrait(_)) = &parsed {
        if param.ty.contains("Path") {
            bindings.push(format!(
                "    let {} = std::path::PathBuf::from({val});",
                param.name
            ));
        } else {
            bindings.push(format!("    let {}: String = ({val}).into();", param.name));
        }
        args.push(param.name.clone());
        return true;
    }

    if let Some(syn::Type::Reference(r)) = &parsed
        && r.mutability.is_none()
    {
        match r.elem.as_ref() {
            syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "str") => {
                bindings.push(format!("    let {}: &str = {val};", param.name));
                args.push(param.name.clone());
                return true;
            }
            syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Path") => {
                bindings.push(format!(
                    "    let {} = std::path::Path::new({val});",
                    param.name
                ));
                args.push(param.name.clone());
                return true;
            }
            syn::Type::Slice(slice) => {
                let inner = crate::ast::compact_tokens(&slice.elem);
                let normalized_inner = if inner.starts_with('&') && inner.ends_with("str") {
                    "&str".to_string()
                } else {
                    inner
                };
                if is_string_type_name(&normalized_inner) {
                    if let Some(expr) = format_string_vec_expr(val) {
                        bindings.push(format!("    let {}: Vec<String> = {expr};", param.name));
                        args.push(format!("&{}", param.name));
                        return true;
                    }
                    return false;
                }
                if !val.contains('{') && !(val.contains(':') && !val.starts_with('[')) {
                    bindings.push(format!(
                        "    let {}: Vec<{normalized_inner}> = vec!{val};",
                        param.name
                    ));
                    args.push(format!("&{}", param.name));
                    return true;
                }
                return false;
            }
            other => {
                let inner_ty = crate::ast::compact_tokens(other);
                if !append_owned_repro_binding(bindings, &param.name, &inner_ty, val) {
                    return false;
                }
                args.push(format!("&{}", param.name));
                return true;
            }
        }
    }

    let resolved_ty = parsed
        .as_ref()
        .map(crate::ast::compact_tokens)
        .unwrap_or_else(|| param.ty.trim().to_string());
    if !append_owned_repro_binding(bindings, &param.name, resolved_ty.as_str(), val) {
        return false;
    }
    args.push(param.name.clone());
    true
}

fn is_string_type_name(ty: &str) -> bool {
    matches!(ty.trim(), "String" | "std::string::String")
}

fn is_quoted_string_literal(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"')
}

fn split_top_level_items(inner: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in inner.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            c if c == sep && depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                parts.push(inner[start..idx].trim());
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn split_first_top_level_colon(entry: &str) -> Option<(&str, &str)> {
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in entry.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            ':' if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                return Some((entry[..idx].trim(), entry[idx + 1..].trim()));
            }
            _ => {}
        }
    }
    None
}

fn format_scalar_value(ty: &str, val: &str) -> Option<String> {
    let trimmed = val.trim();
    if is_string_type_name(ty) {
        if is_quoted_string_literal(trimmed) {
            return Some(format!("String::from({trimmed})"));
        }
        return None;
    }
    if ty == "f32" || ty == "f64" {
        return Some(match trimmed {
            "NaN" => format!("{ty}::NAN"),
            "inf" => format!("{ty}::INFINITY"),
            "-inf" => format!("{ty}::NEG_INFINITY"),
            other => other.to_string(),
        });
    }
    if trimmed.contains('{') || (trimmed.contains(':') && !is_quoted_string_literal(trimmed)) {
        return None;
    }
    Some(trimmed.to_string())
}

fn format_string_vec_expr(val: &str) -> Option<String> {
    let trimmed = val.trim();
    if trimmed == "[]" {
        return Some("Vec::new()".to_string());
    }
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    let items = split_top_level_items(inner, ',');
    if items.iter().all(|item| is_quoted_string_literal(item)) {
        Some(format!(
            "[{}].into_iter().map(String::from).collect()",
            items.join(", ")
        ))
    } else {
        None
    }
}

fn extract_generic_args<'a>(
    ty: &'a str,
    prefixes: &[&'static str],
) -> Option<(&'static str, &'a str)> {
    for &prefix in prefixes {
        if let Some(rest) = ty.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix('>')
        {
            return Some((prefix.strip_suffix('<').unwrap_or(prefix), inner.trim()));
        }
    }
    None
}

fn append_owned_repro_binding(bindings: &mut Vec<String>, name: &str, ty: &str, val: &str) -> bool {
    let ty = ty.trim();
    let val = val.trim();

    if ty == "PathBuf" || ty == "std::path::PathBuf" {
        if !is_quoted_string_literal(val) {
            return false;
        }
        bindings.push(format!("    let {name} = std::path::PathBuf::from({val});"));
        return true;
    }

    if is_string_type_name(ty) {
        if !is_quoted_string_literal(val) {
            return false;
        }
        bindings.push(format!("    let {name}: String = ({val}).into();"));
        return true;
    }

    if ty == "f32" || ty == "f64" {
        let Some(lit) = format_scalar_value(ty, val) else {
            return false;
        };
        bindings.push(format!("    let {name}: {ty} = {lit};"));
        return true;
    }

    if let Some((_, inner_ty)) = extract_generic_args(ty, &["Vec<", "std::vec::Vec<"]) {
        if is_string_type_name(inner_ty) {
            let Some(expr) = format_string_vec_expr(val) else {
                return false;
            };
            bindings.push(format!("    let {name}: Vec<String> = {expr};"));
            return true;
        }
        if val.contains('{') || (val.contains(':') && !val.starts_with('[')) {
            return false;
        }
        bindings.push(format!("    let {name}: {ty} = vec!{val};"));
        return true;
    }

    if let Some((_, inner_ty)) = extract_generic_args(ty, &["Option<", "std::option::Option<"]) {
        if val == "None" {
            bindings.push(format!("    let {name}: {ty} = None;"));
            return true;
        }
        if let Some(payload) = val.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
            let Some(formatted) = format_scalar_value(inner_ty, payload) else {
                return false;
            };
            bindings.push(format!("    let {name}: {ty} = Some({formatted});"));
            return true;
        }
        return false;
    }

    if let Some((_, inner_args)) = extract_generic_args(ty, &["Result<", "std::result::Result<"]) {
        let arg_parts = split_top_level_items(inner_args, ',');
        if arg_parts.len() != 2 {
            return false;
        }
        if let Some(payload) = val.strip_prefix("Ok(").and_then(|s| s.strip_suffix(')')) {
            let Some(formatted) = format_scalar_value(arg_parts[0], payload) else {
                return false;
            };
            bindings.push(format!("    let {name}: {ty} = Ok({formatted});"));
            return true;
        }
        if let Some(payload) = val.strip_prefix("Err(").and_then(|s| s.strip_suffix(')')) {
            let Some(formatted) = format_scalar_value(arg_parts[1], payload) else {
                return false;
            };
            bindings.push(format!("    let {name}: {ty} = Err({formatted});"));
            return true;
        }
        return false;
    }

    if let Some((base, inner_ty)) = extract_generic_args(
        ty,
        &[
            "BTreeSet<",
            "std::collections::BTreeSet<",
            "HashSet<",
            "std::collections::HashSet<",
        ],
    ) {
        let full_base = if base.contains("HashSet") {
            "std::collections::HashSet"
        } else {
            "std::collections::BTreeSet"
        };
        let Some(inner) = val.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return false;
        };
        let inner = inner.trim();
        if inner.is_empty() {
            bindings.push(format!(
                "    let {name}: {full_base}<{inner_ty}> = {full_base}::new();"
            ));
            return true;
        }
        let items = split_top_level_items(inner, ',');
        let mut rendered_items = Vec::with_capacity(items.len());
        for item in items {
            let Some(fmt_item) = format_scalar_value(inner_ty, item) else {
                return false;
            };
            rendered_items.push(fmt_item);
        }
        bindings.push(format!(
            "    let {name}: {full_base}<{inner_ty}> = [{}].into_iter().collect();",
            rendered_items.join(", ")
        ));
        return true;
    }

    if let Some((base, inner_args)) = extract_generic_args(
        ty,
        &[
            "BTreeMap<",
            "std::collections::BTreeMap<",
            "HashMap<",
            "std::collections::HashMap<",
        ],
    ) {
        let full_base = if base.contains("HashMap") {
            "std::collections::HashMap"
        } else {
            "std::collections::BTreeMap"
        };
        let arg_parts = split_top_level_items(inner_args, ',');
        if arg_parts.len() != 2 {
            return false;
        }
        let Some(inner) = val.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return false;
        };
        let inner = inner.trim();
        if inner.is_empty() {
            bindings.push(format!(
                "    let {name}: {full_base}<{inner_args}> = {full_base}::new();"
            ));
            return true;
        }
        let entries = split_top_level_items(inner, ',');
        let mut pairs = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some((k, v)) = split_first_top_level_colon(entry) else {
                return false;
            };
            let (Some(fk), Some(fv)) = (
                format_scalar_value(arg_parts[0], k),
                format_scalar_value(arg_parts[1], v),
            ) else {
                return false;
            };
            pairs.push(format!("({fk}, {fv})"));
        }
        bindings.push(format!(
            "    let {name}: {full_base}<{inner_args}> = [{}].into_iter().collect();",
            pairs.join(", ")
        ));
        return true;
    }

    if val.contains('{') || (val.contains(':') && !is_quoted_string_literal(val)) {
        return false;
    }
    bindings.push(format!("    let {name}: {ty} = {val};"));
    true
}

fn split_top_level_assignments(input: &str) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            ',' if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                parts.push(input[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < input.len() {
        parts.push(input[start..].trim());
    }

    parts
        .into_iter()
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

fn is_missing_default_error(output: &str) -> bool {
    output.contains("E0277") && output.contains("Default` is not satisfied")
}

fn is_non_std_path_error(func: &ChangedFunction, output: &str) -> bool {
    let mentions_unqualified_path = func
        .params
        .iter()
        .any(|p| p.ty.contains("Path") && !p.ty.contains("std::path::Path"));
    mentions_unqualified_path
        && output.contains("E0308")
        && (output.contains("found `std::path::Path") || output.contains("found `&std::path::Path"))
}

fn summarize_failure(output: &str) -> String {
    let mut rendered_errors = Vec::new();
    let mut plain_lines = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{')
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
        {
            if val["reason"].as_str() == Some("compiler-message")
                && val["message"]["level"].as_str() == Some("error")
                && let Some(rendered) = val["message"]["rendered"].as_str()
            {
                rendered_errors.push(rendered.trim().to_string());
            }
            continue;
        }
        plain_lines.push(trimmed);
    }

    if !rendered_errors.is_empty() {
        let joined = rendered_errors
            .into_iter()
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        let kept: Vec<&str> = joined.lines().take(24).collect();
        return kept.join("\n");
    }

    let tail_start = plain_lines.len().saturating_sub(12);
    plain_lines[tail_start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fn() -> ChangedFunction {
        ChangedFunction {
            name: "divide".to_string(),
            qualified_path: "demo::divide".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn divide(a: i32, b: i32) -> i32".to_string(),
            params: vec![
                FnParam {
                    name: "a".to_string(),
                    ty: "i32".to_string(),
                },
                FnParam {
                    name: "b".to_string(),
                    ty: "i32".to_string(),
                },
            ],
            return_type: Some("i32".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn divide(a: i32, b: i32) -> i32 { a / b }".to_string(),
        }
    }

    #[test]
    fn parses_proptest_minimal_failing_input_and_panic() {
        let output = "\
running 1 test
thread '__refute_demo__divide_l1' panicked at tests/harness.rs:5:9:
attempt to divide by zero
Test failed: attempt to divide by zero.
minimal failing input: a = 0, b = 0
\tsuccesses: 0
\tlocal rejects: 0
";
        let ce =
            parse_proptest_counterexample(&sample_fn(), HarnessTargetMode::ExternalCrate, output)
                .unwrap();
        assert_eq!(ce.failing_input, "a = 0, b = 0");
        assert_eq!(
            ce.panic_message.as_deref(),
            Some("attempt to divide by zero")
        );
        assert!(ce.reproduction_test.contains("let a: i32 = 0;"));
        assert!(ce.reproduction_test.contains("let b: i32 = 0;"));
        assert!(ce.reproduction_test.contains("demo::divide(a, b);"));
    }

    #[test]
    fn extracts_test_executables_from_cargo_json() {
        let json = r#"{"reason":"compiler-artifact","profile":{"test":false},"executable":null}
{"reason":"compiler-artifact","profile":{"test":true},"executable":"/tmp/target/debug/deps/harness-1234"}"#;
        let exes = extract_test_executables(json);
        assert_eq!(
            exes,
            vec![PathBuf::from("/tmp/target/debug/deps/harness-1234")]
        );
    }

    #[test]
    fn formats_reproduction_test_for_vec_str_and_nan() {
        let mut func = sample_fn();
        func.params = vec![
            FnParam {
                name: "items".to_string(),
                ty: "Vec<u8>".to_string(),
            },
            FnParam {
                name: "label".to_string(),
                ty: "&str".to_string(),
            },
            FnParam {
                name: "ratio".to_string(),
                ty: "f64".to_string(),
            },
        ];
        let repro = build_reproduction_test(
            &func,
            "items = [1, 2], label = \"hi\", ratio = NaN",
            HarnessTargetMode::ExternalCrate,
        );
        assert!(repro.contains("let items: Vec<u8> = vec![1, 2];"));
        assert!(repro.contains("let label: &str = \"hi\";"));
        assert!(repro.contains("let ratio: f64 = f64::NAN;"));
    }

    #[test]
    fn formats_reproduction_test_for_self_method_and_generics() {
        let method = ChangedFunction {
            name: "div_self".to_string(),
            qualified_path: "demo::Counter::div_self".to_string(),
            module_path: vec![],
            impl_type: Some("Counter".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 10,
            end_line: 12,
            signature: "pub fn div_self(&self, x: i32) -> i32".to_string(),
            params: vec![
                FnParam {
                    name: "self".to_string(),
                    ty: "&self".to_string(),
                },
                FnParam {
                    name: "x".to_string(),
                    ty: "i32".to_string(),
                },
            ],
            return_type: Some("i32".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn div_self(&self, x: i32) -> i32 { self.val / x }".to_string(),
        };
        let repro_method =
            build_reproduction_test(&method, "x = 0", HarnessTargetMode::ExternalCrate);
        assert!(repro_method.contains("let x: i32 = 0;"));
        assert!(repro_method.contains("let __self = <demo::Counter as Default>::default();"));
        assert!(repro_method.contains("let _ = __self.div_self(x);"));
        assert!(!repro_method.contains("#[ignore"));
        assert!(syn::parse_file(&repro_method).is_ok());

        let generic_fn = ChangedFunction {
            name: "pick_first".to_string(),
            qualified_path: "demo::pick_first".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: true,
            file_path: "src/lib.rs".to_string(),
            start_line: 15,
            end_line: 17,
            signature: "pub fn pick_first<T: Clone>(items: &[T]) -> T".to_string(),
            params: vec![FnParam {
                name: "items".to_string(),
                ty: "&[T]".to_string(),
            }],
            return_type: Some("T".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn pick_first<T: Clone>(items: &[T]) -> T { items[0].clone() }"
                .to_string(),
        };
        let repro_generic =
            build_reproduction_test(&generic_fn, "items = []", HarnessTargetMode::InCrateModule);
        assert!(repro_generic.contains("let items: Vec<i32> = vec![];"));
        assert!(repro_generic.contains("let _ = pick_first::<i32>(&items);"));
        assert!(syn::parse_file(&repro_generic).is_ok());
    }

    #[test]
    fn selects_in_crate_and_bin_flag_for_binary_files_in_dual_crates() {
        let info = CrateInfo {
            manifest_dir: PathBuf::from("/tmp/dual"),
            package_name: "dual".to_string(),
            version: "0.1.0".to_string(),
            edition: "2024".to_string(),
            has_lib: true,
            bin_targets: vec![BinTarget {
                name: "dual-cli".to_string(),
                src_path: PathBuf::from("/tmp/dual/src/main.rs"),
            }],
            dependencies: vec![],
        };

        let mut bin_pub = sample_fn();
        bin_pub.file_path = "src/main.rs".to_string();
        assert_eq!(
            select_target_mode(&bin_pub, Some(&info)),
            HarnessTargetMode::InCrateModule
        );
        assert_eq!(
            select_cargo_target_args(
                &info,
                Path::new("/tmp/dual/src/main.rs"),
                Path::new("src/main.rs")
            ),
            vec!["--bin", "dual-cli"]
        );

        let lib_pub = sample_fn();
        assert_eq!(
            select_target_mode(&lib_pub, Some(&info)),
            HarnessTargetMode::ExternalCrate
        );
        assert_eq!(
            select_cargo_target_args(
                &info,
                Path::new("/tmp/dual/src/lib.rs"),
                Path::new("src/lib.rs")
            ),
            vec!["--lib"]
        );
    }

    #[test]
    fn summarizes_cargo_json_compiler_errors_concisely() {
        let json_output = r#"{"reason":"compiler-artifact","profile":{"test":false},"executable":null}
{"reason":"compiler-message","message":{"level":"warning","rendered":"warning: unused import"}}
{"reason":"compiler-message","message":{"level":"error","rendered":"error[E0277]: the trait bound `Scanner: Default` is not satisfied\n --> tests/harness.rs:7:23\n"}}
{"reason":"compiler-message","message":{"level":"failure-note","rendered":"For more information about this error, try `rustc --explain E0277`."}}
error: could not compile `refute-harness` due to 1 previous error"#;

        let summary = summarize_failure(json_output);
        assert!(
            summary.contains("error[E0277]: the trait bound `Scanner: Default` is not satisfied")
        );
        assert!(!summary.contains("\"reason\""));
        assert!(!summary.contains("unused import"));
    }

    #[test]
    fn detects_non_std_path_type_mismatch_for_graceful_skip() {
        let mut func = sample_fn();
        func.params = vec![FnParam {
            name: "path".to_string(),
            ty: "&Path".to_string(),
        }];
        let err =
            "error[E0308]: mismatched types\n  expected `&syn::Path`, found `&std::path::Path`";
        assert!(is_non_std_path_error(&func, err));
        assert!(!is_non_std_path_error(&sample_fn(), err));
    }

    #[test]
    fn formats_compilable_reproduction_tests_for_collections_and_string_containers() {
        let mut func = sample_fn();
        func.params = vec![
            FnParam {
                name: "words".to_string(),
                ty: "Vec<String>".to_string(),
            },
            FnParam {
                name: "maybe".to_string(),
                ty: "Option<String>".to_string(),
            },
            FnParam {
                name: "res".to_string(),
                ty: "Result<String, i32>".to_string(),
            },
            FnParam {
                name: "tags".to_string(),
                ty: "BTreeSet<String>".to_string(),
            },
            FnParam {
                name: "counts".to_string(),
                ty: "std::collections::BTreeMap<String, i32>".to_string(),
            },
            FnParam {
                name: "ids".to_string(),
                ty: "HashMap<i32, i32>".to_string(),
            },
        ];

        let repro = build_reproduction_test(
            &func,
            "words = [\"a\", \"b\"], maybe = Some(\"hi\"), res = Ok(\"ok\"), tags = {\"t1\"}, counts = {\"k\": 1}, ids = {2: 3}",
            HarnessTargetMode::ExternalCrate,
        );
        assert!(!repro.contains("#[ignore"));
        assert!(syn::parse_file(&repro).is_ok());
        assert!(repro.contains("[\"a\", \"b\"].into_iter().map(String::from).collect()"));
        assert!(repro.contains("Some(String::from(\"hi\"))"));
        assert!(repro.contains("Ok(String::from(\"ok\"))"));
        assert!(repro.contains(
            "std::collections::BTreeSet<String> = [String::from(\"t1\")].into_iter().collect();"
        ));
        assert!(repro.contains("std::collections::BTreeMap<String, i32> = [(String::from(\"k\"), 1)].into_iter().collect();"));
        assert!(
            repro.contains("std::collections::HashMap<i32, i32> = [(2, 3)].into_iter().collect();")
        );

        // Unrepresentable debug-printed struct/map value falls back to #[ignore] instead of broken Rust.
        let mut custom = sample_fn();
        custom.params = vec![FnParam {
            name: "cfg".to_string(),
            ty: "CustomCfg".to_string(),
        }];
        let ignored = build_reproduction_test(
            &custom,
            "cfg = CustomCfg { flag: true }",
            HarnessTargetMode::ExternalCrate,
        );
        assert!(ignored.contains("#[ignore"));
        assert!(syn::parse_file(&ignored).is_ok());
    }
}
