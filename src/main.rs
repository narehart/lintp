//! The `lintp` command-line entry point: resolves the config file, runs the
//! lint, prints the results, and sets the exit code.

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser};
use clap_complete::Shell;
use colored::Colorize;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

use lintp::{config, dsl, lint};

mod report;
use report::{BaselineSummary, Format, ReportOptions, SarifFinding};

/// Filenames checked during automatic config discovery, in priority order.
const CONFIG_FILENAMES: &[&str] = &["lintp.yml", "lintp.yaml"];

/// When to emit ANSI color codes.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ColorMode {
    /// Emit color when stdout is a terminal and `NO_COLOR` is unset
    Auto,
    /// Always emit color (useful for CI log viewers that support ANSI)
    Always,
    /// Never emit color
    Never,
}

const AFTER_HELP: &str = "\
Examples:
  lintp                          Lint the current directory
  lintp src/ tests/              Lint specific files or directories
  lintp --staged                 Lint only files staged in git
  lintp --diff origin/main       Lint files changed since origin/main
  lintp --fix --dry-run          Preview automatic renames for case violations
  lintp --watch                  Re-lint automatically when files or config change
  lintp --baseline base.json     Fail only on violations not recorded in base.json
  lintp --format sarif           Emit SARIF 2.1.0 for GitHub Code Scanning / IDEs
  lintp --init                   Generate a starter lintp.yml
  lintp --explain src/main.rs    Show which rule applies to one or more paths
  lintp --list-matchers          List built-in matchers, variables, and functions

Docs: https://narehart.github.io/lintp/";

#[derive(Parser)]
#[allow(clippy::struct_excessive_bools)]
#[command(
    author,
    version,
    about = "File system linter with DSL",
    after_help = AFTER_HELP
)]
struct Cli {
    /// Path to the lintp.yml config file
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Files or directories to lint (defaults to '.')
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Show passing files and elapsed timing (or config summary with `--check-config`)
    #[arg(short, long, conflicts_with = "quiet")]
    verbose: bool,

    /// Suppress all output and report status via exit code only
    #[arg(short, long)]
    quiet: bool,

    /// Output format
    #[arg(long, value_enum, default_value = "human")]
    format: Format,

    /// When to use colored output
    #[arg(long, value_enum, default_value = "auto")]
    color: ColorMode,

    /// Also ignore paths matched by `.gitignore` files and `.git/info/exclude`
    #[arg(long)]
    respect_gitignore: bool,

    /// Additional glob pattern(s) to ignore for this run (repeatable)
    #[arg(long = "ignore", value_name = "GLOB")]
    extra_ignore: Vec<String>,

    /// Treat `severity: warn` rule violations as errors (exit code 1)
    #[arg(long)]
    deny_warnings: bool,

    /// Cap the number of failure lines printed in human output
    #[arg(long, value_name = "N")]
    max_errors: Option<usize>,

    /// Print per-rule match/outcome counts and unmatched path totals
    #[arg(long, conflicts_with_all = ["init", "check_config", "explain", "completions", "list_matchers", "fix", "write_baseline"])]
    stats: bool,

    /// Suppress violations recorded in a baseline file (fail only on new violations)
    #[arg(long, value_name = "FILE", conflicts_with_all = ["init", "check_config", "explain", "completions", "list_matchers", "write_baseline"])]
    baseline: Option<PathBuf>,

    /// Write current violations to a baseline file and exit 0
    #[arg(long, value_name = "FILE", conflicts_with_all = ["init", "check_config", "explain", "completions", "list_matchers", "fix", "watch", "baseline"])]
    write_baseline: Option<PathBuf>,

    /// Read target file/directory paths from stdin (one per line)
    #[arg(long, conflicts_with_all = ["paths", "staged", "diff", "init", "check_config", "explain", "completions", "list_matchers", "watch"])]
    stdin: bool,

    /// Split `--stdin` paths on NUL bytes instead of newlines (pairs with `git diff -z` / `fd -0`)
    #[arg(long, short = '0', requires = "stdin")]
    stdin_null: bool,

    /// Re-lint automatically when watched files, directories, or config files change
    #[arg(long, conflicts_with_all = ["init", "check_config", "explain", "completions", "list_matchers", "staged", "diff", "fix", "stdin", "write_baseline"])]
    watch: bool,

    /// Poll interval in milliseconds for `--watch` (minimum 50)
    #[arg(long, value_name = "MS", requires = "watch", default_value_t = 300)]
    watch_interval: u64,

    /// Automatically rename failing files and directories when a built-in case suggestion exists
    #[arg(long, conflicts_with_all = ["init", "check_config", "explain", "completions", "list_matchers", "watch"])]
    fix: bool,

    /// Preview `--fix` renames without modifying files on disk
    #[arg(long, requires = "fix")]
    dry_run: bool,

    /// Lint only files currently staged in git (plus their ancestor directories)
    #[arg(long, conflicts_with_all = ["diff", "init", "check_config", "explain", "completions", "list_matchers"])]
    staged: bool,

    /// Lint only files changed since a git ref (e.g. origin/main or HEAD~1)
    #[arg(long, value_name = "REF", conflicts_with_all = ["staged", "init", "check_config", "explain", "completions", "list_matchers"])]
    diff: Option<String>,

    /// Validate the config file (including warnings) and exit without walking
    #[arg(long, conflicts_with_all = ["init", "explain", "completions", "list_matchers", "fix"])]
    check_config: bool,

    /// Treat warnings from `--check-config` as errors (exit code 2)
    #[arg(long, requires = "check_config")]
    strict: bool,

    /// Explain which scope, rule, and variables apply to one or more paths
    #[arg(long, num_args = 1.., value_name = "PATH", conflicts_with_all = ["init", "check_config", "completions", "list_matchers", "fix"])]
    explain: Option<Vec<PathBuf>>,

    /// Generate a starter lintp.yml (or `--config` path) in the target directory
    #[arg(long, conflicts_with_all = ["check_config", "explain", "completions", "list_matchers", "fix"])]
    init: bool,

    /// List built-in matchers, variables, and functions (plus custom matchers from config)
    #[arg(long, conflicts_with_all = ["init", "check_config", "explain", "completions", "staged", "diff", "fix"])]
    list_matchers: bool,

