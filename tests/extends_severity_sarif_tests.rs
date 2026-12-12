//! Integration tests for config inheritance (`extends`), rule severity (`warn`),
//! `--deny-warnings`, SARIF 2.1.0 output (`--format sarif`), `--check-config`
//! `.gitignore` & duplicate-rule warnings, DSL `$DEPTH` / `lower()` / `upper()`,
//! and `--watch` CLI validation.

use anyhow::Result;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

use lintp::config::{lint_config, lint_config_in_dir_with_gitignore, load_config, Severity};
use lintp::lint::{collect_watched_entries, explain_path, run_lint, LintResult};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_lintp"))
}

fn load_err(path: &std::path::Path) -> String {
    match load_config(path) {
        Ok(_) => panic!("expected config load error for {}", path.display()),
        Err(err) => err.to_string(),
    }
}

#[test]
fn extends_merges_multiple_bases_preserves_siblings_and_handles_overrides() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("shared"))?;
    fs::create_dir_all(root.join("packages/web/src/ui"))?;

    // Diamond base shared by both base-a and base-b
    fs::write(
        root.join("shared/common.yml"),
        r#"
lintp:
  custom-matchers:
    common-tag: 'startsWith($BASENAME, "c-")'
  config:
    .json: "kebab-case"
  ignore:
    - "node_modules"
  respect-gitignore: true
"#,
    )?;

    fs::write(
        root.join("shared/base-a.yml"),
        r#"
lintp:
  extends: ./common.yml
  custom-matchers:
    js-style: "snake-case"
  config:
    .js: "js-style"
    "src/ui/*":
      .css: "kebab-case"
      .tsx: "kebab-case"
  ignore:
    - "dist"
"#,
    )?;

    fs::write(
        root.join("shared/base-b.yml"),
        r#"
lintp:
  extends: ./common.yml
  custom-matchers:
    js-style: "kebab-case"
  config:
    "src/ui/*":
      .tsx: "pascal-case"
  ignore:
    - "node_modules"
    - "build"
"#,
    )?;

    // Child extends both bases, omits `ignore`, overrides `respect-gitignore: false`,
    // and adds its own global rule while inheriting `src/ui/*` (.css from a, .tsx from b).
    let child_cfg = root.join("packages/web/lintp.yml");
    fs::write(
        &child_cfg,
        r#"
lintp:
  extends:
    - ../../shared/base-a.yml
    - ../../shared/base-b.yml
  config:
    .md: "common-tag || kebab-case"
  respect-gitignore: false
"#,
    )?;

    let parsed = load_config(&child_cfg)?;
    assert!(
        !parsed.raw.lintp.respect_gitignore,
        "child's explicit `respect-gitignore: false` must override parent's `true`"
    );
    assert_eq!(
        parsed.raw.lintp.ignore,
        vec!["node_modules", "dist", "build"],
        "ignores should merge left-to-right and deduplicate"
    );
    assert_eq!(
        parsed.loaded_files.len(),
        4,
        "diamond inheritance should deduplicate shared/common.yml: {:?}",
        parsed.loaded_files
    );

    let ui_rules = &parsed.raw.lintp.config.path_rules["src/ui/*"];
    assert_eq!(ui_rules[".css"].rule, "kebab-case");
    assert_eq!(ui_rules[".tsx"].rule, "pascal-case");
    assert_eq!(parsed.raw.lintp.custom_matchers["js-style"], "kebab-case");

    // Verify child omitting `config:` completely works when `extends:` is set
    let extend_only = root.join("packages/web/extend-only.yml");
    fs::write(&extend_only, "lintp:\n  extends: ../../shared/common.yml\n")?;
    let parsed_only = load_config(&extend_only)?;
    assert!(parsed_only.raw.lintp.respect_gitignore);
    assert!(parsed_only
        .raw
        .lintp
        .config
        .global_rules
        .contains_key(".json"));

    Ok(())
}

