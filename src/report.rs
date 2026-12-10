//! Rendering lint results for the CLI.
//!
//! Kept out of the library on purpose: [`LintResult`] is the stable thing a
//! library consumer matches on, while the shapes below are this binary's
//! output contract and are free to change with the CLI.

use anyhow::Result;
use colored::Colorize;
use lintp::lint::{FixReport, FixStatus, LintResult, PathExplanation};
use lintp::util::forward_slashes;
use serde::Serialize;
use std::io::Write;
use std::time::Duration;

/// Options controlling how [`write_report`] renders results.
#[derive(Copy, Clone, Debug, Default)]
pub struct ReportOptions {
    /// Include passing paths alongside failures and append elapsed timing.
    pub verbose: bool,
    /// Cap the number of failures printed in human output (still counts all).
    pub max_errors: Option<usize>,
    /// Elapsed wall-clock time of the lint run, displayed when `verbose` is true.
    pub elapsed: Option<Duration>,
}

/// How results are rendered.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// Colored, one line per reported path, for reading in a terminal
    Human,
    /// A single JSON object, for CI annotations and editor integrations
    Json,
    /// GitHub Actions workflow commands (`::error file=...::...`) for PR diffs
    Github,
}

/// The whole run, whatever `--verbose` chose to list.
#[derive(Serialize)]
struct JsonReport<'a> {
    summary: Summary,
    results: Vec<JsonResult<'a>>,
}

/// Counts for the entire run, not just the reported subset.
#[derive(Serialize)]
struct Summary {
    checked: usize,
    passed: usize,
    failed: usize,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum JsonResult<'a> {
    Success {
        path: String,
    },
    Failure {
        path: String,
        rule: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        suggestion: Option<&'a str>,
        message: &'a str,
    },
}

impl<'a> From<&'a LintResult> for JsonResult<'a> {
    fn from(result: &'a LintResult) -> Self {
        // Paths are forward-slashed so a consumer parsing this on Windows
        // sees the separators the DSL and the docs use.
        let slashed = |path: &std::path::Path| forward_slashes(&path.display().to_string());

        match result {
            LintResult::Success(path) => Self::Success {
                path: slashed(path),
            },
            LintResult::Failure {
                path,
                rule,
                scope,
                suggestion,
                message,
            } => Self::Failure {
                path: slashed(path),
                rule,
                scope: scope.as_deref(),
                suggestion: suggestion.as_deref(),
                message,
            },
        }
    }
}