    /// Print shell completion script to stdout and exit
    #[arg(long, value_name = "SHELL", conflicts_with_all = ["init", "check_config", "explain", "list_matchers", "fix"])]
    completions: Option<Shell>,
}

/// Locate `lintp.yml` or `lintp.yaml` when `--config` is not explicitly given:
/// 1. Check `<first_path>/lintp.{yml,yaml}` (or its parent if it is a file),
///    walking upward to the nearest `.git` boundary.
/// 2. Fall back to `./lintp.{yml,yaml}` in the current working directory.
///
/// Returns `(config_path, was_auto_discovered)`.
fn resolve_config_path(explicit: Option<PathBuf>, first_target: &Path) -> Result<(PathBuf, bool)> {
    if let Some(path) = explicit {
        return Ok((path, false));
    }

    let start = if first_target.is_file() {
        first_target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    } else {
        first_target
    };

    if let Some(found) = find_config_in_ancestors(start) {
        return Ok((found, true));
    }

    for filename in CONFIG_FILENAMES {
        let cwd_default = PathBuf::from(filename);
        if cwd_default.is_file() {
            return Ok((cwd_default, true));
        }
    }

    bail!(
        "No config file found. Use --config to specify a config file path, or run `lintp --init` to create lintp.yml."
    );
}

fn find_config_in_ancestors(start: &Path) -> Option<PathBuf> {
    let abs_start = if start.is_absolute() {
        start.to_path_buf()
    } else {
        let cwd = std::env::current_dir().ok()?;
        if start == Path::new(".") {
            cwd
        } else {
            cwd.join(start)
        }
    };

    for dir in abs_start.ancestors() {
        for filename in CONFIG_FILENAMES {
            let candidate = dir.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        // Stop at the repository root so we never silently inherit an unrelated
        // lintp.yml from a parent directory outside this project.
        if dir.join(".git").exists() {
            break;
        }
    }

    None
}

/// Determine the project root used to anchor relative path scopes (`"src/*"`)
/// and relative `find()` calls.
fn determine_root(config_path: &Path, auto_discovered: bool, targets: &[PathBuf]) -> PathBuf {
    if auto_discovered {
        if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            return parent.to_path_buf();
        }
    }
    if targets.len() == 1 && targets[0].is_dir() {
        return targets[0].clone();
    }
    PathBuf::from(".")
}

const INIT_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "coverage",
    ".next",
    ".venv",
    "__pycache__",
    "vendor",
];

/// Canonical naming styles considered during `--init` convention inference.
const INFER_STYLES: &[&str] = &[
    "kebab-case",
    "snake-case",
    "camel-case",
    "pascal-case",
    "screaming-snake-case",
];

/// Sample existing files and directories in `dir` and infer the dominant
/// built-in naming convention per extension (and `.dir`) when distinctive
/// names clearly establish a convention.
fn infer_conventions(dir: &Path) -> HashMap<String, &'static str> {
    let style_regexes: Vec<(&'static str, Regex)> = INFER_STYLES
        .iter()
        .filter_map(|&name| {
            dsl::evaluator::builtin_matcher_defs()
                .iter()
                .find(|(n, _)| *n == name)
                .and_then(|(_, pat)| Regex::new(pat).ok().map(|re| (name, re)))
        })
        .collect();

    // Per rule key (".ts", ".dir", ...): (total_samples, all_hits_per_style, distinctive_hits_per_style)
    let mut stats: HashMap<String, (usize, Vec<usize>, Vec<usize>)> = HashMap::new();
    let style_count = style_regexes.len();
    let mut visited = 0usize;

    for entry in WalkDir::new(dir)
        .min_depth(1)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !name.starts_with('.') && !INIT_SKIP_DIRS.contains(&name.as_ref())
        })
        .flatten()
    {
        visited += 1;
        if visited > 1500 {
            break;
        }
        let is_dir = entry.file_type().is_dir();
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.is_empty() || stem.starts_with('.') {
            continue;
        }
        let key = if is_dir {
            ".dir".to_string()
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            format!(".{ext}")
        } else {
            continue;
        };

        let matching: Vec<usize> = style_regexes
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, re))| re.is_match(stem).then_some(idx))
            .collect();

        let entry_stats = stats
            .entry(key)
            .or_insert_with(|| (0, vec![0; style_count], vec![0; style_count]));
        entry_stats.0 += 1;
        for &idx in &matching {
            entry_stats.1[idx] += 1;
        }
        if matching.len() == 1 {
            entry_stats.2[matching[0]] += 1;
        }
    }

    let mut inferred = HashMap::new();
    for (key, (total, all_hits, distinctive)) in stats {
        let Some(&best_distinctive) = distinctive.iter().max() else {
            continue;
        };
        if best_distinctive == 0 {
            continue;
        }
        // Treat ties as ambiguous and fall back to the language default.
        let is_tied = distinctive
            .iter()
            .filter(|&&count| count == best_distinctive)
            .count()
            > 1;
        if is_tied {
            continue;
        }
        let Some(best_idx) = distinctive
            .iter()
            .position(|&count| count == best_distinctive)
        else {
            continue;
        };
        // Require >= 50% overall conformance across all samples for this key.
        if all_hits[best_idx] * 2 >= total {
            inferred.insert(key, style_regexes[best_idx].0);
        }
    }
    inferred
}

fn push_init_rule(
    rules: &mut Vec<String>,
    detected: &mut Vec<String>,
    inferred: &HashMap<String, &'static str>,
    ext: &str,
    default: &'static str,
) {
    let style = inferred.get(ext).copied().unwrap_or(default);
    rules.push(format!("    {ext}: \"{style}\""));
    if style != default {
        detected.push(format!("{ext} -> {style}"));
    }
}

