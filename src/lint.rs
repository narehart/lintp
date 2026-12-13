use anyhow::{Context as ErrorContext, Result};
use glob::Pattern;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::config::{ParsedConfig, RuleEntry, Severity};
use crate::dsl::ast::{BinaryOperator, Expression};
use crate::dsl::evaluator::{
    builtin_matcher, evaluate_impl, suggest_case_rename, DirCache, EvalContext, EvalVars, FsCache,
    GlobCache, RegexCache, Value,
};
use crate::dsl::parser::parse_expression;
use crate::gitignore::GitignoreMatcher;
use crate::util::forward_slashes_cow;

type Res<T> = std::result::Result<T, crate::Error>;

/// Outcome of checking a single file or directory against its applicable
/// rule.
#[must_use]
#[derive(Debug, Clone)]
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
        /// The matching path-scope glob from `config:` (e.g. `"src/*"`), or
        /// `None` when a global rule applied.
        scope: Option<String>,
        /// Concrete rename suggestion when a built-in case matcher failed
        /// (e.g. `"bad-file.js"`), or `None` when no automatic rename applies.
        suggestion: Option<String>,
        /// Whether this violation is an error or a warning (`severity: warn`).
        severity: Severity,
        /// The configured message, or the rule expression, plus the
        /// `(failed: ...)` breakdown when the rule is a chain of `&&`.
        message: String,
    },
}

impl LintResult {
    /// Returns `true` if this result should fail the lint run under the given
    /// `deny_warnings` policy.
    #[must_use]
    pub fn is_blocking(&self, deny_warnings: bool) -> bool {
        matches!(
            self,
            Self::Failure { severity, .. } if *severity == Severity::Error || deny_warnings
        )
    }
}

/// Outcome of attempting to auto-fix a single failing path with `--fix`.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixStatus {
    /// The file or directory was renamed (or would be under `--dry-run`).
    Renamed,
    /// Skipped because the destination path already exists or collides with
    /// another planned rename.
    SkippedCollision,
    /// Skipped because renaming failed on the filesystem.
    Error(String),
}

/// Record of one planned or executed rename from [`apply_fixes`].
#[must_use]
#[derive(Debug, Clone)]
pub struct FixEntry {
    /// Original path before renaming.
    pub from: PathBuf,
    /// Destination path after renaming.
    pub to: PathBuf,
    /// Rule key that triggered the rename.
    pub rule: String,
    /// Severity of the rule that triggered the rename.
    pub severity: Severity,
    /// Whether the rename succeeded (or would succeed), collided, or errored.
    pub status: FixStatus,
}

/// Summary of a `--fix` (or `--fix --dry-run`) pass over lint results.
#[must_use]
#[derive(Debug)]
pub struct FixReport {
    /// `true` when renames were previewed without modifying the filesystem.
    pub dry_run: bool,
    /// Every fixable violation that was renamed, previewed, skipped, or errored.
    pub entries: Vec<FixEntry>,
    /// Remaining failures that had no automatic rename suggestion.
    pub unfixable: Vec<LintResult>,
}

impl FixReport {
    /// Returns `true` when no blocking violations remain on disk (including a
    /// `--dry-run` that found nothing blocking to rename or fix).
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.is_clean_with(false)
    }

    /// Like [`FixReport::is_clean`], optionally treating `severity: warn`
    /// violations as blocking when `deny_warnings` is `true`.
    #[must_use]
    pub fn is_clean_with(&self, deny_warnings: bool) -> bool {
        let blocking_entry = |entry: &FixEntry| {
            let unfixed = self.dry_run || entry.status != FixStatus::Renamed;
            unfixed
                && (entry.severity == Severity::Error
                    || deny_warnings
                    || matches!(entry.status, FixStatus::Error(_)))
        };
        !self.entries.iter().any(blocking_entry)
            && !self
                .unfixable
                .iter()
                .any(|item| item.is_blocking(deny_warnings))
    }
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
    /// Built-in variable values visible to the rule (`NAME`, `BASENAME`, `EXT`, `PATH`, `PARENT`, `DEPTH`).
    pub variables: Vec<(&'static str, String)>,
    /// Evaluated custom matchers referenced by the winning rule.
    pub matcher_traces: Vec<MatcherTrace>,
    /// Concrete rename suggestion when a built-in case matcher failed.
    pub suggestion: Option<String>,
    /// The final lint outcome (when not ignored).
    pub result: Option<LintResult>,
}

