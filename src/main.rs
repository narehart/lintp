//! The `lintp` command-line entry point: resolves the config file, runs the
//! lint, prints the results, and sets the exit code.

use anyhow::{bail, Result};
use clap::Parser;
use std::io::Write;
use std::path::{Path, PathBuf};

use lintp::{config, lint};

mod report;
use report::Format;

#[derive(Parser)]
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

    /// Directory (or single file) to lint
    #[arg(value_name = "DIR", default_value = ".")]
    dir: PathBuf,

    /// Show passing files as well as failures
    #[arg(short, long)]
    verbose: bool,

    /// Output format
    #[arg(long, value_enum, default_value = "human")]
    format: Format,

    /// Validate the config file and exit without walking the filesystem
    #[arg(long)]
    check_config: bool,

    /// Explain which scope, rule, and variables apply to a single path
    #[arg(long, value_name = "PATH")]
    explain: Option<PathBuf>,
}

/// Locate `lintp.yml` when `--config` is not explicitly given:
/// 1. Check `<dir>/lintp.yml` (or its parent if `<dir>` is a file), walking
///    upward to the nearest `.git` boundary.
/// 2. Fall back to `./lintp.yml` in the current working directory.
fn resolve_config_path(explicit: Option<PathBuf>, dir: &Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }

    let start = if dir.is_file() {
        dir.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    } else {
        dir
    };

    if let Some(found) = find_config_in_ancestors(start) {
        return Ok(found);
    }

    let cwd_default = PathBuf::from("lintp.yml");
    if cwd_default.exists() {
        return Ok(cwd_default);
    }

    bail!(
        "No config file found. Use --config to specify a config file path or create lintp.yml in the project root."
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
        let candidate = dir.join("lintp.yml");
        if candidate.is_file() {
            return Some(candidate);
        }
        // Stop at the repository root so we never silently inherit an unrelated
        // lintp.yml from a parent directory outside this project.
        if dir.join(".git").exists() {
            break;
        }
    }

    None
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = resolve_config_path(cli.config, &cli.dir)?;
    let config = config::load_config(&config_path)?;

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if cli.check_config {
        match cli.format {
            Format::Human => writeln!(out, "Config is valid: {}", config_path.display())?,
            Format::Json => {
                let doc = serde_json::json!({
                    "valid": true,
                    "config": lintp::util::forward_slashes(&config_path.display().to_string()),
                });
                serde_json::to_writer_pretty(&mut out, &doc)?;
                writeln!(out)?;
            }
        }
        return Ok(());
    }

    if let Some(target) = cli.explain {
        let explanation = lint::explain_path(&cli.dir, &target, &config)?;
        let success = report::write_explanation(&mut out, &explanation, cli.format)?;
        if !success {
            std::process::exit(1);
        }
        return Ok(());
    }

    // Not cli.verbose: run_lint's own verbose flag prints "Checking: <path>"
    // to stdout, which would sit in front of the JSON document and break any
    // consumer parsing it. Verbosity is a reporting concern, and the ✓ lines
    // below already say every path that was checked.
    let results = lint::run_lint(&cli.dir, &config, false)?;

    // Locked once rather than per line: a large --verbose run is thousands of
    // writes, and stdout's lock is re-acquired on every one otherwise.
    let success = report::write_report(&mut out, &results, cli.format, cli.verbose)?;

    if !success {
        std::process::exit(1);
    }

    Ok(())
}
