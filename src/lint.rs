use anyhow::{Context as ErrorContext, Result};
use glob::Pattern;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::config::{ParsedConfig, RuleEntry};
use crate::dsl::ast::{BinaryOperator, Expression};
use crate::dsl::evaluator::{
    builtin_matcher, evaluate_impl, suggest_case_rename, DirCache, EvalContext, EvalVars, FsCache,
    GlobCache, RegexCache, Value,
};
use crate::dsl::parser::parse_expression;
use crate::util::forward_slashes_cow;

/// Outcome of checking a single file or directory against its applicable
/// rule.
#[must_use]
#[derive(Debug)]
pub enum LintResult {
    /// The path matched its applicable rule (or no rule applied to it).
    Success(PathBuf),
    /// The path failed its applicable rule, or could not be checked at all
    /// (e.g. an I/O error reading the path), with `rule` identifying which
    /// rule key was applied (or `"io"` for a filesystem access failure).
    Failure {
        /// The path that failed.
        path: PathBuf,
        /// The rule key that was applied (`.ts`, `.dir`, `.*`), or `"io"`
        /// when the path could not be read at all.
        rule: String,
        /// The configured message, or the rule expression, plus the
        /// `(failed: ...)` breakdown when the rule is a chain of `&&`.
        message: String,
    },
}

/// Evaluated status of a named custom matcher referenced by a rule,
/// surfaced by `lintp --explain <PATH>`.
#[must_use]
#[derive(Debug, Clone)]
pub struct MatcherTrace {
    /// Custom matcher name as written in `custom-matchers:`.
    pub name: String,
    /// Raw DSL expression defining this matcher.
    pub expr: String,
    /// Whether the matcher evaluated to `true` for the explained path.
    pub matched: bool,
}

/// Detailed diagnostic explaining how a single path is resolved and evaluated
/// against a [`ParsedConfig`], used by `lintp --explain <PATH>`.
#[must_use]
#[derive(Debug)]
pub struct PathExplanation {
    /// The path that was inspected.
    pub path: PathBuf,
    /// Whether the path currently exists on disk.
    pub exists: bool,
    /// Whether the path is treated as a directory (including symlinked dirs).
    pub is_dir: bool,
    /// First `ignore:` (or `.gitignore`) pattern that excluded this path, if any.
    pub ignored_by: Option<String>,
    /// The matching path-scope glob from `config:`, or `None` if global rules won.
    pub matched_scope: Option<String>,
    /// The winning suffix/type key (`.ts`, `.dir`, `.*`), or `None` if no rule applied.
    pub rule_key: Option<String>,
    /// The raw DSL rule expression, if a rule applied.
    pub rule_expr: Option<String>,
    /// Built-in variable values visible to the rule (`NAME`, `BASENAME`, `EXT`, `PATH`, `PARENT`).
    pub variables: Vec<(&'static str, String)>,
    /// Evaluated custom matchers referenced by the winning rule.
    pub matcher_traces: Vec<MatcherTrace>,
    /// Concrete rename suggestion when a built-in case matcher failed.
    pub suggestion: Option<String>,
    /// The final lint outcome (when not ignored).
    pub result: Option<LintResult>,
}

/// A compiled ignore entry; unanchored patterns (no `/`) also match any
/// nested entry's filename, while anchored patterns match the full relative path.
struct IgnoreRule {
    pattern: Pattern,
    anchored: bool,
}

/// Compiled ignore and path-scope patterns prepared once per run.
struct CompiledMatchers<'a> {
    ignore: Vec<IgnoreRule>,
    path_rules: Vec<(Pattern, &'a HashMap<String, RuleEntry>)>,
}

impl<'a> CompiledMatchers<'a> {
    fn compile(
        config: &'a ParsedConfig,
        gitignore_root: Option<&Path>,
    ) -> std::result::Result<Self, crate::Error> {
        let mut ignore = config
            .raw
            .lintp
            .ignore
            .iter()
            .map(|raw| {
                Pattern::new(raw)
                    .map(|pattern| IgnoreRule {
                        anchored: raw.contains('/'),
                        pattern,
                    })
                    .map_err(|e| crate::Error::Glob {
                        kind: "ignore pattern",
                        pattern: raw.clone(),
                        source: e,
                    })
            })
            .collect::<std::result::Result<Vec<IgnoreRule>, crate::Error>>()?;

        if let Some(root) = gitignore_root {
            load_gitignore_rules(root, &mut ignore);
        }

        let mut path_rules: Vec<(Pattern, &HashMap<String, RuleEntry>)> = config
            .raw
            .lintp
            .config
            .path_rules
            .iter()
            .map(|(glob_pattern, pattern_rules)| {
                Pattern::new(glob_pattern)
                    .map(|pattern| (pattern, pattern_rules))
                    .map_err(|e| crate::Error::Glob {
                        kind: "path-rule glob",
                        pattern: glob_pattern.clone(),
                        source: e,
                    })
            })
            .collect::<std::result::Result<Vec<_>, crate::Error>>()?;

        // Overlapping scopes merge in order, later entries overwriting earlier
        // ones, so sort ascending by specificity (pattern length, then text):
        // when both src/* and src/ui/* match, src/ui/* wins — deterministically.
        path_rules.sort_by(|(a, _), (b, _)| {
            (a.as_str().len(), a.as_str()).cmp(&(b.as_str().len(), b.as_str()))
        });

        Ok(Self { ignore, path_rules })
    }
}

/// Parse `<root>/.gitignore` into [`IgnoreRule`] entries when `respect-gitignore`
/// is enabled. Comments, blank lines, negation lines (`!`), and patterns that
/// don't compile as simple globs are skipped quietly.
fn load_gitignore_rules(root: &Path, out: &mut Vec<IgnoreRule>) {
    let Ok(contents) = std::fs::read_to_string(root.join(".gitignore")) else {
        return;
    };

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            continue;
        }
        let anchored_root = trimmed.starts_with('/');
        let cleaned = trimmed
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/');
        if cleaned.is_empty() {
            continue;
        }
        if let Ok(pattern) = Pattern::new(cleaned) {
            out.push(IgnoreRule {
                anchored: anchored_root || cleaned.contains('/'),
                pattern,
            });
        }
    }
}