#[test]
fn extends_detects_cycles_and_missing_files() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();

    fs::write(root.join("a.yml"), "lintp:\n  extends: ./b.yml\n")?;
    fs::write(root.join("b.yml"), "lintp:\n  extends: ./a.yml\n")?;

    let cycle_err = load_err(&root.join("a.yml"));
    assert!(
        cycle_err.contains("Circular config extends detected"),
        "got: {cycle_err}"
    );

    fs::write(
        root.join("missing-parent.yml"),
        "lintp:\n  extends: ./does-not-exist.yml\n",
    )?;
    let missing_err = load_err(&root.join("missing-parent.yml"));
    assert!(
        missing_err.contains("does-not-exist.yml"),
        "got: {missing_err}"
    );

    // Chain of 34 configs exceeds MAX_EXTENDS_DEPTH (32)
    let deep_dir = root.join("deep");
    fs::create_dir_all(&deep_dir)?;
    for i in 0..33 {
        fs::write(
            deep_dir.join(format!("c{i}.yml")),
            format!("lintp:\n  extends: ./c{}.yml\n", i + 1),
        )?;
    }
    fs::write(deep_dir.join("c33.yml"), "lintp:\n  config: {}\n")?;
    let depth_err = load_err(&deep_dir.join("c0.yml"));
    assert!(
        depth_err.contains("exceeded maximum depth"),
        "expected max depth guard error, got: {depth_err}"
    );

    Ok(())
}

#[test]
fn severity_warn_and_deny_warnings_across_lint_explain_fix_and_formats() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();

    fs::write(
        root.join("lintp.yml"),
        r#"
lintp:
  config:
    .ts:
      rule: "kebab-case"
      severity: warn
      message: "prefer kebab-case for TypeScript"
  ignore:
    - "lintp.yml"
"#,
    )?;
    fs::write(root.join("WarnFile.ts"), "")?;

    // Default run: exits 0, shows yellow warning icon and summary
    let human = Command::new(bin()).current_dir(root).output()?;
    assert_eq!(human.status.code(), Some(0));
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_stdout.contains("⚠ WarnFile.ts (.ts)"),
        "got: {human_stdout}"
    );
    assert!(
        human_stdout.contains("⚠ 1 checked, 0 failed, 1 warning"),
        "got: {human_stdout}"
    );

    // --deny-warnings: exits 1
    let denied = Command::new(bin())
        .current_dir(root)
        .arg("--deny-warnings")
        .output()?;
    assert_eq!(denied.status.code(), Some(1));
    let denied_stdout = String::from_utf8_lossy(&denied.stdout);
    assert!(
        denied_stdout.contains("1 warning (denied)"),
        "got: {denied_stdout}"
    );

    // --quiet: exits 0 normally, 1 with --deny-warnings
    let quiet_ok = Command::new(bin())
        .current_dir(root)
        .arg("--quiet")
        .output()?;
    assert_eq!(quiet_ok.status.code(), Some(0));
    assert!(quiet_ok.stdout.is_empty());

    let quiet_denied = Command::new(bin())
        .current_dir(root)
        .args(["--quiet", "--deny-warnings"])
        .output()?;
    assert_eq!(quiet_denied.status.code(), Some(1));

    // --format json
    let json_out = Command::new(bin())
        .current_dir(root)
        .args(["--format", "json"])
        .output()?;
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert_eq!(parsed["summary"]["failed"], 0);
    assert_eq!(parsed["summary"]["warnings"], 1);
    assert_eq!(parsed["results"][0]["severity"], "warn");

    // --format github emits ::warning
    let gh_out = Command::new(bin())
        .current_dir(root)
        .args(["--format", "github"])
        .output()?;
    assert_eq!(gh_out.status.code(), Some(0));
    let gh_str = String::from_utf8_lossy(&gh_out.stdout);
    assert!(
        gh_str.starts_with("::warning file=WarnFile.ts,title=lintp (.ts)::"),
        "got: {gh_str}"
    );

    // --format sarif emits valid SARIF 2.1.0 with level "warning"
    let sarif_out = Command::new(bin())
        .current_dir(root)
        .args(["--format", "sarif"])
        .output()?;
    assert_eq!(sarif_out.status.code(), Some(0));
    let sarif: serde_json::Value = serde_json::from_slice(&sarif_out.stdout)?;
    assert_eq!(sarif["version"], "2.1.0");
    assert_eq!(sarif["runs"][0]["tool"]["driver"]["name"], "lintp");
    assert_eq!(sarif["runs"][0]["results"][0]["ruleId"], ".ts");
    assert_eq!(sarif["runs"][0]["results"][0]["level"], "warning");
    assert_eq!(
        sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
            ["uri"],
        "WarnFile.ts"
    );

    // --explain on warn rule: exits 0 without --deny-warnings, exits 1 with it
    let explain_ok = Command::new(bin())
        .current_dir(root)
        .args(["--explain", "WarnFile.ts"])
        .output()?;
    assert_eq!(explain_ok.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&explain_ok.stdout).contains("⚠ warn"));

    let explain_denied = Command::new(bin())
        .current_dir(root)
        .args(["--explain", "WarnFile.ts", "--deny-warnings"])
        .output()?;
    assert_eq!(explain_denied.status.code(), Some(1));

    // --fix --dry-run on warn-only rule: exits 0 without --deny-warnings, 1 with it
    let fix_dry = Command::new(bin())
        .current_dir(root)
        .args(["--fix", "--dry-run", "--format", "sarif"])
        .output()?;
    assert_eq!(fix_dry.status.code(), Some(0));
    let fix_sarif: serde_json::Value = serde_json::from_slice(&fix_dry.stdout)?;
    assert_eq!(fix_sarif["runs"][0]["results"][0]["level"], "warning");

    let fix_dry_denied = Command::new(bin())
        .current_dir(root)
        .args(["--fix", "--dry-run", "--deny-warnings"])
        .output()?;
    assert_eq!(fix_dry_denied.status.code(), Some(1));

    // Invalid severity rejected at load time
    let bad_cfg = root.join("bad-sev.yml");
    fs::write(
        &bad_cfg,
        "lintp:\n  config:\n    .ts:\n      rule: kebab-case\n      severity: fatal\n",
    )?;
    let err = load_err(&bad_cfg);
    assert!(
        err.contains("Invalid severity 'fatal'") && err.contains("'error' or 'warn'"),
        "got: {err}"
    );

    Ok(())
}

