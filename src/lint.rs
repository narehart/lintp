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
    builtin_matcher, compute_path_depth, evaluate_impl, path_to_forward_slashes,
    suggest_case_rename, DirCache, EvalContext, EvalVars, FsCache, GlobCache, RegexCache, Value,
};
use crate::dsl::parser::parse_expression;
use crate::gitignore::GitignoreMatcher;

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
    /// True when the raw pattern is a bare literal filename (no path separators
    /// or glob metacharacters), allowing direct `==` checks instead of glob matching.
    literal_name: bool,
}

fn compile_ignore_rules<'a>(
    patterns: impl Iterator<Item = &'a String>,
) -> std::result::Result<Vec<IgnoreRule>, crate::Error> {
    patterns
        .map(|raw| {
            Pattern::new(raw)
                .map(|pattern| {
                    let anchored = raw.contains('/');
                    let literal_name = !anchored && !raw.contains(['\\', '*', '?', '[']);
                    IgnoreRule {
                        pattern,
                        anchored,
                        literal_name,
                    }
                })
                .map_err(|e| crate::Error::Glob {
                    kind: "ignore pattern",
                    pattern: raw.clone(),
                    source: e,
                })
        })
        .collect()
}

/// A single configured rule paired with its pre-compiled per-rule `ignore:` globs.
struct CompiledRuleEntry<'a> {
    key: &'a str,
    entry: &'a RuleEntry,
    ignore: Vec<IgnoreRule>,
}

/// Pre-indexed rule map for O(1) lookup of `.dir`, `.*`, and standard
/// single-dot extensions (`.rs`, `.ts`, ...) plus length-sorted compound
/// suffixes (`.test.ts`, `.d.ts`) so the first match is always the longest.
struct CompiledRuleSet<'a> {
    dir_rule: Option<CompiledRuleEntry<'a>>,
    wildcard_rule: Option<CompiledRuleEntry<'a>>,
    /// Single-dot extension rules keyed by the extension without leading `.`.
    single_ext: HashMap<&'a str, CompiledRuleEntry<'a>>,
    /// Compound suffix or non-extension rules, sorted descending by key length.
    compound_suffixes: Vec<CompiledRuleEntry<'a>>,
}

impl<'a> CompiledRuleSet<'a> {
    fn compile(rules: &'a HashMap<String, RuleEntry>) -> std::result::Result<Self, crate::Error> {
        let mut dir_rule = None;
        let mut wildcard_rule = None;
        let mut single_ext = HashMap::new();
        let mut compound_suffixes = Vec::new();

        for (key, entry) in rules {
            let compiled = CompiledRuleEntry {
                key: key.as_str(),
                entry,
                ignore: compile_ignore_rules(entry.ignore.iter())?,
            };
            if key == ".dir" {
                dir_rule = Some(compiled);
            } else if key == ".*" {
                wildcard_rule = Some(compiled);
            } else if let Some(ext) = key.strip_prefix('.') {
                if !ext.is_empty() && !ext.contains('.') {
                    single_ext.insert(ext, compiled);
                } else {
                    compound_suffixes.push(compiled);
                }
            }
        }

        // Longest suffix first so the first matching compound suffix wins.
        compound_suffixes.sort_by(|a, b| b.key.len().cmp(&a.key.len()).then(a.key.cmp(b.key)));

        Ok(Self {
            dir_rule,
            wildcard_rule,
            single_ext,
            compound_suffixes,
        })
    }
}

/// Compiled ignore rules and optional `.gitignore` matcher shared by full lint
/// runs and `--watch` polling.
struct IgnoreFilter {
    ignore: Vec<IgnoreRule>,
    gitignore: Option<GitignoreMatcher>,
}

impl IgnoreFilter {
    fn compile(
        config: &ParsedConfig,
        gitignore_root: Option<&Path>,
        extra_ignore: &[String],
    ) -> std::result::Result<Self, crate::Error> {
        let ignore = compile_ignore_rules(config.raw.lintp.ignore.iter().chain(extra_ignore))?;
        let gitignore = gitignore_root.map(GitignoreMatcher::new);
        Ok(Self { ignore, gitignore })
    }