/// Caches threaded through an entire lint run so repeated work — parsing a
/// rule string, compiling a regex or glob, reading a directory — happens
/// once per distinct input rather than once per file visited.
struct LintCaches<'a> {
    preparsed_rules: &'a HashMap<String, Expression>,
    lazy_rules: HashMap<String, Expression>,
    fs: FsCache,
    dirs: DirCache,
    regex: RegexCache,
    globs: GlobCache,
}

impl<'a> LintCaches<'a> {
    fn new(preparsed_rules: &'a HashMap<String, Expression>) -> Self {
        Self {
            preparsed_rules,
            lazy_rules: HashMap::new(),
            fs: FsCache::default(),
            dirs: DirCache::default(),
            regex: RegexCache::default(),
            globs: GlobCache::default(),
        }
    }

    fn ensure_rule_parsed(&mut self, rule_str: &str) -> Result<()> {
        if self.preparsed_rules.contains_key(rule_str) || self.lazy_rules.contains_key(rule_str) {
            return Ok(());
        }
        let expr = parse_expression(rule_str)
            .with_context(|| format!("Failed to parse rule: {rule_str}"))?;
        self.lazy_rules.insert(rule_str.to_string(), expr);
        Ok(())
    }

    fn get_rule_expr(&self, rule_str: &str) -> &Expression {
        self.preparsed_rules
            .get(rule_str)
            .unwrap_or_else(|| &self.lazy_rules[rule_str])
    }
}