/// Per-rule match and outcome counts collected for `--stats`.
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RuleStats {
    /// Total paths evaluated against this rule (`passed + failed + warnings`).
    pub matched: usize,
    /// Paths that satisfied this rule.
    pub passed: usize,
    /// Paths that failed with `severity: error`.
    pub failed: usize,
    /// Paths that failed with `severity: warn`.
    pub warnings: usize,
    /// Paths exempted by this rule's own `ignore:` patterns.
    pub ignored: usize,
}

/// Aggregate rule-coverage statistics collected during a lint run (`--stats`).
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LintStats {
    /// Total non-ignored paths visited during the run.
    pub total_visited: usize,
    /// Visited paths that matched no configured rule.
    pub unmatched: usize,
    /// Per-rule breakdown keyed by rule label (e.g. `.rs` or `src/ui/* -> .tsx`).
    pub by_rule: BTreeMap<String, RuleStats>,
}

/// A compiled ignore entry; unanchored patterns (no `/`) also match any
/// nested entry's filename, while anchored patterns match the full relative path.
struct IgnoreRule {
    pattern: Pattern,
    anchored: bool,
}

fn compile_ignore_rules<'a>(
    patterns: impl Iterator<Item = &'a String>,
) -> std::result::Result<Vec<IgnoreRule>, crate::Error> {
    patterns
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
        .collect()
}

/// Compiled ignore and path-scope patterns prepared once per run.
struct CompiledMatchers<'a> {
    ignore: Vec<IgnoreRule>,
    gitignore: Option<GitignoreMatcher>,
    path_rules: Vec<(Pattern, &'a HashMap<String, RuleEntry>)>,
}

impl<'a> CompiledMatchers<'a> {
    fn compile(
        config: &'a ParsedConfig,
        gitignore_root: Option<&Path>,
        extra_ignore: &[String],
    ) -> std::result::Result<Self, crate::Error> {
        let ignore = compile_ignore_rules(config.raw.lintp.ignore.iter().chain(extra_ignore))?;

        let gitignore = gitignore_root.map(GitignoreMatcher::new);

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

        Ok(Self {
            ignore,
            gitignore,
            path_rules,
        })
    }

    fn first_matching_ignore(
        &self,
        rel_path: &Path,
        is_dir: bool,
        check_ancestors: bool,
    ) -> Option<String> {
        if let Some(pat) = first_matching_ignore(rel_path, &self.ignore, check_ancestors) {
            return Some(pat.as_str().to_string());
        }
        self.gitignore
            .as_ref()
            .and_then(|gi| gi.matched_rule(rel_path, is_dir, check_ancestors))
    }
}

/// Caches threaded through an entire lint run so repeated work — parsing a
/// rule string, compiling a regex or glob, reading a directory — happens
/// once per distinct input rather than once per file visited.
struct LintCaches<'a> {
    preparsed_rules: &'a HashMap<String, Expression>,
    lazy_rules: HashMap<String, Expression>,
    rule_ignores: HashMap<Vec<String>, Vec<IgnoreRule>>,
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
            rule_ignores: HashMap::new(),
            fs: FsCache::default(),
            dirs: DirCache::default(),
            regex: RegexCache::default(),
            globs: GlobCache::default(),
        }
    }

    fn first_rule_ignore(
        &mut self,
        rel_path: &Path,
        patterns: &[String],
    ) -> std::result::Result<Option<String>, crate::Error> {
        if patterns.is_empty() {
            return Ok(None);
        }
        if !self.rule_ignores.contains_key(patterns) {
            let compiled = compile_ignore_rules(patterns.iter())?;
            self.rule_ignores.insert(patterns.to_vec(), compiled);
        }
        let compiled = &self.rule_ignores[patterns];
        Ok(first_matching_ignore(rel_path, compiled, true).map(|p| p.as_str().to_string()))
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

    run_lint_with_options(
        root,
        &[dir.to_path_buf()],
        config,
        LintOptions {
            respect_gitignore: false,
            recurse_dirs: true,
            verbose,
            extra_ignore: Vec::new(),
        },
    )
}