/// Build a starter `lintp.yml` tailored to the project files present in `dir`,
/// returning the generated YAML and a list of detected project traits.
fn generate_starter_config(dir: &Path) -> (String, Vec<String>) {
    let inferred = infer_conventions(dir);
    let mut rules = Vec::new();
    let mut detected: Vec<String> = Vec::new();

    if dir.join("Cargo.toml").is_file() {
        detected.push("Rust".to_string());
        push_init_rule(&mut rules, &mut detected, &inferred, ".rs", "snake-case");
    }
    if dir.join("tsconfig.json").is_file() {
        detected.push("TypeScript".to_string());
        push_init_rule(&mut rules, &mut detected, &inferred, ".ts", "kebab-case");
        push_init_rule(&mut rules, &mut detected, &inferred, ".tsx", "pascal-case");
    } else if dir.join("package.json").is_file() {
        detected.push("JavaScript".to_string());
        push_init_rule(&mut rules, &mut detected, &inferred, ".js", "kebab-case");
        push_init_rule(&mut rules, &mut detected, &inferred, ".jsx", "pascal-case");
    }
    if dir.join("pyproject.toml").is_file() {
        detected.push("Python".to_string());
        push_init_rule(&mut rules, &mut detected, &inferred, ".py", "snake-case");
    }
    if dir.join("go.mod").is_file() {
        detected.push("Go".to_string());
        push_init_rule(&mut rules, &mut detected, &inferred, ".go", "snake-case");
    }
    if dir.join("pom.xml").is_file()
        || dir.join("build.gradle").is_file()
        || dir.join("build.gradle.kts").is_file()
    {
        detected.push("Java".to_string());
        push_init_rule(&mut rules, &mut detected, &inferred, ".java", "pascal-case");
    }
    if rules.is_empty() {
        push_init_rule(&mut rules, &mut detected, &inferred, ".js", "kebab-case");
        push_init_rule(&mut rules, &mut detected, &inferred, ".ts", "kebab-case");
    }
    push_init_rule(&mut rules, &mut detected, &inferred, ".dir", "kebab-case");

    let candidate_ignores = [
        ".git",
        "node_modules",
        "target",
        "dist",
        "build",
        "coverage",
        ".next",
        ".venv",
        "__pycache__",
    ];
    let mut ignores: Vec<&str> = candidate_ignores
        .iter()
        .copied()
        .filter(|name| *name == ".git" || dir.join(name).exists())
        .collect();
    if ignores.len() == 1 {
        ignores.extend(["node_modules", "dist"]);
    }

    let respect_gitignore = if dir.join(".gitignore").is_file() {
        detected.push(".gitignore".to_string());
        "\n  respect-gitignore: true\n"
    } else {
        ""
    };

    let rules_block = rules.join("\n");
    let ignore_block = ignores
        .iter()
        .map(|item| format!("    - {item}"))
        .collect::<Vec<_>>()
        .join("\n");

    let content = format!(
        "# yaml-language-server: $schema=https://narehart.github.io/lintp/lintp.schema.json\n\
         lintp:\n\
         \x20\x20# Built-in matchers available without configuration:\n\
         \x20\x20# kebab-case, snake-case, camel-case, pascal-case, screaming-snake-case\n\
         \x20\x20config:\n\
         {rules_block}\n\
         {respect_gitignore}\
         \x20\x20ignore:\n\
         {ignore_block}\n"
    );
    (content, detected)
}

fn display_rel_to_cwd(path: &Path) -> String {
    let shown = std::env::current_dir()
        .ok()
        .and_then(|cwd| path.strip_prefix(&cwd).ok().map(Path::to_path_buf))
        .unwrap_or_else(|| path.to_path_buf());
    let s = lintp::util::forward_slashes(&shown.display().to_string());
    s.strip_prefix("./").unwrap_or(&s).to_string()
}

fn run_init(
    target_dir: &Path,
    explicit_config: Option<&Path>,
    out: &mut impl Write,
    quiet: bool,
) -> Result<()> {
    if !target_dir.is_dir() {
        bail!("Target directory not found: {}", target_dir.display());
    }
    let dest = if let Some(cfg) = explicit_config {
        if cfg.exists() {
            bail!(
                "Config file already exists at {}. Remove it first if you want to regenerate.",
                display_rel_to_cwd(cfg)
            );
        }
        cfg.to_path_buf()
    } else {
        for existing in CONFIG_FILENAMES {
            let candidate = target_dir.join(existing);
            if candidate.exists() {
                bail!(
                    "Config file already exists at {}. Remove it first if you want to regenerate.",
                    display_rel_to_cwd(&candidate)
                );
            }
        }
        target_dir.join("lintp.yml")
    };

    let (content, detected) = generate_starter_config(target_dir);
    std::fs::write(&dest, content)?;
    if !quiet {
        let suffix = if detected.is_empty() {
            String::new()
        } else {
            format!(" (detected: {})", detected.join(", "))
        };
        writeln!(
            out,
            "{} Created {}{}",
            "✓".green(),
            display_rel_to_cwd(&dest).cyan(),
            suffix.dimmed(),
        )?;
        writeln!(
            out,
            "  Run `lintp` to check paths, or `lintp --explain <path>` to inspect a rule."
        )?;
    }
    Ok(())
}

/// Collect existing added/copied/modified/renamed files from `git diff -z`
/// along with their existing ancestor directories beneath `root` so `--staged`
/// and `--diff <REF>` validate `.dir` rules on newly created or nested paths
/// without walking untouched sibling files.
fn resolve_git_targets(root: &Path, staged: bool, diff_ref: Option<&str>) -> Result<Vec<PathBuf>> {
    let top_out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Failed to execute `git` (is git installed?)")?;
    if !top_out.status.success() {
        let stderr = String::from_utf8_lossy(&top_out.stderr).trim().to_string();
        bail!("Not a git repository: {stderr}");
    }
    let git_root_raw = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());
    let git_root = git_root_raw.canonicalize().unwrap_or(git_root_raw);
    let abs_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    let mut diff_cmd = Command::new("git");
    diff_cmd
        .arg("-C")
        .arg(root)
        .args(["diff", "--name-only", "-z", "--diff-filter=ACMR"]);
    if staged {
        diff_cmd.arg("--cached");
    } else if let Some(git_ref) = diff_ref {
        diff_cmd.arg(git_ref);
    }

    let output = diff_cmd.output().context("Failed to run `git diff`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("`git diff` failed: {stderr}");
    }

    let cwd = std::env::current_dir()
        .ok()
        .map(|c| c.canonicalize().unwrap_or(c));
    let mut collected: BTreeSet<PathBuf> = BTreeSet::new();

    for raw in output.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let rel = String::from_utf8_lossy(raw);
        let abs = git_root.join(rel.as_ref());
        if abs.symlink_metadata().is_err() {
            continue;
        }
        // Canonicalize only the parent directory so staged symlinks keep their
        // own path and filename instead of dereferencing to their target.
        let canonical = abs
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .and_then(|p| abs.file_name().map(|name| p.join(name)))
            .unwrap_or(abs);
        if !canonical.starts_with(&abs_root) {
            continue;
        }
        let mut cursor = canonical.parent();
        while let Some(dir) = cursor {
            if dir == abs_root || !dir.starts_with(&abs_root) {
                break;
            }
            collected.insert(dir.to_path_buf());
            cursor = dir.parent();
        }
        collected.insert(canonical);
    }

    let paths = collected
        .into_iter()
        .map(|abs| {
            cwd.as_deref()
                .and_then(|c| abs.strip_prefix(c).ok().map(Path::to_path_buf))
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(abs)
        })
        .collect();
    Ok(paths)
}