/// Walk `dir` (or check `dir` directly if it is a single file) and validate
/// every visited path against `config`'s rules, returning one [`LintResult`]
/// per path in deterministic sorted order (after ignore patterns are applied).
/// A per-path I/O error (e.g. a permission-denied subdirectory) is reported as
/// a [`LintResult::Failure`] rather than aborting the run.
///
/// # Errors
///
/// Returns [`crate::Error::Glob`] if an ignore or path-rule glob pattern
/// fails to compile, [`crate::Error::Dsl`] if a rule expression fails to
/// parse or fails to evaluate (e.g. an unknown variable or matcher
/// reference), or [`crate::Error::Internal`] if a walked path unexpectedly
/// has no file name (should not occur in practice).
pub fn run_lint(
    dir: &Path,
    config: &ParsedConfig,
    verbose: bool,
) -> std::result::Result<Vec<LintResult>, crate::Error> {
    let root = if std::fs::metadata(dir).is_ok_and(|meta| meta.is_file()) {
        dir.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    } else {
        dir
    };

    run_lint_internal(root, &[dir.to_path_buf()], config, false, verbose)
}

/// Lint one or more files or directories (`targets`) anchored at project `root`
/// so path-scoped rules (like `"src/*"`) and `find()` resolve relative to
/// `root` even when linting individual files (e.g. from `lint-staged`).
///
/// When `respect_gitignore` or `config.raw.lintp.respect_gitignore` is true,
/// patterns from `<root>/.gitignore` are applied alongside `ignore:`.
///
/// # Errors
///
/// Same error conditions as [`run_lint`].
pub fn run_lint_paths(
    root: &Path,
    targets: &[PathBuf],
    config: &ParsedConfig,
    respect_gitignore: bool,
) -> std::result::Result<Vec<LintResult>, crate::Error> {
    run_lint_internal(root, targets, config, respect_gitignore, false)
}

fn run_lint_internal(
    root: &Path,
    targets: &[PathBuf],
    config: &ParsedConfig,
    respect_gitignore: bool,
    verbose: bool,
) -> std::result::Result<Vec<LintResult>, crate::Error> {
    let gitignore_root = (respect_gitignore || config.raw.lintp.respect_gitignore).then_some(root);
    let compiled = CompiledMatchers::compile(config, gitignore_root)?;
    let mut caches = LintCaches::new(&config.parsed_rules);
    let mut results = Vec::new();

    for target in targets {
        if std::fs::metadata(target).is_ok_and(|meta| meta.is_file()) {
            let name = path_file_name(target)?;
            let rel_path = compute_rel_path(root, target);
            if first_matching_ignore(&rel_path, &compiled.ignore, true).is_some() {
                continue;
            }
            if verbose {
                println!("Checking: {}", rel_path.display());
            }
            let eval_path = normalize_eval_path(target, &rel_path);
            let result = check_single_path(
                target,
                &eval_path,
                &rel_path,
                &name,
                false,
                root,
                config,
                &compiled.path_rules,
                &mut caches,
            )?;
            results.push(result);
            continue;
        }

        // Determine whether `target` sits inside `root` (e.g. `lintp src` from
        // the project root) so relative paths preserve `"src/*"` scopes.
        let walk_anchor = if path_is_within(root, target) {
            root
        } else {
            target
        };

        for entry in WalkDir::new(target)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                let rel = compute_rel_path(walk_anchor, e.path());
                first_matching_ignore(&rel, &compiled.ignore, false).is_none()
            })
        {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let path = e.path().unwrap_or(target).to_path_buf();
                    results.push(LintResult::Failure {
                        path,
                        rule: "io".to_string(),
                        message: format!("Could not read: {e}"),
                    });
                    continue;
                }
            };
            let path = entry.path();
            let rel_path = compute_rel_path(walk_anchor, path);

            if verbose {
                println!("Checking: {}", rel_path.display());
            }

            let name = path_file_name(path)?;
            let is_dir =
                entry.file_type().is_dir() || (entry.path_is_symlink() && entry.path().is_dir());
            let eval_path = normalize_eval_path(path, &rel_path);

            let result = check_single_path(
                path,
                &eval_path,
                &rel_path,
                &name,
                is_dir,
                walk_anchor,
                config,
                &compiled.path_rules,
                &mut caches,
            )?;
            results.push(result);
        }
    }

    Ok(results)
}