/// Options controlling how [`run_lint_with_options`] walks and filters targets.
#[derive(Clone, Debug)]
pub struct LintOptions {
    /// Also apply `.gitignore` files and `.git/info/exclude`.
    pub respect_gitignore: bool,
    /// When `true`, directory targets are walked recursively; when `false`,
    /// directory targets are checked directly against `.dir` rules without
    /// descending into their children.
    pub recurse_dirs: bool,
    /// Print each checked path to stdout as it is visited.
    pub verbose: bool,
    /// Additional ignore glob patterns (e.g. from CLI `--ignore <GLOB>`).
    pub extra_ignore: Vec<String>,
}

impl Default for LintOptions {
    fn default() -> Self {
        Self {
            respect_gitignore: false,
            recurse_dirs: true,
            verbose: false,
            extra_ignore: Vec::new(),
        }
    }
}

/// Lint one or more files or directories (`targets`) anchored at project `root`
/// so path-scoped rules (like `"src/*"`) and `find()` resolve relative to
/// `root` even when linting individual files (e.g. from `lint-staged`).
///
/// When `respect_gitignore` or `config.raw.lintp.respect_gitignore` is true,
/// patterns from `.gitignore` files (including nested `.gitignore` and
/// `.git/info/exclude`) are applied alongside `ignore:`.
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
    run_lint_with_options(
        root,
        targets,
        config,
        LintOptions {
            respect_gitignore,
            ..LintOptions::default()
        },
    )
}

/// Lint `targets` anchored at project `root` with explicit [`LintOptions`]
/// (e.g. `recurse_dirs: false` for `--staged` / `--diff` so changed files and
/// their ancestor directories are checked without walking untouched siblings).
///
/// # Errors
///
/// Same error conditions as [`run_lint`].
#[allow(clippy::needless_pass_by_value)]
pub fn run_lint_with_options(
    root: &Path,
    targets: &[PathBuf],
    config: &ParsedConfig,
    options: LintOptions,
) -> Res<Vec<LintResult>> {
    run_lint_with_stats(root, targets, config, &options).map(|(results, _)| results)
}

fn format_rule_label(scope: Option<&str>, rule_key: &str) -> String {
    match scope {
        Some(s) => format!("{s} -> {rule_key}"),
        None => rule_key.to_string(),
    }
}