#[test]
fn check_config_honors_gitignore_warns_on_duplicate_scoped_rules_and_supports_sarif() -> Result<()>
{
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("generated"))?;
    fs::create_dir_all(root.join("src/sub"))?;
    fs::write(root.join(".gitignore"), "generated/\n")?;
    fs::write(root.join("generated/a.ts"), "")?;
    fs::write(root.join("src/sub/b.ts"), "")?;

    // Scope "generated/*" matches only gitignored files, and "src/*" duplicates global `.ts`.
    // Meanwhile "src/sub/*" re-establishes global `.ts` after an intermediate "src/*" override
    // (tested separately below to ensure no false positive).
    let cfg_path = root.join("lintp.yml");
    fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .ts: "kebab-case"
    "generated/*":
      .ts: "snake-case"
    "src/*":
      .ts: "kebab-case"
  ignore:
    - "lintp.yml"
"#,
    )?;

    let cfg = load_config(&cfg_path)?;

    // Without respect-gitignore, generated/a.ts matches "generated/*" so only duplicate warning appears
    let without_gi = lint_config_in_dir_with_gitignore(&cfg, root, false);
    assert!(
        !without_gi.iter().any(|w| w.contains("generated/*")),
        "without respect-gitignore, generated/* should match: {without_gi:?}"
    );
    assert!(
        without_gi
            .iter()
            .any(|w| w.contains("duplicates the global '.ts' rule")),
        "expected duplicate scoped-rule warning: {without_gi:?}"
    );

    // With respect-gitignore (CLI flag), generated/a.ts is gitignored so "generated/*" warns!
    let with_gi = lint_config_in_dir_with_gitignore(&cfg, root, true);
    assert!(
        with_gi.iter().any(|w| w.contains("generated/*")),
        "with respect-gitignore, generated/* should warn as unmatched: {with_gi:?}"
    );

    // CLI `--check-config --respect-gitignore --format sarif` (non-strict) exits 0 and emits SARIF warnings
    let sarif_warn = Command::new(bin())
        .current_dir(root)
        .args(["--check-config", "--respect-gitignore", "--format", "sarif"])
        .output()?;
    assert_eq!(sarif_warn.status.code(), Some(0));
    let warn_doc: serde_json::Value = serde_json::from_slice(&sarif_warn.stdout)?;
    assert_eq!(warn_doc["version"], "2.1.0");
    let warn_results = warn_doc["runs"][0]["results"].as_array().unwrap();
    assert!(
        warn_results.len() >= 2,
        "expected >= 2 SARIF warnings: {warn_doc}"
    );
    assert!(warn_results
        .iter()
        .all(|r| r["ruleId"] == "config/warning" && r["level"] == "warning"));

    // CLI `--check-config --respect-gitignore --format sarif --strict` exits 2 and emits SARIF errors
    let sarif_strict = Command::new(bin())
        .current_dir(root)
        .args([
            "--check-config",
            "--respect-gitignore",
            "--strict",
            "--format",
            "sarif",
        ])
        .output()?;
    assert_eq!(sarif_strict.status.code(), Some(2));
    let sarif: serde_json::Value = serde_json::from_slice(&sarif_strict.stdout)?;
    assert_eq!(sarif["version"], "2.1.0");
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    assert!(results.len() >= 2, "expected >= 2 SARIF findings: {sarif}");
    assert!(results
        .iter()
        .all(|r| r["ruleId"] == "config/warning" && r["level"] == "error"));

    // Verify no false positive duplicate warning when a shorter intermediate scope overrides global
    let nested_cfg_path = root.join("nested.yml");
    fs::write(
        &nested_cfg_path,
        r#"
lintp:
  config:
    .ts: "kebab-case"
    "src/*":
      .ts: "pascal-case"
    "src/sub/*":
      .ts: "kebab-case"
"#,
    )?;
    let nested_cfg = load_config(&nested_cfg_path)?;
    let nested_warnings = lint_config(&nested_cfg);
    assert!(
        nested_warnings.is_empty(),
        "nested scope re-enabling global rule over shorter scope must not warn: {nested_warnings:?}"
    );

    // Broken config with --check-config --format sarif emits config/error SARIF
    fs::write(
        root.join("broken.yml"),
        "lintp:\n  config:\n    .ts: nope\n",
    )?;
    let broken_sarif = Command::new(bin())
        .current_dir(root)
        .args([
            "--config",
            "broken.yml",
            "--check-config",
            "--format",
            "sarif",
        ])
        .output()?;
    assert_eq!(broken_sarif.status.code(), Some(2));
    let parsed_broken: serde_json::Value = serde_json::from_slice(&broken_sarif.stdout)?;
    assert_eq!(
        parsed_broken["runs"][0]["results"][0]["ruleId"],
        "config/error"
    );

    Ok(())
}