/// Explain how a single `target` path (under `root`) is handled by `config`:
/// whether it is ignored, which path scope and suffix rule apply, what built-in
/// variables are bound, and whether the rule passes or fails.
///
/// # Errors
///
/// Returns [`crate::Error::Glob`] if a config glob fails to compile,
/// [`crate::Error::Dsl`] if the matched rule fails to parse or evaluate, or
/// [`crate::Error::Internal`] if `target` has no file name.
pub fn explain_path(
    root: &Path,
    target: &Path,
    config: &ParsedConfig,
) -> std::result::Result<PathExplanation, crate::Error> {
    explain_path_with_gitignore(root, target, config, false)
}

/// Like [`explain_path`], with an explicit `respect_gitignore` override
/// mirroring the CLI `--respect-gitignore` flag.
///
/// # Errors
///
/// Same error conditions as [`explain_path`].
pub fn explain_path_with_gitignore(
    root: &Path,
    target: &Path,
    config: &ParsedConfig,
    respect_gitignore: bool,
) -> std::result::Result<PathExplanation, crate::Error> {
    let gitignore_root = (respect_gitignore || config.raw.lintp.respect_gitignore).then_some(root);
    let compiled = CompiledMatchers::compile(config, gitignore_root)?;
    let mut caches = LintCaches::new(&config.parsed_rules);

    let rel_path = compute_rel_path(root, target);
    let eval_path = normalize_eval_path(target, &rel_path);
    let name = path_file_name(target)?;
    let exists = target.exists();
    let is_dir = target.is_dir();

    let ignored_by =
        first_matching_ignore(&rel_path, &compiled.ignore, true).map(|p| p.as_str().to_string());

    let extracted = ExtractedVars::from_path(&eval_path);
    let variables = vec![
        ("NAME", name.to_string()),
        ("BASENAME", extracted.basename.to_string()),
        ("EXT", extracted.ext.to_string()),
        ("PATH", extracted.path.to_string()),
        (
            "PARENT",
            extracted.parent.as_deref().unwrap_or("").to_string(),
        ),
    ];

    if ignored_by.is_some() {
        return Ok(PathExplanation {
            path: target.to_path_buf(),
            exists,
            is_dir,
            ignored_by,
            matched_scope: None,
            rule_key: None,
            rule_expr: None,
            variables,
            matcher_traces: Vec::new(),
            suggestion: None,
            result: None,
        });
    }

    let matched = find_matching_rule(
        &rel_path,
        &name,
        is_dir,
        &config.raw.lintp.config.global_rules,
        &compiled.path_rules,
    );

    let (matched_scope, rule_key, rule_expr, matcher_traces, suggestion, result) =
        if let Some((scope, key, entry)) = matched {
            let (eval_result, suggestion, traces) = evaluate_rule_entry(
                target,
                &eval_path,
                &name,
                is_dir,
                root,
                key,
                entry,
                config,
                true,
                &mut caches,
            )
            .map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

            (
                scope.map(ToString::to_string),
                Some(key.to_string()),
                Some(entry.rule.clone()),
                traces,
                suggestion,
                Some(eval_result),
            )
        } else {
            (
                None,
                None,
                None,
                Vec::new(),
                None,
                Some(LintResult::Success(target.to_path_buf())),
            )
        };

    Ok(PathExplanation {
        path: target.to_path_buf(),
        exists,
        is_dir,
        ignored_by: None,
        matched_scope,
        rule_key,
        rule_expr,
        variables,
        matcher_traces,
        suggestion,
        result,
    })
}

/// Anchor relative paths with a leading `./` matching `WalkDir::new(".")` so
/// rules referencing `$PARENT == "."` or `contains($PATH, "/tests/")` evaluate
/// identically across full-tree walks, single-file runs, and `--explain`.
fn normalize_eval_path<'a>(path: &'a Path, rel_path: &Path) -> Cow<'a, Path> {
    if path.is_relative() && !path.starts_with("..") && !rel_path.as_os_str().is_empty() {
        Cow::Owned(Path::new(".").join(rel_path))
    } else {
        Cow::Borrowed(path)
    }
}

