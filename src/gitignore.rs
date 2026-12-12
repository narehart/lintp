//! `.gitignore` and `.git/info/exclude` matching with nested directory
//! support, `!` negation, trailing `/` directory-only rules, and `**` globs.

use regex::Regex;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::util::forward_slashes_cow;

/// A single parsed rule from a `.gitignore` or `.git/info/exclude` file.
struct GitignoreRule {
    regex: Regex,
    negated: bool,
    dir_only: bool,
    label: String,
}

/// Lazily loads and evaluates `.git/info/exclude` plus `<root>/.gitignore` and
/// any nested `<dir>/.gitignore` files beneath `root`.
pub(crate) struct GitignoreMatcher {
    root: PathBuf,
    exclude_rules: Vec<GitignoreRule>,
    /// Cache keyed by directory path relative to `root` (`""` for root).
    dir_rules: RefCell<HashMap<PathBuf, Vec<GitignoreRule>>>,
}

impl GitignoreMatcher {
    /// Build a matcher rooted at `root`. Only `.git/info/exclude` is read up
    /// front; `.gitignore` files are loaded lazily per directory and cached.
    pub(crate) fn new(root: &Path) -> Self {
        let exclude_rules = find_git_info_exclude(root)
            .and_then(|p| std::fs::read_to_string(&p).ok())
            .map(|contents| parse_gitignore_rules(&contents, ".git/info/exclude"))
            .unwrap_or_default();

        Self {
            root: root.to_path_buf(),
            exclude_rules,
            dir_rules: RefCell::new(HashMap::new()),
        }
    }

    /// Return the winning `.gitignore` rule label if `rel_path` (relative to
    /// `root`, without a leading `./`) is ignored.
    ///
    /// When `check_ancestors` is `true`, each parent directory of `rel_path` is
    /// checked top-down first: per gitignore semantics, files inside an
    /// excluded directory remain excluded even if a later `!` rule matches the
    /// child.
    pub(crate) fn matched_rule(
        &self,
        rel_path: &Path,
        is_dir: bool,
        check_ancestors: bool,
    ) -> Option<String> {
        if check_ancestors {
            let mut ancestors: Vec<&Path> = rel_path
                .ancestors()
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            ancestors.reverse();

            let last_idx = ancestors.len().saturating_sub(1);
            for (idx, ancestor) in ancestors.into_iter().enumerate() {
                let ancestor_is_dir = if idx == last_idx { is_dir } else { true };
                if let Some(label) = self.eval_single(ancestor, ancestor_is_dir) {
                    return Some(label);
                }
            }
            None
        } else {
            self.eval_single(rel_path, is_dir)
        }
    }

    /// Evaluate all applicable `.git/info/exclude` and `.gitignore` files
    /// from outermost (`root`) to innermost (`rel_path.parent()`) against one
    /// path, letting later positive/negated rules override earlier ones.
    fn eval_single(&self, rel_path: &Path, is_dir: bool) -> Option<String> {
        let mut matched: Option<String> = None;

        // 1. `.git/info/exclude` applies relative to `root` (lowest precedence).
        apply_rules(&self.exclude_rules, rel_path, is_dir, &mut matched);

        // 2. `.gitignore` files from `root` down to `rel_path`'s parent dir.
        let parent = rel_path.parent().unwrap_or(Path::new(""));
        let mut dirs: Vec<&Path> = parent.ancestors().collect();
        dirs.reverse();

        for dir in dirs {
            self.ensure_dir_loaded(dir);
            let sub_rel = if dir.as_os_str().is_empty() {
                rel_path
            } else if let Ok(stripped) = rel_path.strip_prefix(dir) {
                stripped
            } else {
                continue;
            };
            let cache = self.dir_rules.borrow();
            if let Some(rules) = cache.get(dir) {
                apply_rules(rules, sub_rel, is_dir, &mut matched);
            }
        }

        matched
    }

    fn ensure_dir_loaded(&self, rel_dir: &Path) {
        if self.dir_rules.borrow().contains_key(rel_dir) {
            return;
        }
        let gitignore_path = if rel_dir.as_os_str().is_empty() {
            self.root.join(".gitignore")
        } else {
            self.root.join(rel_dir).join(".gitignore")
        };
        let source_label = if rel_dir.as_os_str().is_empty() {
            ".gitignore".to_string()
        } else {
            let rel_str = rel_dir.to_string_lossy();
            format!("{}/.gitignore", forward_slashes_cow(&rel_str))
        };

        let rules = std::fs::read_to_string(&gitignore_path)
            .ok()
            .map(|contents| parse_gitignore_rules(&contents, &source_label))
            .unwrap_or_default();

        self.dir_rules
            .borrow_mut()
            .insert(rel_dir.to_path_buf(), rules);
    }
}