/// Like [`run_lint_with_options`], additionally returning [`LintStats`] with
/// per-rule hit/pass/fail/warn/ignored counts and unmatched path totals.
///
/// # Errors
///
/// Same error conditions as [`run_lint`].
pub fn run_lint_with_stats(
    root: &Path,
    targets: &[PathBuf],
    config: &ParsedConfig,
    options: &LintOptions,
) -> std::result::Result<(Vec<LintResult>, LintStats), crate::Error> {
    let gitignore_root =
        (options.respect_gitignore || config.raw.lintp.respect_gitignore).then_some(root);
    let compiled = CompiledMatchers::compile(config, gitignore_root, &options.extra_ignore)?;
    let mut caches = LintCaches::new(&config.parsed_rules);
    let mut results = Vec::new();
    let mut stats = LintStats::default();
    let verbose = options.verbose;
    let recurse_dirs = options.recurse_dirs;

    for target in targets {
        let is_dir = match std::fs::symlink_metadata(target) {
            Ok(link_meta) if link_meta.file_type().is_symlink() => {
                // Follow live symlink targets to classify symlinked directories
                // under `.dir`, while treating dangling symlinks as files.
                std::fs::metadata(target).is_ok_and(|meta| meta.is_dir())
            }
            Ok(meta) => meta.is_dir(),
            Err(e) => {
                results.push(LintResult::Failure {
                    path: target.clone(),
                    rule: "io".to_string(),
                    scope: None,
                    suggestion: None,
                    severity: Severity::Error,
                    message: format!("Could not read: {e}"),
                });
                continue;
            }
        };
        if !recurse_dirs || !is_dir {
            let name = path_file_name(target)?;
            let rel_path = compute_rel_path(root, target);
            if compiled
                .first_matching_ignore(&rel_path, is_dir, true)
                .is_some()
            {
                continue;
            }
            if verbose {
                println!("Checking: {}", rel_path.display());
            }
            let eval_path = normalize_eval_path(target, &rel_path);
            if let Some(result) = check_single_path(
                target,
                &eval_path,
                &rel_path,
                &name,
                is_dir,
                root,
                config,
                &compiled.path_rules,
                &mut caches,
                &mut stats,
            )? {
                results.push(result);
            }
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
                let entry_is_dir =
                    e.file_type().is_dir() || (e.path_is_symlink() && e.path().is_dir());
                compiled
                    .first_matching_ignore(&rel, entry_is_dir, false)
                    .is_none()
            })
        {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let path = e.path().unwrap_or(target).to_path_buf();
                    results.push(LintResult::Failure {
                        path,
                        rule: "io".to_string(),
                        scope: None,
                        suggestion: None,
                        severity: Severity::Error,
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
            let entry_is_dir =
                entry.file_type().is_dir() || (entry.path_is_symlink() && entry.path().is_dir());
            let eval_path = normalize_eval_path(path, &rel_path);

            if let Some(result) = check_single_path(
                path,
                &eval_path,
                &rel_path,
                &name,
                entry_is_dir,
                walk_anchor,
                config,
                &compiled.path_rules,
                &mut caches,
                &mut stats,
            )? {
                results.push(result);
            }
        }
    }

    Ok((results, stats))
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
pub fn explain_path(root: &Path, target: &Path, config: &ParsedConfig) -> Res<PathExplanation> {
    explain_path_with_ignores(root, target, config, false, &[])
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
) -> Res<PathExplanation> {
    explain_path_with_ignores(root, target, config, respect_gitignore, &[])
}

/// Like [`explain_path_with_gitignore`], additionally honoring extra CLI
/// `--ignore` glob patterns.
///
/// # Errors
///
/// Same error conditions as [`explain_path`].
pub fn explain_path_with_ignores(
    root: &Path,
    target: &Path,
    config: &ParsedConfig,
    respect_gitignore: bool,
    extra_ignore: &[String],
) -> std::result::Result<PathExplanation, crate::Error> {
    let gitignore_root = (respect_gitignore || config.raw.lintp.respect_gitignore).then_some(root);
    let compiled = CompiledMatchers::compile(config, gitignore_root, extra_ignore)?;
    let mut caches = LintCaches::new(&config.parsed_rules);

    let rel_path = compute_rel_path(root, target);
    let eval_path = normalize_eval_path(target, &rel_path);
    let name = path_file_name(target)?;
    let exists = target.exists();
    let is_dir = target.is_dir();

    let ignored_by = compiled.first_matching_ignore(&rel_path, is_dir, true);

    let extracted = ExtractedVars::from_path(&eval_path, &rel_path);
    let variables = vec![
        ("NAME", name.to_string()),
        ("BASENAME", extracted.basename.to_string()),
        ("EXT", extracted.ext.to_string()),
        ("PATH", extracted.path.to_string()),
        (
            "PARENT",
            extracted.parent.as_deref().unwrap_or("").to_string(),
        ),
        ("DEPTH", extracted.depth.to_string()),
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

    if let Some((scope, key, entry)) = matched {
        if let Some(pat) = caches.first_rule_ignore(&rel_path, &entry.ignore)? {
            return Ok(PathExplanation {
                path: target.to_path_buf(),
                exists,
                is_dir,
                ignored_by: Some(format!("{pat} (rule '{key}')")),
                matched_scope: scope.map(ToString::to_string),
                rule_key: Some(key.to_string()),
                rule_expr: Some(entry.rule.clone()),
                variables,
                matcher_traces: Vec::new(),
                suggestion: None,
                result: None,
            });
        }
    }

    let (matched_scope, rule_key, rule_expr, matcher_traces, suggestion, result) =
        if let Some((scope, key, entry)) = matched {
            let (eval_result, suggestion, traces) = evaluate_rule_entry(
                target,
                &eval_path,
                &rel_path,
                &name,
                is_dir,
                root,
                scope,
                key,
                entry,
                config,
                &compiled.path_rules,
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
    if let (Ok(abs_root), Ok(abs_cand)) =
        (root.canonicalize(), canonicalize_preserving_leaf(candidate))
    {
        return abs_cand.strip_prefix(&abs_root).is_ok();
    }
    false
}

/// Canonicalize `path`'s parent directory while keeping its own final
/// component intact so symlinks are never dereferenced to their target's name.
fn canonicalize_preserving_leaf(path: &Path) -> std::io::Result<PathBuf> {
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let parent_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        return parent_dir
            .canonicalize()
            .map(|abs_parent| abs_parent.join(name));
    }
    path.canonicalize()
}

/// Compute `path` relative to `root` without a leading `./`, falling back to
/// canonicalized prefix stripping when `root` and `path` mix absolute and
/// relative representations (e.g. discovered `/repo/lintp.yml` + `src/a.rs`).
fn compute_rel_path(root: &Path, path: &Path) -> PathBuf {
    if let Ok(rel) = path.strip_prefix(root) {
        return rel.to_path_buf();
    }
    if let (Ok(abs_root), Ok(abs_path)) = (root.canonicalize(), canonicalize_preserving_leaf(path))
    {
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
    stats: &mut LintStats,
) -> std::result::Result<Option<LintResult>, crate::Error> {
    stats.total_visited += 1;

    let Some((scope, rule_key, entry)) = find_matching_rule(
        rel_path,
        name,
        is_dir,
        &config.raw.lintp.config.global_rules,
        path_rule_patterns,
    ) else {
        stats.unmatched += 1;
        return Ok(Some(LintResult::Success(path.to_path_buf())));
    };

    let rule_label = format_rule_label(scope, rule_key);
    if caches.first_rule_ignore(rel_path, &entry.ignore)?.is_some() {
        stats.by_rule.entry(rule_label).or_default().ignored += 1;
        return Ok(None);
    }

    let result = evaluate_rule_entry(
        path,
        eval_path,
        rel_path,
        name,
        is_dir,
        root_dir,
        scope,
        rule_key,
        entry,
        config,
        path_rule_patterns,
        false,
        caches,
    )
    .map(|(result, _, _)| result)
    .map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

    let rule_stat = stats.by_rule.entry(rule_label).or_default();
    rule_stat.matched += 1;
    match &result {
        LintResult::Success(_) => rule_stat.passed += 1,
        LintResult::Failure {
            severity: Severity::Error,
            ..
        } => rule_stat.failed += 1,
        LintResult::Failure {
            severity: Severity::Warn,
            ..
        } => rule_stat.warnings += 1,
    }

    Ok(Some(result))
}

/// Borrowed/owned path-derived strings for `EvalVars::File` — avoids allocating
/// on Unix where paths are UTF-8 and contain no backslashes.
struct ExtractedVars<'a> {
    path: Cow<'a, str>,
    parent: Option<Cow<'a, str>>,
    ext: Cow<'a, str>,
    basename: Cow<'a, str>,
    depth: i64,
}

/// Directory nesting depth relative to the linted root:
/// root entries (`README.md`, `src`) have depth `0`, `src/main.rs` has depth `1`, etc.
fn compute_path_depth(rel_path: &Path) -> i64 {
    let normal_count = rel_path
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    i64::try_from(normal_count.saturating_sub(1)).unwrap_or(i64::MAX)
}

impl<'a> ExtractedVars<'a> {
    fn from_path(path: &'a Path, rel_path: &Path) -> Self {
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
        let depth = compute_path_depth(rel_path);

        Self {
            path: path_str,
            parent,
            ext,
            basename,
            depth,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_eval_context<'a>(
    name: &'a str,
    extracted: &'a ExtractedVars<'a>,
    path: &'a Path,
    is_dir: bool,
    root_dir: &'a Path,
    config: &'a ParsedConfig,
    caches: &'a LintCaches<'a>,
) -> EvalContext<'a> {
    EvalContext {
        vars: EvalVars::File {
            name,
            path: &extracted.path,
            parent: extracted.parent.as_deref(),
            ext: &extracted.ext,
            basename: &extracted.basename,
            depth: extracted.depth,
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
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_rule_entry(
    path: &Path,
    eval_path: &Path,
    rel_path: &Path,
    name: &str,
    is_dir: bool,
    root_dir: &Path,
    scope: Option<&str>,
    rule_key: &str,
    entry: &RuleEntry,
    config: &ParsedConfig,
    path_rule_patterns: &[(Pattern, &HashMap<String, RuleEntry>)],
    collect_traces: bool,
    caches: &mut LintCaches,
) -> Result<(LintResult, Option<String>, Vec<MatcherTrace>)> {
    let extracted = ExtractedVars::from_path(eval_path, rel_path);
    let rule_str = &entry.rule;
    caches.ensure_rule_parsed(rule_str)?;
    let rule_expr = caches.get_rule_expr(rule_str);
    let context = build_eval_context(name, &extracted, path, is_dir, root_dir, config, caches);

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
            let raw_candidates = collect_rename_candidates(
                rule_expr,
                &failed_exprs,
                &extracted.basename,
                &extracted.ext,
                is_dir,
            );
            let suggestion = raw_candidates.into_iter().find(|candidate| {
                candidate_satisfies_config(
                    path,
                    eval_path,
                    rel_path,
                    candidate,
                    is_dir,
                    root_dir,
                    config,
                    path_rule_patterns,
                    caches,
                )
            });
            if let Some(ref suggested) = suggestion {
                let _ = write!(message, " (e.g. {suggested})");
            }
            Ok((
                LintResult::Failure {
                    path: path.to_path_buf(),
                    rule: rule_key.to_string(),
                    scope: scope.map(ToString::to_string),
                    suggestion: suggestion.clone(),
                    severity: entry.severity,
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
                scope: scope.map(ToString::to_string),
                suggestion: None,
                severity: Severity::Error,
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

fn collect_rename_candidates(
    rule_expr: &Expression,
    failed: &[&Expression],
    basename: &str,
    ext: &str,
    is_dir: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_from = |expr: &Expression| {
        if let Expression::Reference(name) = expr {
            if let Some(s) = suggest_case_rename(basename, ext, is_dir, name) {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    };
    push_from(rule_expr);
    for expr in failed {
        push_from(expr);
    }
    out
}

fn replace_file_name(path: &Path, new_name: &str) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(new_name),
        _ => PathBuf::from(new_name),
    }
}

/// Verify that renaming `path` to `suggested_name` actually satisfies the
/// effective rule in `config` (honoring all `&&` conjuncts, user-overridden
/// custom matchers, and path scopes).
#[allow(clippy::too_many_arguments)]
fn candidate_satisfies_config(
    path: &Path,
    eval_path: &Path,
    rel_path: &Path,
    suggested_name: &str,
    is_dir: bool,
    root_dir: &Path,
    config: &ParsedConfig,
    path_rule_patterns: &[(Pattern, &HashMap<String, RuleEntry>)],
    caches: &mut LintCaches,
) -> bool {
    let candidate_rel = replace_file_name(rel_path, suggested_name);
    let Some((_, _, entry)) = find_matching_rule(
        &candidate_rel,
        suggested_name,
        is_dir,
        &config.raw.lintp.config.global_rules,
        path_rule_patterns,
    ) else {
        return true;
    };

    if caches.ensure_rule_parsed(&entry.rule).is_err() {
        return false;
    }
    let rule_expr = caches.get_rule_expr(&entry.rule);
    // For directories, evaluate filesystem functions (`exists`, `children`)
    // against the existing on-disk directory while binding name/path variables
    // to the suggested name.
    let candidate_path = if is_dir {
        path.to_path_buf()
    } else {
        replace_file_name(path, suggested_name)
    };
    let candidate_eval = replace_file_name(eval_path, suggested_name);
    let extracted = ExtractedVars::from_path(&candidate_eval, &candidate_rel);
    let context = build_eval_context(
        suggested_name,
        &extracted,
        &candidate_path,
        is_dir,
        root_dir,
        config,
        caches,
    );
    matches!(evaluate_impl(rule_expr, &context), Ok(Value::Boolean(true)))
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

/// Rename failing files and directories that have a concrete case-conversion
/// suggestion, ordered deepest-path-first so nested files rename before their
/// parent directories.
///
/// Refuses to overwrite existing files or collide with another planned rename,
/// and uses a two-step temporary rename for case-only renames so macOS and
/// Windows case-insensitive filesystems update the on-disk casing reliably.
pub fn apply_fixes(results: &[LintResult], dry_run: bool) -> FixReport {
    let mut fixable: Vec<(&PathBuf, &str, &str, Severity)> = Vec::new();
    let mut unfixable: Vec<LintResult> = Vec::new();

    for result in results {
        if let LintResult::Failure {
            path,
            rule,
            suggestion,
            severity,
            ..
        } = result
        {
            if let Some(suggested) = suggestion.as_deref() {
                fixable.push((path, rule.as_str(), suggested, *severity));
            } else {
                unfixable.push(result.clone());
            }
        }
    }

    // Rename deepest entries first so files inside a renamed directory move
    // before their parent directory's name changes.
    fixable.sort_by(|(a, _, _, _), (b, _, _, _)| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });

    let mut entries = Vec::with_capacity(fixable.len());
    let mut claimed: HashSet<PathBuf> = HashSet::new();
    let mut claimed_folded: HashSet<String> = HashSet::new();
    let mut tmp_counter: usize = 0;

    for (from, rule, suggested, severity) in fixable {
        let to = replace_file_name(from, suggested);
        let to_folded = to.to_string_lossy().to_lowercase();
        let case_only = is_case_only_rename(from, &to);

        let collides = claimed.contains(&to)
            || claimed_folded.contains(&to_folded)
            || if case_only {
                exact_name_exists_in_parent(&to)
            } else {
                to.symlink_metadata().is_ok()
            };

        if collides {
            entries.push(FixEntry {
                from: from.clone(),
                to,
                rule: rule.to_string(),
                severity,
                status: FixStatus::SkippedCollision,
            });
            continue;
        }

        let status = if dry_run {
            claimed.insert(to.clone());
            claimed_folded.insert(to_folded);
            FixStatus::Renamed
        } else {
            tmp_counter += 1;
            match rename_path(from, &to, case_only, tmp_counter) {
                Ok(()) => {
                    claimed.insert(to.clone());
                    claimed_folded.insert(to_folded);
                    FixStatus::Renamed
                }
                Err(e) => FixStatus::Error(e.to_string()),
            }
        };

        entries.push(FixEntry {
            from: from.clone(),
            to,
            rule: rule.to_string(),
            severity,
            status,
        });
    }

    FixReport {
        dry_run,
        entries,
        unfixable,
    }
}

/// Snapshot all non-ignored `(path, is_dir)` entries under `targets` for
/// `--watch` change detection, honoring both `ignore:` and `.gitignore` so
/// ignored trees (like `node_modules` or `target`) are never walked.
pub fn collect_watched_entries(
    root: &Path,
    targets: &[PathBuf],
    config: &ParsedConfig,
    respect_gitignore: bool,
) -> Vec<(PathBuf, bool)> {
    collect_watched_entries_with_ignores(root, targets, config, respect_gitignore, &[])
}

/// Like [`collect_watched_entries`], additionally honoring extra CLI `--ignore`
/// glob patterns.
pub fn collect_watched_entries_with_ignores(
    root: &Path,
    targets: &[PathBuf],
    config: &ParsedConfig,
    respect_gitignore: bool,
    extra_ignore: &[String],
) -> Vec<(PathBuf, bool)> {
    let gitignore_root = (respect_gitignore || config.raw.lintp.respect_gitignore).then_some(root);
    let Ok(compiled) = CompiledMatchers::compile(config, gitignore_root, extra_ignore) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for target in targets {
        let Ok(meta) = std::fs::symlink_metadata(target) else {
            continue;
        };
        let is_dir = if meta.file_type().is_symlink() {
            std::fs::metadata(target).is_ok_and(|m| m.is_dir())
        } else {
            meta.is_dir()
        };
        if !is_dir {
            entries.push((target.clone(), false));
            continue;
        }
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
                let dir = e.file_type().is_dir() || (e.path_is_symlink() && e.path().is_dir());
                compiled.first_matching_ignore(&rel, dir, false).is_none()
            })
            .flatten()
        {
            let dir =
                entry.file_type().is_dir() || (entry.path_is_symlink() && entry.path().is_dir());
            entries.push((entry.into_path(), dir));
        }
    }
    entries
}

fn is_case_only_rename(from: &Path, to: &Path) -> bool {
    if from.parent() != to.parent() {
        return false;
    }
    let (Some(a), Some(b)) = (from.file_name(), to.file_name()) else {
        return false;
    };
    a != b
        && a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Check whether an entry with the exact filename of `target` already exists
/// in `target`'s parent directory (distinguishes real collisions from same-file
/// case-only matches on case-insensitive filesystems).
fn exact_name_exists_in_parent(target: &Path) -> bool {
    let Some(expected) = target.file_name() else {
        return false;
    };
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    entries.flatten().any(|entry| entry.file_name() == expected)
}

fn rename_path(from: &Path, to: &Path, case_only: bool, seq: usize) -> std::io::Result<()> {
    if !case_only {
        return std::fs::rename(from, to);
    }
    let parent = from
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let pid = std::process::id();
    let mut attempt = seq;
    let tmp = loop {
        let candidate = parent.join(format!(".lintp-fix-tmp-{pid}-{attempt}"));
        if candidate.symlink_metadata().is_err() {
            break candidate;
        }
        attempt += 1;
    };
    std::fs::rename(from, &tmp)?;
    if let Err(err) = std::fs::rename(&tmp, to) {
        let _ = std::fs::rename(&tmp, from);
        return Err(err);
    }
    Ok(())
}
