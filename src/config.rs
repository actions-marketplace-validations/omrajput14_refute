use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_FILE: &str = ".refute.toml";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RefuteConfig {
    pub cases: Option<u32>,
    pub timeout: Option<u64>,
    pub build_timeout: Option<u64>,
    pub offline: Option<bool>,
    pub kani: Option<bool>,
    pub fail_on_error: Option<bool>,
    pub annotations: Option<bool>,
    pub seed: Option<u64>,
    pub exclude: Vec<String>,
    pub exclude_functions: Vec<String>,
}

impl RefuteConfig {
    pub fn is_file_excluded(&self, file_path: &str) -> bool {
        let normalized = normalize_path(file_path);
        self.exclude.iter().any(|pattern| {
            let norm_pat = normalize_path(pattern);
            glob_matches(&norm_pat, &normalized)
        })
    }

    pub fn is_function_excluded(&self, name: &str, qualified_path: &str) -> bool {
        self.exclude_functions.iter().any(|pattern| {
            wildcard_matches(pattern, name) || wildcard_matches(pattern, qualified_path)
        })
    }
}

pub fn load_config(
    repo_root: &Path,
    explicit_path: Option<&Path>,
) -> Result<Option<(PathBuf, RefuteConfig)>> {
    let config_path = match explicit_path {
        Some(path) => {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                repo_root.join(path)
            }
        }
        None => {
            let default_path = repo_root.join(DEFAULT_CONFIG_FILE);
            if !default_path.exists() {
                return Ok(None);
            }
            default_path
        }
    };

    let content = fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read config file `{}`", config_path.display()))?;
    let parsed: RefuteConfig = toml::from_str(&content)
        .with_context(|| format!("failed to parse config file `{}`", config_path.display()))?;
    Ok(Some((config_path, parsed)))
}

fn normalize_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    replaced.strip_prefix("./").unwrap_or(&replaced).to_string()
}

/// Glob matcher for repository paths supporting `*` (single segment),
/// `**` (zero or more segments including `/`), and `?` (single non-`/` char).
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let pat_bytes = pattern.as_bytes();
    let txt_bytes = text.as_bytes();
    glob_match_bytes(pat_bytes, txt_bytes, true)
}

/// Wildcard matcher for function names / qualified paths supporting `*` and `?`.
fn wildcard_matches(pattern: &str, text: &str) -> bool {
    glob_match_bytes(pattern.as_bytes(), text.as_bytes(), false)
}

fn glob_match_bytes(pattern: &[u8], text: &[u8], path_mode: bool) -> bool {
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;
    let mut star_cross_slash = false;

    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            if path_mode && p + 1 < pattern.len() && pattern[p + 1] == b'*' {
                let mut next_p = p + 2;
                while next_p < pattern.len() && pattern[next_p] == b'*' {
                    next_p += 1;
                }
                // Treat `**/` as zero or more directory segments so `**/fixtures/*.rs`
                // matches `fixtures/x.rs` and `a/b/fixtures/x.rs`, not `a/not_fixtures/x.rs`.
                if next_p < pattern.len() && pattern[next_p] == b'/' {
                    let rest = &pattern[next_p + 1..];
                    if glob_match_bytes(rest, &text[t..], true) {
                        return true;
                    }
                    let mut search = t;
                    while let Some(rel) = text[search..].iter().position(|&b| b == b'/') {
                        search += rel + 1;
                        if glob_match_bytes(rest, &text[search..], true) {
                            return true;
                        }
                    }
                    return false;
                }
                star_p = Some(next_p);
                star_t = t;
                star_cross_slash = true;
                p = next_p;
                continue;
            }
            star_p = Some(p + 1);
            star_t = t;
            star_cross_slash = !path_mode;
            p += 1;
            continue;
        }

        if p < pattern.len()
            && (pattern[p] == text[t] || (pattern[p] == b'?' && (!path_mode || text[t] != b'/')))
        {
            p += 1;
            t += 1;
            continue;
        }

        if let Some(sp) = star_p
            && (star_cross_slash || text[star_t] != b'/')
        {
            star_t += 1;
            t = star_t;
            p = sp;
            continue;
        }

        return false;
    }

    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_refute_toml_and_rejects_unknown_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join(DEFAULT_CONFIG_FILE);
        fs::write(
            &cfg_path,
            r#"
cases = 128
timeout = 30
build_timeout = 90
offline = true
kani = false
fail_on_error = true
annotations = true
seed = 42
exclude = ["src/generated/**", "**/fixtures/*.rs"]
exclude_functions = ["*::parse_cli", "legacy_*"]
"#,
        )
        .unwrap();

        let (loaded_path, cfg) = load_config(tmp.path(), None).unwrap().unwrap();
        assert_eq!(loaded_path, cfg_path);
        assert_eq!(cfg.cases, Some(128));
        assert_eq!(cfg.timeout, Some(30));
        assert_eq!(cfg.build_timeout, Some(90));
        assert_eq!(cfg.offline, Some(true));
        assert_eq!(cfg.kani, Some(false));
        assert_eq!(cfg.fail_on_error, Some(true));
        assert_eq!(cfg.annotations, Some(true));
        assert_eq!(cfg.seed, Some(42));
        assert!(cfg.is_file_excluded("src/generated/proto.rs"));
        assert!(cfg.is_file_excluded("./src/generated/nested/a.rs"));
        assert!(cfg.is_file_excluded("tests/fixtures/bad.rs"));
        assert!(cfg.is_file_excluded("fixtures/bad.rs"));
        assert!(!cfg.is_file_excluded("src/lib.rs"));
        assert!(cfg.is_function_excluded("parse_cli", "demo::cli::parse_cli"));
        assert!(cfg.is_function_excluded("legacy_div", "demo::legacy_div"));
        assert!(!cfg.is_function_excluded("divide", "demo::divide"));

        let bad_path = tmp.path().join("bad.toml");
        fs::write(&bad_path, "unknown_option = true\n").unwrap();
        assert!(load_config(tmp.path(), Some(&bad_path)).is_err());
    }

    #[test]
    fn missing_default_returns_none_and_missing_explicit_errors() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(load_config(tmp.path(), None).unwrap().is_none());
        assert!(load_config(tmp.path(), Some(Path::new("missing.toml"))).is_err());
    }

    #[test]
    fn glob_matches_single_and_double_star_patterns() {
        assert!(glob_matches("src/generated/**", "src/generated/a.rs"));
        assert!(glob_matches("src/generated/**", "src/generated/sub/b.rs"));
        assert!(!glob_matches(
            "src/generated/*.rs",
            "src/generated/sub/b.rs"
        ));
        assert!(glob_matches("**/fixtures/*.rs", "fixtures/x.rs"));
        assert!(glob_matches("**/fixtures/*.rs", "a/b/fixtures/x.rs"));
        assert!(!glob_matches("**/fixtures/*.rs", "a/b/not_fixtures/x.rs"));
        assert!(!glob_matches("**/fixtures/*.rs", "a/b/fixtures/sub/x.rs"));
        assert!(glob_matches("src/f?.rs", "src/f1.rs"));
        assert!(!glob_matches("src/f?.rs", "src/f12.rs"));
    }
}
