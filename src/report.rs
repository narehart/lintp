//! Rendering lint results for the CLI.
//!
//! Kept out of the library on purpose: [`LintResult`] is the stable thing a
//! library consumer matches on, while the shapes below are this binary's
//! output contract and are free to change with the CLI.

use anyhow::Result;
use colored::Colorize;
use lintp::config::Severity;
use lintp::lint::{FixReport, FixStatus, LintResult, LintStats, PathExplanation};
use lintp::util::forward_slashes;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

/// Baseline filtering summary attached when `--baseline` is active.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BaselineSummary {
    /// Violations suppressed because they matched an entry in the baseline file.
    pub baselined: usize,
    /// Entries in the baseline file that no longer failed on a full-tree run.
    pub stale: Option<usize>,
}

/// Options controlling how [`write_report`] renders results.
#[derive(Copy, Clone, Debug, Default)]
pub struct ReportOptions<'a> {
    /// Include passing paths alongside failures and append elapsed timing.
    pub verbose: bool,
    /// Cap the number of failures printed in human output (still counts all).
    pub max_errors: Option<usize>,
    /// Elapsed wall-clock time of the lint run, displayed when `verbose` is true.
    pub elapsed: Option<Duration>,
    /// Treat `severity: warn` violations as blocking (return `Ok(false)`).
    pub deny_warnings: bool,
    /// Optional baseline suppression / staleness counts (`--baseline`).
    pub baseline: Option<BaselineSummary>,
    /// Optional per-rule coverage breakdown (`--stats`).
    pub stats: Option<&'a LintStats>,
}

/// How results are rendered.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// Colored, one line per reported path, for reading in a terminal
    Human,
    /// A single JSON object, for CI annotations and editor integrations
    Json,
    /// GitHub Actions workflow commands (`::error`/`::warning`) for PR diffs
    Github,
    /// SARIF 2.1.0 JSON for GitHub Code Scanning, VS Code, and GitLab
    Sarif,
}

/// The whole run, whatever `--verbose` chose to list.
#[derive(Serialize)]
struct JsonReport<'a> {
    summary: Summary,
    results: Vec<JsonResult<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<&'a LintStats>,
}

/// Counts for the entire run, not just the reported subset.
#[derive(Serialize)]
struct Summary {
    checked: usize,
    passed: usize,
    failed: usize,
    warnings: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    baselined: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stale_baseline: Option<usize>,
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
        severity: Severity,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        suggestion: Option<&'a str>,
        message: &'a str,
    },
}

fn slashed_path(path: &std::path::Path) -> String {
    forward_slashes(&path.display().to_string())
}

impl<'a> From<&'a LintResult> for JsonResult<'a> {
    fn from(result: &'a LintResult) -> Self {
        // Paths are forward-slashed so a consumer parsing this on Windows
        // sees the separators the DSL and the docs use.
        match result {
            LintResult::Success(path) => Self::Success {
                path: slashed_path(path),
            },
            LintResult::Failure {
                path,
                rule,
                severity,
                scope,
                suggestion,
                message,
            } => Self::Failure {
                path: slashed_path(path),
                rule,
                severity: *severity,
                scope: scope.as_deref(),
                suggestion: suggestion.as_deref(),
                message,
            },
        }
    }
}

/// A single diagnostic rendered into a SARIF 2.1.0 report.
pub struct SarifFinding<'a> {
    /// Rule identifier (e.g. `.js`, `.dir`, or `config/warning`).
    pub rule_id: &'a str,
    /// Short human description of the rule.
    pub rule_description: String,
    /// Severity mapped to SARIF `level` (`error` or `warning`).
    pub severity: Severity,
    /// Path relative to the project root, displayed with forward slashes.
    pub uri: String,
    /// Human-readable diagnostic message.
    pub message: String,
}