    fn is_ignored(&self, rel_path: &Path, is_dir: bool, check_ancestors: bool) -> bool {
        first_matching_ignore(rel_path, &self.ignore, check_ancestors).is_some()
            || self
                .gitignore
                .as_ref()
                .is_some_and(|gi| gi.is_ignored(rel_path, is_dir, check_ancestors))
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

/// Compiled ignore, rule-index, and path-scope patterns prepared once per run.
struct CompiledMatchers<'a> {
    ignores: IgnoreFilter,
    global_rules: CompiledRuleSet<'a>,
    path_rules: Vec<(&'a str, Pattern, CompiledRuleSet<'a>)>,
}

impl<'a> CompiledMatchers<'a> {
    fn compile(
        config: &'a ParsedConfig,
        gitignore_root: Option<&Path>,
        extra_ignore: &[String],
    ) -> std::result::Result<Self, crate::Error> {
        let ignores = IgnoreFilter::compile(config, gitignore_root, extra_ignore)?;
        let global_rules = CompiledRuleSet::compile(&config.raw.lintp.config.global_rules)?;

        let mut path_rules: Vec<(&'a str, Pattern, CompiledRuleSet<'a>)> = config
            .raw
            .lintp
            .config
            .path_rules
            .iter()
            .map(|(glob_pattern, pattern_rules)| {
                let pattern = Pattern::new(glob_pattern).map_err(|e| crate::Error::Glob {
                    kind: "path-rule glob",
                    pattern: glob_pattern.clone(),
                    source: e,
                })?;
                let compiled_rules = CompiledRuleSet::compile(pattern_rules)?;
                Ok((glob_pattern.as_str(), pattern, compiled_rules))
            })
            .collect::<std::result::Result<Vec<_>, crate::Error>>()?;

        // Overlapping scopes merge in order, later entries overwriting earlier
        // ones, so sort ascending by specificity (pattern length, then text):
        // when both src/* and src/ui/* match, src/ui/* wins — deterministically.
        path_rules.sort_by(|(a, _, _), (b, _, _)| (a.len(), *a).cmp(&(b.len(), *b)));

        Ok(Self {
            ignores,
            global_rules,
            path_rules,
        })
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

/// Zero-allocation per-rule stats accumulator keyed by borrowed `(scope, key)`
/// pairs during the walk; formatted into `BTreeMap<String, RuleStats>` once at
/// the end when `--stats` is requested.
#[derive(Default)]
struct StatsAccumulator<'a> {
    total_visited: usize,
    unmatched: usize,
    by_rule: HashMap<(Option<&'a str>, &'a str), RuleStats>,
}

impl StatsAccumulator<'_> {
    fn into_lint_stats(self) -> LintStats {
        let by_rule = self
            .by_rule
            .into_iter()
            .map(|((scope, key), stat)| (format_rule_label(scope, key), stat))
            .collect();
        LintStats {
            total_visited: self.total_visited,
            unmatched: self.unmatched,
            by_rule,
        }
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
    run_lint_core(root, targets, config, &options, None)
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
    let mut stats = StatsAccumulator::default();
    let results = run_lint_core(root, targets, config, options, Some(&mut stats))?;
    Ok((results, stats.into_lint_stats()))
}

fn run_lint_core<'a>(
    root: &Path,
    targets: &[PathBuf],
    config: &'a ParsedConfig,
    options: &LintOptions,
    mut stats: Option<&mut StatsAccumulator<'a>>,
) -> std::result::Result<Vec<LintResult>, crate::Error> {
    let gitignore_root =
        (options.respect_gitignore || config.raw.lintp.respect_gitignore).then_some(root);
    let compiled = CompiledMatchers::compile(config, gitignore_root, &options.extra_ignore)?;
    let mut caches = LintCaches::new(&config.parsed_rules);
    let mut results = Vec::new();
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
            if compiled.ignores.is_ignored(&rel_path, is_dir, true) {
                continue;
            }
            if verbose {
                println!("Checking: {}", rel_path.display());
            }
            let eval_path = normalize_eval_path(target, &rel_path);
            match check_single_path(
                target,
                &eval_path,
                &rel_path,
                &name,
                is_dir,
                root,
                config,
                &compiled,
                &mut caches,
                stats.as_deref_mut(),
            )? {
                Some(PathOutcome::Success) => results.push(LintResult::Success(target.clone())),
                Some(PathOutcome::Failure(failure)) => results.push(failure),
                None => {}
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
                !compiled.ignores.is_ignored(&rel, entry_is_dir, false)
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
            let outcome = {
                let path = entry.path();
                let rel_path = compute_rel_path(walk_anchor, path);

                if verbose {
                    println!("Checking: {}", rel_path.display());
                }

                let name = entry.file_name().to_string_lossy();
                let entry_is_dir = entry.file_type().is_dir()
                    || (entry.path_is_symlink() && entry.path().is_dir());
                let eval_path = normalize_eval_path(path, &rel_path);

                check_single_path(
                    path,
                    &eval_path,
                    &rel_path,
                    &name,
                    entry_is_dir,
                    walk_anchor,
                    config,
                    &compiled,
                    &mut caches,
                    stats.as_deref_mut(),
                )?
            };
            match outcome {
                Some(PathOutcome::Success) => results.push(LintResult::Success(entry.into_path())),
                Some(PathOutcome::Failure(failure)) => results.push(failure),
                None => {}
            }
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

    let ignored_by = compiled
        .ignores
        .first_matching_ignore(&rel_path, is_dir, true);

    let (basename, ext) = split_stem_and_ext(&name);
    let path_str = path_to_forward_slashes(&eval_path);
    let parent_str = eval_path.parent().map(path_to_forward_slashes);
    let depth = compute_path_depth(&rel_path);
    let variables = vec![
        ("NAME", name.to_string()),
        ("BASENAME", basename.to_string()),
        ("EXT", ext.to_string()),
        ("PATH", path_str.into_owned()),
        (
            "PARENT",
            parent_str.map_or_else(String::new, Cow::into_owned),
        ),
        ("DEPTH", depth.to_string()),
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

    let matched = find_matching_rule(&rel_path, &name, is_dir, &compiled);

    if let Some((scope, compiled_entry)) = matched {
        if let Some(pat) = first_matching_ignore(&rel_path, &compiled_entry.ignore, true) {
            return Ok(PathExplanation {
                path: target.to_path_buf(),
                exists,
                is_dir,
                ignored_by: Some(format!("{} (rule '{}')", pat.as_str(), compiled_entry.key)),
                matched_scope: scope.map(ToString::to_string),
                rule_key: Some(compiled_entry.key.to_string()),
                rule_expr: Some(compiled_entry.entry.rule.clone()),
                variables,
                matcher_traces: Vec::new(),
                suggestion: None,
                result: None,
            });
        }
    }

    let (matched_scope, rule_key, rule_expr, matcher_traces, suggestion, result) =
        if let Some((scope, compiled_entry)) = matched {
            let (eval_result, suggestion, traces) = evaluate_rule_entry(
                target,
                &eval_path,
                &rel_path,
                &name,
                is_dir,
                root,
                scope,
                compiled_entry.key,
                compiled_entry.entry,
                config,
                &compiled,
                true,
                &mut caches,
            )
            .map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

            (
                scope.map(ToString::to_string),
                Some(compiled_entry.key.to_string()),
                Some(compiled_entry.entry.rule.clone()),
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
        // Avoid allocating a new PathBuf on every entry when `WalkDir::new(".")`
        // already produced `./<rel_path>`.
        if path.strip_prefix(".") == Ok(rel_path) {
            return Cow::Borrowed(path);
        }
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

/// Compute `path` relative to `root` without a leading `./`, borrowing with
/// zero allocations in the common case and falling back to canonicalized prefix
/// stripping when `root` and `path` mix absolute and relative representations
/// (e.g. discovered `/repo/lintp.yml` + `src/a.rs`).
fn compute_rel_path<'a>(root: &Path, path: &'a Path) -> Cow<'a, Path> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Cow::Borrowed(rel);
    }
    if let (Ok(abs_root), Ok(abs_path)) = (root.canonicalize(), canonicalize_preserving_leaf(path))
    {
        if let Ok(rel) = abs_path.strip_prefix(&abs_root) {
            return Cow::Owned(rel.to_path_buf());
        }
    }
    Cow::Borrowed(path.strip_prefix(".").unwrap_or(path))
}

fn path_file_name(path: &Path) -> std::result::Result<Cow<'_, str>, crate::Error> {
    path.file_name()
        .map(|n| n.to_string_lossy())
        .ok_or_else(|| {
            crate::Error::Internal(format!("Walked path '{}' has no file name", path.display()))
        })
}

fn match_ignore_candidate<'a>(
    candidate: &Path,
    ignore_rules: &'a [IgnoreRule],
) -> Option<&'a Pattern> {
    let file_name = candidate.file_name().map(|n| n.to_string_lossy());
    for rule in ignore_rules {
        if rule.literal_name {
            if file_name.as_deref() == Some(rule.pattern.as_str()) {
                return Some(&rule.pattern);
            }
            continue;
        }
        if rule.pattern.matches_path(candidate)
            || (!rule.anchored
                && file_name
                    .as_deref()
                    .is_some_and(|name| rule.pattern.matches(name)))
        {
            return Some(&rule.pattern);
        }
    }
    None
}

