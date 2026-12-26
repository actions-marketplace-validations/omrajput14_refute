use crate::generator::{HarnessTargetMode, call_target_for_mode, inline_module_suffix};
use crate::model::{
    ChangedFunction, Counterexample, FnParam, FunctionResult, GeneratedHarness, GeneratorKind,
    VerificationBackend, VerificationStatus,
};
use crate::runner::{CrateInfo, RunConfig, select_target_mode};
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use syn::{GenericArgument, PathArguments, Type};

const KANI_COLLECTION_BOUND: usize = 8;
const KANI_UNWIND_BOUND: usize = 16;

const SECRET_ENV_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "REFUTE_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "CARGO_REGISTRY_TOKEN",
];

#[derive(Debug, Clone)]
pub enum KaniPlan {
    Ready(GeneratedHarness),
    Skip(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KaniOutcome {
    PassedBounded,
    CounterexampleFound(Counterexample),
    Error(String),
}

/// Checks whether `cargo kani` is installed and callable in the current environment.
pub fn is_kani_available() -> bool {
    Command::new("cargo")
        .args(["kani", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Produces a globally unique, valid Rust identifier for a Kani proof harness.
pub fn sanitize_kani_test_name(func: &ChangedFunction) -> String {
    let cleaned: String = func
        .qualified_path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("__refute_kani_{cleaned}_l{}_end", func.start_line)
}

/// Generates a `#[kani::proof]` harness for small, pure changed functions with supported inputs.
pub fn generate_kani_harness(func: &ChangedFunction, target_mode: HarnessTargetMode) -> KaniPlan {
    if func.is_async {
        return KaniPlan::Skip(
            "async functions are not supported by Kani harness generation".to_string(),
        );
    }
    if func.is_unsafe {
        return KaniPlan::Skip(
            "unsafe functions are skipped by default for Kani verification".to_string(),
        );
    }
    if func.has_generics {
        return KaniPlan::Skip(
            "generic functions require monomorphization hints for Kani".to_string(),
        );
    }
    if func.impl_type.is_some() {
        return KaniPlan::Skip(
            "impl methods require receiver construction (skipped for Kani)".to_string(),
        );
    }
    if target_mode == HarnessTargetMode::StandaloneInline
        && (func.source.contains("crate::") || func.source.contains("super::"))
    {
        return KaniPlan::Skip(
            "standalone function references crate/super items without a Cargo package".to_string(),
        );
    }
    if target_mode == HarnessTargetMode::InCrateModule
        && !inline_module_suffix(func).is_empty()
        && !func.signature.starts_with("pub")
    {
        return KaniPlan::Skip(
            "private function inside an inline `mod` cannot be called from a file-level test module"
                .to_string(),
        );
    }

    let mut setup_lines = Vec::new();
    let mut call_args = Vec::new();
    let mut uses_bounded_collection = false;

    for param in &func.params {
        let Some(binding) = kani_binding_for_param(param, &mut uses_bounded_collection) else {
            return KaniPlan::Skip(format!(
                "Kani generator does not support parameter `{}: {}`",
                param.name, param.ty
            ));
        };
        setup_lines.extend(binding.setup_lines);
        call_args.push(binding.arg_expr);
    }

    let test_name = sanitize_kani_test_name(func);
    let call_target = call_target_for_mode(func, target_mode);

    let mut body_lines = setup_lines;
    body_lines.push(format!(
        "    let _ = {call_target}({});",
        call_args.join(", ")
    ));

    let unwind_attr = if uses_bounded_collection {
        format!("#[kani::unwind({KANI_UNWIND_BOUND})]\n")
    } else {
        String::new()
    };

    let proof_fn = format!(
        "#[kani::proof]\n{unwind_attr}fn {test_name}() {{\n{}\n}}",
        body_lines.join("\n")
    );

    let code = if target_mode == HarnessTargetMode::StandaloneInline {
        format!("{}\n\n{proof_fn}\n", func.source)
    } else {
        format!("{proof_fn}\n")
    };

    KaniPlan::Ready(GeneratedHarness {
        function_name: func.name.clone(),
        test_name,
        generator: GeneratorKind::Kani,
        code,
        notes: vec!["Generated deterministic Kani bounded model checking harness.".to_string()],
    })
}

/// Runs a generated `#[kani::proof]` harness via `cargo kani` in an isolated scratch crate copy.
pub fn run_kani_harness(
    func: &ChangedFunction,
    harness: &GeneratedHarness,
    crate_info: Option<&CrateInfo>,
    target_mode: HarnessTargetMode,
    repo_root: &Path,
    scratch_root: &Path,
    config: &RunConfig,
) -> Result<FunctionResult> {
    let start = Instant::now();
    if !is_kani_available() {
        return Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::Skipped,
            backend: VerificationBackend::Kani,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some("cargo-kani is not installed; skipping Kani pass".to_string()),
        });
    }

    let resolved_mode = select_target_mode(func, crate_info);
    let effective_mode = if target_mode == resolved_mode {
        target_mode
    } else {
        resolved_mode
    };

    let case_dir = scratch_root.join(&harness.test_name);
    fs::create_dir_all(&case_dir)?;

    let manifest_path = prepare_kani_package(
        func,
        harness,
        crate_info,
        effective_mode,
        repo_root,
        &case_dir,
    )?;

    let target_dir = config
        .target_dir
        .clone()
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| std::env::temp_dir().join("refute-kani-target-cache"));

    let mut cmd = Command::new("cargo");
    cmd.arg("kani")
        .arg("--manifest-path")
        .arg(&manifest_path)
        .arg("--harness")
        .arg(&harness.test_name)
        .arg("--target-dir")
        .arg(&target_dir);
    scrub_secret_env(&mut cmd);

    let out = run_with_timeout(
        cmd,
        &case_dir.join("kani.stdout.log"),
        &case_dir.join("kani.stderr.log"),
        Duration::from_secs(config.timeout_secs.max(1)),
    )
    .context("failed to execute `cargo kani`")?;

    if out.timed_out {
        return Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::TimedOut,
            backend: VerificationBackend::Kani,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some(format!(
                "Kani verification exceeded {}s timeout",
                config.timeout_secs
            )),
        });
    }