/// Write a valid SARIF 2.1.0 JSON document containing `findings` to `out`.
///
/// # Errors
///
/// Returns an error if serialization or writing to `out` fails.
pub fn write_sarif_findings<W: Write>(out: &mut W, findings: &[SarifFinding<'_>]) -> Result<()> {
    let mut rules_map: BTreeMap<&str, &str> = BTreeMap::new();
    for finding in findings {
        rules_map
            .entry(finding.rule_id)
            .or_insert(finding.rule_description.as_str());
    }

    let rules: Vec<serde_json::Value> = rules_map
        .into_iter()
        .map(|(id, desc)| {
            serde_json::json!({
                "id": id,
                "shortDescription": { "text": desc }
            })
        })
        .collect();

    let results: Vec<serde_json::Value> = findings
        .iter()
        .map(|f| {
            let level = match f.severity {
                Severity::Error => "error",
                Severity::Warn => "warning",
            };
            serde_json::json!({
                "ruleId": f.rule_id,
                "level": level,
                "message": { "text": f.message },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": { "uri": f.uri }
                    }
                }]
            })
        })
        .collect();

    let doc = serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "lintp",
                    "version": env!("CARGO_PKG_VERSION"),
                    "informationUri": "https://narehart.github.io/lintp/",
                    "rules": rules,
                }
            },
            "results": results,
        }]
    });
    serde_json::to_writer_pretty(&mut *out, &doc)?;
    writeln!(out)?;
    Ok(())
}

fn write_github_findings<W: Write>(out: &mut W, findings: &[SarifFinding<'_>]) -> Result<()> {
    for finding in findings {
        let level = match finding.severity {
            Severity::Error => "error",
            Severity::Warn => "warning",
        };
        let title = escape_github_value(&format!("lintp ({})", finding.rule_id));
        let body = escape_github_value(&finding.message);
        writeln!(out, "::{level} file={},title={title}::{body}", finding.uri)?;
    }
    Ok(())
}

fn sarif_finding_from_result(result: &LintResult) -> Option<SarifFinding<'_>> {
    match result {
        LintResult::Success(_) => None,
        LintResult::Failure {
            path,
            rule,
            severity,
            message,
            ..
        } => Some(SarifFinding {
            rule_id: rule.as_str(),
            rule_description: format!("Path naming rule for {rule}"),
            severity: *severity,
            uri: display_path(path),
            message: message.clone(),
        }),
    }
}

fn plural(count: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if count == 1 {
        singular
    } else {
        plural
    }
}

fn write_failure_line<W: Write>(
    out: &mut W,
    path: &std::path::Path,
    rule: &str,
    severity: Severity,
    message: &str,
) -> Result<()> {
    let icon = match severity {
        Severity::Error => "✗".red(),
        Severity::Warn => "⚠".yellow(),
    };
    writeln!(
        out,
        "{icon} {} {}  {}",
        display_path(path).cyan(),
        format!("({rule})").dimmed(),
        format_failure_message(message),
    )?;
    Ok(())
}

/// Write `results` to `out` and report whether the run passed.
///
/// Failures (both `error` and `warn`) are always reported; passing paths only
/// when `verbose`, so a clean run on a large project prints one line rather
/// than one per file. Returns `Ok(true)` when there are zero `error` findings
/// and either zero `warn` findings or `!opts.deny_warnings`.
///
/// # Errors
///
/// Returns an error if `out` cannot be written to (a closed pipe, say), or if
/// the JSON/SARIF report fails to serialize.
pub fn write_report<W: Write>(
    out: &mut W,
    results: &[LintResult],
    format: Format,
    opts: ReportOptions<'_>,
) -> Result<bool> {
    let mut failed = 0usize;
    let mut warnings = 0usize;
    for result in results {
        if let LintResult::Failure { severity, .. } = result {
            match severity {
                Severity::Error => failed += 1,
                Severity::Warn => warnings += 1,
            }
        }
    }

    // Which paths get listed is one decision, made here, rather than each
    // format re-deriving it and drifting apart.
    let listed: Vec<&LintResult> = results
        .iter()
        .filter(|r| opts.verbose || matches!(r, LintResult::Failure { .. }))
        .collect();

    let counts = Summary {
        checked: results.len(),
        passed: results.len() - failed - warnings,
        failed,
        warnings,
        baselined: opts.baseline.map(|b| b.baselined),
        stale_baseline: opts.baseline.and_then(|b| b.stale),
    };

    match format {
        Format::Human => write_human_report(out, &listed, &counts, opts)?,
        Format::Json => {
            let report = JsonReport {
                summary: counts,
                results: listed.iter().copied().map(JsonResult::from).collect(),
                stats: opts.stats,
            };

            serde_json::to_writer_pretty(&mut *out, &report)?;
            writeln!(out)?;
        }
        Format::Github | Format::Sarif => {
            let findings: Vec<SarifFinding<'_>> = results
                .iter()
                .filter_map(sarif_finding_from_result)
                .collect();
            if format == Format::Github {
                write_github_findings(out, &findings)?;
            } else {
                write_sarif_findings(out, &findings)?;
            }
        }
    }

    Ok(failed == 0 && (!opts.deny_warnings || warnings == 0))
}