#[test]
fn dsl_depth_lower_and_upper_work_end_to_end() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("a/b/c"))?;
    fs::write(root.join("README.md"), "")?;
    fs::write(root.join("a/ok.ts"), "")?;
    fs::write(root.join("a/b/ok.ts"), "")?;
    fs::write(root.join("a/b/c/too-deep.ts"), "")?;
    fs::write(root.join("CAFÉ.txt"), "")?;

    let cfg_path = root.join("lintp.yml");
    fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .md: 'lower($BASENAME) == "readme" && $DEPTH == 0'
    .ts: 'kebab-case && $DEPTH <= 2'
    .txt: 'lower($BASENAME) == "café" && upper($EXT) == "TXT"'
  ignore:
    - "lintp.yml"
"#,
    )?;
    let cfg = load_config(&cfg_path)?;
    let results = run_lint(root, &cfg, false)?;

    let mut failed_paths = Vec::new();
    for res in &results {
        if let LintResult::Failure { path, severity, .. } = res {
            assert_eq!(*severity, Severity::Error);
            failed_paths.push(path.file_name().unwrap().to_string_lossy().to_string());
        }
    }
    assert_eq!(
        failed_paths,
        vec!["too-deep.ts"],
        "only depth-3 file should fail: {results:?}"
    );

    // Explain surfaces $DEPTH
    let explained = explain_path(root, &root.join("a/b/ok.ts"), &cfg)?;
    assert!(
        explained
            .variables
            .iter()
            .any(|(k, v)| *k == "DEPTH" && v == "2"),
        "expected DEPTH=2 in explain variables: {:?}",
        explained.variables
    );

    // Wrong argument type for lower()/upper() returns a clean evaluation error
    let bad_type_cfg = root.join("bad-type.yml");
    fs::write(
        &bad_type_cfg,
        "lintp:\n  config:\n    .md: 'lower($DEPTH) == \"0\"'\n",
    )?;
    let loaded_bad = load_config(&bad_type_cfg)?;
    let err = run_lint(root, &loaded_bad, false).unwrap_err().to_string();
    assert!(
        err.contains("lower() argument must be a string"),
        "got: {err}"
    );

    Ok(())
}

