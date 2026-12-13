//! Integration tests for per-rule `ignore:`, CLI `--ignore`, `--baseline` /
//! `--write-baseline`, `--stdin` / `--stdin-null`, `--stats`, DSL
//! `withoutPrefix()` / `replace()`, built-in `flatcase` / `dot-case` matchers,
//! `action.yml`, and `cargo-binstall` metadata.

use anyhow::Result;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

use lintp::config::load_config;
use lintp::dsl::evaluator::suggest_case_rename;
use lintp::lint::{run_lint, LintResult};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_lintp"))
}

fn load_err(path: &Path) -> String {
    match load_config(path) {
        Ok(_) => panic!("expected config load error for {}", path.display()),
        Err(err) => err.to_string(),
    }
}

#[test]
fn per_rule_ignore_and_cli_ignore_exempt_matching_paths_and_validate_globs() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("src/legacy"))?;
    fs::create_dir_all(root.join("src/Active"))?;
    fs::write(root.join("src/legacy/BadName.ts"), "")?;
    fs::write(root.join("src/legacy/BadStyle.css"), "")?;
    fs::write(root.join("src/Active/good-file.ts"), "")?;
    fs::write(root.join("src/Active/ExtraIgnored.ts"), "")?;

    let cfg_path = root.join("lintp.yml");
    fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .ts:
      rule: "kebab-case"
      ignore:
        - "src/legacy/*"
    .css: "kebab-case"
    .dir: "kebab-case"
  ignore:
    - "lintp.yml"
"#,
    )?;

    // Without CLI --ignore: src/legacy/BadName.ts is exempted by `.ts` rule ignore,
    // while src/legacy/BadStyle.css, src/Active (dir), and src/Active/ExtraIgnored.ts fail.
    let out = Command::new(bin())
        .current_dir(root)
        .args(["--format", "json"])
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let failing: Vec<&str> = parsed["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert!(
        !failing.iter().any(|p| p.contains("BadName.ts")),
        "per-rule ignore must exempt BadName.ts: {failing:?}"
    );
    assert!(
        failing.iter().any(|p| p.contains("BadStyle.css")),
        "other rules (.css) must still check files in src/legacy: {failing:?}"
    );
    assert!(failing.iter().any(|p| p.contains("ExtraIgnored.ts")));

    // CLI repeatable --ignore suppresses BadStyle.css and Active dir/files too -> exit 0
    let cli_ignored = Command::new(bin())
        .current_dir(root)
        .args(["--ignore", "*.css", "--ignore", "Active"])
        .output()?;
    assert_eq!(
        cli_ignored.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&cli_ignored.stdout),
        String::from_utf8_lossy(&cli_ignored.stderr)
    );

    // --explain reports per-rule ignore clearly
    let explain = Command::new(bin())
        .current_dir(root)
        .args(["--explain", "src/legacy/BadName.ts"])
        .output()?;
    assert_eq!(explain.status.code(), Some(0));
    let explain_out = String::from_utf8_lossy(&explain.stdout);
    assert!(
        explain_out.contains("ignored") && explain_out.contains("rule '.ts'"),
        "got: {explain_out}"
    );

    // --explain honors CLI --ignore too
    let explain_cli = Command::new(bin())
        .current_dir(root)
        .args(["--explain", "src/legacy/BadStyle.css", "--ignore", "*.css"])
        .output()?;
    assert_eq!(explain_cli.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&explain_cli.stdout).contains("ignored"));

    // Invalid per-rule ignore shapes / globs fail at load time
    let bad_glob = root.join("bad-glob.yml");
    fs::write(
        &bad_glob,
        "lintp:\n  config:\n    .ts:\n      rule: kebab-case\n      ignore:\n        - \"src/[\"\n",
    )?;
    assert!(load_err(&bad_glob).contains("ignore pattern"));

    let bad_type = root.join("bad-type.yml");
    fs::write(
        &bad_type,
        "lintp:\n  config:\n    .ts:\n      rule: kebab-case\n      ignore: \"not-a-list\"\n",
    )?;
    assert!(load_err(&bad_type).contains("must be a list of strings"));

    let empty_item = root.join("empty-item.yml");
    fs::write(
        &empty_item,
        "lintp:\n  config:\n    .ts:\n      rule: kebab-case\n      ignore:\n        - \"   \"\n",
    )?;
    assert!(load_err(&empty_item).contains("non-empty strings"));

    Ok(())
}