fn write_human_report<W: Write>(
    out: &mut W,
    listed: &[&LintResult],
    counts: &Summary,
    opts: ReportOptions<'_>,
) -> Result<()> {
    let mut shown_findings = 0usize;
    let mut printed_any = false;
    for result in listed {
        match result {
            LintResult::Success(path) => {
                writeln!(out, "{} {}", "✓".green(), display_path(path))?;
                printed_any = true;
            }
            LintResult::Failure {
                path,
                rule,
                severity,
                message,
                ..
            } => {
                if opts.max_errors.is_some_and(|limit| shown_findings >= limit) {
                    continue;
                }
                write_failure_line(out, path, rule, *severity, message)?;
                shown_findings += 1;
                printed_any = true;
            }
        }
    }

    let total_findings = counts.failed + counts.warnings;
    let omitted = total_findings.saturating_sub(shown_findings);
    if omitted > 0 {
        let noun = match (counts.failed > 0, counts.warnings > 0) {
            (true, false) => plural(omitted, "failure", "failures"),
            (false, true) => plural(omitted, "warning", "warnings"),
            _ => plural(omitted, "issue", "issues"),
        };
        writeln!(out, "{}", format!("… and {omitted} more {noun}").dimmed())?;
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

    let w_word = plural(counts.warnings, "warning", "warnings");
    let baselined = opts.baseline.map_or(0, |b| b.baselined);
    if counts.checked == 0 && baselined == 0 {
        writeln!(out, "{}", "⚠ 0 paths checked".yellow())?;
    } else if counts.failed == 0 && counts.warnings == 0 {
        writeln!(
            out,
            "{}",
            format!("✓ {} checked, 0 failed{timing}", counts.checked).green()
        )?;
    } else if counts.failed == 0 {
        if opts.deny_warnings {
            writeln!(
                out,
                "{}",
                format!(
                    "✗ {} checked, {} {w_word} (denied){timing}",
                    counts.checked, counts.warnings
                )
                .red()
                .bold()
            )?;
        } else {
            writeln!(
                out,
                "{}",
                format!(
                    "⚠ {} checked, 0 failed, {} {w_word}{timing}",
                    counts.checked, counts.warnings
                )
                .yellow()
                .bold()
            )?;
        }
    } else if counts.warnings > 0 {
        writeln!(
            out,
            "{}",
            format!(
                "✗ {} of {} failed, {} {w_word}{timing}",
                counts.failed, counts.checked, counts.warnings
            )
            .red()
            .bold()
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

    if let Some(base) = opts.baseline {
        let mut notes = Vec::new();
        if base.baselined > 0 {
            notes.push(format!("{} baselined", base.baselined));
        }
        if let Some(stale) = base.stale.filter(|&n| n > 0) {
            notes.push(format!(
                "{stale} stale {} (re-run --write-baseline to prune)",
                plural(stale, "entry", "entries")
            ));
        }
        if !notes.is_empty() {
            writeln!(
                out,
                "{}",
                format!("  baseline: {}", notes.join(", ")).dimmed()
            )?;
        }
    }

    if let Some(stats) = opts.stats {
        write_human_stats(out, stats)?;
    }
    Ok(())
}

fn write_human_stats<W: Write>(out: &mut W, stats: &LintStats) -> Result<()> {
    writeln!(out)?;
    writeln!(out, "{}", "Rule coverage stats:".bold())?;
    let show_ignored = stats.by_rule.values().any(|s| s.ignored > 0);
    let label_width = stats
        .by_rule
        .keys()
        .map(String::len)
        .max()
        .unwrap_or(4)
        .max(4);
    if show_ignored {
        writeln!(
            out,
            "  {}",
            format!(
                "{:<label_width$}  {:>7}  {:>6}  {:>6}  {:>6}  {:>7}",
                "Rule", "Checked", "Passed", "Failed", "Warned", "Ignored"
            )
            .dimmed()
        )?;
    } else {
        writeln!(
            out,
            "  {}",
            format!(
                "{:<label_width$}  {:>7}  {:>6}  {:>6}  {:>6}",
                "Rule", "Checked", "Passed", "Failed", "Warned"
            )
            .dimmed()
        )?;
    }
    for (rule, s) in &stats.by_rule {
        if show_ignored {
            writeln!(
                out,
                "  {:<label_width$}  {:>7}  {:>6}  {:>6}  {:>6}  {:>7}",
                rule.cyan(),
                s.matched,
                s.passed,
                s.failed,
                s.warnings,
                s.ignored
            )?;
        } else {
            writeln!(
                out,
                "  {:<label_width$}  {:>7}  {:>6}  {:>6}  {:>6}",
                rule.cyan(),
                s.matched,
                s.passed,
                s.failed,
                s.warnings
            )?;
        }
    }
    writeln!(
        out,
        "  {}",
        format!(
            "Visited: {} ({} unmatched)",
            stats.total_visited, stats.unmatched
        )
        .dimmed()
    )?;
    Ok(())
}

fn format_duration(d: Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{}ms", d.as_millis())
    }
}

pub fn display_path(path: &std::path::Path) -> String {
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

fn build_json_explanation(explanation: &PathExplanation) -> JsonExplanation<'_> {
    let variables = explanation
        .variables
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    let matchers = explanation
        .matcher_traces
        .iter()
        .map(|m| JsonMatcherTrace {
            name: &m.name,
            expr: &m.expr,
            matched: m.matched,
        })
        .collect();
    JsonExplanation {
        path: slashed_path(&explanation.path),
        exists: explanation.exists,
        is_dir: explanation.is_dir,
        ignored_by: explanation.ignored_by.as_deref(),
        matched_scope: explanation.matched_scope.as_deref(),
        rule_key: explanation.rule_key.as_deref(),
        rule: explanation.rule_expr.as_deref(),
        variables,
        matchers,
        suggestion: explanation.suggestion.as_deref(),
        result: explanation.result.as_ref().map(JsonResult::from),
    }
}

/// Render one or more [`PathExplanation`]s for `lintp --explain <PATH>...` and
/// return whether every explained path passed (or was ignored/non-blocking).
///
/// A single path renders identically to [`write_explanation`] (a single JSON
/// object in `--format json`); multiple paths render as a JSON array in JSON
/// mode, a single SARIF document in SARIF mode, or separated blocks in human mode.
pub fn write_explanations<W: Write>(
    out: &mut W,
    explanations: &[PathExplanation],
    format: Format,
    deny_warnings: bool,
) -> Result<bool> {
    let all_passed = explanations.iter().all(|e| {
        !e.result
            .as_ref()
            .is_some_and(|r| r.is_blocking(deny_warnings))
    });

    if format == Format::Sarif {
        let findings: Vec<SarifFinding<'_>> = explanations
            .iter()
            .filter_map(|e| e.result.as_ref().and_then(sarif_finding_from_result))
            .collect();
        write_sarif_findings(out, &findings)?;
        return Ok(all_passed);
    }

    if explanations.len() == 1 {
        return write_explanation(out, &explanations[0], format, deny_warnings);
    }

    if format == Format::Json {
        let docs: Vec<JsonExplanation<'_>> =
            explanations.iter().map(build_json_explanation).collect();
        serde_json::to_writer_pretty(&mut *out, &docs)?;
        writeln!(out)?;
        return Ok(all_passed);
    }

    for (idx, explanation) in explanations.iter().enumerate() {
        if idx > 0 && format == Format::Human {
            writeln!(out)?;
        }
        write_explanation(out, explanation, format, deny_warnings)?;
    }
    Ok(all_passed)
}

/// Render a [`PathExplanation`] for `lintp --explain <PATH>` and return whether
/// the path passed (or was ignored/non-blocking).
///
/// # Errors
///
/// Returns an error if `out` cannot be written to or if JSON/SARIF serialization fails.
pub fn write_explanation<W: Write>(
    out: &mut W,
    explanation: &PathExplanation,
    format: Format,
    deny_warnings: bool,
) -> Result<bool> {
    let passed = !explanation
        .result
        .as_ref()
        .is_some_and(|r| r.is_blocking(deny_warnings));

    if format == Format::Json {
        let doc = build_json_explanation(explanation);
        serde_json::to_writer_pretty(&mut *out, &doc)?;
        writeln!(out)?;
        return Ok(passed);
    }

    if matches!(format, Format::Sarif | Format::Github) {
        let findings: Vec<SarifFinding<'_>> = explanation
            .result
            .as_ref()
            .and_then(sarif_finding_from_result)
            .into_iter()
            .collect();
        if format == Format::Sarif {
            write_sarif_findings(out, &findings)?;
        } else {
            write_github_findings(out, &findings)?;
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
        Some(LintResult::Failure {
            severity: Severity::Warn,
            ..
        }) => {
            writeln!(
                out,
                "{}  {} {kind_label}",
                "⚠ warn".yellow().bold(),
                path_str.cyan()
            )?;
        }
        Some(LintResult::Failure {
            severity: Severity::Error,
            ..
        }) => {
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
    severity: Severity,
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

impl JsonFixSummary {
    fn from_report(report: &FixReport) -> Self {
        let mut summary = Self {
            renamed: 0,
            skipped: 0,
            errors: 0,
            unfixable: report.unfixable.len(),
        };
        for entry in &report.entries {
            match entry.status {
                FixStatus::Renamed => summary.renamed += 1,
                FixStatus::SkippedCollision => summary.skipped += 1,
                FixStatus::Error(_) => summary.errors += 1,
            }
        }
        summary
    }

    fn remaining(&self, dry_run: bool) -> usize {
        self.skipped + self.errors + self.unfixable + usize::from(dry_run) * self.renamed
    }
}

impl<'a> JsonFixEntry<'a> {
    fn new(entry: &'a lintp::lint::FixEntry, dry_run: bool) -> Self {
        let (status, error) = match &entry.status {
            FixStatus::Renamed if dry_run => ("planned", None),
            FixStatus::Renamed => ("renamed", None),
            FixStatus::SkippedCollision => ("skipped_collision", None),
            FixStatus::Error(msg) => ("error", Some(msg.as_str())),
        };
        Self {
            from: slashed_path(&entry.from),
            to: slashed_path(&entry.to),
            rule: &entry.rule,
            severity: entry.severity,
            status,
            error,
        }
    }
}

fn fix_entry_diagnostic(
    entry: &lintp::lint::FixEntry,
    dry_run: bool,
) -> Option<(Severity, String)> {
    match &entry.status {
        FixStatus::Renamed if dry_run => Some((
            entry.severity,
            format!("would rename to {}", display_path(&entry.to)),
        )),
        FixStatus::Renamed => None,
        FixStatus::SkippedCollision => Some((
            entry.severity,
            format!(
                "cannot rename to {} (target already exists)",
                display_path(&entry.to)
            ),
        )),
        FixStatus::Error(err) => Some((Severity::Error, format!("rename failed: {err}"))),
    }
}

/// Render the result of `--fix` (or `--fix --dry-run`) and return whether the
/// workspace has zero remaining blocking violations.
pub fn write_fix_report<W: Write>(
    out: &mut W,
    report: &FixReport,
    format: Format,
    deny_warnings: bool,
) -> Result<bool> {
    let summary = JsonFixSummary::from_report(report);
    let remaining = summary.remaining(report.dry_run);
    let is_clean = report.is_clean_with(deny_warnings);
    match format {
        Format::Json => {
            let doc = JsonFixReport {
                dry_run: report.dry_run,
                summary,
                fixes: report
                    .entries
                    .iter()
                    .map(|e| JsonFixEntry::new(e, report.dry_run))
                    .collect(),
                unfixable: report.unfixable.iter().map(JsonResult::from).collect(),
            };
            serde_json::to_writer_pretty(&mut *out, &doc)?;
            writeln!(out)?;
        }
        Format::Github | Format::Sarif => {
            let findings = collect_fix_findings(report);
            if format == Format::Github {
                write_github_findings(out, &findings)?;
            } else {
                write_sarif_findings(out, &findings)?;
            }
        }
        Format::Human => write_fix_human(out, report, &summary, remaining, is_clean)?,
    }
    Ok(is_clean)
}

fn collect_fix_findings(report: &FixReport) -> Vec<SarifFinding<'_>> {
    let mut findings: Vec<SarifFinding<'_>> = report
        .entries
        .iter()
        .filter_map(|entry| {
            let (severity, message) = fix_entry_diagnostic(entry, report.dry_run)?;
            Some(SarifFinding {
                rule_id: entry.rule.as_str(),
                rule_description: format!("Path naming rule for {}", entry.rule),
                severity,
                uri: display_path(&entry.from),
                message,
            })
        })
        .collect();
    findings.extend(
        report
            .unfixable
            .iter()
            .filter_map(sarif_finding_from_result),
    );
    findings
}

fn write_fix_human<W: Write>(
    out: &mut W,
    report: &FixReport,
    summary: &JsonFixSummary,
    remaining: usize,
    is_clean: bool,
) -> Result<()> {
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
    }
    for item in &report.unfixable {
        if let LintResult::Failure {
            path,
            rule,
            severity,
            message,
            ..
        } = item
        {
            write_failure_line(out, path, rule, *severity, message)?;
        }
    }
    if !report.entries.is_empty() || !report.unfixable.is_empty() {
        writeln!(out)?;
    }

    let renamed = summary.renamed;
    if report.entries.is_empty() && summary.unfixable == 0 {
        writeln!(out, "{}", "✓ Nothing to fix".green())?;
    } else if report.dry_run {
        let extra = summary.skipped + summary.errors + summary.unfixable;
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
    } else if remaining == 0 {
        writeln!(
            out,
            "{}",
            format!(
                "✓ Fixed {renamed} path{}",
                if renamed == 1 { "" } else { "s" }
            )
            .green()
        )?;
    } else if is_clean {
        writeln!(
            out,
            "{}",
            format!(
                "⚠ Fixed {renamed}, {remaining} warning{} remaining",
                if remaining == 1 { "" } else { "s" }
            )
            .yellow()
            .bold()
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
    Ok(())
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
    use lintp::config::Severity;
    use lintp::lint::{LintResult, MatcherTrace};
    use std::path::PathBuf;
    use std::time::Duration;

    fn mixed() -> Vec<LintResult> {
        vec![
            LintResult::Success(PathBuf::from("./src/good-file.js")),
            LintResult::Failure {
                path: PathBuf::from("./src/badFile.js"),
                rule: ".js".to_string(),
                severity: Severity::Error,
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
                deny_warnings: false,
                ..ReportOptions::default()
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
                severity: Severity::Error,
                scope: None,
                suggestion: Some("one.js".to_string()),
                message: "expected kebab-case".to_string(),
            },
            LintResult::Failure {
                path: PathBuf::from("src/Two.js"),
                rule: ".js".to_string(),
                severity: Severity::Error,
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
                deny_warnings: false,
                ..ReportOptions::default()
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
                deny_warnings: false,
                ..ReportOptions::default()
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
    fn explanation_renders_human_json_github_and_sarif() {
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
                severity: Severity::Error,
                scope: Some("src/*".to_string()),
                suggestion: Some("bad-file.js".to_string()),
                message: "expected kebab-case (failed: kebab-case) (e.g. bad-file.js)".to_string(),
            }),
        };

        let mut human_out = Vec::new();
        let ok = write_explanation(&mut human_out, &failing, Format::Human, false).unwrap();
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
        let ok = write_explanation(&mut gh_out, &failing, Format::Github, false).unwrap();
        assert!(!ok);
        assert!(
            String::from_utf8(gh_out)
                .unwrap()
                .starts_with("::error file=src/BadFile.js,title=lintp (.js)::"),
            "expected github error command"
        );

        let mut json_out = Vec::new();
        let ok = write_explanation(&mut json_out, &failing, Format::Json, false).unwrap();
        assert!(!ok);
        let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(parsed["exists"], false);
        assert_eq!(parsed["matched_scope"], "src/*");
        assert_eq!(parsed["rule_key"], ".js");
        assert_eq!(parsed["suggestion"], "bad-file.js");
        assert_eq!(parsed["result"]["status"], "failure");
        assert_eq!(parsed["result"]["severity"], "error");

        let mut sarif_out = Vec::new();
        let ok = write_explanation(&mut sarif_out, &failing, Format::Sarif, false).unwrap();
        assert!(!ok);
        let sarif: serde_json::Value = serde_json::from_slice(&sarif_out).unwrap();
        assert_eq!(sarif["version"], "2.1.0");
        assert_eq!(sarif["runs"][0]["results"][0]["ruleId"], ".js");
        assert_eq!(sarif["runs"][0]["results"][0]["level"], "error");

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
        let ok = write_explanation(&mut ign_out, &ignored, Format::Human, false).unwrap();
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
        assert_eq!(parsed["summary"]["warnings"], 0);

        let reported = parsed["results"].as_array().expect("an array");
        assert_eq!(reported.len(), 1, "passing paths are omitted: {out}");
        assert_eq!(reported[0]["status"], "failure");
        assert_eq!(reported[0]["severity"], "error");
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
            severity: Severity::Error,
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
        assert_eq!(parsed["summary"]["warnings"], 0);
        assert!(parsed["results"].as_array().expect("an array").is_empty());
    }

    #[test]
    fn github_format_emits_workflow_commands_and_escapes_special_chars() {
        let results = vec![
            LintResult::Success(PathBuf::from("./src/good-file.js")),
            LintResult::Failure {
                path: PathBuf::from("./src/badFile.js"),
                rule: ".js".to_string(),
                severity: Severity::Error,
                scope: None,
                suggestion: None,
                message: "100% bad\nnext line".to_string(),
            },
            LintResult::Failure {
                path: PathBuf::from("./src/WarnFile.ts"),
                rule: ".ts".to_string(),
                severity: Severity::Warn,
                scope: None,
                suggestion: None,
                message: "should be kebab-case".to_string(),
            },
        ];
        let (out, success) = render(Format::Github, false, &results);
        assert!(!success);
        assert_eq!(
            out,
            "::error file=src/badFile.js,title=lintp (.js)::100%25 bad%0Anext line\n\
             ::warning file=src/WarnFile.ts,title=lintp (.ts)::should be kebab-case\n"
        );

        let clean = vec![LintResult::Success(PathBuf::from("./src/good-file.js"))];
        let (clean_out, clean_ok) = render(Format::Github, false, &clean);
        assert!(clean_ok);
        assert!(clean_out.is_empty());
    }

    #[test]
    fn warnings_pass_by_default_and_fail_when_denied_across_formats() {
        let warn_only = vec![
            LintResult::Success(PathBuf::from("./src/good.js")),
            LintResult::Failure {
                path: PathBuf::from("./src/WarnFile.js"),
                rule: ".js".to_string(),
                severity: Severity::Warn,
                scope: None,
                suggestion: Some("warn-file.js".to_string()),
                message: "expected kebab-case".to_string(),
            },
        ];

        let (human, ok) = render(Format::Human, false, &warn_only);
        assert!(ok, "warnings alone should pass without --deny-warnings");
        assert!(human.contains("⚠ src/WarnFile.js (.js)"), "got: {human}");
        assert!(
            human.contains("⚠ 2 checked, 0 failed, 1 warning"),
            "got: {human}"
        );

        let (denied_human, denied_ok) = render_with(
            Format::Human,
            ReportOptions {
                deny_warnings: true,
                ..ReportOptions::default()
            },
            &warn_only,
        );
        assert!(!denied_ok, "--deny-warnings must fail on warnings");
        assert!(
            denied_human.contains("✗ 2 checked, 1 warning (denied)"),
            "got: {denied_human}"
        );

        let (sarif_str, sarif_ok) = render(Format::Sarif, false, &warn_only);
        assert!(sarif_ok);
        let sarif: serde_json::Value = serde_json::from_str(&sarif_str).expect("valid sarif");
        assert_eq!(sarif["version"], "2.1.0");
        assert_eq!(sarif["runs"][0]["tool"]["driver"]["name"], "lintp");
        assert_eq!(
            sarif["runs"][0]["tool"]["driver"]["rules"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(sarif["runs"][0]["results"][0]["ruleId"], ".js");
        assert_eq!(sarif["runs"][0]["results"][0]["level"], "warning");
        assert_eq!(
            sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "src/WarnFile.js"
        );
    }

    #[test]
    fn max_errors_omission_noun_matches_warnings_and_mixed_findings() {
        let make_finding = |name: &str, severity: Severity| LintResult::Failure {
            path: PathBuf::from(format!("src/{name}.js")),
            rule: ".js".to_string(),
            severity,
            scope: None,
            suggestion: None,
            message: "expected kebab-case".to_string(),
        };
        let opts = ReportOptions {
            max_errors: Some(1),
            ..ReportOptions::default()
        };

        let (warn_singular, ok) = render_with(
            Format::Human,
            opts,
            &[
                make_finding("One", Severity::Warn),
                make_finding("Two", Severity::Warn),
            ],
        );
        assert!(ok);
        assert!(
            warn_singular.contains("… and 1 more warning\n"),
            "got: {warn_singular}"
        );

        let (warn_plural, ok) = render_with(
            Format::Human,
            opts,
            &[
                make_finding("One", Severity::Warn),
                make_finding("Two", Severity::Warn),
                make_finding("Three", Severity::Warn),
            ],
        );
        assert!(ok);
        assert!(
            warn_plural.contains("… and 2 more warnings\n"),
            "got: {warn_plural}"
        );

        let (mixed_singular, ok) = render_with(
            Format::Human,
            opts,
            &[
                make_finding("One", Severity::Error),
                make_finding("Two", Severity::Warn),
            ],
        );
        assert!(!ok);
        assert!(
            mixed_singular.contains("… and 1 more issue\n"),
            "got: {mixed_singular}"
        );

        let (mixed_plural, ok) = render_with(
            Format::Human,
            opts,
            &[
                make_finding("One", Severity::Error),
                make_finding("Two", Severity::Warn),
                make_finding("Three", Severity::Warn),
            ],
        );
        assert!(!ok);
        assert!(
            mixed_plural.contains("… and 2 more issues\n"),
            "got: {mixed_plural}"
        );
    }
}
