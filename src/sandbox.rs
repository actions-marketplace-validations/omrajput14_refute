use crate::runner::CrateInfo;
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const SECRET_ENV_VARS: &[&str] = &[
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

pub(crate) fn scrub_secret_env(cmd: &mut Command) {
    for var in SECRET_ENV_VARS {
        cmd.env_remove(var);
    }
}

pub(crate) fn apply_strict_test_env(cmd: &mut Command) {
    const ALLOWED: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "TMPDIR",
        "TEMP",
        "TMP",
        "TERM",
        "LANG",
        "LC_ALL",
        "RUST_TEST_THREADS",
    ];
    cmd.env_clear();
    for key in ALLOWED {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("RUST_BACKTRACE", "0");
}

pub(crate) struct ProcessOutput {
    pub(crate) status: Option<ExitStatus>,
    pub(crate) timed_out: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn run_with_timeout(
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

pub(crate) fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-KILL", &pgid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<()> {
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

pub(crate) fn escape_toml_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub(crate) fn is_workspace_inherited(val: &toml::Value) -> bool {
    val.as_table()
        .and_then(|t| t.get("workspace"))
        .and_then(|w| w.as_bool())
        == Some(true)
}

pub(crate) fn resolve_workspace_package_fields(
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

pub(crate) fn resolve_and_absolutize_deps(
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