enum CliOutcome {
    Passed,
    LintFailed,
    AlreadyReportedError,
}

fn run() -> Result<CliOutcome> {
    let cli = Cli::parse();

    match cli.color {
        ColorMode::Always => colored::control::set_override(true),
        ColorMode::Never => colored::control::set_override(false),
        ColorMode::Auto => {}
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if let Some(shell) = cli.completions {
        clap_complete::generate(shell, &mut Cli::command(), "lintp", &mut out);
        return Ok(CliOutcome::Passed);
    }

    let targets = if cli.paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        cli.paths
    };

    if cli.list_matchers {
        run_list_matchers(cli.config, cli.format, cli.quiet, &targets[0], &mut out)?;
        return Ok(CliOutcome::Passed);
    }

    if cli.init {
        run_init(&targets[0], cli.config.as_deref(), &mut out, cli.quiet)?;
        return Ok(CliOutcome::Passed);
    }

    if cli.check_config {
        return run_check_config(
            CheckConfigOptions {
                explicit_config: cli.config,
                format: cli.format,
                quiet: cli.quiet,
                strict: cli.strict,
                verbose: cli.verbose,
                respect_gitignore: cli.respect_gitignore,
                extra_ignore: cli.extra_ignore,
            },
            &targets[0],
            &mut out,
        );
    }

    let (config_path, auto_discovered) = resolve_config_path(cli.config, &targets[0])?;
    let config = config::load_config(&config_path)?;
    let root = determine_root(&config_path, auto_discovered, &targets);

    if let Some(explain_paths) = cli.explain {
        let mut explanations = Vec::with_capacity(explain_paths.len());
        for target in &explain_paths {
            explanations.push(lint::explain_path_with_ignores(
                &root,
                target,
                &config,
                cli.respect_gitignore,
                &cli.extra_ignore,
            )?);
        }
        let passed = if cli.quiet {
            explanations.iter().all(|e| {
                !e.result
                    .as_ref()
                    .is_some_and(|r| r.is_blocking(cli.deny_warnings))
            })
        } else {
            report::write_explanations(&mut out, &explanations, cli.format, cli.deny_warnings)?
        };
        return Ok(if passed {
            CliOutcome::Passed
        } else {
            CliOutcome::LintFailed
        });
    }

    let loaded_baseline = match cli.baseline.as_deref() {
        Some(path) => Some(load_baseline_file(path)?),
        None => None,
    };

    if cli.watch {
        if cli.watch_interval < 50 {
            bail!("--watch-interval must be at least 50ms");
        }
        for target in &targets {
            if !target.exists() {
                bail!("Path not found: {}", target.display());
            }
        }
        let compute_stale = targets.len() == 1 && targets[0].is_dir();
        let stderr = std::io::stderr();
        let mut err_out = stderr.lock();
        let passed = run_watch_loop(
            &WatchOptions {
                config_path,
                root,
                targets,
                format: cli.format,
                verbose: cli.verbose,
                max_errors: cli.max_errors,
                deny_warnings: cli.deny_warnings,
                stats: cli.stats,
                quiet: cli.quiet,
                respect_gitignore: cli.respect_gitignore,
                extra_ignore: cli.extra_ignore,
                baseline: loaded_baseline,
                compute_stale,
                interval: Duration::from_millis(cli.watch_interval),
                max_reloads: None,
            },
            Some(config),
            &mut out,
            &mut err_out,
        )?;
        return Ok(if passed {
            CliOutcome::Passed
        } else {
            CliOutcome::LintFailed
        });
    }

    let is_git_mode = cli.staged || cli.diff.is_some();
    let is_full_tree = !is_git_mode
        && !cli.stdin
        && targets.len() == 1
        && targets[0].is_dir()
        && (targets[0] == Path::new(".")
            || targets[0].canonicalize().ok() == root.canonicalize().ok());
    let lint_targets = if is_git_mode {
        let changed = resolve_git_targets(&root, cli.staged, cli.diff.as_deref())?;
        if changed.is_empty() {
            return handle_empty_targets(
                cli.write_baseline.as_deref(),
                cli.format,
                cli.quiet,
                "✓ 0 changed files",
                &mut out,
            );
        }
        changed
    } else if cli.stdin {
        let stdin_paths = read_paths_from_reader(std::io::stdin().lock(), cli.stdin_null)?;
        if stdin_paths.is_empty() {
            return handle_empty_targets(
                cli.write_baseline.as_deref(),
                cli.format,
                cli.quiet,
                "✓ 0 paths from stdin",
                &mut out,
            );
        }
        for target in &stdin_paths {
            if !target.exists() {
                bail!("Path not found: {}", target.display());
            }
        }
        stdin_paths
    } else {
        for target in &targets {
            if !target.exists() {
                bail!("Path not found: {}", target.display());
            }
        }
        targets
    };

    let started = Instant::now();
    let (raw_results, stats) = lint::run_lint_with_stats(
        &root,
        &lint_targets,
        &config,
        &lint::LintOptions {
            respect_gitignore: cli.respect_gitignore,
            recurse_dirs: !is_git_mode,
            verbose: false,
            extra_ignore: cli.extra_ignore,
        },
    )?;
    let elapsed = started.elapsed();

    if let Some(baseline_dest) = cli.write_baseline.as_deref() {
        let written = write_baseline_file(baseline_dest, &root, &raw_results)?;
        if !cli.quiet {
            let shown = display_rel_to_cwd(baseline_dest);
            if cli.format == Format::Json {
                let doc = serde_json::json!({
                    "baseline": shown,
                    "entries": written,
                });
                serde_json::to_writer_pretty(&mut out, &doc)?;
                writeln!(out)?;
            } else {
                writeln!(
                    out,
                    "{} Wrote {written} baseline {} to {}",
                    "✓".green(),
                    if written == 1 { "entry" } else { "entries" },
                    shown.cyan()
                )?;
            }
        }
        return Ok(CliOutcome::Passed);
    }

    let (results, baseline_summary) = match loaded_baseline.as_ref() {
        Some(base) => {
            let (filtered, summary) = apply_baseline(raw_results, &root, base, is_full_tree);
            (filtered, Some(summary))
        }
        None => (raw_results, None),
    };

    if cli.fix {
        let fix_report = lint::apply_fixes(&results, cli.dry_run);
        let passed = if cli.quiet {
            fix_report.is_clean_with(cli.deny_warnings)
        } else {
            report::write_fix_report(&mut out, &fix_report, cli.format, cli.deny_warnings)?
        };
        return Ok(if passed {
            CliOutcome::Passed
        } else {
            CliOutcome::LintFailed
        });
    }

    let passed = if cli.quiet {
        !results.iter().any(|r| r.is_blocking(cli.deny_warnings))
    } else {
        report::write_report(
            &mut out,
            &results,
            cli.format,
            ReportOptions {
                verbose: cli.verbose,
                max_errors: cli.max_errors,
                elapsed: Some(elapsed),
                deny_warnings: cli.deny_warnings,
                baseline: baseline_summary,
                stats: cli.stats.then_some(&stats),
            },
        )?
    };

    Ok(if passed {
        CliOutcome::Passed
    } else {
        CliOutcome::LintFailed
    })
}