/// Write `results` to `out` and report whether the run passed.
///
/// Failures are always reported; passing paths only when `verbose`, so a
/// clean run on a large project prints one line rather than one per file.
///
/// # Errors
///
/// Returns an error if `out` cannot be written to (a closed pipe, say), or if
/// the JSON report fails to serialize.
pub fn write_report<W: Write>(
    out: &mut W,
    results: &[LintResult],
    format: Format,
    opts: ReportOptions,
) -> Result<bool> {
    let failed = results
        .iter()
        .filter(|r| matches!(r, LintResult::Failure { .. }))
        .count();

    // Which paths get listed is one decision, made here, rather than each
    // format re-deriving it and drifting apart.
    let listed: Vec<&LintResult> = results
        .iter()
        .filter(|r| opts.verbose || matches!(r, LintResult::Failure { .. }))
        .collect();

    let counts = Summary {
        checked: results.len(),
        passed: results.len() - failed,
        failed,
    };

    match format {
        Format::Human => {
            let mut shown_failures = 0usize;
            let mut printed_any = false;
            for result in &listed {
                match result {
                    LintResult::Success(path) => {
                        writeln!(out, "{} {}", "✓".green(), display_path(path))?;
                        printed_any = true;
                    }
                    LintResult::Failure {
                        path,
                        rule,
                        message,
                        ..
                    } => {
                        if opts.max_errors.is_some_and(|limit| shown_failures >= limit) {
                            continue;
                        }
                        writeln!(
                            out,
                            "{} {} {}  {}",
                            "✗".red(),
                            display_path(path).cyan(),
                            format!("({rule})").dimmed(),
                            format_failure_message(message),
                        )?;
                        shown_failures += 1;
                        printed_any = true;
                    }
                }
            }
            let omitted = counts.failed.saturating_sub(shown_failures);
            if omitted > 0 {
                writeln!(
                    out,
                    "{}",
                    format!(
                        "… and {omitted} more failure{}",
                        if omitted == 1 { "" } else { "s" }
                    )
                    .dimmed()
                )?;
                printed_any = true;
            }
            if printed_any {
                writeln!(out)?;
            }
            let timing = if opts.verbose {
                opts.elapsed
                    .map(|d| format!(" in {}", format_duration(d)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if counts.checked == 0 {
                writeln!(out, "{}", "⚠ 0 paths checked".yellow())?;
            } else if counts.failed == 0 {
                writeln!(
                    out,
                    "{}",
                    format!("✓ {} checked, 0 failed{timing}", counts.checked).green()
                )?;
            } else {
                writeln!(
                    out,
                    "{}",
                    format!("✗ {} of {} failed{timing}", counts.failed, counts.checked)
                        .red()
                        .bold()
                )?;
            }
        }
        Format::Json => {
            let report = JsonReport {
                summary: counts,
                results: listed.iter().copied().map(JsonResult::from).collect(),
            };

            serde_json::to_writer_pretty(&mut *out, &report)?;
            writeln!(out)?;
        }
        Format::Github => {
            for result in results {
                if let LintResult::Failure {
                    path,
                    rule,
                    message,
                    ..
                } = result
                {
                    write_github_error(out, path, rule, message)?;
                }
            }
        }
    }

    Ok(failed == 0)
}

fn format_duration(d: Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{}ms", d.as_millis())
    }
}

fn display_path(path: &std::path::Path) -> String {
    let raw = forward_slashes(&path.display().to_string());
    raw.strip_prefix("./").unwrap_or(&raw).to_string()
}

/// Highlight `(e.g. ...)` rename hints and dim `(failed: ...)` breakdowns.
fn format_failure_message(message: &str) -> String {
    let (body, suggestion) = match message.rsplit_once(" (e.g. ") {
        Some((head, tail)) => (head, Some(format!(" (e.g. {tail}"))),
        None => (message, None),
    };
    let styled_body = match body.rsplit_once(" (failed: ") {
        Some((head, tail)) => format!("{head}{}", format!(" (failed: {tail}").dimmed()),
        None => body.to_string(),
    };
    match suggestion {
        Some(sugg) => format!("{styled_body}{}", sugg.green()),
        None => styled_body,
    }
}

fn write_github_error<W: Write>(
    out: &mut W,
    path: &std::path::Path,
    rule: &str,
    message: &str,
) -> Result<()> {
    let file = display_path(path);
    let title = escape_github_value(&format!("lintp ({rule})"));
    let body = escape_github_value(message);
    writeln!(out, "::error file={file},title={title}::{body}")?;
    Ok(())
}

pub fn escape_github_value(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

#[derive(Serialize)]
struct JsonMatcherTrace<'a> {
    name: &'a str,
    expr: &'a str,
    matched: bool,
}

#[derive(Serialize)]
struct JsonExplanation<'a> {
    path: String,
    exists: bool,
    is_dir: bool,
    ignored_by: Option<&'a str>,
    matched_scope: Option<&'a str>,
    rule_key: Option<&'a str>,
    rule: Option<&'a str>,
    variables: Vec<(&'static str, &'a str)>,
    matchers: Vec<JsonMatcherTrace<'a>>,
    suggestion: Option<&'a str>,
    result: Option<JsonResult<'a>>,
}

impl<'a> From<&'a PathExplanation> for JsonExplanation<'a> {
    fn from(explanation: &'a PathExplanation) -> Self {
        Self {
            path: forward_slashes(&explanation.path.display().to_string()),
            exists: explanation.exists,
            is_dir: explanation.is_dir,
            ignored_by: explanation.ignored_by.as_deref(),
            matched_scope: explanation.matched_scope.as_deref(),
            rule_key: explanation.rule_key.as_deref(),
            rule: explanation.rule_expr.as_deref(),
            variables: explanation
                .variables
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect(),
            matchers: explanation
                .matcher_traces
                .iter()
                .map(|m| JsonMatcherTrace {
                    name: &m.name,
                    expr: &m.expr,
                    matched: m.matched,
                })
                .collect(),
            suggestion: explanation.suggestion.as_deref(),
            result: explanation.result.as_ref().map(JsonResult::from),
        }
    }
}