    let combined = format!("{}\n{}", out.stdout, out.stderr);
    match parse_kani_output(func, effective_mode, &combined) {
        KaniOutcome::PassedBounded => Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::PassedBounded,
            backend: VerificationBackend::Kani,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: None,
        }),
        KaniOutcome::CounterexampleFound(ce) => Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::CounterexampleFound,
            backend: VerificationBackend::Kani,
            harness: Some(harness.clone()),
            counterexample: Some(ce),
            duration_ms: start.elapsed().as_millis() as u64,
            message: None,
        }),
        KaniOutcome::Error(err_msg) => Ok(FunctionResult {
            function: func.clone(),
            status: VerificationStatus::Error,
            backend: VerificationBackend::Kani,
            harness: Some(harness.clone()),
            counterexample: None,
            duration_ms: start.elapsed().as_millis() as u64,
            message: Some(err_msg),
        }),
    }
}

/// Parses `cargo kani` output for `VERIFICATION:- SUCCESSFUL` vs `VERIFICATION:- FAILED`.
pub fn parse_kani_output(
    func: &ChangedFunction,
    target_mode: HarnessTargetMode,
    output: &str,
) -> KaniOutcome {
    if output.contains("VERIFICATION:- SUCCESSFUL") {
        return KaniOutcome::PassedBounded;
    }

    if output.contains("VERIFICATION:- FAILED") {
        let panic_message = extract_kani_failure_description(output);
        let location = extract_kani_failure_location(output);
        let trace =
            extract_kani_trace_summary(output, panic_message.as_deref(), location.as_deref());
        let reproduction_test = extract_or_build_kani_repro(
            func,
            target_mode,
            output,
            panic_message.as_deref(),
            &trace,
        );

        return KaniOutcome::CounterexampleFound(Counterexample {
            failing_input: trace,
            panic_message,
            reproduction_test,
        });
    }

    KaniOutcome::Error(summarize_failure(output))
}

struct KaniParamBinding {
    setup_lines: Vec<String>,
    arg_expr: String,
}