/// Returns the first ignore pattern matching `rel_path` (or any non-empty
/// ancestor prefix when `check_ancestors` is true), with zero heap allocations.
///
/// Unanchored patterns without a `/` (like `node_modules` or `.DS_Store`) match
/// against the entry's filename anywhere in the tree as well as at the root;
/// anchored patterns match against the full relative path.
fn first_matching_ignore<'a>(
    rel_path: &Path,
    ignore_rules: &'a [IgnoreRule],
    check_ancestors: bool,
) -> Option<&'a Pattern> {
    if ignore_rules.is_empty() {
        return None;
    }
    if check_ancestors {
        for candidate in rel_path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            if let Some(pat) = match_ignore_candidate(candidate, ignore_rules) {
                return Some(pat);
            }
        }
        None
    } else {
        match_ignore_candidate(rel_path, ignore_rules)
    }
}

/// Resolve the winning `(scope, compiled_rule_entry)` for a single path in O(1)
/// for standard single-dot extensions and with early-exit length-sorted matching
/// for compound suffixes.
fn find_matching_rule<'a, 'b>(
    rel_path: &Path,
    name: &str,
    is_dir: bool,
    compiled: &'b CompiledMatchers<'a>,
) -> Option<(Option<&'a str>, &'b CompiledRuleEntry<'a>)> {
    if is_dir {
        let mut matched = compiled.global_rules.dir_rule.as_ref().map(|e| (None, e));
        for &(scope, ref pattern, ref rules) in &compiled.path_rules {
            if pattern.matches_path(rel_path) {
                if let Some(ref entry) = rules.dir_rule {
                    matched = Some((Some(scope), entry));
                }
            }
        }
        return matched;
    }

    let last_ext = name.rsplit_once('.').map(|(_, ext)| ext);
    let mut best_suffix: Option<(Option<&'a str>, &'b CompiledRuleEntry<'a>)> = None;
    let mut wildcard: Option<(Option<&'a str>, &'b CompiledRuleEntry<'a>)> = None;

    let mut consider = |scope: Option<&'a str>, rules: &'b CompiledRuleSet<'a>| {
        if let Some(ref entry) = rules.wildcard_rule {
            wildcard = Some((scope, entry));
        }
        // Compound suffixes are sorted descending by key length, so the first
        // match is the longest compound suffix in this scope.
        for candidate in &rules.compound_suffixes {
            if best_suffix.is_some_and(|(_, best)| candidate.key.len() < best.key.len()) {
                break;
            }
            if name.ends_with(candidate.key) {
                best_suffix = Some((scope, candidate));
                break;
            }
        }
        if let Some(ext) = last_ext {
            if let Some(candidate) = rules.single_ext.get(ext) {
                if best_suffix.is_none_or(|(_, best)| candidate.key.len() >= best.key.len()) {
                    best_suffix = Some((scope, candidate));
                }
            }
        }
    };

    consider(None, &compiled.global_rules);
    for &(scope, ref pattern, ref rules) in &compiled.path_rules {
        if pattern.matches_path(rel_path) {
            consider(Some(scope), rules);
        }
    }

    best_suffix.or(wildcard)
}

/// Internal outcome of checking a single path, letting the `WalkDir` loop move
/// `entry.into_path()` on passing files instead of cloning `PathBuf`.
enum PathOutcome {
    Success,
    Failure(LintResult),
}

#[allow(clippy::too_many_arguments)]
fn check_single_path<'a>(
    path: &Path,
    eval_path: &Path,
    rel_path: &Path,
    name: &str,
    is_dir: bool,
    root_dir: &Path,
    config: &'a ParsedConfig,
    compiled: &CompiledMatchers<'a>,
    caches: &mut LintCaches<'a>,
    mut stats: Option<&mut StatsAccumulator<'a>>,
) -> std::result::Result<Option<PathOutcome>, crate::Error> {
    if let Some(ref mut acc) = stats {
        acc.total_visited += 1;
    }

    let Some((scope, compiled_entry)) = find_matching_rule(rel_path, name, is_dir, compiled) else {
        if let Some(ref mut acc) = stats {
            acc.unmatched += 1;
        }
        return Ok(Some(PathOutcome::Success));
    };

    if first_matching_ignore(rel_path, &compiled_entry.ignore, true).is_some() {
        if let Some(ref mut acc) = stats {
            acc.by_rule
                .entry((scope, compiled_entry.key))
                .or_default()
                .ignored += 1;
        }
        return Ok(None);
    }

    let outcome = evaluate_rule_entry_outcome(
        path,
        eval_path,
        rel_path,
        name,
        is_dir,
        root_dir,
        scope,
        compiled_entry.key,
        compiled_entry.entry,
        config,
        compiled,
        false,
        caches,
    )
    .map(|(outcome, _, _)| outcome)
    .map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

    if let Some(acc) = stats {
        let rule_stat = acc.by_rule.entry((scope, compiled_entry.key)).or_default();
        rule_stat.matched += 1;
        match &outcome {
            PathOutcome::Success => rule_stat.passed += 1,
            PathOutcome::Failure(LintResult::Failure {
                severity: Severity::Error,
                ..
            }) => rule_stat.failed += 1,
            PathOutcome::Failure(LintResult::Failure {
                severity: Severity::Warn,
                ..
            }) => rule_stat.warnings += 1,
            PathOutcome::Failure(LintResult::Success(_)) => unreachable!(),
        }
    }

    Ok(Some(outcome))
}