/// Render one or more [`PathExplanation`]s for `lintp --explain <PATH>...` and
/// return whether every explained path passed (or was ignored).
///
/// A single path renders identically to [`write_explanation`] (a single JSON
/// object in `--format json`); multiple paths render as a JSON array in JSON
/// mode or separated blocks in human mode.
pub fn write_explanations<W: Write>(
    out: &mut W,
    explanations: &[PathExplanation],
    format: Format,
) -> Result<bool> {
    if explanations.len() == 1 {
        return write_explanation(out, &explanations[0], format);
    }

    let all_passed = explanations
        .iter()
        .all(|e| !matches!(e.result, Some(LintResult::Failure { .. })));

    if format == Format::Json {
        let docs: Vec<JsonExplanation<'_>> =
            explanations.iter().map(JsonExplanation::from).collect();
        serde_json::to_writer_pretty(&mut *out, &docs)?;
        writeln!(out)?;
        return Ok(all_passed);
    }

    for (idx, explanation) in explanations.iter().enumerate() {
        if idx > 0 && format == Format::Human {
            writeln!(out)?;
        }
        write_explanation(out, explanation, format)?;
    }
    Ok(all_passed)
}

/// Render a [`PathExplanation`] for `lintp --explain <PATH>` and return whether
/// the path passed (or was ignored).
///
/// # Errors
///
/// Returns an error if `out` cannot be written to or if JSON serialization fails.
pub fn write_explanation<W: Write>(
    out: &mut W,
    explanation: &PathExplanation,
    format: Format,
) -> Result<bool> {
    let passed = !matches!(explanation.result, Some(LintResult::Failure { .. }));

    if format == Format::Json {
        let doc = JsonExplanation::from(explanation);
        serde_json::to_writer_pretty(&mut *out, &doc)?;
        writeln!(out)?;
        return Ok(passed);
    }

    if format == Format::Github {
        if let Some(LintResult::Failure {
            path,
            rule,
            message,
            ..
        }) = &explanation.result
        {
            write_github_error(out, path, rule, message)?;
        }
        return Ok(passed);
    }

    let kind = match (explanation.is_dir, explanation.exists) {
        (true, true) => "directory",
        (false, true) => "file",
        (true, false) => "directory, does not exist",
        (false, false) => "file, does not exist",
    };
    let path_str = display_path(&explanation.path);
    let kind_label = if explanation.exists {
        format!("({kind})").dimmed()
    } else {
        format!("({kind})").yellow()
    };

    if let Some(pattern) = &explanation.ignored_by {
        writeln!(
            out,
            "{}  {} {kind_label}",
            "⊘ ignored".yellow(),
            path_str.cyan(),
        )?;
        writeln!(
            out,
            "  {} matched ignore pattern '{pattern}'",
            "reason:".dimmed()
        )?;
        return Ok(true);
    }

    match &explanation.result {
        Some(LintResult::Success(_)) | None => {
            writeln!(
                out,
                "{}  {} {kind_label}",
                "✓ pass".green(),
                path_str.cyan()
            )?;
        }
        Some(LintResult::Failure { .. }) => {
            writeln!(
                out,
                "{}  {} {kind_label}",
                "✗ fail".red().bold(),
                path_str.cyan()
            )?;
        }
    }

    writeln!(
        out,
        "  {} {}",
        "scope: ".dimmed(),
        explanation.matched_scope.as_deref().unwrap_or("<global>")
    )?;
    if let (Some(key), Some(expr)) = (&explanation.rule_key, &explanation.rule_expr) {
        writeln!(out, "  {} {key} -> {expr}", "rule:  ".dimmed())?;
    } else {
        writeln!(out, "  {} <none>", "rule:  ".dimmed())?;
    }
    if let Some(LintResult::Failure { message, .. }) = &explanation.result {
        writeln!(
            out,
            "  {} {}",
            "reason:".dimmed(),
            format_failure_message(message)
        )?;
    }

    if !explanation.matcher_traces.is_empty() {
        writeln!(out, "  {}", "matchers:".dimmed())?;
        let width = explanation
            .matcher_traces
            .iter()
            .map(|m| m.name.len())
            .max()
            .unwrap_or(0);
        for trace in &explanation.matcher_traces {
            let status = if trace.matched {
                "true ".green()
            } else {
                "false".yellow()
            };
            writeln!(
                out,
                "    {:<width$} = {}  {}",
                trace.name,
                status,
                format!("({})", trace.expr).dimmed()
            )?;
        }
    }

    let vars = explanation
        .variables
        .iter()
        .map(|(name, value)| format!("${name}=\"{value}\""))
        .collect::<Vec<_>>()
        .join("  ");
    writeln!(out, "  {} {vars}", "vars:  ".dimmed())?;

    Ok(passed)
}