fn kani_binding_for_param(
    param: &FnParam,
    uses_bounded_collection: &mut bool,
) -> Option<KaniParamBinding> {
    let parsed_ty = syn::parse_str::<Type>(param.ty.trim()).ok()?;
    let ident = &param.name;

    if let Type::Reference(type_ref) = &parsed_ty {
        if type_ref.mutability.is_some() {
            return None;
        }
        if let Type::Slice(slice) = type_ref.elem.as_ref() {
            *uses_bounded_collection = true;
            let vec_var = format!("__kani_{ident}");
            let mut setup_lines = Vec::new();
            emit_bounded_vec_setup(&vec_var, &slice.elem, &mut setup_lines)?;
            return Some(KaniParamBinding {
                setup_lines,
                arg_expr: format!("&{vec_var}"),
            });
        }
        return None;
    }

    let mut setup_lines = Vec::new();
    let value_expr = kani_owned_expr(&parsed_ty, ident, &mut setup_lines, uses_bounded_collection)?;
    if !setup_lines.is_empty() && value_expr == *ident {
        return Some(KaniParamBinding {
            setup_lines,
            arg_expr: ident.clone(),
        });
    }

    let ty_str = format_kani_type(&parsed_ty)?;
    setup_lines.push(format!("    let {ident}: {ty_str} = {value_expr};"));
    Some(KaniParamBinding {
        setup_lines,
        arg_expr: ident.clone(),
    })
}

fn format_kani_type(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(type_path) if type_path.qself.is_none() => {
            let last = type_path.path.segments.last()?;
            let ident = last.ident.to_string();
            if is_kani_primitive(&ident) && matches!(last.arguments, PathArguments::None) {
                return Some(ident);
            }
            if ident == "Option"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                return Some(format!("Option<{}>", format_kani_type(inner)?));
            }
            if ident == "Vec"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                return Some(format!("Vec<{}>", format_kani_type(inner)?));
            }
            None
        }
        Type::Tuple(tuple) if !tuple.elems.is_empty() && tuple.elems.len() <= 4 => {
            let parts: Option<Vec<String>> = tuple.elems.iter().map(format_kani_type).collect();
            Some(format!("({})", parts?.join(", ")))
        }
        _ => None,
    }
}

fn kani_owned_expr(
    ty: &Type,
    hint: &str,
    setup_lines: &mut Vec<String>,
    uses_bounded_collection: &mut bool,
) -> Option<String> {
    match ty {
        Type::Path(type_path) if type_path.qself.is_none() => {
            let last = type_path.path.segments.last()?;
            let ident = last.ident.to_string();

            if is_kani_primitive(&ident) && matches!(last.arguments, PathArguments::None) {
                return Some(format!("kani::any::<{ident}>()"));
            }

            if ident == "Option"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                let mut inner_setup = Vec::new();
                let inner_expr = kani_owned_expr(
                    inner,
                    &format!("{hint}_some"),
                    &mut inner_setup,
                    uses_bounded_collection,
                )?;
                let inner_ty_str = format_kani_type(inner)?;
                if inner_setup.is_empty() {
                    return Some(format!("kani::any::<Option<{inner_ty_str}>>()"));
                }
                let opt_var = format!("__kani_opt_{hint}");
                setup_lines.push(format!(
                    "    let {opt_var}: Option<{inner_ty_str}> = if kani::any() {{"
                ));
                for line in inner_setup {
                    setup_lines.push(format!("    {line}"));
                }
                setup_lines.push(format!("        Some({inner_expr})"));
                setup_lines.push("    } else {".to_string());
                setup_lines.push("        None".to_string());
                setup_lines.push("    };".to_string());
                return Some(opt_var);
            }

            if ident == "Vec"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                *uses_bounded_collection = true;
                emit_bounded_vec_setup(hint, inner, setup_lines)?;
                return Some(hint.to_string());
            }

            None
        }
        Type::Tuple(tuple) if !tuple.elems.is_empty() && tuple.elems.len() <= 4 => {
            let mut elem_exprs = Vec::with_capacity(tuple.elems.len());
            for (idx, elem) in tuple.elems.iter().enumerate() {
                let expr = kani_owned_expr(
                    elem,
                    &format!("{hint}_{idx}"),
                    setup_lines,
                    uses_bounded_collection,
                )?;
                elem_exprs.push(expr);
            }
            Some(format!("({})", elem_exprs.join(", ")))
        }
        _ => None,
    }
}