/// Split a UTF-8 filename into `(basename, ext)` matching `Path::file_stem` and
/// `Path::extension` semantics without `OsStr` conversions or allocations.
fn split_stem_and_ext(name: &str) -> (&str, &str) {
    if name == ".." {
        return (name, "");
    }
    match name.rsplit_once('.') {
        Some((before, after)) if !before.is_empty() => (before, after),
        _ => (name, ""),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_eval_context<'a>(
    name: &'a str,
    basename: &'a str,
    ext: &'a str,
    eval_path: &'a Path,
    rel_path: &'a Path,
    path: &'a Path,
    is_dir: bool,
    root_dir: &'a Path,
    config: &'a ParsedConfig,
    caches: &'a LintCaches<'a>,
) -> EvalContext<'a> {
    EvalContext {
        vars: EvalVars::File {
            name,
            basename,
            ext,
            eval_path,
            rel_path,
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
    compiled: &CompiledMatchers,
    collect_traces: bool,
    caches: &mut LintCaches,
) -> Result<(LintResult, Option<String>, Vec<MatcherTrace>)> {
    let (outcome, suggestion, traces) = evaluate_rule_entry_outcome(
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
        compiled,
        collect_traces,
        caches,
    )?;
    let result = match outcome {
        PathOutcome::Success => LintResult::Success(path.to_path_buf()),
        PathOutcome::Failure(failure) => failure,
    };
    Ok((result, suggestion, traces))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_rule_entry_outcome(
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
    compiled: &CompiledMatchers,
    collect_traces: bool,
    caches: &mut LintCaches,
) -> Result<(PathOutcome, Option<String>, Vec<MatcherTrace>)> {
    let (basename, ext) = split_stem_and_ext(name);
    let rule_str = &entry.rule;
    caches.ensure_rule_parsed(rule_str)?;
    let rule_expr = caches.get_rule_expr(rule_str);
    let context = build_eval_context(
        name, basename, ext, eval_path, rel_path, path, is_dir, root_dir, config, caches,
    );

    let value = evaluate_impl(rule_expr, &context)
        .with_context(|| format!("Error evaluating rule '{rule_key}' on '{}'", path.display()))?;

    let traces = if collect_traces {
        collect_matcher_traces(rule_expr, config, &context)
    } else {
        Vec::new()
    };

    match value {
        Value::Boolean(true) => Ok((PathOutcome::Success, None, traces)),
        Value::Boolean(false) => {
            let mut message = match &entry.message {
                Some(custom) => custom.clone(),
                None => format!("expected {rule_str}"),
            };
            let failed_exprs = failed_conjuncts(rule_expr, &context);
            if let Some(failed) = format_failed_conjuncts(&failed_exprs) {
                let _ = write!(message, " (failed: {failed})");
            }
            let raw_candidates =
                collect_rename_candidates(rule_expr, &failed_exprs, basename, ext, is_dir);
            let suggestion = raw_candidates.into_iter().find(|candidate| {
                candidate_satisfies_config(
                    path, eval_path, rel_path, candidate, is_dir, root_dir, config, compiled,
                    caches,
                )
            });
            if let Some(ref suggested) = suggestion {
                let _ = write!(message, " (e.g. {suggested})");
            }
            Ok((
                PathOutcome::Failure(LintResult::Failure {
                    path: path.to_path_buf(),
                    rule: rule_key.to_string(),
                    scope: scope.map(ToString::to_string),
                    suggestion: suggestion.clone(),
                    severity: entry.severity,
                    message,
                }),
                suggestion,
                traces,
            ))
        }
        other => Ok((
            PathOutcome::Failure(LintResult::Failure {
                path: path.to_path_buf(),
                rule: rule_key.to_string(),
                scope: scope.map(ToString::to_string),
                suggestion: None,
                severity: Severity::Error,
                message: format!(
                    "Rule did not evaluate to a boolean (got {}): {rule_str}",
                    other.describe()
                ),
            }),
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
    compiled: &CompiledMatchers,
    caches: &mut LintCaches,
) -> bool {
    let candidate_rel = replace_file_name(rel_path, suggested_name);
    let Some((_, compiled_entry)) =
        find_matching_rule(&candidate_rel, suggested_name, is_dir, compiled)
    else {
        return true;
    };

    let entry = compiled_entry.entry;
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
    let (basename, ext) = split_stem_and_ext(suggested_name);
    let context = build_eval_context(
        suggested_name,
        basename,
        ext,
        &candidate_eval,
        &candidate_rel,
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

type FileStamp = Option<(Option<std::time::SystemTime>, u64)>;

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn collect_file_stamps(paths: Vec<PathBuf>) -> Vec<(PathBuf, FileStamp)> {
    paths
        .into_iter()
        .map(|p| {
            let stamp = file_stamp(&p);
            (p, stamp)
        })
        .collect()
}

/// Reusable ignore + `.gitignore` matcher for `--watch` polling loops.
///
/// Compiles `ignore:` globs once per config load and caches `.gitignore`
/// matchers across poll ticks, automatically refreshing `.gitignore` rules only
/// when a loaded `.gitignore` (or `.git/info/exclude`) file changes on disk.
pub struct WatchMatcher {
    ignores: IgnoreFilter,
    gitignore_root: Option<PathBuf>,
    gitignore_stamps: Vec<(PathBuf, FileStamp)>,
}

impl WatchMatcher {
    /// Build a reusable watch matcher from `config`, `respect_gitignore`, and
    /// extra CLI `--ignore` patterns.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Glob`] if any ignore pattern fails to compile.
    pub fn new(
        root: &Path,
        config: &ParsedConfig,
        respect_gitignore: bool,
        extra_ignore: &[String],
    ) -> std::result::Result<Self, crate::Error> {
        let use_gitignore = respect_gitignore || config.raw.lintp.respect_gitignore;
        let gitignore_root = use_gitignore.then(|| root.to_path_buf());
        let ignores = IgnoreFilter::compile(config, gitignore_root.as_deref(), extra_ignore)?;
        let mut watcher = Self {
            ignores,
            gitignore_root,
            gitignore_stamps: Vec::new(),
        };
        watcher.sync_loaded_gitignore_stamps();
        Ok(watcher)
    }

    fn refresh_gitignore_if_stale(&mut self) {
        let Some(ref gi_root) = self.gitignore_root else {
            return;
        };
        if self
            .gitignore_stamps
            .iter()
            .any(|(path, prev)| file_stamp(path) != *prev)
        {
            let fresh = GitignoreMatcher::new(gi_root);
            self.gitignore_stamps = collect_file_stamps(fresh.loaded_files());
            self.ignores.gitignore = Some(fresh);
        }
    }

    fn sync_loaded_gitignore_stamps(&mut self) {
        let Some(ref gi) = self.ignores.gitignore else {
            return;
        };
        let files = gi.loaded_files();
        if files.len() != self.gitignore_stamps.len() {
            self.gitignore_stamps = collect_file_stamps(files);
        }
    }

    /// Snapshot all non-ignored `(path, is_dir)` entries under `targets`.
    #[must_use]
    pub fn collect_entries(&mut self, root: &Path, targets: &[PathBuf]) -> Vec<(PathBuf, bool)> {
        self.refresh_gitignore_if_stale();
        let entries = walk_watched_entries(root, targets, &self.ignores);
        self.sync_loaded_gitignore_stamps();
        entries
    }
}

fn walk_watched_entries(
    root: &Path,
    targets: &[PathBuf],
    ignores: &IgnoreFilter,
) -> Vec<(PathBuf, bool)> {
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
                !ignores.is_ignored(&rel, dir, false)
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
    let Ok(ignores) = IgnoreFilter::compile(config, gitignore_root, extra_ignore) else {
        return Vec::new();
    };
    walk_watched_entries(root, targets, &ignores)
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