#[derive(Serialize)]
struct JsonFixSummary {
    renamed: usize,
    skipped: usize,
    errors: usize,
    unfixable: usize,
}

#[derive(Serialize)]
struct JsonFixEntry<'a> {
    from: String,
    to: String,
    rule: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

#[derive(Serialize)]
struct JsonFixReport<'a> {
    dry_run: bool,
    summary: JsonFixSummary,
    fixes: Vec<JsonFixEntry<'a>>,
    unfixable: Vec<JsonResult<'a>>,
}

/// Render the result of `--fix` (or `--fix --dry-run`) and return whether the
/// workspace has zero remaining violations.
pub fn write_fix_report<W: Write>(out: &mut W, report: &FixReport, format: Format) -> Result<bool> {
    let renamed = report
        .entries
        .iter()
        .filter(|e| e.status == FixStatus::Renamed)
        .count();
    let skipped = report
        .entries
        .iter()
        .filter(|e| e.status == FixStatus::SkippedCollision)
        .count();
    let errors = report
        .entries
        .iter()
        .filter(|e| matches!(e.status, FixStatus::Error(_)))
        .count();
    let unfixable = report.unfixable.len();
    let remaining = if report.dry_run {
        renamed + skipped + errors + unfixable
    } else {
        skipped + errors + unfixable
    };
    let passed = remaining == 0;

    match format {
        Format::Json => {
            let doc = JsonFixReport {
                dry_run: report.dry_run,
                summary: JsonFixSummary {
                    renamed,
                    skipped,
                    errors,
                    unfixable,
                },
                fixes: report
                    .entries
                    .iter()
                    .map(|e| {
                        let (status, error) = match &e.status {
                            FixStatus::Renamed => {
                                (if report.dry_run { "planned" } else { "renamed" }, None)
                            }
                            FixStatus::SkippedCollision => ("skipped_collision", None),
                            FixStatus::Error(msg) => ("error", Some(msg.as_str())),
                        };
                        JsonFixEntry {
                            from: forward_slashes(&e.from.display().to_string()),
                            to: forward_slashes(&e.to.display().to_string()),
                            rule: &e.rule,
                            status,
                            error,
                        }
                    })
                    .collect(),
                unfixable: report.unfixable.iter().map(JsonResult::from).collect(),
            };
            serde_json::to_writer_pretty(&mut *out, &doc)?;
            writeln!(out)?;
        }
        Format::Github => {
            for entry in &report.entries {
                match &entry.status {
                    FixStatus::Renamed if report.dry_run => {
                        let msg = format!("would rename to {}", display_path(&entry.to));
                        write_github_error(out, &entry.from, &entry.rule, &msg)?;
                    }
                    FixStatus::Renamed => {}
                    FixStatus::SkippedCollision => {
                        let msg = format!(
                            "cannot rename to {} (target already exists)",
                            display_path(&entry.to)
                        );
                        write_github_error(out, &entry.from, &entry.rule, &msg)?;
                    }
                    FixStatus::Error(err) => {
                        let msg = format!("rename failed: {err}");
                        write_github_error(out, &entry.from, &entry.rule, &msg)?;
                    }
                }
            }
            for item in &report.unfixable {
                if let LintResult::Failure {
                    path,
                    rule,
                    message,
                    ..
                } = item
                {
                    write_github_error(out, path, rule, message)?;
                }
            }
        }
        Format::Human => {
            let mut printed_any = false;
            for entry in &report.entries {
                let from = display_path(&entry.from);
                let to = display_path(&entry.to);
                let rule = format!("({})", entry.rule).dimmed();
                match &entry.status {
                    FixStatus::Renamed if report.dry_run => {
                        writeln!(
                            out,
                            "{} {} -> {} {rule}",
                            "~".yellow(),
                            from.cyan(),
                            to.green()
                        )?;
                    }
                    FixStatus::Renamed => {
                        writeln!(
                            out,
                            "{} {} -> {} {rule}",
                            "✓".green(),
                            from.cyan(),
                            to.green()
                        )?;
                    }
                    FixStatus::SkippedCollision => {
                        writeln!(
                            out,
                            "{} {} -> {} {rule}  {}",
                            "⚠".yellow(),
                            from.cyan(),
                            to,
                            "skipped: target already exists".yellow()
                        )?;
                    }
                    FixStatus::Error(err) => {
                        writeln!(
                            out,
                            "{} {} -> {} {rule}  error: {err}",
                            "✗".red(),
                            from.cyan(),
                            to
                        )?;
                    }
                }
                printed_any = true;
            }
            for item in &report.unfixable {
                if let LintResult::Failure {
                    path,
                    rule,
                    message,
                    ..
                } = item
                {
                    writeln!(
                        out,
                        "{} {} {}  {}",
                        "✗".red(),
                        display_path(path).cyan(),
                        format!("({rule})").dimmed(),
                        format_failure_message(message),
                    )?;
                    printed_any = true;
                }
            }
            if printed_any {
                writeln!(out)?;
            }
            if report.entries.is_empty() && unfixable == 0 {
                writeln!(out, "{}", "✓ Nothing to fix".green())?;
            } else if report.dry_run {
                let extra = skipped + errors + unfixable;
                let suffix = if extra > 0 {
                    format!(", {extra} unfixable/skipped")
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "{}",
                    format!(
                        "~ {renamed} rename{} planned (dry run; no files modified{suffix})",
                        if renamed == 1 { "" } else { "s" }
                    )
                    .yellow()
                    .bold()
                )?;
            } else if passed {
                writeln!(
                    out,
                    "{}",
                    format!(
                        "✓ Fixed {renamed} path{}",
                        if renamed == 1 { "" } else { "s" }
                    )
                    .green()
                )?;
            } else {
                writeln!(
                    out,
                    "{}",
                    format!("✗ Fixed {renamed}, {remaining} remaining")
                        .red()
                        .bold()
                )?;
            }
        }
    }

    Ok(passed)
}