fn handle_empty_targets(
    write_baseline: Option<&Path>,
    format: Format,
    quiet: bool,
    human_msg: &str,
    out: &mut impl Write,
) -> Result<CliOutcome> {
    if let Some(dest) = write_baseline {
        write_baseline_file(dest, Path::new("."), &[])?;
        if !quiet {
            let shown = display_rel_to_cwd(dest);
            if format == Format::Json {
                serde_json::to_writer_pretty(
                    &mut *out,
                    &serde_json::json!({ "baseline": shown, "entries": 0 }),
                )?;
                writeln!(out)?;
            } else {
                writeln!(
                    out,
                    "{} Wrote 0 baseline entries to {}",
                    "✓".green(),
                    shown.cyan()
                )?;
            }
        }
        return Ok(CliOutcome::Passed);
    }
    if !quiet {
        match format {
            Format::Human => writeln!(out, "{}", human_msg.green())?,
            Format::Json | Format::Sarif => {
                report::write_report(out, &[], format, ReportOptions::default())?;
            }
            Format::Github => {}
        }
    }
    Ok(CliOutcome::Passed)
}

fn run_list_matchers(
    explicit_config: Option<PathBuf>,
    format: Format,
    quiet: bool,
    first_target: &Path,
    out: &mut impl Write,
) -> Result<()> {
    let loaded_config = if let Some(path) = explicit_config {
        Some(config::load_config(&path)?)
    } else if let Ok((path, _)) = resolve_config_path(None, first_target) {
        Some(config::load_config(&path)?)
    } else {
        None
    };

    if quiet {
        return Ok(());
    }

    let mut custom_owned: Vec<(String, String)> = loaded_config
        .as_ref()
        .map(|cfg| {
            cfg.raw
                .lintp
                .custom_matchers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    custom_owned.sort_by(|a, b| a.0.cmp(&b.0));
    let custom_refs: Vec<(&str, &str)> = custom_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let vars: Vec<&str> = config::builtin_var_names().collect();
    let funcs: Vec<&str> = config::builtin_function_names().collect();

    report::write_matchers_list(
        out,
        dsl::evaluator::builtin_matcher_defs(),
        &custom_refs,
        &vars,
        &funcs,
        format,
    )
}

#[allow(clippy::struct_excessive_bools)]
struct CheckConfigOptions {
    explicit_config: Option<PathBuf>,
    format: Format,
    quiet: bool,
    strict: bool,
    verbose: bool,
    respect_gitignore: bool,
    extra_ignore: Vec<String>,
}

fn run_check_config(
    opts: CheckConfigOptions,
    first_target: &Path,
    out: &mut impl Write,
) -> Result<CliOutcome> {
    let CheckConfigOptions {
        explicit_config,
        format,
        quiet,
        strict,
        verbose,
        respect_gitignore,
        extra_ignore,
    } = opts;
    let loaded = resolve_config_path(explicit_config, first_target)
        .map_err(|err| (None, err))
        .and_then(|(config_path, auto)| {
            config::load_config(&config_path)
                .map(|cfg| (config_path.clone(), auto, cfg))
                .map_err(|err| (Some(config_path), anyhow::Error::new(err)))
        });

    let (config_path, auto_discovered, config) = match loaded {
        Ok(triple) => triple,
        Err((maybe_path, err)) => {
            if !quiet && matches!(format, Format::Json | Format::Sarif) {
                let err_msg = format!("{err:#}").replace(": \n", ":\n");
                if format == Format::Json {
                    let doc = serde_json::json!({
                        "valid": false,
                        "config": maybe_path.as_deref().map(display_rel_to_cwd),
                        "error": err_msg,
                    });
                    serde_json::to_writer_pretty(&mut *out, &doc)?;
                    writeln!(out)?;
                } else {
                    let uri = maybe_path
                        .as_deref()
                        .map_or_else(|| "lintp.yml".to_string(), display_rel_to_cwd);
                    report::write_sarif_findings(
                        out,
                        &[SarifFinding {
                            rule_id: "config/error",
                            rule_description: "Invalid lintp configuration".to_string(),
                            severity: config::Severity::Error,
                            uri,
                            message: err_msg,
                        }],
                    )?;
                }
                return Ok(CliOutcome::AlreadyReportedError);
            }
            return Err(err);
        }
    };

    let root = determine_root(&config_path, auto_discovered, &[first_target.to_path_buf()]);
    let warnings =
        config::lint_config_in_dir_with_ignores(&config, &root, respect_gitignore, &extra_ignore);
    let strict_failed = strict && !warnings.is_empty();
    if !quiet {
        let shown = display_rel_to_cwd(&config_path);
        match format {
            Format::Human => {
                let warn_note = match warnings.len() {
                    0 => String::new(),
                    1 => " (1 warning)".yellow().to_string(),
                    n => format!(" ({n} warnings)").yellow().to_string(),
                };
                if strict_failed {
                    writeln!(
                        out,
                        "{} {} failed strict check{warn_note}",
                        "✗".red(),
                        shown.cyan()
                    )?;
                } else {
                    writeln!(out, "{} {} is valid{warn_note}", "✓".green(), shown.cyan())?;
                }
                if verbose {
                    write_config_summary(out, &config)?;
                }
                for warning in &warnings {
                    eprintln!("{} {warning}", "warning:".yellow().bold());
                }
            }
            Format::Github => {
                for warning in &warnings {
                    writeln!(
                        out,
                        "::warning file={shown}::{}",
                        report::escape_github_value(warning)
                    )?;
                }
            }
            Format::Sarif => {
                let severity = if strict {
                    config::Severity::Error
                } else {
                    config::Severity::Warn
                };
                let findings: Vec<SarifFinding<'_>> = warnings
                    .iter()
                    .map(|warning| SarifFinding {
                        rule_id: "config/warning",
                        rule_description: "Lintp configuration warning".to_string(),
                        severity,
                        uri: shown.clone(),
                        message: warning.clone(),
                    })
                    .collect();
                report::write_sarif_findings(out, &findings)?;
            }
            Format::Json => {
                let mut doc = serde_json::json!({
                    "valid": !strict_failed,
                    "config": shown,
                    "warnings": warnings,
                });
                if verbose {
                    let mut matcher_names: Vec<&str> = config
                        .raw
                        .lintp
                        .custom_matchers
                        .keys()
                        .map(String::as_str)
                        .collect();
                    matcher_names.sort_unstable();
                    let mut scope_names: Vec<&str> = config
                        .raw
                        .lintp
                        .config
                        .path_rules
                        .keys()
                        .map(String::as_str)
                        .collect();
                    scope_names.sort_unstable();
                    doc["summary"] = serde_json::json!({
                        "extends": config.raw.lintp.extends,
                        "custom_matchers": matcher_names,
                        "global_rules": config.raw.lintp.config.global_rules.len(),
                        "path_scopes": scope_names,
                        "ignore_patterns": config.raw.lintp.ignore.len(),
                        "respect_gitignore": config.raw.lintp.respect_gitignore,
                    });
                }
                serde_json::to_writer_pretty(&mut *out, &doc)?;
                writeln!(out)?;
            }
        }
    }
    Ok(if strict_failed {
        CliOutcome::AlreadyReportedError
    } else {
        CliOutcome::Passed
    })
}

fn write_config_summary(out: &mut impl Write, config: &config::ParsedConfig) -> Result<()> {
    let lintp = &config.raw.lintp;
    if !lintp.extends.is_empty() {
        writeln!(
            out,
            "  {} {}",
            "extends:".dimmed(),
            lintp.extends.join(", ")
        )?;
    }

    let mut matchers: Vec<(&str, &str)> = lintp
        .custom_matchers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    matchers.sort_by_key(|(k, _)| *k);

    if !matchers.is_empty() {
        writeln!(
            out,
            "  {} ({}):",
            "custom-matchers".dimmed(),
            matchers.len()
        )?;
        for (name, expr) in matchers {
            writeln!(out, "    {} = {}", name.cyan(), expr.dimmed())?;
        }
    }

    let mut globals: Vec<(&str, &str, config::Severity)> = lintp
        .config
        .global_rules
        .iter()
        .map(|(k, v)| (k.as_str(), v.rule.as_str(), v.severity))
        .collect();
    globals.sort_by_key(|(k, _, _)| *k);
    if !globals.is_empty() {
        writeln!(out, "  {} ({}):", "global rules".dimmed(), globals.len())?;
        for (key, rule, severity) in globals {
            let sev_tag = if severity == config::Severity::Warn {
                format!(" {}", "[warn]".yellow())
            } else {
                String::new()
            };
            writeln!(out, "    {key} -> {rule}{sev_tag}")?;
        }
    }

    let mut scopes: Vec<(&str, usize)> = lintp
        .config
        .path_rules
        .iter()
        .map(|(k, v)| (k.as_str(), v.len()))
        .collect();
    scopes.sort_by_key(|(k, _)| *k);
    if !scopes.is_empty() {
        writeln!(out, "  {} ({}):", "path scopes".dimmed(), scopes.len())?;
        for (scope, count) in scopes {
            writeln!(
                out,
                "    {} ({count} rule{})",
                scope.cyan(),
                if count == 1 { "" } else { "s" }
            )?;
        }
    }

    writeln!(
        out,
        "  {} {} pattern{}, respect-gitignore: {}",
        "ignore:".dimmed(),
        lintp.ignore.len(),
        if lintp.ignore.len() == 1 { "" } else { "s" },
        lintp.respect_gitignore
    )?;
    Ok(())
}

const BASELINE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
struct BaselineEntry {
    path: String,
    rule: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct BaselineFile {
    version: u32,
    entries: Vec<BaselineEntry>,
}

fn baseline_key_path(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    report::display_path(rel)
}

fn write_baseline_file(dest: &Path, root: &Path, results: &[lint::LintResult]) -> Result<usize> {
    let mut entries = BTreeSet::new();
    for result in results {
        if let lint::LintResult::Failure { path, rule, .. } = result {
            entries.insert(BaselineEntry {
                path: baseline_key_path(root, path),
                rule: rule.clone(),
            });
        }
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create baseline directory '{}'", parent.display())
        })?;
    }
    let count = entries.len();
    let doc = BaselineFile {
        version: BASELINE_VERSION,
        entries: entries.into_iter().collect(),
    };
    let mut json = serde_json::to_string_pretty(&doc)?;
    json.push('\n');
    std::fs::write(dest, json)
        .with_context(|| format!("Failed to write baseline file '{}'", dest.display()))?;
    Ok(count)
}

fn load_baseline_file(src: &Path) -> Result<BTreeSet<BaselineEntry>> {
    let raw = std::fs::read_to_string(src)
        .with_context(|| format!("Failed to read baseline file '{}'", src.display()))?;
    let parsed: BaselineFile = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse baseline file '{}'", src.display()))?;
    if parsed.version != BASELINE_VERSION {
        bail!(
            "Unsupported baseline version {} in '{}' (expected {BASELINE_VERSION})",
            parsed.version,
            src.display()
        );
    }
    Ok(parsed
        .entries
        .into_iter()
        .map(|entry| BaselineEntry {
            path: report::display_path(Path::new(&entry.path)),
            rule: entry.rule,
        })
        .collect())
}

fn apply_baseline(
    results: Vec<lint::LintResult>,
    root: &Path,
    baseline: &BTreeSet<BaselineEntry>,
    compute_stale: bool,
) -> (Vec<lint::LintResult>, BaselineSummary) {
    let mut filtered = Vec::with_capacity(results.len());
    let mut matched = HashSet::new();
    let mut baselined = 0usize;

    for result in results {
        if let lint::LintResult::Failure { path, rule, .. } = &result {
            let key = BaselineEntry {
                path: baseline_key_path(root, path),
                rule: rule.clone(),
            };
            if baseline.contains(&key) {
                matched.insert(key);
                baselined += 1;
                continue;
            }
        }
        filtered.push(result);
    }

    let stale = compute_stale.then(|| baseline.len().saturating_sub(matched.len()));
    (filtered, BaselineSummary { baselined, stale })
}

fn read_paths_from_reader(mut reader: impl Read, nul_delimited: bool) -> Result<Vec<PathBuf>> {
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .context("Failed to read paths from stdin")?;
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    if nul_delimited {
        for chunk in buf.split(|&b| b == 0) {
            if chunk.is_empty() {
                continue;
            }
            let s = String::from_utf8_lossy(chunk);
            let trimmed = s.as_ref();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                paths.push(PathBuf::from(trimmed));
            }
        }
    } else {
        let text = String::from_utf8_lossy(&buf);
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                paths.push(PathBuf::from(trimmed));
            }
        }
    }
    Ok(paths)
}