fn emit_bounded_vec_setup(
    var_name: &str,
    elem_ty: &Type,
    setup_lines: &mut Vec<String>,
) -> Option<()> {
    let mut dummy_collection = true;
    let mut inner_setup = Vec::new();
    let elem_expr = kani_owned_expr(
        elem_ty,
        &format!("{var_name}_elem"),
        &mut inner_setup,
        &mut dummy_collection,
    )?;
    let elem_ty_str = format_kani_type(elem_ty)?;
    let len_var = format!("__len_{var_name}");

    setup_lines.push(format!(
        "    let mut {var_name}: Vec<{elem_ty_str}> = Vec::with_capacity({KANI_COLLECTION_BOUND});"
    ));
    setup_lines.push(format!("    let {len_var}: usize = kani::any();"));
    setup_lines.push(format!(
        "    kani::assume({len_var} <= {KANI_COLLECTION_BOUND});"
    ));
    setup_lines.push(format!("    for _ in 0..{KANI_COLLECTION_BOUND} {{"));
    setup_lines.push(format!("        if {var_name}.len() < {len_var} {{"));
    for line in inner_setup {
        setup_lines.push(format!("        {line}"));
    }
    setup_lines.push(format!("            {var_name}.push({elem_expr});"));
    setup_lines.push("        }".to_string());
    setup_lines.push("    }".to_string());
    Some(())
}

fn single_type_arg(args: &PathArguments) -> Option<&Type> {
    let PathArguments::AngleBracketed(ab) = args else {
        return None;
    };
    if ab.args.len() != 1 {
        return None;
    }
    match ab.args.first()? {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    }
}

fn is_kani_primitive(ty: &str) -> bool {
    matches!(
        ty,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "bool"
            | "char"
    )
}

fn prepare_kani_package(
    func: &ChangedFunction,
    harness: &GeneratedHarness,
    crate_info: Option<&CrateInfo>,
    target_mode: HarnessTargetMode,
    repo_root: &Path,
    case_dir: &Path,
) -> Result<PathBuf> {
    match target_mode {
        HarnessTargetMode::ExternalCrate | HarnessTargetMode::StandaloneInline => {
            let src_dir = case_dir.join("src");
            fs::create_dir_all(&src_dir)?;

            let edition = crate_info.map(|c| c.edition.as_str()).unwrap_or("2021");
            let mut manifest = format!(
                "[package]\nname = \"refute-kani-harness\"\nversion = \"0.1.0\"\nedition = \"{edition}\"\n\n[workspace]\n\n[dependencies]\n"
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
            }

            let manifest_path = case_dir.join("Cargo.toml");
            fs::write(&manifest_path, manifest)?;
            fs::write(src_dir.join("lib.rs"), &harness.code)?;
            Ok(manifest_path)
        }
        HarnessTargetMode::InCrateModule => {
            let info = crate_info.context("InCrateModule mode requires CrateInfo")?;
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
            }
            fs::write(&manifest_path, toml::to_string_pretty(&doc)?)?;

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
                "{existing}\n\n#[cfg(kani)]\nmod __refute_kani_tests {{\n    use super::*;\n{}\n}}\n",
                harness.code
            );
            fs::write(&copied_source_file, injected)?;
            Ok(manifest_path)
        }
    }
}

fn is_workspace_inherited(val: &toml::Value) -> bool {
    val.as_table()
        .and_then(|t| t.get("workspace"))
        .and_then(|w| w.as_bool())
        == Some(true)
}