#[test]
fn baseline_write_suppress_new_failures_stale_detection_and_fix_interaction() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/good-file.ts"), "")?;
    fs::write(root.join("src/OldBadOne.ts"), "")?;
    fs::write(root.join("src/OldBadTwo.ts"), "")?;

    fs::write(
        root.join("lintp.yml"),
        r#"
lintp:
  config:
    .ts: "kebab-case"
  ignore:
    - "lintp.yml"
    - "baseline.json"
"#,
    )?;

    let baseline_path = root.join("baseline.json");

    // 1. Write baseline (JSON mode)
    let write_out = Command::new(bin())
        .current_dir(root)
        .args(["--write-baseline", "baseline.json", "--format", "json"])
        .output()?;
    assert_eq!(write_out.status.code(), Some(0));
    let write_json: serde_json::Value = serde_json::from_slice(&write_out.stdout)?;
    assert_eq!(write_json["entries"], 2);

    let baseline_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&baseline_path)?)?;
    assert_eq!(baseline_doc["version"], 1);
    assert_eq!(baseline_doc["entries"][0]["path"], "src/OldBadOne.ts");
    assert_eq!(baseline_doc["entries"][1]["path"], "src/OldBadTwo.ts");

    // 2. Lint with baseline: exits 0, reports 2 baselined and 0 stale
    let clean_base = Command::new(bin())
        .current_dir(root)
        .args(["--baseline", "baseline.json", "--format", "json"])
        .output()?;
    assert_eq!(clean_base.status.code(), Some(0));
    let clean_json: serde_json::Value = serde_json::from_slice(&clean_base.stdout)?;
    assert_eq!(clean_json["summary"]["failed"], 0);
    assert_eq!(clean_json["summary"]["baselined"], 2);
    assert_eq!(clean_json["summary"]["stale_baseline"], 0);

    // 3. Add a brand new violating file -> exits 1, ONLY the new file fails
    fs::write(root.join("src/NewViolation.ts"), "")?;
    let new_fail = Command::new(bin())
        .current_dir(root)
        .args(["--baseline", "baseline.json", "--format", "json"])
        .output()?;
    assert_eq!(new_fail.status.code(), Some(1));
    let fail_json: serde_json::Value = serde_json::from_slice(&new_fail.stdout)?;
    assert_eq!(fail_json["summary"]["failed"], 1);
    assert_eq!(fail_json["summary"]["baselined"], 2);
    assert_eq!(fail_json["results"][0]["path"], "./src/NewViolation.ts");

    // 4. --fix --baseline only renames the NEW violation, leaving baselined files intact
    let fix_out = Command::new(bin())
        .current_dir(root)
        .args(["--fix", "--baseline", "baseline.json"])
        .output()?;
    assert_eq!(fix_out.status.code(), Some(0));
    assert!(root.join("src/new-violation.ts").exists());
    assert!(root.join("src/OldBadOne.ts").exists());
    assert!(root.join("src/OldBadTwo.ts").exists());

    // 5. Fix one baselined file -> full-tree run detects 1 stale entry
    fs::rename(
        root.join("src/OldBadOne.ts"),
        root.join("src/old-bad-one.ts"),
    )?;
    let stale_human = Command::new(bin())
        .current_dir(root)
        .args(["--baseline", "baseline.json"])
        .output()?;
    assert_eq!(stale_human.status.code(), Some(0));
    let stale_stdout = String::from_utf8_lossy(&stale_human.stdout);
    assert!(
        stale_stdout.contains("1 baselined") && stale_stdout.contains("1 stale entry"),
        "got: {stale_stdout}"
    );

    // 6. Subset run omits stale_baseline so untouched files aren't falsely flagged stale
    let subset_json_out = Command::new(bin())
        .current_dir(root)
        .args([
            "src/good-file.ts",
            "--baseline",
            "baseline.json",
            "--format",
            "json",
        ])
        .output()?;
    assert_eq!(subset_json_out.status.code(), Some(0));
    let subset_json: serde_json::Value = serde_json::from_slice(&subset_json_out.stdout)?;
    assert!(subset_json["summary"].get("stale_baseline").is_none());

    // 7. Unsupported baseline version exits 2
    fs::write(
        root.join("bad-baseline.json"),
        r#"{"version": 99, "entries": []}"#,
    )?;
    let bad_ver = Command::new(bin())
        .current_dir(root)
        .args(["--baseline", "bad-baseline.json"])
        .output()?;
    assert_eq!(bad_ver.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_ver.stderr).contains("Unsupported baseline version 99"));

    // 8. --write-baseline conflicts with partial-scope flags (--staged, --diff, --stdin)
    for extra in [&["--staged"][..], &["--diff", "HEAD"][..], &["--stdin"][..]] {
        let mut cmd = Command::new(bin());
        cmd.current_dir(root)
            .args(["--write-baseline", "baseline.json"])
            .args(extra);
        let conflict = cmd.output()?;
        assert_eq!(
            conflict.status.code(),
            Some(2),
            "expected clap conflict for --write-baseline with {extra:?}"
        );
    }

    // 9. --write-baseline on a clean tree writes 0 entries cleanly in human mode
    let clean_dir = TempDir::new()?;
    fs::write(
        clean_dir.path().join("lintp.yml"),
        "lintp:\n  config:\n    .ts: kebab-case\n  ignore:\n    - lintp.yml\n",
    )?;
    fs::write(clean_dir.path().join("good-file.ts"), "")?;
    let empty_base = Command::new(bin())
        .current_dir(clean_dir.path())
        .args(["--write-baseline", "empty-baseline.json"])
        .output()?;
    assert_eq!(empty_base.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&empty_base.stdout).contains("Wrote 0 baseline entries"),
        "got: {}",
        String::from_utf8_lossy(&empty_base.stdout)
    );
    let empty_doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(
        clean_dir.path().join("empty-baseline.json"),
    )?)?;
    assert_eq!(
        empty_doc,
        serde_json::json!({ "version": 1, "entries": [] })
    );

    Ok(())
}

