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
    evaluate_impl, DirCache, EvalContext, EvalVars, FsCache, GlobCache, RegexCache, Value,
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

/// Detailed diagnostic explaining how a single path is resolved and evaluated
/// against a [`ParsedConfig`], used by `lintp --explain <PATH>`.
#[must_use]
#[derive(Debug)]
pub struct PathExplanation {
    /// The path that was inspected.
    pub path: PathBuf,
    /// Whether the path is treated as a directory (including symlinked dirs).
    pub is_dir: bool,
    /// First `ignore:` pattern that excluded this path, if any.
    pub ignored_by: Option<String>,
    /// The matching path-scope glob from `config:`, or `None` if global rules won.
    pub matched_scope: Option<String>,
    /// The winning suffix/type key (`.ts`, `.dir`, `.*`), or `None` if no rule applied.
    pub rule_key: Option<String>,
    /// The raw DSL rule expression, if a rule applied.
    pub rule_expr: Option<String>,
    /// Built-in variable values visible to the rule (`NAME`, `BASENAME`, `EXT`, `PATH`, `PARENT`).
    pub variables: Vec<(&'static str, String)>,
    /// The final lint outcome (when not ignored).
    pub result: Option<LintResult>,
}

/// Compiled ignore and path-scope patterns prepared once per run.
struct CompiledMatchers<'a> {
    ignore: Vec<Pattern>,
    path_rules: Vec<(Pattern, &'a HashMap<String, RuleEntry>)>,
}

impl<'a> CompiledMatchers<'a> {
    fn compile(config: &'a ParsedConfig) -> std::result::Result<Self, crate::Error> {
        let ignore = config
            .raw
            .lintp
            .ignore
            .iter()
            .map(|pattern| {
                Pattern::new(pattern).map_err(|e| crate::Error::Glob {
                    kind: "ignore pattern",
                    pattern: pattern.clone(),
                    source: e,
                })
            })
            .collect::<std::result::Result<Vec<Pattern>, crate::Error>>()?;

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
    let compiled = CompiledMatchers::compile(config)?;
    let mut caches = LintCaches::new(&config.parsed_rules);

    // Passing a single file (e.g. from pre-commit / lint-staged) checks that
    // file directly instead of returning 0 results from `min_depth(1)`.
    if std::fs::metadata(dir).is_ok_and(|meta| meta.is_file()) {
        let name = path_file_name(dir)?;
        let root_dir = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let rel_path = Path::new(name.as_ref());
        if first_matching_ignore(rel_path, &compiled.ignore).is_some() {
            return Ok(Vec::new());
        }
        if verbose {
            println!("Checking: {}", rel_path.display());
        }
        let result = check_single_path(
            dir,
            rel_path,
            &name,
            false,
            root_dir,
            config,
            &compiled.path_rules,
            &mut caches,
        )?;
        return Ok(vec![result]);
    }

    let mut results = Vec::new();

    // Process all files and directories in deterministic lexicographical order.
    for entry in WalkDir::new(dir)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if let Ok(rel_path) = e.path().strip_prefix(dir) {
                first_matching_ignore(rel_path, &compiled.ignore).is_none()
            } else {
                true // If we can't get relative path, don't ignore
            }
        })
    {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let path = e.path().unwrap_or(dir).to_path_buf();
                results.push(LintResult::Failure {
                    path,
                    rule: "io".to_string(),
                    message: format!("Could not read: {e}"),
                });
                continue;
            }
        };
        let path = entry.path();

        // Get relative path from the linted directory. Unreachable in
        // practice: every entry here was yielded by walking `dir` itself.
        let rel_path = path.strip_prefix(dir).map_err(|_| {
            crate::Error::Internal(format!(
                "Walked path '{}' is not under '{}'",
                path.display(),
                dir.display()
            ))
        })?;

        if verbose {
            println!("Checking: {}", rel_path.display());
        }

        let name = path_file_name(path)?;

        // WalkDir already stat'd this entry to build it; asking the entry
        // instead of re-stat'ing `path` avoids a redundant syscall per file.
        // A symlink whose target is a directory is treated as a directory
        // for rule-matching purposes (its name is checked against `.dir`
        // rules) even though WalkDir does not traverse into it; a broken
        // symlink (missing target) falls through and is treated as a file.
        let is_dir =
            entry.file_type().is_dir() || (entry.path_is_symlink() && entry.path().is_dir());

        let result = check_single_path(
            path,
            rel_path,
            &name,
            is_dir,
            dir,
            config,
            &compiled.path_rules,
            &mut caches,
        )?;
        results.push(result);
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
    let compiled = CompiledMatchers::compile(config)?;
    let mut caches = LintCaches::new(&config.parsed_rules);

    let rel_path = target.strip_prefix(root).unwrap_or(target);
    let name = path_file_name(target)?;
    let is_dir = target.is_dir();

    // Check every ancestor prefix of `rel_path` as well as `rel_path` itself,
    // matching WalkDir's `filter_entry` pruning behavior.
    let ignored_by = rel_path
        .ancestors()
        .filter(|p| !p.as_os_str().is_empty())
        .find_map(|prefix| first_matching_ignore(prefix, &compiled.ignore))
        .map(|p| p.as_str().to_string());

    let extracted = ExtractedVars::from_path(target, &name);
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
            is_dir,
            ignored_by,
            matched_scope: None,
            rule_key: None,
            rule_expr: None,
            variables,
            result: None,
        });
    }

    let matched = find_matching_rule(
        rel_path,
        &name,
        is_dir,
        &config.raw.lintp.config.global_rules,
        &compiled.path_rules,
    );

    let (matched_scope, rule_key, rule_expr, result) = if let Some((scope, key, entry)) = matched {
        let eval_result = evaluate_rule_entry(
            target,
            &name,
            is_dir,
            root,
            key,
            entry,
            &config.parsed_matchers,
            &mut caches,
        )
        .map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

        (
            scope.map(ToString::to_string),
            Some(key.to_string()),
            Some(entry.rule.clone()),
            Some(eval_result),
        )
    } else {
        (
            None,
            None,
            None,
            Some(LintResult::Success(target.to_path_buf())),
        )
    };

    Ok(PathExplanation {
        path: target.to_path_buf(),
        is_dir,
        ignored_by: None,
        matched_scope,
        rule_key,
        rule_expr,
        variables,
        result,
    })
}