fn resolve_workspace_package_fields(
    manifest: &mut toml::map::Map<String, toml::Value>,
    info: &CrateInfo,
) {
    let Some(toml::Value::Table(pkg)) = manifest.get_mut("package") else {
        return;
    };
    if pkg.get("version").is_some_and(is_workspace_inherited) {
        pkg.insert(
            "version".to_string(),
            toml::Value::String(info.version.clone()),
        );
    }
    if pkg.get("edition").is_some_and(is_workspace_inherited) {
        pkg.insert(
            "edition".to_string(),
            toml::Value::String(info.edition.clone()),
        );
    }
    let drop_keys: Vec<String> = pkg
        .iter()
        .filter(|(_, v)| is_workspace_inherited(v))
        .map(|(k, _)| k.clone())
        .collect();
    for key in drop_keys {
        pkg.remove(&key);
    }
}

fn resolve_and_absolutize_deps(
    manifest: &mut toml::map::Map<String, toml::Value>,
    info: &CrateInfo,
) {
    let sections = [
        ("dependencies", None),
        ("dev-dependencies", Some("dev")),
        ("build-dependencies", Some("build")),
    ];
    for (section, expected_kind) in sections {
        let Some(toml::Value::Table(deps)) = manifest.get_mut(section) else {
            continue;
        };
        for (dep_key, val) in deps.iter_mut() {
            if is_workspace_inherited(val)
                && let Some(resolved) = info.dependencies.iter().find(|d| {
                    let key_match = d.rename.as_deref().unwrap_or(&d.name) == dep_key;
                    let kind_match = d.kind.as_deref() == expected_kind;
                    key_match && kind_match
                })
            {
                let mut tbl = toml::map::Map::new();
                tbl.insert(
                    "version".to_string(),
                    toml::Value::String(resolved.req.clone()),
                );
                if resolved.rename.is_some() {
                    tbl.insert(
                        "package".to_string(),
                        toml::Value::String(resolved.name.clone()),
                    );
                }
                if let Some(path) = &resolved.path {
                    tbl.insert(
                        "path".to_string(),
                        toml::Value::String(path.to_string_lossy().into_owned()),
                    );
                }
                if !resolved.uses_default_features {
                    tbl.insert("default-features".to_string(), toml::Value::Boolean(false));
                }
                if !resolved.features.is_empty() {
                    tbl.insert(
                        "features".to_string(),
                        toml::Value::Array(
                            resolved
                                .features
                                .iter()
                                .map(|f| toml::Value::String(f.clone()))
                                .collect(),
                        ),
                    );
                }
                if resolved.optional {
                    tbl.insert("optional".to_string(), toml::Value::Boolean(true));
                }
                *val = toml::Value::Table(tbl);
                continue;
            }
            if let toml::Value::Table(dep_tbl) = val
                && let Some(toml::Value::String(rel)) = dep_tbl.get_mut("path")
            {
                let p = Path::new(rel.as_str());
                if p.is_relative() {
                    *rel = info.manifest_dir.join(p).to_string_lossy().into_owned();
                }
            }
        }
    }
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "target" || name == ".git" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_filtered(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path)?;
        } else if file_type.is_symlink()
            && let Ok(meta) = fs::metadata(&src_path)
        {
            if meta.is_dir() {
                copy_dir_filtered(&src_path, &dst_path)?;
            } else if meta.is_file() {
                fs::copy(&src_path, &dst_path)?;
            }
        }
    }
    Ok(())
}

fn escape_toml_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

struct ProcessOutput {
    #[allow(dead_code)]
    status: Option<ExitStatus>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

fn run_with_timeout(
    mut cmd: Command,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ProcessOutput> {
    let stdout_file = File::create(stdout_path)?;
    let stderr_file = File::create(stderr_path)?;
    cmd.stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().context("failed to spawn child process")?;
    let start = Instant::now();

    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().context("failed to poll child process")? {
            break (Some(status), false);
        }
        if start.elapsed() >= timeout {
            kill_process_tree(&mut child);
            break (None, true);
        }
        thread::sleep(Duration::from_millis(25));
    };

    let stdout = fs::read_to_string(stdout_path).unwrap_or_default();
    let stderr = fs::read_to_string(stderr_path).unwrap_or_default();

    Ok(ProcessOutput {
        status,
        timed_out,
        stdout,
        stderr,
    })
}

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-KILL", &pgid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn scrub_secret_env(cmd: &mut Command) {
    for var in SECRET_ENV_VARS {
        cmd.env_remove(var);
    }
}