#[test]
fn stdin_reads_newline_and_nul_delimited_paths_and_handles_empty_input() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/good-file.ts"), "")?;
    fs::write(root.join("src/BadFile.ts"), "")?;
    fs::write(root.join("src/also bad.ts"), "")?;

    fs::write(
        root.join("lintp.yml"),
        "lintp:\n  config:\n    .ts: \"kebab-case\"\n",
    )?;

    // Newline-delimited with only the good file -> exits 0
    let mut child = Command::new(bin())
        .current_dir(root)
        .args(["--stdin", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"src/good-file.ts\r\n\nsrc/good-file.ts\n")?;
    let out = child.wait_with_output()?;
    assert_eq!(out.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(parsed["summary"]["checked"], 1);

    // NUL-delimited (-0) handles filenames with spaces -> exits 1 with both failing files
    let mut child_nul = Command::new(bin())
        .current_dir(root)
        .args(["--stdin", "-0", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child_nul
        .stdin
        .take()
        .unwrap()
        .write_all(b"src/BadFile.ts\0src/also bad.ts\0")?;
    let out_nul = child_nul.wait_with_output()?;
    assert_eq!(out_nul.status.code(), Some(1));
    let parsed_nul: serde_json::Value = serde_json::from_slice(&out_nul.stdout)?;
    assert_eq!(parsed_nul["summary"]["failed"], 2);

    // Empty stdin -> exits 0 cleanly
    let mut child_empty = Command::new(bin())
        .current_dir(root)
        .arg("--stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    drop(child_empty.stdin.take());
    let out_empty = child_empty.wait_with_output()?;
    assert_eq!(out_empty.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out_empty.stdout).contains("0 paths from stdin"));

    // Conflict with positional paths -> exits 2
    let conflict = Command::new(bin())
        .current_dir(root)
        .args(["--stdin", "src/good-file.ts"])
        .output()?;
    assert_eq!(conflict.status.code(), Some(2));

    Ok(())
}

#[test]
fn stats_reports_per_rule_counts_ignored_and_unmatched_in_human_and_json() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("src/legacy"))?;
    fs::write(root.join("src/good-file.ts"), "")?;
    fs::write(root.join("src/BadFile.ts"), "")?;
    fs::write(root.join("src/legacy/SkipMe.ts"), "")?;
    fs::write(root.join("src/WarnDoc.md"), "")?;
    fs::write(root.join("src/unmatched.xyz"), "")?;

    fs::write(
        root.join("lintp.yml"),
        r#"
lintp:
  config:
    .ts:
      rule: "kebab-case"
      ignore:
        - "src/legacy/*"
    .md:
      rule: "kebab-case"
      severity: warn
  ignore:
    - "lintp.yml"
"#,
    )?;

    let human = Command::new(bin())
        .current_dir(root)
        .arg("--stats")
        .output()?;
    assert_eq!(human.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Rule coverage stats:"), "got: {stdout}");
    assert!(stdout.contains("Ignored"), "got: {stdout}");
    assert!(stdout.contains("unmatched"), "got: {stdout}");

    let json_out = Command::new(bin())
        .current_dir(root)
        .args(["--stats", "--format", "json"])
        .output()?;
    assert_eq!(json_out.status.code(), Some(1));
    let doc: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert_eq!(doc["stats"]["by_rule"][".ts"]["matched"], 2);
    assert_eq!(doc["stats"]["by_rule"][".ts"]["passed"], 1);
    assert_eq!(doc["stats"]["by_rule"][".ts"]["failed"], 1);
    assert_eq!(doc["stats"]["by_rule"][".ts"]["ignored"], 1);
    assert_eq!(doc["stats"]["by_rule"][".md"]["warnings"], 1);
    assert!(doc["stats"]["unmatched"].as_u64().unwrap() >= 1);

    Ok(())
}

#[test]
fn dsl_without_prefix_replace_and_flatcase_dot_case_matchers_work_end_to_end() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::write(root.join("Auth.tsx"), "")?;
    fs::write(root.join("useAuth.ts"), "")?;
    fs::write(root.join("useOrphan.ts"), "")?;
    fs::write(root.join("flatname.txt"), "")?;
    fs::write(root.join("Bad_Flat.txt"), "")?;
    fs::write(root.join("my.dot.name.cfg"), "")?;
    fs::write(root.join("BadDotName.cfg"), "")?;
    fs::write(root.join("user_service.rs"), "")?;

    let cfg_path = root.join("lintp.yml");
    fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .tsx: "pascal-case"
    .ts: 'startsWith($BASENAME, "use") && exists("${withoutPrefix($BASENAME, ''use'')}.tsx")'
    .txt: "flatcase"
    .cfg: "dot-case"
    .rs: 'replace($BASENAME, "_", "-") == "user-service"'
  ignore:
    - "lintp.yml"
"#,
    )?;
    let cfg = load_config(&cfg_path)?;
    let results = run_lint(root, &cfg, false)?;

    let mut failed: Vec<String> = results
        .iter()
        .filter_map(|r| match r {
            LintResult::Failure { path, .. } => {
                Some(path.file_name().unwrap().to_string_lossy().to_string())
            }
            LintResult::Success(_) => None,
        })
        .collect();
    failed.sort();
    assert_eq!(
        failed,
        vec!["BadDotName.cfg", "Bad_Flat.txt", "useOrphan.ts"]
    );

    assert_eq!(
        suggest_case_rename("Bad_Flat", "txt", false, "flatcase").as_deref(),
        Some("badflat.txt")
    );
    assert_eq!(
        suggest_case_rename("BadDotName", "cfg", false, "dot-case").as_deref(),
        Some("bad.dot.name.cfg")
    );

    // Wrong argument types for withoutPrefix / replace return clean errors
    let bad_wp = root.join("bad-wp.yml");
    fs::write(
        &bad_wp,
        "lintp:\n  config:\n    .txt: 'withoutPrefix($DEPTH, \"a\") == \"0\"'\n",
    )?;
    assert!(run_lint(root, &load_config(&bad_wp)?, false)
        .unwrap_err()
        .to_string()
        .contains("withoutPrefix() requires string arguments"));

    let bad_rep = root.join("bad-rep.yml");
    fs::write(
        &bad_rep,
        "lintp:\n  config:\n    .txt: 'replace($BASENAME, $DEPTH, \"x\") == \"a\"'\n",
    )?;
    assert!(run_lint(root, &load_config(&bad_rep)?, false)
        .unwrap_err()
        .to_string()
        .contains("replace() requires three string arguments"));

    Ok(())
}

#[test]
fn action_yml_and_cargo_binstall_metadata_are_valid() -> Result<()> {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let action_raw = fs::read_to_string(repo.join("action.yml"))?;
    let action: serde_norway::Value = serde_norway::from_str(&action_raw)?;
    assert_eq!(action["name"].as_str(), Some("lintp"));
    assert_eq!(action["runs"]["using"].as_str(), Some("composite"));
    assert!(action["inputs"]["format"].is_mapping());
    assert!(action["inputs"]["baseline"].is_mapping());
    assert!(action["inputs"]["sarif-file"].is_mapping());

    let cargo_toml = fs::read_to_string(repo.join("Cargo.toml"))?;
    assert!(cargo_toml.contains("[package.metadata.binstall]"));
    assert!(cargo_toml.contains("pkg-fmt = \"bin\""));

    Ok(())
}
