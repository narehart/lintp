//! The `lintp` command-line entry point: resolves the config file, runs the
//! lint, prints the results, and sets the exit code.

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser};
use clap_complete::Shell;
use colored::Colorize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use lintp::{config, lint};

mod report;
use report::{Format, ReportOptions};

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
  lintp                       Lint the current directory
  lintp src/ tests/           Lint specific files or directories
  lintp --staged              Lint only files staged in git
  lintp --diff origin/main    Lint files changed since origin/main
  lintp --init                Generate a starter lintp.yml
  lintp --explain src/main.rs Show which rule applies to a path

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

    /// Show passing files and elapsed timing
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

    /// Also ignore paths matched by `.gitignore` in the project root
    #[arg(long)]
    respect_gitignore: bool,

    /// Cap the number of failure lines printed in human output
    #[arg(long, value_name = "N")]
    max_errors: Option<usize>,

    /// Lint only files currently staged in git
    #[arg(long, conflicts_with_all = ["diff", "init", "check_config", "explain", "completions"])]
    staged: bool,

    /// Lint only files changed since a git ref (e.g. origin/main or HEAD~1)
    #[arg(long, value_name = "REF", conflicts_with_all = ["staged", "init", "check_config", "explain", "completions"])]
    diff: Option<String>,

    /// Validate the config file (including warnings) and exit without walking
    #[arg(long, conflicts_with_all = ["init", "explain", "completions"])]
    check_config: bool,

    /// Treat warnings from `--check-config` as errors (exit code 2)
    #[arg(long, requires = "check_config")]
    strict: bool,

    /// Explain which scope, rule, and variables apply to a single path
    #[arg(long, value_name = "PATH", conflicts_with_all = ["init", "check_config", "completions"])]
    explain: Option<PathBuf>,

    /// Generate a starter lintp.yml (or `--config` path) in the target directory
    #[arg(long, conflicts_with_all = ["check_config", "explain", "completions"])]
    init: bool,

    /// Print shell completion script to stdout and exit
    #[arg(long, value_name = "SHELL", conflicts_with_all = ["init", "check_config", "explain"])]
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

