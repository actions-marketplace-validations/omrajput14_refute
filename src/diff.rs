use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub changed_lines: BTreeSet<usize>,
}

/// Runs `git diff` in `repo_root` with zero context lines.
pub fn run_git_diff(repo_root: &Path, base: Option<&str>, head: Option<&str>) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root).args([
        "-c",
        "core.quotePath=false",
        "diff",
        "--unified=0",
        "--no-color",
        "--no-ext-diff",
    ]);

    match (base, head) {
        (Some(b), Some(h)) => {
            cmd.args([b, h]);
        }
        (Some(b), None) => {
            cmd.arg(b);
        }
        (None, Some(h)) => {
            cmd.args(["HEAD", h]);
        }
        (None, None) => {
            cmd.arg("HEAD");
        }
    }

    let output = cmd.output().context("failed to execute `git diff`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("`git diff` failed ({}): {}", output.status, stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Runs `git diff --cached` in `repo_root` to inspect only staged changes.
pub fn run_git_diff_staged(repo_root: &Path) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo_root)
        .args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--cached",
            "--unified=0",
            "--no-color",
            "--no-ext-diff",
        ])
        .output()
        .context("failed to execute `git diff --cached`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`git diff --cached` failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads the staged index blob (`:<path>`) for `--staged` AST line matching.
pub fn read_git_index_file(repo_root: &Path, rel_path: &str) -> Result<String> {
    let spec = format!(":{rel_path}");
    let output = Command::new("git")
        .current_dir(repo_root)
        .args(["show", &spec])
        .output()
        .with_context(|| format!("failed to execute `git show {spec}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`git show {spec}` failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Materializes the staged git index into `dest` so `--staged` compiles staged
/// blobs instead of unstaged working-tree edits. Returns the staged repo root.
pub fn materialize_staged_repo(repo_root: &Path, dest: &Path) -> Result<PathBuf> {
    let toplevel_out = Command::new("git")
        .current_dir(repo_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to execute `git rev-parse --show-toplevel`")?;
    if !toplevel_out.status.success() {
        let stderr = String::from_utf8_lossy(&toplevel_out.stderr);
        bail!(
            "`git rev-parse --show-toplevel` failed ({}): {}",
            toplevel_out.status,
            stderr.trim()
        );
    }
    let toplevel = PathBuf::from(String::from_utf8_lossy(&toplevel_out.stdout).trim());

    let prefix_out = Command::new("git")
        .current_dir(repo_root)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .context("failed to execute `git rev-parse --show-prefix`")?;
    if !prefix_out.status.success() {
        let stderr = String::from_utf8_lossy(&prefix_out.stderr);
        bail!(
            "`git rev-parse --show-prefix` failed ({}): {}",
            prefix_out.status,
            stderr.trim()
        );
    }
    let rel_prefix = String::from_utf8_lossy(&prefix_out.stdout)
        .trim()
        .to_string();

    fs::create_dir_all(dest).with_context(|| {
        format!(
            "failed to create staged repo directory `{}`",
            dest.display()
        )
    })?;
    let mut prefix_arg = dest.to_string_lossy().replace('\\', "/");
    if !prefix_arg.ends_with('/') {
        prefix_arg.push('/');
    }

    let checkout = Command::new("git")
        .current_dir(&toplevel)
        .args([
            "checkout-index",
            "--all",
            "--force",
            &format!("--prefix={prefix_arg}"),
        ])
        .output()
        .context("failed to execute `git checkout-index`")?;
    if !checkout.status.success() {
        let stderr = String::from_utf8_lossy(&checkout.stderr);
        bail!(
            "`git checkout-index` failed ({}): {}",
            checkout.status,
            stderr.trim()
        );
    }

    let staged_root = if rel_prefix.is_empty() {
        dest.to_path_buf()
    } else {
        dest.join(rel_prefix)
    };
    Ok(staged_root.canonicalize().unwrap_or(staged_root))
}

/// Lists untracked, non-gitignored `.rs` files in `repo_root` and marks all lines as changed.
pub fn collect_untracked_rust_files(repo_root: &Path) -> Result<Vec<FileDiff>> {
    let output = Command::new("git")
        .current_dir(repo_root)
        .args([
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "--",
            "*.rs",
        ])
        .output()
        .context("failed to execute `git ls-files`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`git ls-files` failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut diffs = Vec::new();
    for rel_path in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let abs = repo_root.join(rel_path);
        if !abs.is_file() {
            continue;
        }
        let line_count = fs::read_to_string(&abs)
            .map(|c| c.lines().count().max(1))
            .unwrap_or(1);
        diffs.push(FileDiff {
            path: rel_path.to_string(),
            changed_lines: (1..=line_count).collect(),
        });
    }
    Ok(diffs)
}

/// Merges untracked `FileDiff` entries into existing diff results without duplicating paths.
pub fn merge_file_diffs(mut base: Vec<FileDiff>, extra: Vec<FileDiff>) -> Vec<FileDiff> {
    for item in extra {
        if let Some(existing) = base.iter_mut().find(|d| d.path == item.path) {
            existing.changed_lines.extend(item.changed_lines);
        } else {
            base.push(item);
        }
    }
    base
}

/// Parses a unified diff and returns touched new-file line numbers for `.rs` files.
pub fn parse_unified_diff(diff: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current_path: Option<String> = None;
    let mut current_lines: BTreeSet<usize> = BTreeSet::new();
    let mut in_hunk = false;
    let mut new_line: usize = 0;
    let mut hunk_had_deletion = false;
    let mut hunk_had_addition = false;
    let mut hunk_start: usize = 0;

    let flush_hunk = |lines: &mut BTreeSet<usize>,
                      in_hunk: &mut bool,
                      had_del: &mut bool,
                      had_add: &mut bool,
                      start: usize| {
        if *in_hunk && *had_del && !*had_add {
            // Pure deletion inside a file: mark the anchor line so the enclosing
            // function (e.g., where a guard was removed) is still re-checked.
            lines.insert(start.max(1));
        }
        *in_hunk = false;
        *had_del = false;
        *had_add = false;
    };

    let flush_file =
        |files: &mut Vec<FileDiff>, path: &mut Option<String>, lines: &mut BTreeSet<usize>| {
            if let Some(p) = path.take()
                && p.ends_with(".rs")
                && !lines.is_empty()
            {
                files.push(FileDiff {
                    path: p,
                    changed_lines: std::mem::take(lines),
                });
            } else {
                lines.clear();
            }
        };

    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            flush_hunk(
                &mut current_lines,
                &mut in_hunk,
                &mut hunk_had_deletion,
                &mut hunk_had_addition,
                hunk_start,
            );
            flush_file(&mut files, &mut current_path, &mut current_lines);
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            flush_hunk(
                &mut current_lines,
                &mut in_hunk,
                &mut hunk_had_deletion,
                &mut hunk_had_addition,
                hunk_start,
            );
            let trimmed = rest.trim();
            if trimmed == "/dev/null" {
                current_path = None;
            } else {
                let normalized = trimmed.strip_prefix("b/").unwrap_or(trimmed);
                current_path = Some(normalized.to_string());
            }
            continue;
        }

        if line.starts_with("--- ") {
            continue;
        }

        if line.starts_with("@@ ") {
            flush_hunk(
                &mut current_lines,
                &mut in_hunk,
                &mut hunk_had_deletion,
                &mut hunk_had_addition,
                hunk_start,
            );
            if let Some(start) = parse_hunk_new_start(line) {
                in_hunk = true;
                new_line = start;
                hunk_start = start;
            }
            continue;
        }

        if !in_hunk {
            continue;
        }

        if line.starts_with('+') {
            current_lines.insert(new_line.max(1));
            new_line += 1;
            hunk_had_addition = true;
        } else if line.starts_with('-') {
            hunk_had_deletion = true;
        } else if line.starts_with(' ') {
            new_line += 1;
        }
    }

    flush_hunk(
        &mut current_lines,
        &mut in_hunk,
        &mut hunk_had_deletion,
        &mut hunk_had_addition,
        hunk_start,
    );
    flush_file(&mut files, &mut current_path, &mut current_lines);

    files
}

fn parse_hunk_new_start(header: &str) -> Option<usize> {
    // Format: @@ -old[,count] +new[,count] @@ ...
    let plus_idx = header.find('+')?;
    let after_plus = &header[plus_idx + 1..];
    let end_idx = after_plus.find([',', ' ']).unwrap_or(after_plus.len());
    after_plus[..end_idx].parse::<usize>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_added_and_modified_lines_for_rust_files() {
        let diff = "\
diff --git a/src/math.rs b/src/math.rs
index 1234567..89abcde 100644
--- a/src/math.rs
+++ b/src/math.rs
@@ -10,2 +10,3 @@ pub fn divide(a: i32, b: i32) -> i32 {
-    a / b
+    if b == 0 { return 0; }
+    a.wrapping_div(b)
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1,2 @@
+# Hello
";

        let parsed = parse_unified_diff(diff);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].path, "src/math.rs");
        assert_eq!(
            parsed[0].changed_lines.iter().copied().collect::<Vec<_>>(),
            vec![10, 11]
        );
    }

    #[test]
    fn records_pure_deletion_anchor_and_ignores_deleted_files() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -5,2 +4,0 @@ fn guard() {
-    assert!(x > 0);
-    assert!(y > 0);
diff --git a/src/old.rs b/src/old.rs
--- a/src/old.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-pub fn gone() {}
";

        let parsed = parse_unified_diff(diff);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].path, "src/lib.rs");
        assert_eq!(
            parsed[0].changed_lines.iter().copied().collect::<Vec<_>>(),
            vec![4]
        );
    }

    #[test]
    fn handles_context_lines_in_standard_unified_diff() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,5 @@
 fn a() {
     let x = 1;
+    let y = 2;
     let z = 3;
 }
";

        let parsed = parse_unified_diff(diff);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].changed_lines.iter().copied().collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn merges_untracked_file_diffs_without_duplicating_paths() {
        let base = vec![FileDiff {
            path: "src/lib.rs".to_string(),
            changed_lines: BTreeSet::from([2, 3]),
        }];
        let extra = vec![
            FileDiff {
                path: "src/lib.rs".to_string(),
                changed_lines: BTreeSet::from([3, 4]),
            },
            FileDiff {
                path: "src/new_mod.rs".to_string(),
                changed_lines: BTreeSet::from([1, 2]),
            },
        ];
        let merged = merge_file_diffs(base, extra);
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged[0].changed_lines.iter().copied().collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(merged[1].path, "src/new_mod.rs");
    }
}