#[derive(Serialize)]
struct JsonMatcherInfo<'a> {
    name: &'a str,
    pattern: &'a str,
}

#[derive(Serialize)]
struct JsonMatchersList<'a> {
    builtin_matchers: Vec<JsonMatcherInfo<'a>>,
    custom_matchers: Vec<JsonMatcherInfo<'a>>,
    variables: Vec<String>,
    functions: Vec<&'a str>,
}

/// Render all built-in matchers, optional custom matchers from the loaded
/// config, built-in variables, and built-in DSL functions (`--list-matchers`).
pub fn write_matchers_list<W: Write>(
    out: &mut W,
    builtin_matchers: &[(&str, &str)],
    custom_matchers: &[(&str, &str)],
    variables: &[&str],
    functions: &[&str],
    format: Format,
) -> Result<()> {
    if format == Format::Json {
        let doc = JsonMatchersList {
            builtin_matchers: builtin_matchers
                .iter()
                .map(|(name, pattern)| JsonMatcherInfo { name, pattern })
                .collect(),
            custom_matchers: custom_matchers
                .iter()
                .map(|(name, pattern)| JsonMatcherInfo { name, pattern })
                .collect(),
            variables: variables.iter().map(|v| format!("${v}")).collect(),
            functions: functions.to_vec(),
        };
        serde_json::to_writer_pretty(&mut *out, &doc)?;
        writeln!(out)?;
        return Ok(());
    }

    writeln!(out, "{}", "Built-in matchers:".bold())?;
    let name_width = builtin_matchers
        .iter()
        .map(|(n, _)| n.len())
        .max()
        .unwrap_or(0);
    for (name, pattern) in builtin_matchers {
        writeln!(
            out,
            "  {:<name_width$}  {}",
            name.cyan(),
            format!("/{pattern}/").dimmed()
        )?;
    }

    if !custom_matchers.is_empty() {
        writeln!(out)?;
        writeln!(out, "{}", "Custom matchers (from config):".bold())?;
        let custom_width = custom_matchers
            .iter()
            .map(|(n, _)| n.len())
            .max()
            .unwrap_or(0);
        for (name, expr) in custom_matchers {
            writeln!(out, "  {:<custom_width$}  {}", name.cyan(), expr.dimmed())?;
        }
    }

    writeln!(out)?;
    let vars_joined = variables
        .iter()
        .map(|v| format!("${v}"))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "{} {vars_joined}", "Built-in variables:".bold())?;

    let fns_joined = functions
        .iter()
        .map(|f| format!("{f}()"))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "{} {fns_joined}", "Built-in functions:".bold())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{write_report, Format, ReportOptions};
    use lintp::lint::{LintResult, MatcherTrace};
    use std::path::PathBuf;
    use std::time::Duration;

    fn mixed() -> Vec<LintResult> {
        vec![
            LintResult::Success(PathBuf::from("./src/good-file.js")),
            LintResult::Failure {
                path: PathBuf::from("./src/badFile.js"),
                rule: ".js".to_string(),
                scope: Some("src/*".to_string()),
                suggestion: Some("bad-file.js".to_string()),
                message: "expected kebab-case (e.g. bad-file.js)".to_string(),
            },
        ]
    }

    fn render(format: Format, verbose: bool, results: &[LintResult]) -> (String, bool) {
        render_with(
            format,
            ReportOptions {
                verbose,
                max_errors: None,
                elapsed: None,
            },
            results,
        )
    }

    fn render_with(format: Format, opts: ReportOptions, results: &[LintResult]) -> (String, bool) {
        colored::control::set_override(false);
        let mut out = Vec::new();
        let success = write_report(&mut out, results, format, opts).expect("writing to a Vec");

        (String::from_utf8(out).expect("valid utf8"), success)
    }

    #[test]
    fn max_errors_caps_human_output_and_verbose_shows_timing() {
        let two_fails = vec![
            LintResult::Failure {
                path: PathBuf::from("src/One.js"),
                rule: ".js".to_string(),
                scope: None,
                suggestion: Some("one.js".to_string()),
                message: "expected kebab-case".to_string(),
            },
            LintResult::Failure {
                path: PathBuf::from("src/Two.js"),
                rule: ".js".to_string(),
                scope: None,
                suggestion: Some("two.js".to_string()),
                message: "expected kebab-case".to_string(),
            },
        ];
        let (out, ok) = render_with(
            Format::Human,
            ReportOptions {
                verbose: true,
                max_errors: Some(1),
                elapsed: Some(Duration::from_millis(12)),
            },
            &two_fails,
        );
        assert!(!ok);
        assert!(out.contains("src/One.js"), "got: {out}");
        assert!(!out.contains("src/Two.js"), "got: {out}");
        assert!(out.contains("… and 1 more failure\n"), "got: {out}");
        assert!(out.contains("✗ 2 of 2 failed in 12ms"), "got: {out}");

        let (sec_out, _) = render_with(
            Format::Human,
            ReportOptions {
                verbose: true,
                max_errors: None,
                elapsed: Some(Duration::from_millis(1250)),
            },
            &[LintResult::Success(PathBuf::from("src/ok.js"))],
        );
        assert!(sec_out.contains("in 1.25s"), "got: {sec_out}");
    }

    #[test]
    fn human_output_hides_passing_paths_by_default() {
        let (out, success) = render(Format::Human, false, &mixed());

        assert!(!success);
        assert!(!out.contains("good-file.js"), "got: {out}");
        assert!(
            out.contains("✗ src/badFile.js (.js)  expected kebab-case (e.g. bad-file.js)"),
            "got: {out}"
        );
        assert!(out.contains("✗ 1 of 2 failed"), "got: {out}");
    }

    #[test]
    fn human_output_lists_passing_paths_when_verbose() {
        let (out, _) = render(Format::Human, true, &mixed());

        assert!(out.contains("✓ src/good-file.js"), "got: {out}");
        assert!(out.contains("✗ src/badFile.js"), "got: {out}");
    }

    #[test]
    fn a_clean_run_still_says_so_and_empty_warns() {
        let clean = vec![LintResult::Success(PathBuf::from("./src/good-file.js"))];
        let (out, success) = render(Format::Human, false, &clean);

        assert!(success);
        assert_eq!(out, "✓ 1 checked, 0 failed\n");

        let (empty_out, empty_ok) = render(Format::Human, false, &[]);
        assert!(empty_ok);
        assert_eq!(empty_out, "⚠ 0 paths checked\n");
    }

    #[test]
    fn explanation_renders_human_json_and_github_for_pass_fail_and_ignored() {
        use super::write_explanation;
        use lintp::lint::PathExplanation;

        colored::control::set_override(false);

        let failing = PathExplanation {
            path: PathBuf::from("./src/BadFile.js"),
            exists: false,
            is_dir: false,
            ignored_by: None,
            matched_scope: Some("src/*".to_string()),
            rule_key: Some(".js".to_string()),
            rule_expr: Some("kebab-case".to_string()),
            variables: vec![("NAME", "BadFile.js".to_string())],
            matcher_traces: vec![MatcherTrace {
                name: "in-src".to_string(),
                expr: "contains($PATH, \"/src/\")".to_string(),
                matched: true,
            }],
            suggestion: Some("bad-file.js".to_string()),
            result: Some(LintResult::Failure {
                path: PathBuf::from("./src/BadFile.js"),
                rule: ".js".to_string(),
                scope: Some("src/*".to_string()),
                suggestion: Some("bad-file.js".to_string()),
                message: "expected kebab-case (failed: kebab-case) (e.g. bad-file.js)".to_string(),
            }),
        };

        let mut human_out = Vec::new();
        let ok = write_explanation(&mut human_out, &failing, Format::Human).unwrap();
        assert!(!ok);
        let human = String::from_utf8(human_out).unwrap();
        assert!(
            human.starts_with("✗ fail  src/BadFile.js (file, does not exist)"),
            "got: {human}"
        );
        assert!(human.contains("scope:  src/*"), "got: {human}");
        assert!(human.contains("rule:   .js -> kebab-case"), "got: {human}");
        assert!(human.contains("$NAME=\"BadFile.js\""), "got: {human}");

        let mut gh_out = Vec::new();
        let ok = write_explanation(&mut gh_out, &failing, Format::Github).unwrap();
        assert!(!ok);
        assert!(
            String::from_utf8(gh_out)
                .unwrap()
                .starts_with("::error file=src/BadFile.js,title=lintp (.js)::"),
            "expected github error command"
        );

        let mut json_out = Vec::new();
        let ok = write_explanation(&mut json_out, &failing, Format::Json).unwrap();
        assert!(!ok);
        let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(parsed["exists"], false);
        assert_eq!(parsed["matched_scope"], "src/*");
        assert_eq!(parsed["rule_key"], ".js");
        assert_eq!(parsed["suggestion"], "bad-file.js");
        assert_eq!(parsed["result"]["status"], "failure");

        let ignored = PathExplanation {
            path: PathBuf::from("./node_modules/foo.js"),
            exists: true,
            is_dir: false,
            ignored_by: Some("node_modules".to_string()),
            matched_scope: None,
            rule_key: None,
            rule_expr: None,
            variables: vec![],
            matcher_traces: vec![],
            suggestion: None,
            result: None,
        };
        let mut ign_out = Vec::new();
        let ok = write_explanation(&mut ign_out, &ignored, Format::Human).unwrap();
        assert!(ok);
        assert!(String::from_utf8(ign_out).unwrap().contains("ignored"));
    }

    #[test]
    fn json_reports_failures_and_whole_run_counts() {
        let (out, success) = render(Format::Json, false, &mixed());
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");

        assert!(!success);
        assert_eq!(parsed["summary"]["checked"], 2);
        assert_eq!(parsed["summary"]["passed"], 1);
        assert_eq!(parsed["summary"]["failed"], 1);

        let reported = parsed["results"].as_array().expect("an array");
        assert_eq!(reported.len(), 1, "passing paths are omitted: {out}");
        assert_eq!(reported[0]["status"], "failure");
        assert_eq!(reported[0]["path"], "./src/badFile.js");
        assert_eq!(reported[0]["rule"], ".js");
        assert_eq!(reported[0]["scope"], "src/*");
        assert_eq!(reported[0]["suggestion"], "bad-file.js");
        assert_eq!(
            reported[0]["message"],
            "expected kebab-case (e.g. bad-file.js)"
        );
    }

    #[test]
    fn json_includes_passing_paths_when_verbose() {
        let (out, _) = render(Format::Json, true, &mixed());
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");

        let reported = parsed["results"].as_array().expect("an array");
        assert_eq!(reported.len(), 2);
        assert_eq!(reported[0]["status"], "success");
        assert_eq!(reported[0]["path"], "./src/good-file.js");
        assert!(reported[0].get("rule").is_none(), "got: {out}");
    }

    #[test]
    fn json_paths_use_forward_slashes() {
        let windows_path = vec![LintResult::Failure {
            path: PathBuf::from(r"src\components\badName.tsx"),
            rule: ".tsx".to_string(),
            scope: None,
            suggestion: None,
            message: "nope".to_string(),
        }];
        let (out, _) = render(Format::Json, false, &windows_path);
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");

        assert_eq!(parsed["results"][0]["path"], "src/components/badName.tsx");
        assert!(parsed["results"][0].get("scope").is_none());
        assert!(parsed["results"][0].get("suggestion").is_none());
    }

    #[test]
    fn json_of_a_clean_run_has_an_empty_result_list() {
        let clean = vec![LintResult::Success(PathBuf::from("./src/good-file.js"))];
        let (out, success) = render(Format::Json, false, &clean);
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");

        assert!(success);
        assert_eq!(parsed["summary"]["failed"], 0);
        assert!(parsed["results"].as_array().expect("an array").is_empty());
    }

    #[test]
    fn github_format_emits_workflow_commands_and_escapes_special_chars() {
        let results = vec![
            LintResult::Success(PathBuf::from("./src/good-file.js")),
            LintResult::Failure {
                path: PathBuf::from("./src/badFile.js"),
                rule: ".js".to_string(),
                scope: None,
                suggestion: None,
                message: "100% bad\nnext line".to_string(),
            },
        ];
        let (out, success) = render(Format::Github, false, &results);
        assert!(!success);
        assert_eq!(
            out,
            "::error file=src/badFile.js,title=lintp (.js)::100%25 bad%0Anext line\n"
        );

        let clean = vec![LintResult::Success(PathBuf::from("./src/good-file.js"))];
        let (clean_out, clean_ok) = render(Format::Github, false, &clean);
        assert!(clean_ok);
        assert!(clean_out.is_empty());
    }
}