#[allow(clippy::struct_excessive_bools)]
struct WatchOptions {
    config_path: PathBuf,
    root: PathBuf,
    targets: Vec<PathBuf>,
    format: Format,
    verbose: bool,
    max_errors: Option<usize>,
    deny_warnings: bool,
    stats: bool,
    quiet: bool,
    respect_gitignore: bool,
    extra_ignore: Vec<String>,
    baseline: Option<BTreeSet<BaselineEntry>>,
    compute_stale: bool,
    interval: Duration,
    max_reloads: Option<usize>,
}

fn collect_config_stamps(paths: &[PathBuf]) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut stamps: Vec<(PathBuf, Option<Vec<u8>>)> = paths
        .iter()
        .map(|p| (p.clone(), std::fs::read(p).ok()))
        .collect();
    stamps.sort_by(|a, b| a.0.cmp(&b.0));
    stamps
}

fn execute_watch_pass(
    opts: &WatchOptions,
    cfg: &config::ParsedConfig,
    out: &mut impl Write,
) -> Result<bool> {
    let started = Instant::now();
    let (raw_results, stats) = lint::run_lint_with_stats(
        &opts.root,
        &opts.targets,
        cfg,
        &lint::LintOptions {
            respect_gitignore: opts.respect_gitignore,
            recurse_dirs: true,
            verbose: false,
            extra_ignore: opts.extra_ignore.clone(),
        },
    )?;
    let elapsed = started.elapsed();

    let (results, baseline_summary) = match opts.baseline.as_ref() {
        Some(base) => {
            let (filtered, summary) =
                apply_baseline(raw_results, &opts.root, base, opts.compute_stale);
            (filtered, Some(summary))
        }
        None => (raw_results, None),
    };

    let passed = if opts.quiet {
        !results.iter().any(|r| r.is_blocking(opts.deny_warnings))
    } else {
        report::write_report(
            out,
            &results,
            opts.format,
            ReportOptions {
                verbose: opts.verbose,
                max_errors: opts.max_errors,
                elapsed: Some(elapsed),
                deny_warnings: opts.deny_warnings,
                baseline: baseline_summary,
                stats: opts.stats.then_some(&stats),
            },
        )?
    };
    out.flush()?;
    Ok(passed)
}