fn path_is_within(root: &Path, candidate: &Path) -> bool {
    if candidate.strip_prefix(root).is_ok() {
        return true;
    }
    if let (Ok(abs_root), Ok(abs_cand)) = (root.canonicalize(), candidate.canonicalize()) {
        return abs_cand.strip_prefix(&abs_root).is_ok();
    }
    false
}

/// Compute `path` relative to `root` without a leading `./`, falling back to
/// canonicalized prefix stripping when `root` and `path` mix absolute and
/// relative representations (e.g. discovered `/repo/lintp.yml` + `src/a.rs`).
fn compute_rel_path(root: &Path, path: &Path) -> PathBuf {
    if let Ok(rel) = path.strip_prefix(root) {
        return rel.to_path_buf();
    }
    if let (Ok(abs_root), Ok(abs_path)) = (root.canonicalize(), path.canonicalize()) {
        if let Ok(rel) = abs_path.strip_prefix(&abs_root) {
            return rel.to_path_buf();
        }
    }
    path.strip_prefix(".").unwrap_or(path).to_path_buf()
}

fn path_file_name(path: &Path) -> std::result::Result<Cow<'_, str>, crate::Error> {
    path.file_name()
        .map(|n| n.to_string_lossy())
        .ok_or_else(|| {
            crate::Error::Internal(format!("Walked path '{}' has no file name", path.display()))
        })
}

/// Returns the first ignore pattern matching `rel_path` (or any non-empty
/// ancestor prefix when `check_ancestors` is true).
///
/// Unanchored patterns without a `/` (like `node_modules` or `.DS_Store`) match
/// against the entry's filename anywhere in the tree as well as at the root;
/// anchored patterns match against the full relative path.
fn first_matching_ignore<'a>(
    rel_path: &Path,
    ignore_rules: &'a [IgnoreRule],
    check_ancestors: bool,
) -> Option<&'a Pattern> {
    let candidates: Vec<&Path> = if check_ancestors {
        rel_path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect()
    } else {
        vec![rel_path]
    };

    for candidate in candidates {
        let file_name = candidate.file_name().map(|n| n.to_string_lossy());
        for rule in ignore_rules {
            if rule.pattern.matches_path(candidate)
                || (!rule.anchored
                    && file_name
                        .as_deref()
                        .is_some_and(|name| rule.pattern.matches(name)))
            {
                return Some(&rule.pattern);
            }
        }
    }

    None
}

/// Resolve the winning `(scope, rule_key, rule_entry)` for a single path
/// without allocating a per-file `HashMap`.
fn find_matching_rule<'a>(
    rel_path: &Path,
    name: &str,
    is_dir: bool,
    global_rules: &'a HashMap<String, RuleEntry>,
    path_rule_patterns: &'a [(Pattern, &'a HashMap<String, RuleEntry>)],
) -> Option<(Option<&'a str>, &'a str, &'a RuleEntry)> {
    if is_dir {
        let mut matched = global_rules.get(".dir").map(|e| (None, ".dir", e));
        for (pattern, rules) in path_rule_patterns {
            if pattern.matches_path(rel_path) {
                if let Some(entry) = rules.get(".dir") {
                    matched = Some((Some(pattern.as_str()), ".dir", entry));
                }
            }
        }
        return matched;
    }

    let mut best_suffix: Option<(Option<&'a str>, &'a str, &'a RuleEntry)> = None;
    let mut wildcard: Option<(Option<&'a str>, &'a RuleEntry)> = None;

    let mut consider = |scope: Option<&'a str>, rules: &'a HashMap<String, RuleEntry>| {
        if let Some(entry) = rules.get(".*") {
            wildcard = Some((scope, entry));
        }
        for (key, entry) in rules {
            if key.starts_with('.')
                && key != ".dir"
                && key != ".*"
                && name.ends_with(key.as_str())
                && best_suffix.is_none_or(|(_, best_key, _)| key.len() >= best_key.len())
            {
                best_suffix = Some((scope, key.as_str(), entry));
            }
        }
    };

    consider(None, global_rules);
    for (pattern, rules) in path_rule_patterns {
        if pattern.matches_path(rel_path) {
            consider(Some(pattern.as_str()), rules);
        }
    }

    best_suffix.or_else(|| wildcard.map(|(scope, entry)| (scope, ".*", entry)))
}

#[allow(clippy::too_many_arguments)]
fn check_single_path(
    path: &Path,
    eval_path: &Path,
    rel_path: &Path,
    name: &str,
    is_dir: bool,
    root_dir: &Path,
    config: &ParsedConfig,
    path_rule_patterns: &[(Pattern, &HashMap<String, RuleEntry>)],
    caches: &mut LintCaches,
) -> std::result::Result<LintResult, crate::Error> {
    let Some((_, rule_key, entry)) = find_matching_rule(
        rel_path,
        name,
        is_dir,
        &config.raw.lintp.config.global_rules,
        path_rule_patterns,
    ) else {
        return Ok(LintResult::Success(path.to_path_buf()));
    };

    evaluate_rule_entry(
        path, eval_path, name, is_dir, root_dir, rule_key, entry, config, false, caches,
    )
    .map(|(result, _, _)| result)
    .map_err(|e| crate::Error::Dsl(format!("{e:#}")))
}

/// Borrowed/owned path-derived strings for `EvalVars::File` — avoids allocating
/// on Unix where paths are UTF-8 and contain no backslashes.
struct ExtractedVars<'a> {
    path: Cow<'a, str>,
    parent: Option<Cow<'a, str>>,
    ext: Cow<'a, str>,
    basename: Cow<'a, str>,
}