fn extract_kani_failure_description(output: &str) -> Option<String> {
    let mut in_failure_block = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.contains("- Status: FAILURE") {
            in_failure_block = true;
            continue;
        }
        if in_failure_block && let Some(desc) = trimmed.strip_prefix("- Description:") {
            let clean = desc.trim().trim_matches('"').trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
        if trimmed.starts_with("Check ") && !trimmed.contains("FAILURE") {
            in_failure_block = false;
        }
    }

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Failed Checks:") {
            let clean = rest.trim().trim_matches('"').trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }

    None
}

fn extract_kani_failure_location(output: &str) -> Option<String> {
    let mut in_failure_block = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.contains("- Status: FAILURE") {
            in_failure_block = true;
            continue;
        }
        if in_failure_block && let Some(loc) = trimmed.strip_prefix("- Location:") {
            let clean = loc.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("File:") {
            let clean = rest.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn extract_kani_trace_summary(
    output: &str,
    description: Option<&str>,
    location: Option<&str>,
) -> String {
    let concrete_values: Vec<String> = output
        .lines()
        .map(str::trim)
        .filter(|l| {
            l.starts_with("let concrete_vals:")
                || l.starts_with("concrete_vals:")
                || (l.contains("kani::any") && l.contains('='))
        })
        .map(ToOwned::to_owned)
        .collect();
    if !concrete_values.is_empty() {
        return concrete_values.join("; ");
    }

    match (description, location) {
        (Some(desc), Some(loc)) => format!("{desc} ({loc})"),
        (Some(desc), None) => desc.to_string(),
        (None, Some(loc)) => format!("Kani assertion failed at {loc}"),
        (None, None) => "Kani verification failed".to_string(),
    }
}

fn extract_or_build_kani_repro(
    func: &ChangedFunction,
    target_mode: HarnessTargetMode,
    output: &str,
    description: Option<&str>,
    trace: &str,
) -> String {
    if let Some(start) = output.find("fn kani_concrete_playback_") {
        let snippet = &output[start..];
        let mut lines = Vec::new();
        let mut depth = 0isize;
        let mut saw_brace = false;
        for line in snippet.lines() {
            lines.push(line);
            for ch in line.chars() {
                if ch == '{' {
                    depth += 1;
                    saw_brace = true;
                } else if ch == '}' {
                    depth -= 1;
                }
            }
            if saw_brace && depth <= 0 {
                break;
            }
        }
        if !lines.is_empty() {
            return format!("#[test]\n{}", lines.join("\n"));
        }
    }

    let call_target = call_target_for_mode(func, target_mode);
    let reason = description.unwrap_or("Kani counterexample found");
    format!(
        "#[test]\n#[ignore = \"Kani counterexample requires concrete input extraction\"]\nfn refute_kani_regression_{}() {{\n    // Kani failed check for `{call_target}`: {trace}\n    panic!(\"Kani check failed for `{call_target}`: {reason}\");\n}}",
        func.name
    )
}

fn summarize_failure(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = lines.len().saturating_sub(12);
    lines[tail_start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fn(params: Vec<FnParam>) -> ChangedFunction {
        ChangedFunction {
            name: "divide".to_string(),
            qualified_path: "demo::math::divide".to_string(),
            module_path: vec!["math".to_string()],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/math.rs".to_string(),
            start_line: 10,
            end_line: 12,
            signature: "pub fn divide(a: i32, b: i32) -> i32".to_string(),
            params,
            return_type: Some("i32".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn divide(a: i32, b: i32) -> i32 { a / b }".to_string(),
        }
    }

    #[test]
    fn generates_kani_proof_harness_with_supported_types() {
        let f = sample_fn(vec![
            FnParam {
                name: "a".to_string(),
                ty: "i32".to_string(),
            },
            FnParam {
                name: "flag".to_string(),
                ty: "bool".to_string(),
            },
            FnParam {
                name: "ch".to_string(),
                ty: "char".to_string(),
            },
            FnParam {
                name: "maybe".to_string(),
                ty: "Option<u8>".to_string(),
            },
            FnParam {
                name: "items".to_string(),
                ty: "Vec<u16>".to_string(),
            },
            FnParam {
                name: "slice".to_string(),
                ty: "&[u8]".to_string(),
            },
        ]);

        let plan = generate_kani_harness(&f, HarnessTargetMode::ExternalCrate);
        match plan {
            KaniPlan::Ready(h) => {
                assert_eq!(h.generator, GeneratorKind::Kani);
                assert_eq!(h.backend(), VerificationBackend::Kani);
                assert_eq!(h.test_name, "__refute_kani_demo__math__divide_l10_end");
                assert!(h.code.contains("#[kani::proof]"));
                assert!(h.code.contains("#[kani::unwind(16)]"));
                assert!(h.code.contains("kani::any::<i32>()"));
                assert!(h.code.contains("kani::any::<bool>()"));
                assert!(h.code.contains("kani::any::<char>()"));
                assert!(h.code.contains("kani::any::<Option<u8>>()"));
                assert!(h.code.contains("kani::assume(__len_items <= 8)"));
                assert!(h.code.contains("kani::assume(__len___kani_slice <= 8)"));
                assert!(
                    h.code
                        .contains("demo::math::divide(a, flag, ch, maybe, items, &__kani_slice)")
                );
            }
            KaniPlan::Skip(reason) => panic!("unexpected skip: {reason}"),
        }
    }

    #[test]
    fn skips_ineligible_functions_and_unsupported_types_cleanly() {
        let mut async_fn = sample_fn(vec![]);
        async_fn.is_async = true;
        assert!(matches!(
            generate_kani_harness(&async_fn, HarnessTargetMode::ExternalCrate),
            KaniPlan::Skip(_)
        ));

        let mut unsafe_fn = sample_fn(vec![]);
        unsafe_fn.is_unsafe = true;
        assert!(matches!(
            generate_kani_harness(&unsafe_fn, HarnessTargetMode::ExternalCrate),
            KaniPlan::Skip(_)
        ));

        let mut generic_fn = sample_fn(vec![]);
        generic_fn.has_generics = true;
        assert!(matches!(
            generate_kani_harness(&generic_fn, HarnessTargetMode::ExternalCrate),
            KaniPlan::Skip(_)
        ));

        let mut impl_fn = sample_fn(vec![]);
        impl_fn.impl_type = Some("Counter".to_string());
        assert!(matches!(
            generate_kani_harness(&impl_fn, HarnessTargetMode::ExternalCrate),
            KaniPlan::Skip(_)
        ));

        let custom_param_fn = sample_fn(vec![FnParam {
            name: "cfg".to_string(),
            ty: "CustomStruct".to_string(),
        }]);
        assert!(matches!(
            generate_kani_harness(&custom_param_fn, HarnessTargetMode::ExternalCrate),
            KaniPlan::Skip(_)
        ));
    }

    #[test]
    fn parses_kani_verification_successful_and_failed() {
        let f = sample_fn(vec![
            FnParam {
                name: "a".to_string(),
                ty: "i32".to_string(),
            },
            FnParam {
                name: "b".to_string(),
                ty: "i32".to_string(),
            },
        ]);

        let pass_output = "\
RESULTS:
Check 1: divide.assertion.1
         - Status: SUCCESS
         - Description: \"attempt to divide by zero\"

SUMMARY:
 ** 0 of 1 failed

VERIFICATION:- SUCCESSFUL
";
        assert_eq!(
            parse_kani_output(&f, HarnessTargetMode::ExternalCrate, pass_output),
            KaniOutcome::PassedBounded
        );

        let fail_output = "\
RESULTS:
Check 1: divide.assertion.1
         - Status: FAILURE
         - Description: \"attempt to divide by zero\"
         - Location: src/math.rs:11:5 in function divide

SUMMARY:
 ** 1 of 1 failed
Failed Checks: attempt to divide by zero
 File: \"src/math.rs\", line 11, in divide

VERIFICATION:- FAILED
";
        match parse_kani_output(&f, HarnessTargetMode::ExternalCrate, fail_output) {
            KaniOutcome::CounterexampleFound(ce) => {
                assert_eq!(
                    ce.panic_message.as_deref(),
                    Some("attempt to divide by zero")
                );
                assert!(ce.failing_input.contains("attempt to divide by zero"));
                assert!(ce.failing_input.contains("src/math.rs:11:5"));
                assert!(ce.reproduction_test.contains("demo::math::divide"));
            }
            other => panic!("expected CounterexampleFound, got {other:?}"),
        }
    }

    #[test]
    fn run_kani_harness_skips_gracefully_when_cargo_kani_is_missing() {
        if is_kani_available() {
            return;
        }
        let f = sample_fn(vec![
            FnParam {
                name: "a".to_string(),
                ty: "i32".to_string(),
            },
            FnParam {
                name: "b".to_string(),
                ty: "i32".to_string(),
            },
        ]);
        let KaniPlan::Ready(harness) =
            generate_kani_harness(&f, HarnessTargetMode::StandaloneInline)
        else {
            panic!("expected ready Kani plan");
        };
        let scratch = tempfile::tempdir().unwrap();
        let res = run_kani_harness(
            &f,
            &harness,
            None,
            HarnessTargetMode::StandaloneInline,
            scratch.path(),
            scratch.path(),
            &RunConfig::default(),
        )
        .unwrap();

        assert_eq!(res.status, VerificationStatus::Skipped);
        assert_eq!(res.backend, VerificationBackend::Kani);
        assert_eq!(
            res.message.as_deref(),
            Some("cargo-kani is not installed; skipping Kani pass")
        );
    }

    #[test]
    fn generates_standalone_and_in_crate_modes_and_nested_option_vec() {
        let f = sample_fn(vec![
            FnParam {
                name: "opt_vec".to_string(),
                ty: "Option<Vec<u8>>".to_string(),
            },
            FnParam {
                name: "pair".to_string(),
                ty: "(i16, bool)".to_string(),
            },
        ]);

        let KaniPlan::Ready(standalone) =
            generate_kani_harness(&f, HarnessTargetMode::StandaloneInline)
        else {
            panic!("expected ready standalone plan");
        };
        assert!(standalone.code.contains("pub fn divide("));
        assert!(standalone.code.contains("Option<Vec<u8>>"));
        assert!(standalone.code.contains("divide(opt_vec, pair)"));

        let KaniPlan::Ready(in_crate) = generate_kani_harness(&f, HarnessTargetMode::InCrateModule)
        else {
            panic!("expected ready in-crate plan");
        };
        assert!(!in_crate.code.contains("pub fn divide("));
        assert!(in_crate.code.contains("let _ = divide(opt_vec, pair);"));
    }

    #[test]
    fn parses_kani_concrete_playback_and_errors() {
        let f = sample_fn(vec![]);
        let with_playback = "\
RESULTS:
Check 1: divide.assertion.1
         - Status: FAILURE
         - Description: \"index out of bounds\"
         - Location: src/math.rs:11:5 in function divide

Concrete playback unit test for __refute_kani_demo__math__divide_l10_end:
fn kani_concrete_playback_divide_123() {
    let concrete_vals: Vec<Vec<u8>> = vec![vec![0, 0]];
    kani::concrete_playback_run(concrete_vals, __refute_kani_demo__math__divide_l10_end);
}

VERIFICATION:- FAILED
";
        match parse_kani_output(&f, HarnessTargetMode::ExternalCrate, with_playback) {
            KaniOutcome::CounterexampleFound(ce) => {
                assert_eq!(ce.panic_message.as_deref(), Some("index out of bounds"));
                assert!(ce.failing_input.contains("concrete_vals:"));
                assert!(
                    ce.reproduction_test
                        .contains("fn kani_concrete_playback_divide_123()")
                );
            }
            other => panic!("expected CounterexampleFound, got {other:?}"),
        }

        assert!(matches!(
            parse_kani_output(
                &f,
                HarnessTargetMode::ExternalCrate,
                "error[E0425]: cannot find value"
            ),
            KaniOutcome::Error(_)
        ));
    }
}