fn apply_rules(
    rules: &[GitignoreRule],
    rel_to_base: &Path,
    is_dir: bool,
    matched: &mut Option<String>,
) {
    if rules.is_empty() {
        return;
    }
    let rel_str = rel_to_base.to_string_lossy();
    let normalized = forward_slashes_cow(&rel_str);
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        if rule.regex.is_match(&normalized) {
            if rule.negated {
                *matched = None;
            } else {
                *matched = Some(rule.label.clone());
            }
        }
    }
}

/// Locate `.git/info/exclude` for a normal repo or a git worktree whose `.git`
/// is a file pointing to `gitdir: <path>`.
fn find_git_info_exclude(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        let exclude = dot_git.join("info").join("exclude");
        return exclude.is_file().then_some(exclude);
    }
    if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
        let resolved = if Path::new(gitdir).is_absolute() {
            PathBuf::from(gitdir)
        } else {
            root.join(gitdir)
        };
        // Linked worktrees point `gitdir:` at `.git/worktrees/<name>`, whose
        // `commondir` file points back to the shared `.git` directory holding
        // `info/exclude`. Submodules have no `commondir` and keep `info/exclude`
        // directly under `resolved`.
        let common = std::fs::read_to_string(resolved.join("commondir"))
            .ok()
            .map(|dir| dir.trim().to_string())
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| resolved.clone(), |dir| resolved.join(dir));
        let exclude = common.join("info").join("exclude");
        return exclude.is_file().then_some(exclude);
    }
    None
}

fn parse_gitignore_rules(contents: &str, source_label: &str) -> Vec<GitignoreRule> {
    contents
        .lines()
        .filter_map(|line| parse_gitignore_line(line, source_label))
        .collect()
}

fn parse_gitignore_line(raw_line: &str, source_label: &str) -> Option<GitignoreRule> {
    let line = strip_unescaped_trailing_spaces(raw_line.trim_end_matches('\r'));
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let raw_trimmed = line.clone();
    let mut pattern = line.as_str();
    let negated = if let Some(rest) = pattern.strip_prefix('!') {
        pattern = rest;
        true
    } else {
        false
    };

    if pattern.is_empty() {
        return None;
    }

    // Unescape leading `\#` or `\!`.
    if pattern.starts_with("\\#") || pattern.starts_with("\\!") {
        pattern = &pattern[1..];
    }

    let dir_only = if let Some(rest) = pattern.strip_suffix('/') {
        pattern = rest;
        true
    } else {
        false
    };

    if pattern.is_empty() {
        return None;
    }

    let (anchored, body) = if let Some(rest) = pattern.strip_prefix('/') {
        (true, rest)
    } else {
        (pattern.contains('/'), pattern)
    };

    if body.is_empty() {
        return None;
    }

    let regex_src = gitignore_glob_to_regex(body, anchored);
    let regex = Regex::new(&regex_src).ok()?;

    Some(GitignoreRule {
        regex,
        negated,
        dir_only,
        label: format!("{source_label}: {raw_trimmed}"),
    })
}

/// Remove trailing unescaped spaces per gitignore rules (`foo\ ` keeps the space).
fn strip_unescaped_trailing_spaces(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        // Count preceding backslashes.
        let mut backslashes = 0;
        let mut j = end - 1;
        while j > 0 && bytes[j - 1] == b'\\' {
            backslashes += 1;
            j -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    line[..end].to_string()
}

/// Convert a gitignore glob body (without leading/trailing `/`) into a regex.
fn gitignore_glob_to_regex(glob: &str, anchored: bool) -> String {
    let mut out = String::with_capacity(glob.len() * 2 + 12);
    if anchored {
        out.push('^');
    } else {
        out.push_str("(?:^|/)");
    }

    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        match ch {
            '\\' if i + 1 < chars.len() => {
                out.push_str(&regex::escape(&chars[i + 1].to_string()));
                i += 2;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                // `**/` matches zero or more path segments.
                if chars.get(i + 2) == Some(&'/') {
                    out.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    out.push_str(".*");
                    i += 2;
                }
            }
            '*' => {
                out.push_str("[^/]*");
                i += 1;
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                if let Some((class_re, next_idx)) = parse_char_class(&chars, i) {
                    out.push_str(&class_re);
                    i = next_idx;
                } else {
                    out.push_str("\\[");
                    i += 1;
                }
            }
            c => {
                out.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }

    out.push('$');
    out
}

fn parse_char_class(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut i = start + 1;
    if i >= chars.len() {
        return None;
    }
    let mut out = String::from("[");
    if chars[i] == '!' || chars[i] == '^' {
        out.push('^');
        i += 1;
    }
    let content_start = i;
    while i < chars.len() {
        let c = chars[i];
        if c == ']' && i > content_start {
            out.push(']');
            return Some((out, i + 1));
        }
        if c == '\\' && i + 1 < chars.len() {
            out.push('\\');
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    None
}