impl<'a> ExtractedVars<'a> {
    fn from_path(path: &'a Path) -> Self {
        let path_str = match path.to_str() {
            Some(s) => forward_slashes_cow(s),
            None => Cow::Owned(crate::util::forward_slashes(&path.display().to_string())),
        };
        let parent = path.parent().map(|p| match p.to_str() {
            Some(s) => forward_slashes_cow(s),
            None => Cow::Owned(crate::util::forward_slashes(&p.display().to_string())),
        });
        let ext = path
            .extension()
            .map_or(Cow::Borrowed(""), |e| e.to_string_lossy());
        let basename = path
            .file_stem()
            .map_or(Cow::Borrowed(""), |s| s.to_string_lossy());

        Self {
            path: path_str,
            parent,
            ext,
            basename,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_rule_entry(
    path: &Path,
    eval_path: &Path,
    name: &str,
    is_dir: bool,
    root_dir: &Path,
    rule_key: &str,
    entry: &RuleEntry,
    config: &ParsedConfig,
    collect_traces: bool,
    caches: &mut LintCaches,
) -> Result<(LintResult, Option<String>, Vec<MatcherTrace>)> {
    let extracted = ExtractedVars::from_path(eval_path);
    let rule_str = &entry.rule;
    caches.ensure_rule_parsed(rule_str)?;
    let rule_expr = caches.get_rule_expr(rule_str);

    let context = EvalContext {
        vars: EvalVars::File {
            name,
            path: &extracted.path,
            parent: extracted.parent.as_deref(),
            ext: &extracted.ext,
            basename: &extracted.basename,
        },
        path,
        is_dir: Some(is_dir),
        root_dir: Some(root_dir),
        custom_matchers: &config.parsed_matchers,
        item_context: None,
        fs_cache: Some(&caches.fs),
        dir_cache: Some(&caches.dirs),
        regex_cache: Some(&caches.regex),
        glob_cache: Some(&caches.globs),
    };

    let value = evaluate_impl(rule_expr, &context)
        .with_context(|| format!("Error evaluating rule '{rule_key}' on '{}'", path.display()))?;

    let traces = if collect_traces {
        collect_matcher_traces(rule_expr, config, &context)
    } else {
        Vec::new()
    };

    match value {
        Value::Boolean(true) => Ok((LintResult::Success(path.to_path_buf()), None, traces)),
        Value::Boolean(false) => {
            let mut message = match &entry.message {
                Some(custom) => custom.clone(),
                None => format!("expected {rule_str}"),
            };
            let failed_exprs = failed_conjuncts(rule_expr, &context);
            if let Some(failed) = format_failed_conjuncts(&failed_exprs) {
                let _ = write!(message, " (failed: {failed})");
            }
            let suggestion = suggest_rename_for_failure(
                rule_expr,
                &failed_exprs,
                &extracted.basename,
                &extracted.ext,
                is_dir,
            );
            if let Some(ref suggested) = suggestion {
                let _ = write!(message, " (e.g. {suggested})");
            }
            Ok((
                LintResult::Failure {
                    path: path.to_path_buf(),
                    rule: rule_key.to_string(),
                    message,
                },
                suggestion,
                traces,
            ))
        }
        other => Ok((
            LintResult::Failure {
                path: path.to_path_buf(),
                rule: rule_key.to_string(),
                message: format!(
                    "Rule did not evaluate to a boolean (got {}): {rule_str}",
                    other.describe()
                ),
            },
            None,
            traces,
        )),
    }
}

/// Evaluate each custom matcher referenced by `rule_expr` (in encounter order)
/// so `--explain` can show what every named matcher expanded to and returned.
fn collect_matcher_traces(
    rule_expr: &Expression,
    config: &ParsedConfig,
    context: &EvalContext,
) -> Vec<MatcherTrace> {
    fn walk(
        expr: &Expression,
        config: &ParsedConfig,
        context: &EvalContext,
        seen: &mut std::collections::HashSet<String>,
        out: &mut Vec<MatcherTrace>,
    ) {
        if let Expression::Reference(name) = expr {
            if let (Some(raw), Some(parsed)) = (
                config.raw.lintp.custom_matchers.get(name),
                config.parsed_matchers.get(name),
            ) {
                if seen.insert(name.clone()) {
                    let matched =
                        matches!(evaluate_impl(parsed, context), Ok(Value::Boolean(true)));
                    out.push(MatcherTrace {
                        name: name.clone(),
                        expr: raw.clone(),
                        matched,
                    });
                    walk(parsed, config, context, seen, out);
                }
            }
        }
        let _ = crate::config::try_for_each_child(expr, &mut |child| {
            walk(child, config, context, seen, out);
            Ok(())
        });
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    walk(rule_expr, config, context, &mut seen, &mut out);
    out
}

/// When a rule is a chain of `&&` conjuncts (including when wrapped in a single
/// named custom matcher), return the conjuncts that did not evaluate to `true`.
fn failed_conjuncts<'a>(
    rule_expr: &'a Expression,
    context: &EvalContext<'a>,
) -> Vec<&'a Expression> {
    let mut conjuncts = Vec::new();
    let effective = match rule_expr {
        Expression::Reference(name) => context
            .custom_matchers
            .get(name)
            .or_else(|| builtin_matcher(name))
            .unwrap_or(rule_expr),
        _ => rule_expr,
    };
    collect_conjuncts(effective, &mut conjuncts);

    if conjuncts.len() < 2 {
        return Vec::new();
    }

    conjuncts
        .into_iter()
        .filter(|conjunct| !matches!(evaluate_impl(conjunct, context), Ok(Value::Boolean(true))))
        .collect()
}

fn format_failed_conjuncts(failed: &[&Expression]) -> Option<String> {
    if failed.is_empty() {
        None
    } else {
        Some(
            failed
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

fn suggest_rename_for_failure(
    rule_expr: &Expression,
    failed: &[&Expression],
    basename: &str,
    ext: &str,
    is_dir: bool,
) -> Option<String> {
    if let Expression::Reference(name) = rule_expr {
        if let Some(s) = suggest_case_rename(basename, ext, is_dir, name) {
            return Some(s);
        }
    }
    for expr in failed {
        if let Expression::Reference(name) = expr {
            if let Some(s) = suggest_case_rename(basename, ext, is_dir, name) {
                return Some(s);
            }
        }
    }
    None
}

fn collect_conjuncts<'a>(expr: &'a Expression, out: &mut Vec<&'a Expression>) {
    match expr {
        Expression::BinaryOp {
            op: BinaryOperator::And,
            left,
            right,
        } => {
            collect_conjuncts(left, out);
            collect_conjuncts(right, out);
        }
        _ => out.push(expr),
    }
}