/// Build a starter `lintp.yml` tailored to the project files present in `dir`,
/// returning the generated YAML and a list of detected project traits.
fn generate_starter_config(dir: &Path) -> (String, Vec<&'static str>) {
    let mut rules = Vec::new();
    let mut detected = Vec::new();
    if dir.join("Cargo.toml").is_file() {
        rules.push("    .rs: \"snake-case\"");
        detected.push("Rust");
    }
    if dir.join("tsconfig.json").is_file() {
        rules.push("    .ts: \"kebab-case\"");
        rules.push("    .tsx: \"pascal-case\"");
        detected.push("TypeScript");
    } else if dir.join("package.json").is_file() {
        rules.push("    .js: \"kebab-case\"");
        rules.push("    .jsx: \"pascal-case\"");
        detected.push("JavaScript");
    }
    if dir.join("pyproject.toml").is_file() {
        rules.push("    .py: \"snake-case\"");
        detected.push("Python");
    }
    if dir.join("go.mod").is_file() {
        rules.push("    .go: \"snake-case\"");
        detected.push("Go");
    }
    if dir.join("pom.xml").is_file()
        || dir.join("build.gradle").is_file()
        || dir.join("build.gradle.kts").is_file()
    {
        rules.push("    .java: \"pascal-case\"");
        detected.push("Java");
    }
    if rules.is_empty() {
        rules.push("    .js: \"kebab-case\"");
        rules.push("    .ts: \"kebab-case\"");
    }
    rules.push("    .dir: \"kebab-case\"");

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
        detected.push(".gitignore");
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

/// Collect existing added/copied/modified/renamed files from `git diff` so
/// `--staged` and `--diff <REF>` lint only changed paths.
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
    let git_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());

    let mut diff_cmd = Command::new("git");
    diff_cmd
        .arg("-C")
        .arg(root)
        .args(["diff", "--name-only", "--diff-filter=ACMR"]);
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

    let cwd = std::env::current_dir().ok();
    let mut paths = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let abs = git_root.join(trimmed);
        if !abs.exists() {
            continue;
        }
        let shown = cwd
            .as_deref()
            .and_then(|c| abs.strip_prefix(c).ok().map(Path::to_path_buf))
            .unwrap_or(abs);
        paths.push(shown);
    }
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

    if cli.init {
        run_init(&targets[0], cli.config.as_deref(), &mut out, cli.quiet)?;
        return Ok(CliOutcome::Passed);
    }

    if cli.check_config {
        return run_check_config(
            cli.config,
            cli.format,
            cli.quiet,
            cli.strict,
            &targets[0],
            &mut out,
        );
    }

    let (config_path, auto_discovered) = resolve_config_path(cli.config, &targets[0])?;
    let config = config::load_config(&config_path)?;
    let root = determine_root(&config_path, auto_discovered, &targets);

    if let Some(target) = cli.explain {
        let explanation =
            lint::explain_path_with_gitignore(&root, &target, &config, cli.respect_gitignore)?;
        let passed = if cli.quiet {
            !matches!(explanation.result, Some(lint::LintResult::Failure { .. }))
        } else {
            report::write_explanation(&mut out, &explanation, cli.format)?
        };
        return Ok(if passed {
            CliOutcome::Passed
        } else {
            CliOutcome::LintFailed
        });
    }

    let lint_targets = if cli.staged || cli.diff.is_some() {
        let changed = resolve_git_targets(&root, cli.staged, cli.diff.as_deref())?;
        if changed.is_empty() {
            if !cli.quiet {
                match cli.format {
                    Format::Human => writeln!(out, "{}", "✓ 0 changed files".green())?,
                    Format::Json => {
                        report::write_report(
                            &mut out,
                            &[],
                            Format::Json,
                            ReportOptions::default(),
                        )?;
                    }
                    Format::Github => {}
                }
            }
            return Ok(CliOutcome::Passed);
        }
        changed
    } else {
        for target in &targets {
            if !target.exists() {
                bail!("Path not found: {}", target.display());
            }
        }
        targets
    };

    let started = Instant::now();
    let results = lint::run_lint_paths(&root, &lint_targets, &config, cli.respect_gitignore)?;
    let elapsed = started.elapsed();

    let passed = if cli.quiet {
        !results
            .iter()
            .any(|r| matches!(r, lint::LintResult::Failure { .. }))
    } else {
        report::write_report(
            &mut out,
            &results,
            cli.format,
            ReportOptions {
                verbose: cli.verbose,
                max_errors: cli.max_errors,
                elapsed: Some(elapsed),
            },
        )?
    };

    Ok(if passed {
        CliOutcome::Passed
    } else {
        CliOutcome::LintFailed
    })
}

fn run_check_config(
    explicit_config: Option<PathBuf>,
    format: Format,
    quiet: bool,
    strict: bool,
    first_target: &Path,
    out: &mut impl Write,
) -> Result<CliOutcome> {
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
            if !quiet && format == Format::Json {
                let doc = serde_json::json!({
                    "valid": false,
                    "config": maybe_path.as_deref().map(display_rel_to_cwd),
                    "error": format!("{err:#}").replace(": \n", ":\n"),
                });
                serde_json::to_writer_pretty(&mut *out, &doc)?;
                writeln!(out)?;
                return Ok(CliOutcome::AlreadyReportedError);
            }
            return Err(err);
        }
    };

    let root = determine_root(&config_path, auto_discovered, &[first_target.to_path_buf()]);
    let warnings = config::lint_config_in_dir(&config, &root);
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
            Format::Json => {
                let doc = serde_json::json!({
                    "valid": !strict_failed,
                    "config": shown,
                    "warnings": warnings,
                });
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