fn path_file_name(path: &Path) -> std::result::Result<Cow<'_, str>, crate::Error> {
    path.file_name()
        .map(|n| n.to_string_lossy())
        .ok_or_else(|| {
            crate::Error::Internal(format!("Walked path '{}' has no file name", path.display()))
        })
}

/// Returns the first ignore pattern matching `rel_path`.
///
/// Bare patterns without a `/` (like `node_modules` or `.DS_Store`) match
/// against the entry's filename anywhere in the tree as well as at the root;
/// patterns containing a `/` match against the full relative path.
fn first_matching_ignore<'a>(
    rel_path: &Path,
    ignore_patterns: &'a [Pattern],
) -> Option<&'a Pattern> {
    let file_name = rel_path.file_name().map(|n| n.to_string_lossy());
    for pattern in ignore_patterns {
        if pattern.matches_path(rel_path) {
            return Some(pattern);
        }
        if !pattern.as_str().contains('/') {
            if let Some(ref name) = file_name {
                if pattern.matches(name) {
                    return Some(pattern);
                }
            }
        }
    }

    None
}

/// Resolve the winning `(scope, rule_key, rule_entry)` for a single path
/// without allocating a per-file `HashMap`.
///
/// Precedence:
/// - Directories match only `.dir` (most specific matching path scope overrides
///   global).
/// - Regular files never match `.dir`; they match the longest suffix key
///   starting with `.` that `name` ends with (more specific matching path scope
///   overrides an identical key from a less specific scope or global), falling
///   back to `.*`.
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
        path,
        name,
        is_dir,
        root_dir,
        rule_key,
        entry,
        &config.parsed_matchers,
        caches,
    )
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
    fn from_path(path: &'a Path, _name: &'a str) -> Self {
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
    name: &str,
    is_dir: bool,
    root_dir: &Path,
    rule_key: &str,
    entry: &RuleEntry,
    custom_matchers: &HashMap<String, Expression>,
    caches: &mut LintCaches,
) -> Result<LintResult> {
    let extracted = ExtractedVars::from_path(path, name);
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
        custom_matchers,
        item_context: None,
        fs_cache: Some(&caches.fs),
        dir_cache: Some(&caches.dirs),
        regex_cache: Some(&caches.regex),
        glob_cache: Some(&caches.globs),
    };

    let value = evaluate_impl(rule_expr, &context)
        .with_context(|| format!("Error evaluating rule '{rule_key}' on '{}'", path.display()))?;

    match value {
        Value::Boolean(true) => Ok(LintResult::Success(path.to_path_buf())),
        Value::Boolean(false) => {
            let mut message = match &entry.message {
                Some(custom) => custom.clone(),
                None => format!("Does not match rule: {rule_str}"),
            };
            if let Some(failed) = explain_failure(rule_expr, &context) {
                let _ = write!(message, " (failed: {failed})");
            }
            Ok(LintResult::Failure {
                path: path.to_path_buf(),
                rule: rule_key.to_string(),
                message,
            })
        }
        _ => Ok(LintResult::Failure {
            path: path.to_path_buf(),
            rule: rule_key.to_string(),
            message: format!("Rule did not evaluate to a boolean: {rule_str}"),
        }),
    }
}

/// When a rule is a chain of `&&` conjuncts (including when wrapped in a single
/// named custom matcher), pinpoint the ones that failed so the user doesn't
/// have to bisect a composed rule by hand.
fn explain_failure(rule_expr: &Expression, context: &EvalContext) -> Option<String> {
    let mut conjuncts = Vec::new();
    // Unwrap a top-level custom matcher reference if it expands to a `&&` chain.
    let effective = match rule_expr {
        Expression::Reference(name) => context.custom_matchers.get(name).unwrap_or(rule_expr),
        _ => rule_expr,
    };
    collect_conjuncts(effective, &mut conjuncts);

    if conjuncts.len() < 2 {
        return None;
    }

    let failed: Vec<String> = conjuncts
        .iter()
        .filter(|conjunct| !matches!(evaluate_impl(conjunct, context), Ok(Value::Boolean(true))))
        .map(ToString::to_string)
        .collect();

    if failed.is_empty() {
        None
    } else {
        Some(failed.join(", "))
    }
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