#[test]
fn watch_flag_validates_interval_conflicts_and_missing_paths() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::write(
        root.join("lintp.yml"),
        "lintp:\n  config:\n    .ts: kebab-case\n",
    )?;

    let too_fast = Command::new(bin())
        .current_dir(root)
        .args(["--watch", "--watch-interval", "10"])
        .output()?;
    assert_eq!(too_fast.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&too_fast.stderr).contains("at least 50ms"),
        "stderr: {}",
        String::from_utf8_lossy(&too_fast.stderr)
    );

    let conflict = Command::new(bin())
        .current_dir(root)
        .args(["--watch", "--staged"])
        .output()?;
    assert_eq!(conflict.status.code(), Some(2));

    let missing = Command::new(bin())
        .current_dir(root)
        .args(["--watch", "does-not-exist"])
        .output()?;
    assert_eq!(missing.status.code(), Some(2));

    Ok(())
}

#[test]
fn collect_watched_entries_respects_ignore_gitignore_symlinks_and_detects_new_files() -> Result<()>
{
    let dir = TempDir::new()?;
    let root = dir.path();

    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("ignored-dir"))?;
    fs::create_dir_all(root.join("gitignored-dir"))?;
    fs::write(root.join("src/good.ts"), "")?;
    fs::write(root.join("ignored-dir/skip.ts"), "")?;
    fs::write(root.join("gitignored-dir/hidden.ts"), "")?;
    fs::write(root.join(".gitignore"), "gitignored-dir/\n")?;

    let cfg_path = root.join("lintp.yml");
    fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .ts: "kebab-case"
  ignore:
    - "lintp.yml"
    - ".gitignore"
    - "ignored-dir"
"#,
    )?;
    let cfg = load_config(&cfg_path)?;

    #[cfg(unix)]
    let _external_dir = {
        let external = TempDir::new()?;
        fs::write(external.path().join("outside.ts"), "")?;
        std::os::unix::fs::symlink(external.path(), root.join("linked-dir"))?;
        external
    };

    let targets = vec![root.to_path_buf()];
    let before = collect_watched_entries(root, &targets, &cfg, true);

    assert!(
        !before.iter().any(|(p, _)| {
            p.components().any(|c| {
                let s = c.as_os_str();
                s == "ignored-dir" || s == "gitignored-dir"
            })
        }),
        "ignored and gitignored trees must be absent: {before:?}"
    );
    assert!(
        before.contains(&(root.join("src"), true)),
        "src directory should have is_dir=true: {before:?}"
    );
    assert!(
        before.contains(&(root.join("src/good.ts"), false)),
        "src/good.ts should have is_dir=false: {before:?}"
    );

    #[cfg(unix)]
    {
        assert!(
            before.contains(&(root.join("linked-dir"), true)),
            "symlinked dir should appear with is_dir=true: {before:?}"
        );
        assert!(
            !before
                .iter()
                .any(|(p, _)| p.file_name().is_some_and(|n| n == "outside.ts")),
            "symlinked dir contents must not be traversed: {before:?}"
        );
    }

    // Creating a new non-ignored file must change the snapshot
    let added = root.join("src/added.ts");
    fs::write(&added, "")?;
    let after = collect_watched_entries(root, &targets, &cfg, true);
    assert_ne!(before, after, "new file should change watched snapshot");
    assert!(
        after.contains(&(added, false)),
        "new file should be recorded with is_dir=false: {after:?}"
    );

    Ok(())
}

#[test]
fn staged_with_zero_changed_files_emits_empty_valid_sarif() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();

    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()?
        .success());
    fs::write(
        root.join("lintp.yml"),
        "lintp:\n  config:\n    .ts: kebab-case\n",
    )?;
    assert!(Command::new("git")
        .args(["add", "lintp.yml"])
        .current_dir(root)
        .status()?
        .success());
    assert!(Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-q",
            "-m",
            "chore: init",
        ])
        .current_dir(root)
        .status()?
        .success());

    let out = Command::new(bin())
        .current_dir(root)
        .args(["--staged", "--format", "sarif"])
        .output()?;
    assert_eq!(out.status.code(), Some(0));
    let sarif: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(sarif["version"], "2.1.0");
    assert_eq!(sarif["runs"][0]["tool"]["driver"]["name"], "lintp");
    assert!(sarif["runs"][0]["results"].as_array().unwrap().is_empty());

    Ok(())
}
