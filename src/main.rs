//! The `lintp` command-line entry point: resolves the config file, runs the
//! lint, prints the results, and sets the exit code.

use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use std::io::Write;
use std::path::{Path, PathBuf};

use lintp::{config, lint};

mod report;
use report::Format;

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

#[derive(Parser)]
#[allow(clippy::struct_excessive_bools)]
#[command(
    author,
    version,
    about = "File system linter with DSL",
    after_help = "Docs: https://narehart.github.io/lintp/"
)]
struct Cli {
    /// Path to the lintp.yml config file
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Files or directories to lint (defaults to '.')
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Show passing files as well as failures
    #[arg(short, long)]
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

    /// Validate the config file (including warnings) and exit without walking
    #[arg(long)]
    check_config: bool,

    /// Explain which scope, rule, and variables apply to a single path
    #[arg(long, value_name = "PATH")]
    explain: Option<PathBuf>,

    /// Generate a starter lintp.yml in the target directory
    #[arg(long)]
    init: bool,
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

/// Build a starter `lintp.yml` tailored to the project files present in `dir`.
fn generate_starter_config(dir: &Path) -> String {
    let mut rules = Vec::new();
    if dir.join("Cargo.toml").is_file() {
        rules.push("    .rs: \"snake-case\"");
    }
    if dir.join("tsconfig.json").is_file() {
        rules.push("    .ts: \"kebab-case\"");
        rules.push("    .tsx: \"pascal-case\"");
    } else if dir.join("package.json").is_file() {
        rules.push("    .js: \"kebab-case\"");
        rules.push("    .jsx: \"pascal-case\"");
    }
    if dir.join("pyproject.toml").is_file() {
        rules.push("    .py: \"snake-case\"");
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

    format!(
        "# yaml-language-server: $schema=https://narehart.github.io/lintp/lintp.schema.json\n\
         lintp:\n\
         \x20\x20# Built-in matchers available without configuration:\n\
         \x20\x20# kebab-case, snake-case, camel-case, pascal-case, screaming-snake-case\n\
         \x20\x20config:\n\
         {rules_block}\n\
         {respect_gitignore}\
         \x20\x20ignore:\n\
         {ignore_block}\n"
    )
}

fn run_init(target_dir: &Path, out: &mut impl Write, quiet: bool) -> Result<()> {
    for existing in CONFIG_FILENAMES {
        let candidate = target_dir.join(existing);
        if candidate.exists() {
            bail!(
                "Config file already exists at {}. Remove it first if you want to regenerate.",
                candidate.display()
            );
        }
    }

    let dest = target_dir.join("lintp.yml");
    std::fs::write(&dest, generate_starter_config(target_dir))?;
    if !quiet {
        writeln!(out, "Created {}", dest.display())?;
    }
    Ok(())
}

fn run() -> Result<bool> {
    let cli = Cli::parse();

    match cli.color {
        ColorMode::Always => colored::control::set_override(true),
        ColorMode::Never => colored::control::set_override(false),
        ColorMode::Auto => {}
    }

    let targets = if cli.paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        cli.paths
    };

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if cli.init {
        run_init(&targets[0], &mut out, cli.quiet)?;
        return Ok(true);
    }

    let (config_path, auto_discovered) = resolve_config_path(cli.config, &targets[0])?;
    let config = config::load_config(&config_path)?;
    let root = determine_root(&config_path, auto_discovered, &targets);

    if cli.check_config {
        let warnings = config::lint_config(&config);
        if !cli.quiet {
            match cli.format {
                Format::Human | Format::Github => {
                    writeln!(out, "Config is valid: {}", config_path.display())?;
                    for warning in &warnings {
                        eprintln!("{} {warning}", "warning:".yellow());
                    }
                }
                Format::Json => {
                    let doc = serde_json::json!({
                        "valid": true,
                        "config": lintp::util::forward_slashes(&config_path.display().to_string()),
                        "warnings": warnings,
                    });
                    serde_json::to_writer_pretty(&mut out, &doc)?;
                    writeln!(out)?;
                }
            }
        }
        return Ok(true);
    }

    if let Some(target) = cli.explain {
        let explanation = lint::explain_path(&root, &target, &config)?;
        if cli.quiet {
            return Ok(!matches!(
                explanation.result,
                Some(lint::LintResult::Failure { .. })
            ));
        }
        return report::write_explanation(&mut out, &explanation, cli.format);
    }

    let results = lint::run_lint_paths(&root, &targets, &config, cli.respect_gitignore)?;

    if cli.quiet {
        return Ok(!results
            .iter()
            .any(|r| matches!(r, lint::LintResult::Failure { .. })));
    }

    report::write_report(&mut out, &results, cli.format, cli.verbose)
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(err) => {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    }
}
