//! `.gitignore` and `.git/info/exclude` matching with nested directory
//! support, `!` negation, trailing `/` directory-only rules, and `**` globs.

use regex::{Regex, RegexSet};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::util::forward_slashes_cow;

/// Metadata for a single parsed rule from a `.gitignore` or `.git/info/exclude` file.
struct GitignoreRuleMeta {
    negated: bool,
    dir_only: bool,
    label: String,
}

/// All rules from one `.gitignore` (or `.git/info/exclude`) file compiled into
/// a single [`RegexSet`] so each path is scanned in one linear pass regardless
/// of how many patterns the file contains.
struct CompiledGitignoreFile {
    set: RegexSet,
    rules: Vec<GitignoreRuleMeta>,
}

impl CompiledGitignoreFile {
    /// Return the last rule in this file that matches `normalized` and applies
    /// to `is_dir`, or `None` if no rule in this file affects the outcome.
    fn last_effective_rule(&self, normalized: &str, is_dir: bool) -> Option<&GitignoreRuleMeta> {
        let matches = self.set.matches(normalized);
        if !matches.matched_any() {
            return None;
        }
        matches
            .iter()
            .filter_map(|idx| {
                let rule = &self.rules[idx];
                (!rule.dir_only || is_dir).then_some(rule)
            })
            .next_back()
    }
}

/// Lazily loads and evaluates `.git/info/exclude` plus `<root>/.gitignore` and
/// any nested `<dir>/.gitignore` files beneath `root`.
pub(crate) struct GitignoreMatcher {
    root: PathBuf,
    exclude_rules: Option<CompiledGitignoreFile>,
    /// Cache keyed by directory path relative to `root` (`""` for root).
    dir_rules: RefCell<HashMap<PathBuf, Option<CompiledGitignoreFile>>>,
    /// On-disk gitignore/exclude files that were actually read, used by
    /// `--watch` to detect edits without reloading every poll tick.
    loaded_files: RefCell<Vec<PathBuf>>,
}

impl GitignoreMatcher {
    /// Build a matcher rooted at `root`. Only `.git/info/exclude` is read up
    /// front; `.gitignore` files are loaded lazily per directory and cached.
    pub(crate) fn new(root: &Path) -> Self {
        let mut loaded_files = Vec::new();
        let exclude_rules = find_git_info_exclude(root).and_then(|p| {
            let contents = std::fs::read_to_string(&p).ok()?;
            loaded_files.push(p);
            parse_gitignore_file(&contents, ".git/info/exclude")
        });

        Self {
            root: root.to_path_buf(),
            exclude_rules,
            dir_rules: RefCell::new(HashMap::new()),
            loaded_files: RefCell::new(loaded_files),
        }
    }

    /// Snapshot of all `.git/info/exclude` and `.gitignore` files loaded so far.
    pub(crate) fn loaded_files(&self) -> Vec<PathBuf> {
        self.loaded_files.borrow().clone()
    }