fn watched_config_paths(config_path: &Path, cfg: Option<&config::ParsedConfig>) -> Vec<PathBuf> {
    let mut paths = vec![config_path.to_path_buf()];
    if let Some(parsed) = cfg {
        for p in &parsed.loaded_files {
            if !paths.contains(p) {
                paths.push(p.clone());
            }
        }
    }
    paths
}

fn run_watch_loop(
    opts: &WatchOptions,
    initial_config: Option<config::ParsedConfig>,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> Result<bool> {
    let interval = opts.interval;
    run_watch_with_hook(opts, initial_config, out, err_out, |_| {
        std::thread::sleep(interval);
    })
}

fn run_watch_with_hook<F>(
    opts: &WatchOptions,
    initial_config: Option<config::ParsedConfig>,
    out: &mut impl Write,
    err_out: &mut impl Write,
    mut wait_step: F,
) -> Result<bool>
where
    F: FnMut(usize),
{
    let mut current_config = match initial_config {
        Some(cfg) => Some(cfg),
        None => Some(config::load_config(&opts.config_path)?),
    };
    let mut config_files = watched_config_paths(&opts.config_path, current_config.as_ref());
    let mut last_config_stamps = collect_config_stamps(&config_files);
    let mut last_entries = current_config.as_ref().map_or_else(Vec::new, |cfg| {
        lint::collect_watched_entries_with_ignores(
            &opts.root,
            &opts.targets,
            cfg,
            opts.respect_gitignore,
            &opts.extra_ignore,
        )
    });

    let mut last_passed = match current_config.as_ref() {
        Some(cfg) => execute_watch_pass(opts, cfg, out)?,
        None => false,
    };

    if !opts.quiet && opts.format == Format::Human {
        writeln!(
            out,
            "{}",
            format!(
                "Watching for changes every {}ms (Ctrl-C to stop)…",
                opts.interval.as_millis()
            )
            .dimmed()
        )?;
        out.flush()?;
    }

    let mut reloads = 0usize;
    let mut ticks = 0usize;
    loop {
        if opts.max_reloads.is_some_and(|limit| reloads >= limit) {
            return Ok(last_passed);
        }
        wait_step(ticks);
        ticks += 1;

        let next_config_stamps = collect_config_stamps(&config_files);
        if next_config_stamps != last_config_stamps {
            last_config_stamps = next_config_stamps;
            match config::load_config(&opts.config_path) {
                Ok(cfg) => {
                    config_files = watched_config_paths(&opts.config_path, Some(&cfg));
                    last_config_stamps = collect_config_stamps(&config_files);
                    last_entries = lint::collect_watched_entries_with_ignores(
                        &opts.root,
                        &opts.targets,
                        &cfg,
                        opts.respect_gitignore,
                        &opts.extra_ignore,
                    );
                    if !opts.quiet && opts.format == Format::Human {
                        writeln!(out, "\n{}", "— Config reloaded —".dimmed())?;
                    }
                    last_passed = execute_watch_pass(opts, &cfg, out)?;
                    current_config = Some(cfg);
                }
                Err(err) => {
                    current_config = None;
                    last_passed = false;
                    if !opts.quiet {
                        writeln!(err_out, "{} {err}", "error:".red().bold())?;
                        err_out.flush()?;
                    }
                }
            }
            reloads += 1;
            continue;
        }

        if let Some(cfg) = current_config.as_ref() {
            let next_entries = lint::collect_watched_entries_with_ignores(
                &opts.root,
                &opts.targets,
                cfg,
                opts.respect_gitignore,
                &opts.extra_ignore,
            );
            if next_entries != last_entries {
                last_entries = next_entries;
                if !opts.quiet && opts.format == Format::Human {
                    writeln!(out, "\n{}", "— Change detected —".dimmed())?;
                }
                last_passed = execute_watch_pass(opts, cfg, out)?;
                reloads += 1;
            }
        }
    }
}

fn print_error(err: &anyhow::Error) {
    let msg = format!("{err:#}").replace(": \n", ":\n");
    match msg.split_once("\nhint: ") {
        Some((head, hint)) => {
            eprintln!("{} {head}", "error:".red().bold());
            eprintln!("{} {hint}", "hint:".cyan().bold());
        }
        None => eprintln!("{} {msg}", "error:".red().bold()),
    }
}

fn main() {
    match run() {
        Ok(CliOutcome::Passed) => {}
        Ok(CliOutcome::LintFailed) => std::process::exit(1),
        Ok(CliOutcome::AlreadyReportedError) => std::process::exit(2),
        Err(err) => {
            print_error(&err);
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{read_paths_from_reader, run_watch_with_hook, WatchOptions};
    use crate::report::Format;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn read_paths_from_reader_handles_newlines_crlf_and_nul_bytes() {
        let lines =
            read_paths_from_reader(&b"src/a.ts\r\n\n  src/b.ts  \nsrc/a.ts\n"[..], false).unwrap();
        assert_eq!(
            lines,
            vec![PathBuf::from("src/a.ts"), PathBuf::from("src/b.ts")]
        );

        let nul = read_paths_from_reader(
            &b"src/a.ts\0\0src/dir with spaces/b.ts\0src/a.ts\0"[..],
            true,
        )
        .unwrap();
        assert_eq!(
            nul,
            vec![
                PathBuf::from("src/a.ts"),
                PathBuf::from("src/dir with spaces/b.ts")
            ]
        );
    }

    #[test]
    fn watch_loop_detects_new_file_and_recovers_from_invalid_config() {
        colored::control::set_override(false);
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        let cfg_path = root.join("lintp.yml");
        fs::write(
            &cfg_path,
            "lintp:\n  config:\n    .ts: \"kebab-case\"\n  ignore:\n    - \"lintp.yml\"\n",
        )
        .unwrap();
        fs::write(root.join("good-file.ts"), "").unwrap();

        let bad_file = root.join("BadFile.ts");
        let cfg_clone = cfg_path.clone();

        let mut out = Vec::new();
        let mut err_out = Vec::new();
        let passed = run_watch_with_hook(
            &WatchOptions {
                config_path: cfg_path,
                root: root.clone(),
                targets: vec![root],
                format: Format::Human,
                verbose: false,
                max_errors: None,
                deny_warnings: false,
                stats: false,
                quiet: false,
                respect_gitignore: false,
                extra_ignore: Vec::new(),
                baseline: None,
                compute_stale: true,
                interval: Duration::from_millis(300),
                max_reloads: Some(3),
            },
            None,
            &mut out,
            &mut err_out,
            |tick| match tick {
                0 => fs::write(&bad_file, "").unwrap(),
                1 => fs::write(&cfg_clone, "lintp:\n  config: [invalid\n").unwrap(),
                2 => {} // unchanged invalid config should not re-trigger or spam
                _ => fs::write(
                    &cfg_clone,
                    "lintp:\n  config:\n    .ts: \"pascal-case || kebab-case\"\n  ignore:\n    - \"lintp.yml\"\n",
                )
                .unwrap(),
            },
        )
        .unwrap();

        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err_out).unwrap();
        assert!(
            passed,
            "expected final reload to pass; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(stdout.contains("Watching for changes"), "stdout:\n{stdout}");
        assert!(stdout.contains("Change detected"), "stdout:\n{stdout}");
        assert!(stdout.contains("BadFile.ts"), "stdout:\n{stdout}");
        assert_eq!(
            stderr.matches("error:").count(),
            1,
            "expected exactly one invalid-config error (no spam on idle tick); stderr:\n{stderr}"
        );
        assert!(stdout.contains("Config reloaded"), "stdout:\n{stdout}");
    }
}