    /// Fast boolean check for the directory walker hot loop (avoids cloning
    /// rule label strings).
    pub(crate) fn is_ignored(&self, rel_path: &Path, is_dir: bool, check_ancestors: bool) -> bool {
        if check_ancestors {
            check_ancestors_any(rel_path, is_dir, |p, d| self.is_ignored_single(p, d))
        } else {
            self.is_ignored_single(rel_path, is_dir)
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

    fn is_ignored_single(&self, rel_path: &Path, is_dir: bool) -> bool {
        let mut ignored = false;
        self.eval_single_rules(rel_path, is_dir, &mut |rule| {
            ignored = !rule.negated;
        });
        ignored
    }

    /// Evaluate all applicable `.git/info/exclude` and `.gitignore` files
    /// from outermost (`root`) to innermost (`rel_path.parent()`) against one
    /// path, letting later positive/negated rules override earlier ones.
    fn eval_single(&self, rel_path: &Path, is_dir: bool) -> Option<String> {
        let mut matched = None;
        self.eval_single_rules(rel_path, is_dir, &mut |rule| {
            matched = (!rule.negated).then(|| rule.label.clone());
        });
        matched
    }

    fn eval_single_rules(
        &self,
        rel_path: &Path,
        is_dir: bool,
        on_rule: &mut impl FnMut(&GitignoreRuleMeta),
    ) {
        // 1. `.git/info/exclude` applies relative to `root` (lowest precedence).
        if let Some(ref exclude) = self.exclude_rules {
            apply_file_rule(exclude, rel_path, is_dir, on_rule);
        }

        // 2. `.gitignore` files from `root` down to `rel_path`'s parent dir.
        let parent = rel_path.parent().unwrap_or(Path::new(""));
        self.apply_dir_chain(parent, rel_path, &mut |file, sub_rel| {
            apply_file_rule(file, sub_rel, is_dir, on_rule);
        });
    }

    /// Walk directories from `""` (root) down to `dir` on the stack (zero heap
    /// allocations), invoking `on_file` for each directory that has compiled
    /// `.gitignore` rules.
    fn apply_dir_chain(
        &self,
        dir: &Path,
        rel_path: &Path,
        on_file: &mut impl FnMut(&CompiledGitignoreFile, &Path),
    ) {
        if !dir.as_os_str().is_empty() {
            let parent = dir.parent().unwrap_or(Path::new(""));
            self.apply_dir_chain(parent, rel_path, on_file);
        }

        let sub_rel = if dir.as_os_str().is_empty() {
            rel_path
        } else if let Ok(stripped) = rel_path.strip_prefix(dir) {
            stripped
        } else {
            return;
        };

        // Fast path: single RefCell borrow + HashMap lookup on cache hit.
        {
            let cache = self.dir_rules.borrow();
            if let Some(entry) = cache.get(dir) {
                if let Some(file) = entry {
                    on_file(file, sub_rel);
                }
                return;
            }
        }

        let loaded = self.load_dir_gitignore(dir);
        if let Some(ref file) = loaded {
            on_file(file, sub_rel);
        }
        self.dir_rules
            .borrow_mut()
            .insert(dir.to_path_buf(), loaded);
    }

    fn load_dir_gitignore(&self, rel_dir: &Path) -> Option<CompiledGitignoreFile> {
        let gitignore_path = if rel_dir.as_os_str().is_empty() {
            self.root.join(".gitignore")
        } else {
            self.root.join(rel_dir).join(".gitignore")
        };
        let contents = std::fs::read_to_string(&gitignore_path).ok()?;
        self.loaded_files.borrow_mut().push(gitignore_path);

        let source_label = if rel_dir.as_os_str().is_empty() {
            ".gitignore".to_string()
        } else {
            let rel_str = rel_dir.to_string_lossy();
            format!("{}/.gitignore", forward_slashes_cow(&rel_str))
        };

        parse_gitignore_file(&contents, &source_label)
    }
}

/// Check `rel_path` and its ancestor directories top-down without allocating a `Vec<&Path>`.
fn check_ancestors_any(
    rel_path: &Path,
    is_dir: bool,
    predicate: impl Fn(&Path, bool) -> bool + Copy,
) -> bool {
    if let Some(parent) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if check_ancestors_any(parent, true, predicate) {
            return true;
        }
    }
    predicate(rel_path, is_dir)
}

fn apply_file_rule(
    file: &CompiledGitignoreFile,
    rel_to_base: &Path,
    is_dir: bool,
    on_rule: &mut impl FnMut(&GitignoreRuleMeta),
) {
    let rel_str = rel_to_base.to_string_lossy();
    let normalized = forward_slashes_cow(&rel_str);
    if let Some(rule) = file.last_effective_rule(&normalized, is_dir) {
        on_rule(rule);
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

fn parse_gitignore_file(contents: &str, source_label: &str) -> Option<CompiledGitignoreFile> {
    let mut patterns = Vec::new();
    let mut rules = Vec::new();
    for line in contents.lines() {
        if let Some((pattern, meta)) = parse_gitignore_line(line, source_label) {
            patterns.push(pattern);
            rules.push(meta);
        }
    }
    if rules.is_empty() {
        return None;
    }
    if let Ok(set) = RegexSet::new(&patterns) {
        return Some(CompiledGitignoreFile { set, rules });
    }
    // Fallback: filter out any individually invalid regexes before building the set.
    let mut valid_patterns = Vec::with_capacity(patterns.len());
    let mut valid_rules = Vec::with_capacity(rules.len());
    for (pat, meta) in patterns.into_iter().zip(rules) {
        if Regex::new(&pat).is_ok() {
            valid_patterns.push(pat);
            valid_rules.push(meta);
        }
    }
    let set = RegexSet::new(&valid_patterns).ok()?;
    (!valid_rules.is_empty()).then_some(CompiledGitignoreFile {
        set,
        rules: valid_rules,
    })
}

fn parse_gitignore_line(raw_line: &str, source_label: &str) -> Option<(String, GitignoreRuleMeta)> {
    let line = strip_unescaped_trailing_spaces(raw_line.trim_end_matches('\r'));
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let raw_trimmed = line;
    let mut pattern = line;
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
    Some((
        regex_src,
        GitignoreRuleMeta {
            negated,
            dir_only,
            label: format!("{source_label}: {raw_trimmed}"),
        },
    ))
}

/// Remove trailing unescaped spaces per gitignore rules (`foo\ ` keeps the space).
fn strip_unescaped_trailing_spaces(line: &str) -> &str {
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
    &line[..end]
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
