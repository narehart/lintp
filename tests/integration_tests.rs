//! End-to-end tests that run the compiled `lintp` binary against a
//! temporary project and assert on its output and exit code.

use anyhow::Result;
use std::path::PathBuf;
use std::process::Command;

mod common;
use common::constants::*;

/// Structure to hold both the temporary directory and the path
struct TestProject {
    _temp_dir: tempfile::TempDir, // Underscore prefix indicates it's kept for its lifetime
    root_path: PathBuf,
}

/// Helper function to create a temporary test project
fn create_test_project() -> Result<TestProject> {
    let temp_dir: tempfile::TempDir = tempfile::tempdir()?;
    let root_path: PathBuf = temp_dir.path().to_path_buf();

    // Create project structure
    std::fs::create_dir(root_path.join("src"))?;
    std::fs::create_dir(root_path.join("src").join("components"))?;
    std::fs::create_dir(root_path.join("src").join("utils"))?;
    std::fs::create_dir(root_path.join("src").join("api"))?;
    std::fs::create_dir(root_path.join("tests"))?;
    std::fs::create_dir(root_path.join("dist"))?;
    std::fs::create_dir(root_path.join("node_modules"))?;

    // Create some files
    std::fs::write(root_path.join("src").join("index.js"), "// Entry point")?;
    std::fs::write(
        root_path.join("src").join("components").join("Button.js"),
        "// Button component",
    )?;
    std::fs::write(
        root_path.join("src").join("components").join("Card.js"),
        "// Card component",
    )?;
    std::fs::write(
        root_path.join("src").join("utils").join("format-date.js"),
        "// Date formatter",
    )?;
    std::fs::write(
        root_path.join("src").join("api").join("users.js"),
        "// Users API",
    )?;
    std::fs::write(root_path.join("tests").join("app.test.js"), "// App tests")?;

    // Create config file using standardized patterns
    let config_content = create_standard_test_config();
    std::fs::write(root_path.join("lintp.yml"), config_content)?;

    Ok(TestProject {
        _temp_dir: temp_dir,
        root_path,
    })
}

/// Helper function to create a test project with invalid files
fn create_test_project_with_errors() -> Result<TestProject> {
    let test_project = create_test_project()?;

    // Create files that violate rules
    std::fs::write(
        test_project.root_path.join("src").join("INVALID-CASE.js"),
        "// Invalid filename - should be kebab-case or PascalCase",
    )?;
    std::fs::write(
        test_project
            .root_path
            .join("src")
            .join("components")
            .join("select.js"),
        "// Invalid PascalCase for component",
    )?;
    std::fs::write(
        test_project
            .root_path
            .join("src")
            .join("utils")
            .join("DateFormatter.js"),
        "// Invalid kebab-case for utility",
    )?;
    std::fs::write(
        test_project
            .root_path
            .join("src")
            .join("api")
            .join("INVALID-API.js"),
        "// Invalid camelCase for API",
    )?;
    std::fs::write(
        test_project.root_path.join("tests").join("app.js"),
        "// Missing .test in filename",
    )?;

    Ok(test_project)
}

/// Integration test for a valid project
#[test]
fn test_valid_project() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let status = output.status;

    // Check that the command was successful
    assert!(
        output.status.success(),
        "Command failed with status {:?}.\nSTDOUT:\n{}\nSTDERR:\n{}",
        status.code(),
        stdout,
        stderr
    );

    // Check that the output contains success message
    assert!(
        stdout.contains("checked, 0 failed"),
        "Expected success message, got: {stdout}"
    );

    Ok(())
}

/// Integration test for a project with errors
#[test]
fn test_project_with_errors() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    // Check that the command failed (non-zero exit code)
    assert!(
        !output.status.success(),
        "Command should have failed but succeeded"
    );

    // Check that the output contains error messages for each invalid file
    assert!(
        stdout.contains("INVALID-CASE.js") || stderr.contains("INVALID-CASE.js"),
        "Should report INVALID-CASE.js"
    );
    assert!(
        stdout.contains("select.js") || stderr.contains("select.js"),
        "Should report select.js"
    );
    assert!(
        stdout.contains("DateFormatter.js") || stderr.contains("DateFormatter.js"),
        "Should report DateFormatter.js"
    );
    assert!(
        stdout.contains("INVALID-API.js") || stderr.contains("INVALID-API.js"),
        "Should report INVALID-API.js"
    );
    assert!(
        stdout.contains("app.js") || stderr.contains("app.js"),
        "Should report app.js"
    );

    // Check that the output contains the failure summary
    assert!(
        stdout.contains("failed"),
        "Expected failure message, got: {stdout}"
    );

    Ok(())
}

/// Integration test with custom config path
#[test]
fn test_with_custom_config_path() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    // Move the config file to a different location
    let custom_config_path = test_project.root_path.join("custom-config.yml");
    std::fs::rename(
        test_project.root_path.join("lintp.yml"),
        &custom_config_path,
    )?;

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--config", "custom-config.yml"])
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let status = output.status;

    // Check that the command was successful
    assert!(
        output.status.success(),
        "Command failed with status {:?}.\nSTDOUT:\n{}\nSTDERR:\n{}",
        status.code(),
        stdout,
        stderr
    );

    // Check that the output contains success message
    assert!(
        stdout.contains("checked, 0 failed"),
        "Expected success message, got: {stdout}"
    );

    Ok(())
}

/// Verbose lists every path checked, not just the failures.
#[test]
fn test_with_verbose_output() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--verbose"])
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let checked = stdout.lines().filter(|line| line.contains('✓')).count();

    assert!(
        checked >= 10,
        "should list every checked path, found {checked}:\n{stdout}"
    );

    Ok(())
}

/// The default output is failures only: a clean run on a large project should
/// print a single line, not one per file.
#[test]
fn test_default_output_lists_only_failures() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    assert!(
        !stdout.contains('✓'),
        "passing paths should be hidden by default:\n{stdout}"
    );
    assert!(stdout.contains("INVALID-CASE.js"), "got:\n{stdout}");

    Ok(())
}

/// A clean run says so in one line rather than listing the whole tree.
#[test]
fn test_clean_run_prints_one_line() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected a single summary line, got:\n{stdout}"
    );

    Ok(())
}

/// The JSON document has to be the only thing on stdout, or a consumer
/// piping it into a parser gets a syntax error.
#[test]
fn test_json_output_is_parseable() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    for args in [
        vec!["--format", "json"],
        vec!["--format", "json", "--verbose"],
    ] {
        let output = Command::new(&binary_path)
            .current_dir(&test_project.root_path)
            .args(&args)
            .output()?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{args:?} did not produce JSON: {e}\n{stdout}"));

        let summary = &parsed["summary"];
        assert!(summary["checked"].as_u64().expect("checked") > 0);
        assert!(summary["failed"].as_u64().expect("failed") > 0);

        let reported = parsed["results"].as_array().expect("results array");
        assert!(reported.iter().any(|r| r["status"] == "failure"));
    }

    Ok(())
}

/// Exit code is the CI contract and must not depend on the format.
#[test]
fn test_exit_code_is_the_same_in_both_formats() -> Result<()> {
    let clean = create_test_project()?;
    let failing = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    for format in ["human", "json"] {
        let ok = Command::new(&binary_path)
            .current_dir(&clean.root_path)
            .args(["--format", format])
            .output()?;
        assert!(ok.status.success(), "{format} should exit 0 on a clean run");

        let bad = Command::new(&binary_path)
            .current_dir(&failing.root_path)
            .args(["--format", format])
            .output()?;
        assert_eq!(
            bad.status.code(),
            Some(1),
            "{format} should exit 1 on a violation"
        );
    }

    Ok(())
}

/// Integration test with missing config
#[test]
fn test_with_missing_config() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    // Remove the config file
    std::fs::remove_file(test_project.root_path.join("lintp.yml"))?;

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    // Check that the command failed
    assert!(
        !output.status.success(),
        "Command should have failed with missing config"
    );

    // Check that the output contains error message about missing config
    assert!(
        stderr.contains("No config file found"),
        "Should report missing config file, got: {stderr}"
    );

    Ok(())
}

/// Running `lintp /path/to/project` from a different working directory should
/// automatically discover `/path/to/project/lintp.yml`.
#[test]
fn test_target_dir_discovers_its_own_config() -> Result<()> {
    let test_project = create_test_project()?;
    let other_dir = tempfile::tempdir()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(other_dir.path())
        .arg(&test_project.root_path)
        .output()?;

    assert!(
        output.status.success(),
        "expected lintp <dir> from another cwd to find <dir>/lintp.yml, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// `--check-config` validates `lintp.yml` in human and JSON formats.
#[test]
fn test_check_config_flag() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let human = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .arg("--check-config")
        .output()?;
    assert!(human.status.success());
    assert!(String::from_utf8_lossy(&human.stdout).contains("is valid"));

    let json = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--check-config", "--format", "json"])
        .output()?;
    assert!(json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(parsed["valid"], true);

    Ok(())
}

/// `--explain <PATH>` prints scope/rule/variables and mirrors pass/fail exit code.
#[test]
fn test_explain_flag() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let fail_out = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--explain", "src/INVALID-CASE.js", "--format", "json"])
        .output()?;
    assert_eq!(fail_out.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&fail_out.stdout)?;
    assert_eq!(parsed["rule_key"], ".js");
    assert_eq!(parsed["result"]["status"], "failure");

    let pass_out = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--explain", "src/index.js"])
        .output()?;
    assert!(pass_out.status.success());
    assert!(String::from_utf8_lossy(&pass_out.stdout).contains("✓ pass"));

    Ok(())
}

/// Passing a single file on the CLI checks that file rather than exiting 0 on 0 files.
#[test]
fn test_single_file_cli_target() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .arg("src/INVALID-CASE.js")
        .output()?;

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("INVALID-CASE.js"));
    Ok(())
}

/// Multi-file CLI targets (e.g. from `lint-staged`) evaluate every given file
/// while preserving path-scoped rules (`src/components/*`).
#[test]
fn test_multiple_file_args_preserve_path_scopes() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["src/index.js", "src/components/select.js"])
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}");
    assert!(
        stdout.contains("select.js"),
        "src/components/* scope must apply to select.js, got: {stdout}"
    );
    assert!(stdout.contains("1 of 2 failed"), "got: {stdout}");

    Ok(())
}

/// `lintp.yaml` is auto-discovered alongside `lintp.yml`.
#[test]
fn test_auto_discovers_lintp_yaml() -> Result<()> {
    let test_project = create_test_project()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));
    std::fs::rename(
        test_project.root_path.join("lintp.yml"),
        test_project.root_path.join("lintp.yaml"),
    )?;

    let output = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .output()?;
    assert!(
        output.status.success(),
        "expected lintp.yaml to be discovered, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// `--init` generates a valid starter `lintp.yml` and refuses to overwrite an existing one.
#[test]
fn test_init_generates_valid_config_and_refuses_overwrite() -> Result<()> {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n")?;
    std::fs::write(temp.path().join(".gitignore"), "target/\n")?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let init = Command::new(&binary_path)
        .current_dir(temp.path())
        .arg("--init")
        .output()?;
    assert!(
        init.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(temp.path().join("lintp.yml").is_file());

    // Generated config must pass --check-config cleanly.
    let check = Command::new(&binary_path)
        .current_dir(temp.path())
        .arg("--check-config")
        .output()?;
    assert!(
        check.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    // Running --init again must refuse to overwrite (exit code 2 for runtime/config error).
    let second = Command::new(&binary_path)
        .current_dir(temp.path())
        .arg("--init")
        .output()?;
    assert_eq!(second.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&second.stderr).contains("already exists"));

    Ok(())
}

/// `--format github`, `--quiet`, `--color`, and `--check-config` warnings work end-to-end.
#[test]
fn test_github_format_quiet_color_and_check_config_warnings() -> Result<()> {
    let test_project = create_test_project_with_errors()?;
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    let gh = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--format", "github"])
        .output()?;
    assert_eq!(gh.status.code(), Some(1));
    let gh_out = String::from_utf8_lossy(&gh.stdout);
    assert!(
        gh_out.contains("::error file=src/INVALID-CASE.js,title=lintp (.js)::"),
        "got: {gh_out}"
    );

    let quiet = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--quiet", "--color", "never"])
        .output()?;
    assert_eq!(quiet.status.code(), Some(1));
    assert!(
        quiet.stdout.is_empty(),
        "expected empty stdout with --quiet"
    );

    // Unused matcher triggers warning in --check-config JSON output.
    let warn_cfg = test_project.root_path.join("warn.yml");
    std::fs::write(
        &warn_cfg,
        "lintp:\n  custom-matchers:\n    unused-one: \"true\"\n  config:\n    .js: \"true\"\n",
    )?;
    let check = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--check-config", "-c", "warn.yml", "--format", "json"])
        .output()?;
    assert!(check.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&check.stdout)?;
    assert_eq!(parsed["valid"], true);
    assert_eq!(parsed["warnings"].as_array().unwrap().len(), 1);

    let check_gh = Command::new(&binary_path)
        .current_dir(&test_project.root_path)
        .args(["--check-config", "-c", "warn.yml", "--format", "github"])
        .output()?;
    assert!(check_gh.status.success());
    assert!(
        String::from_utf8_lossy(&check_gh.stdout).contains("::warning file=warn.yml::"),
        "expected github warning command"
    );

    Ok(())
}

/// CLI DX checks: exit code 2 for runtime/config errors, `--check-config --format json`
/// errors on stdout, conflicting flags, `--explain` root normalization and `--respect-gitignore`,
/// nonexistent path errors, and rename suggestions.
#[test]
fn test_cli_dx_exit_codes_json_errors_explain_parity_and_suggestions() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    std::fs::write(
        root.join("lintp.yml"),
        "lintp:\n  config:\n    .ts: \"kebab-case && $PARENT == \\\".\\\"\"\n  ignore: []\n",
    )?;
    std::fs::write(root.join("BadName.ts"), "")?;
    std::fs::write(root.join(".gitignore"), "IgnoredFile.ts\n")?;
    std::fs::write(root.join("IgnoredFile.ts"), "")?;

    // Full lint and `--explain` agree on root `$PARENT == "."` and emit rename suggestion.
    let lint_out = Command::new(&binary_path).current_dir(root).output()?;
    assert_eq!(lint_out.status.code(), Some(1));
    let lint_stdout = String::from_utf8_lossy(&lint_out.stdout);
    assert!(
        lint_stdout.contains("(e.g. bad-name.ts)"),
        "expected rename suggestion, got: {lint_stdout}"
    );

    let explain_out = Command::new(&binary_path)
        .current_dir(root)
        .args(["--explain", "BadName.ts"])
        .output()?;
    assert_eq!(explain_out.status.code(), Some(1));
    let explain_stdout = String::from_utf8_lossy(&explain_out.stdout);
    assert!(
        explain_stdout.contains("$PARENT=\".\""),
        "got: {explain_stdout}"
    );
    assert!(
        explain_stdout.contains("(e.g. bad-name.ts)"),
        "got: {explain_stdout}"
    );

    // `--explain --respect-gitignore` honors CLI gitignore override.
    let ignored_explain = Command::new(&binary_path)
        .current_dir(root)
        .args(["--explain", "IgnoredFile.ts", "--respect-gitignore"])
        .output()?;
    assert!(ignored_explain.status.success());
    assert!(
        String::from_utf8_lossy(&ignored_explain.stdout).contains("ignored"),
        "expected gitignored path to be reported as ignored"
    );

    // `--explain` on nonexistent path flags `(file, does not exist)`.
    let missing_explain = Command::new(&binary_path)
        .current_dir(root)
        .args(["--explain", "FutureFile.ts"])
        .output()?;
    assert_eq!(missing_explain.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_explain.stdout).contains("does not exist"),
        "expected does not exist tag"
    );

    // Nonexistent explicit target exits 2 with a clean error message.
    let missing_target = Command::new(&binary_path)
        .current_dir(root)
        .arg("no-such-path")
        .output()?;
    assert_eq!(missing_target.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&missing_target.stderr).contains("Path not found: no-such-path")
    );

    // Conflicting mode flags exit 2 via clap.
    let conflict = Command::new(&binary_path)
        .current_dir(root)
        .args(["--check-config", "--explain", "BadName.ts"])
        .output()?;
    assert_eq!(conflict.status.code(), Some(2));

    // `--check-config --format json` emits valid JSON with valid=false and exits 2 on bad config.
    std::fs::write(
        root.join("broken.yml"),
        "lintp:\n  config:\n    .ts: '$NAME = \"a.ts\"'\n",
    )?;
    let bad_json = Command::new(&binary_path)
        .current_dir(root)
        .args(["--check-config", "-c", "broken.yml", "--format", "json"])
        .output()?;
    assert_eq!(bad_json.status.code(), Some(2));
    let parsed: serde_json::Value = serde_json::from_slice(&bad_json.stdout)?;
    assert_eq!(parsed["valid"], false);
    assert!(
        parsed["error"]
            .as_str()
            .unwrap()
            .contains("end of expression"),
        "expected friendly renamed Pest rules, got: {}",
        parsed["error"]
    );

    Ok(())
}

/// Tests bare root-level file `siblings()`/`exists()`, `--explain` matcher traces,
/// `--check-config --strict`, `--init --config`, `--max-errors`, `--verbose` timing,
/// `--completions`, and `--staged` / `--diff`.
#[test]
fn test_root_siblings_strict_check_explain_traces_completions_and_git_diff() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    // 1. Bare root-level file target with exists() + siblings() must match full walk.
    std::fs::write(
        root.join("lintp.yml"),
        "lintp:\n  custom-matchers:\n    has-readme: 'exists(\"README.md\") && in(\"README.md\", siblings(\"*.md\"))'\n    unused-one: \"true\"\n  config:\n    .md: \"has-readme\"\n    .ts: \"kebab-case\"\n",
    )?;
    std::fs::write(root.join("README.md"), "")?;

    let bare_file = Command::new(&binary_path)
        .current_dir(root)
        .arg("README.md")
        .output()?;
    assert!(
        bare_file.status.success(),
        "bare root file with exists/siblings failed: {}",
        String::from_utf8_lossy(&bare_file.stdout)
    );

    // 2. `--explain` shows custom matcher breakdown in human and JSON formats.
    let explain = Command::new(&binary_path)
        .current_dir(root)
        .args(["--explain", "README.md"])
        .output()?;
    assert!(explain.status.success());
    let explain_out = String::from_utf8_lossy(&explain.stdout);
    assert!(explain_out.contains("matchers:"), "got: {explain_out}");
    assert!(explain_out.contains("has-readme"), "got: {explain_out}");

    let explain_json = Command::new(&binary_path)
        .current_dir(root)
        .args(["--explain", "README.md", "--format", "json"])
        .output()?;
    let parsed: serde_json::Value = serde_json::from_slice(&explain_json.stdout)?;
    assert_eq!(parsed["matchers"][0]["name"], "has-readme");
    assert_eq!(parsed["matchers"][0]["matched"], true);

    // 3. `--check-config --strict` exits 2 when warnings exist (human & JSON).
    let strict_human = Command::new(&binary_path)
        .current_dir(root)
        .args(["--check-config", "--strict"])
        .output()?;
    assert_eq!(strict_human.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&strict_human.stdout).contains("failed strict check"));

    let strict_json = Command::new(&binary_path)
        .current_dir(root)
        .args(["--check-config", "--strict", "--format", "json"])
        .output()?;
    assert_eq!(strict_json.status.code(), Some(2));
    let strict_parsed: serde_json::Value = serde_json::from_slice(&strict_json.stdout)?;
    assert_eq!(strict_parsed["valid"], false);

    // 4. `--init --config custom.yml` honors `--config` and detects Go/Java projects.
    std::fs::write(root.join("go.mod"), "module example.com/app\n")?;
    let init_custom = Command::new(&binary_path)
        .current_dir(root)
        .args(["--init", "--config", "custom.yml"])
        .output()?;
    assert!(init_custom.status.success());
    assert!(root.join("custom.yml").is_file());
    assert!(String::from_utf8_lossy(&init_custom.stdout).contains("Go"));
    std::fs::remove_file(root.join("custom.yml"))?;

    // 5. `--max-errors 1` caps printed failures and `--verbose` prints duration.
    std::fs::write(root.join("BadOne.ts"), "")?;
    std::fs::write(root.join("BadTwo.ts"), "")?;
    let capped = Command::new(&binary_path)
        .current_dir(root)
        .args(["--max-errors", "1", "--verbose"])
        .output()?;
    assert_eq!(capped.status.code(), Some(1));
    let capped_out = String::from_utf8_lossy(&capped.stdout);
    assert!(
        capped_out.contains("… and 1 more failure"),
        "got: {capped_out}"
    );
    assert!(
        capped_out.contains("ms\n") || capped_out.contains("s\n"),
        "expected timing in verbose output, got: {capped_out}"
    );

    // 6. `--completions zsh` prints shell completion script.
    let comp = Command::new(&binary_path)
        .args(["--completions", "zsh"])
        .output()?;
    assert!(comp.status.success());
    assert!(String::from_utf8_lossy(&comp.stdout).contains("#compdef lintp"));

    // 7. `--staged` and `--diff HEAD` lint only git-changed files.
    let git_init = Command::new("git").current_dir(root).arg("init").output()?;
    assert!(git_init.status.success());
    let _ = Command::new("git")
        .current_dir(root)
        .args(["config", "user.email", "test@example.com"])
        .output()?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["config", "user.name", "Test"])
        .output()?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["add", "lintp.yml", "README.md", "BadOne.ts"])
        .output()?;
    let commit_out = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            "chore: init",
        ])
        .output()?;
    assert!(
        commit_out.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );

    // Clean diff against HEAD -> 0 changed files.
    let empty_staged = Command::new(&binary_path)
        .current_dir(root)
        .arg("--staged")
        .output()?;
    assert!(empty_staged.status.success());
    assert!(String::from_utf8_lossy(&empty_staged.stdout).contains("0 changed files"));

    // Stage only a valid file -> `--staged` passes despite existing BadOne.ts in repo!
    std::fs::write(root.join("good-file.ts"), "")?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["add", "good-file.ts"])
        .output()?;
    let staged_ok = Command::new(&binary_path)
        .current_dir(root)
        .arg("--staged")
        .output()?;
    assert!(
        staged_ok.status.success(),
        "expected --staged to check only good-file.ts, got: {}",
        String::from_utf8_lossy(&staged_ok.stdout)
    );

    // Stage BadTwo.ts -> `--diff HEAD` catches BadTwo.ts.
    let _ = Command::new("git")
        .current_dir(root)
        .args(["add", "BadTwo.ts"])
        .output()?;
    let diff_fail = Command::new(&binary_path)
        .current_dir(root)
        .args(["--diff", "HEAD"])
        .output()?;
    assert_eq!(diff_fail.status.code(), Some(1));
    let diff_out = String::from_utf8_lossy(&diff_fail.stdout);
    assert!(diff_out.contains("BadTwo.ts"), "got: {diff_out}");
    assert!(
        !diff_out.contains("BadOne.ts"),
        "unchanged BadOne.ts must not be checked: {diff_out}"
    );

    Ok(())
}

/// Covers `--fix` / `--dry-run`, structured JSON `scope`/`suggestion`,
/// multi-path `--explain`, `--list-matchers`, `--check-config --verbose`,
/// smart `--init` inference, and `--staged` ancestor `.dir` + NUL-safe `-z` parsing.
#[test]
fn test_fix_list_matchers_multi_explain_smart_init_and_staged_dirs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    // 1. `--list-matchers` works without a config file (human & JSON).
    let list_no_cfg = Command::new(&binary_path)
        .current_dir(root)
        .arg("--list-matchers")
        .output()?;
    assert!(list_no_cfg.status.success());
    let list_out = String::from_utf8_lossy(&list_no_cfg.stdout);
    assert!(list_out.contains("kebab-case"), "got: {list_out}");
    assert!(list_out.contains("$BASENAME"), "got: {list_out}");
    assert!(list_out.contains("siblings()"), "got: {list_out}");

    // 2. Smart `--init` infers dominant camel-case from existing `.ts` files.
    std::fs::write(root.join("tsconfig.json"), "{}\n")?;
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::write(root.join("src/userService.ts"), "")?;
    std::fs::write(root.join("src/authHelper.ts"), "")?;
    std::fs::write(root.join("src/apiClient.ts"), "")?;

    let smart_init = Command::new(&binary_path)
        .current_dir(root)
        .arg("--init")
        .output()?;
    assert!(smart_init.status.success());
    let init_stdout = String::from_utf8_lossy(&smart_init.stdout);
    assert!(
        init_stdout.contains(".ts -> camel-case"),
        "expected inferred camel-case in summary, got: {init_stdout}"
    );
    let generated_cfg = std::fs::read_to_string(root.join("lintp.yml"))?;
    assert!(
        generated_cfg.contains(".ts: \"camel-case\""),
        "expected inferred .ts camel-case rule, got:\n{generated_cfg}"
    );

    // Replace lintp.yml with a scoped config for the remaining CLI tests.
    std::fs::write(
        root.join("lintp.yml"),
        r#"lintp:
  custom-matchers:
    short-name: "count($BASENAME) >= 4"
  config:
    .ts: "kebab-case"
    .dir: "kebab-case"
    .py: "short-name"
    "src/*":
      .ts: "kebab-case"
  ignore:
    - lintp.yml
    - tsconfig.json
    - .git
"#,
    )?;

    // 3. `--list-matchers` with config includes custom matchers (human & JSON).
    let list_json = Command::new(&binary_path)
        .current_dir(root)
        .args(["--list-matchers", "--format", "json"])
        .output()?;
    assert!(list_json.status.success());
    let list_parsed: serde_json::Value = serde_json::from_slice(&list_json.stdout)?;
    assert_eq!(list_parsed["custom_matchers"][0]["name"], "short-name");
    assert!(list_parsed["builtin_matchers"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|m| m["name"] == "kebab-case")));

    // 4. `--check-config --verbose` prints effective config summary (human & JSON).
    let verbose_human = Command::new(&binary_path)
        .current_dir(root)
        .args(["--check-config", "--verbose"])
        .output()?;
    assert!(verbose_human.status.success());
    let vh_out = String::from_utf8_lossy(&verbose_human.stdout);
    assert!(vh_out.contains("custom-matchers"), "got: {vh_out}");
    assert!(vh_out.contains("path scopes"), "got: {vh_out}");
    assert!(vh_out.contains("src/*"), "got: {vh_out}");

    let verbose_json = Command::new(&binary_path)
        .current_dir(root)
        .args(["--check-config", "--verbose", "--format", "json"])
        .output()?;
    assert!(verbose_json.status.success());
    let vj_parsed: serde_json::Value = serde_json::from_slice(&verbose_json.stdout)?;
    assert_eq!(vj_parsed["summary"]["path_scopes"][0], "src/*");
    assert_eq!(vj_parsed["summary"]["custom_matchers"][0], "short-name");

    // 5. Structured `--format json` exposes `scope` and `suggestion`.
    let json_run = Command::new(&binary_path)
        .current_dir(root)
        .args(["--format", "json"])
        .output()?;
    assert_eq!(json_run.status.code(), Some(1));
    let json_parsed: serde_json::Value = serde_json::from_slice(&json_run.stdout)?;
    let results = json_parsed["results"].as_array().expect("results array");
    let user_service = results
        .iter()
        .find(|r| {
            r["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("userService.ts"))
        })
        .expect("userService.ts failure");
    assert_eq!(user_service["scope"], "src/*");
    assert_eq!(user_service["suggestion"], "user-service.ts");

    // 6. Multi-path `--explain` (human & JSON array).
    std::fs::write(root.join("src/good-file.ts"), "")?;
    let multi_explain = Command::new(&binary_path)
        .current_dir(root)
        .args([
            "--explain",
            "src/good-file.ts",
            "src/userService.ts",
            "--format",
            "json",
        ])
        .output()?;
    assert_eq!(multi_explain.status.code(), Some(1));
    let explain_arr: serde_json::Value = serde_json::from_slice(&multi_explain.stdout)?;
    assert_eq!(explain_arr.as_array().map(Vec::len), Some(2));
    assert_eq!(explain_arr[0]["result"]["status"], "success");
    assert_eq!(explain_arr[1]["result"]["status"], "failure");

    let multi_human = Command::new(&binary_path)
        .current_dir(root)
        .args(["--explain", "src/good-file.ts", "src/userService.ts"])
        .output()?;
    assert_eq!(multi_human.status.code(), Some(1));
    let mh_out = String::from_utf8_lossy(&multi_human.stdout);
    assert!(mh_out.contains("✓ pass"), "got: {mh_out}");
    assert!(mh_out.contains("✗ fail"), "got: {mh_out}");

    // 7. `--fix --dry-run` previews without modifying disk (human, JSON, github).
    std::fs::write(root.join("src/a.py"), "")?;
    let dry_human = Command::new(&binary_path)
        .current_dir(root)
        .args(["--fix", "--dry-run"])
        .output()?;
    assert_eq!(dry_human.status.code(), Some(1));
    let dry_out = String::from_utf8_lossy(&dry_human.stdout);
    assert!(dry_out.contains("dry run"), "got: {dry_out}");
    assert!(root.join("src/userService.ts").exists());

    let dry_json = Command::new(&binary_path)
        .current_dir(root)
        .args(["--fix", "--dry-run", "--format", "json"])
        .output()?;
    assert_eq!(dry_json.status.code(), Some(1));
    let dry_parsed: serde_json::Value = serde_json::from_slice(&dry_json.stdout)?;
    assert_eq!(dry_parsed["dry_run"], true);
    assert_eq!(dry_parsed["summary"]["renamed"], 3);
    assert_eq!(dry_parsed["summary"]["unfixable"], 1);

    let dry_gh = Command::new(&binary_path)
        .current_dir(root)
        .args(["--fix", "--dry-run", "--format", "github"])
        .output()?;
    assert_eq!(dry_gh.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dry_gh.stdout).contains("::error file="));

    // 8. Real `--fix` renames all 3 TS files; exits 1 because `a.py` is unfixable.
    let fix_partial = Command::new(&binary_path)
        .current_dir(root)
        .arg("--fix")
        .output()?;
    assert_eq!(fix_partial.status.code(), Some(1));
    assert!(root.join("src/user-service.ts").exists());
    assert!(root.join("src/auth-helper.ts").exists());
    assert!(root.join("src/api-client.ts").exists());

    // Remove unfixable `a.py` and confirm `--fix` and `--fix --dry-run --quiet` exit 0.
    std::fs::remove_file(root.join("src/a.py"))?;
    let fix_clean = Command::new(&binary_path)
        .current_dir(root)
        .arg("--fix")
        .output()?;
    assert!(fix_clean.status.success());
    assert!(String::from_utf8_lossy(&fix_clean.stdout).contains("Nothing to fix"));

    let dry_quiet_clean = Command::new(&binary_path)
        .current_dir(root)
        .args(["--fix", "--dry-run", "--quiet"])
        .output()?;
    assert!(
        dry_quiet_clean.status.success(),
        "expected --fix --dry-run --quiet on clean repo to exit 0"
    );
    assert!(dry_quiet_clean.stdout.is_empty());

    // `--fix --dry-run --quiet` with ONLY a fixable file must exit 1 and leave it unrenamed.
    let dry_quiet_dir = tempfile::tempdir()?;
    std::fs::write(
        dry_quiet_dir.path().join("lintp.yml"),
        "lintp:\n  config:\n    .ts: \"kebab-case\"\n  ignore:\n    - lintp.yml\n",
    )?;
    std::fs::write(dry_quiet_dir.path().join("BadFile.ts"), "")?;
    let dry_quiet_dirty = Command::new(&binary_path)
        .current_dir(dry_quiet_dir.path())
        .args(["--fix", "--dry-run", "--quiet"])
        .output()?;
    assert_eq!(
        dry_quiet_dirty.status.code(),
        Some(1),
        "expected --fix --dry-run --quiet with pending renames to exit 1"
    );
    assert!(dry_quiet_dirty.stdout.is_empty());
    assert!(
        dry_quiet_dir.path().join("BadFile.ts").is_file(),
        "dry run must not rename BadFile.ts"
    );
    assert!(!dry_quiet_dir.path().join("bad-file.ts").exists());

    // 9. `--staged` checks ancestor `.dir` rules AND handles spaces + Unicode (`-z`).
    assert!(Command::new("git")
        .current_dir(root)
        .arg("init")
        .output()?
        .status
        .success());
    let _ = Command::new("git")
        .current_dir(root)
        .args(["config", "user.email", "test@example.com"])
        .output()?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["config", "user.name", "Test"])
        .output()?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["add", "."])
        .output()?;
    assert!(Command::new("git")
        .current_dir(root)
        .args(["commit", "--no-gpg-sign", "-m", "chore: initial"])
        .output()?
        .status
        .success());

    // Add a valid file inside a BAD directory + an untracked bad sibling outside it.
    std::fs::write(root.join("src/UntrackedBad.ts"), "")?;
    std::fs::create_dir_all(root.join("src/BadDir"))?;
    std::fs::write(root.join("src/BadDir/good-child.ts"), "")?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["add", "src/BadDir/good-child.ts"])
        .output()?;

    let staged_dir_fail = Command::new(&binary_path)
        .current_dir(root)
        .arg("--staged")
        .output()?;
    assert_eq!(staged_dir_fail.status.code(), Some(1));
    let staged_out = String::from_utf8_lossy(&staged_dir_fail.stdout);
    assert!(
        staged_out.contains("src/BadDir"),
        "expected --staged to catch BadDir .dir violation, got: {staged_out}"
    );
    assert!(
        !staged_out.contains("UntrackedBad.ts"),
        "must not walk untouched siblings in src/: {staged_out}"
    );

    // Stage a file with spaces & non-ASCII characters (git would C-escape without `-z`).
    std::fs::write(root.join("src/café file.ts"), "")?;
    let _ = Command::new("git")
        .current_dir(root)
        .args(["add", "src/café file.ts"])
        .output()?;
    let staged_unicode = Command::new(&binary_path)
        .current_dir(root)
        .arg("--staged")
        .output()?;
    assert_eq!(staged_unicode.status.code(), Some(1));
    let unicode_out = String::from_utf8_lossy(&staged_unicode.stdout);
    assert!(
        unicode_out.contains("café file.ts"),
        "expected NUL-safe git parsing for Unicode/spaced filename, got: {unicode_out}"
    );

    // 10. Running `--staged` from inside `src/` checks `src` without an `io` empty-path error.
    let staged_from_subdir = Command::new(&binary_path)
        .current_dir(root.join("src"))
        .arg("--staged")
        .output()?;
    let subdir_out = String::from_utf8_lossy(&staged_from_subdir.stdout);
    assert!(
        !subdir_out.contains("(io)"),
        "running --staged from a subdirectory must not fail with io error: {subdir_out}"
    );

    // 11. `--list-matchers` fails (exit 2) when an auto-discovered `lintp.yml` is invalid.
    let broken_dir = tempfile::tempdir()?;
    std::fs::write(
        broken_dir.path().join("lintp.yml"),
        "lintp:\n  config:\n    .ts: \"unknown-matcher\"\n",
    )?;
    let broken_list = Command::new(&binary_path)
        .current_dir(broken_dir.path())
        .arg("--list-matchers")
        .output()?;
    assert_eq!(
        broken_list.status.code(),
        Some(2),
        "expected exit 2 on invalid auto-discovered lintp.yml, stderr: {}",
        String::from_utf8_lossy(&broken_list.stderr)
    );

    // 12. `--init` tie-breaking: 1 kebab-case + 1 snake-case `.ts` file is ambiguous
    //     and must fall back to the TypeScript default (`kebab-case`).
    let tie_dir = tempfile::tempdir()?;
    std::fs::write(tie_dir.path().join("tsconfig.json"), "{}\n")?;
    std::fs::write(tie_dir.path().join("my-file.ts"), "")?;
    std::fs::write(tie_dir.path().join("my_file.ts"), "")?;
    let tie_init = Command::new(&binary_path)
        .current_dir(tie_dir.path())
        .arg("--init")
        .output()?;
    assert!(tie_init.status.success());
    let tie_cfg = std::fs::read_to_string(tie_dir.path().join("lintp.yml"))?;
    assert!(
        tie_cfg.contains(".ts: \"kebab-case\""),
        "expected tied sample to fall back to default kebab-case, got:\n{tie_cfg}"
    );

    // 13. Staged symlinks keep their own path (not dereferenced to target) under `--staged` and `--fix`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_repo = tempfile::tempdir()?;
        let sroot = sym_repo.path();
        std::fs::write(
            sroot.join("lintp.yml"),
            "lintp:\n  config:\n    .ts: \"kebab-case\"\n  ignore:\n    - lintp.yml\n    - .git\n",
        )?;
        std::fs::write(sroot.join("good-name.ts"), "target")?;
        assert!(Command::new("git")
            .current_dir(sroot)
            .arg("init")
            .output()?
            .status
            .success());
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["config", "user.email", "test@example.com"])
            .output()?;
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["config", "user.name", "Test"])
            .output()?;
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["add", "."])
            .output()?;
        assert!(Command::new("git")
            .current_dir(sroot)
            .args(["commit", "--no-gpg-sign", "-m", "chore: init"])
            .output()?
            .status
            .success());

        symlink("good-name.ts", sroot.join("BadLink.ts"))?;
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["add", "BadLink.ts"])
            .output()?;

        let sym_staged = Command::new(&binary_path)
            .current_dir(sroot)
            .arg("--staged")
            .output()?;
        assert_eq!(sym_staged.status.code(), Some(1));
        let sym_out = String::from_utf8_lossy(&sym_staged.stdout);
        assert!(
            sym_out.contains("BadLink.ts"),
            "expected staged symlink to be linted as BadLink.ts, got: {sym_out}"
        );

        let sym_fix = Command::new(&binary_path)
            .current_dir(sroot)
            .args(["--staged", "--fix"])
            .output()?;
        assert!(
            sym_fix.status.success(),
            "expected --staged --fix to rename symlink cleanly, stdout: {}",
            String::from_utf8_lossy(&sym_fix.stdout)
        );
        assert!(
            sroot
                .join("bad-link.ts")
                .symlink_metadata()?
                .file_type()
                .is_symlink(),
            "symlink itself should be renamed to bad-link.ts"
        );
        assert!(
            sroot.join("good-name.ts").is_file(),
            "symlink target must remain untouched"
        );

        // Good symlink pointing to a badly-named unchanged target must pass `--staged`
        // and `--staged --fix` must NOT rename the target (which would leave the link dangling).
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["reset", "--hard"])
            .output()?;
        std::fs::remove_file(sroot.join("bad-link.ts"))?;
        std::fs::write(sroot.join("BadTarget.ts"), "unchanged target")?;
        symlink("BadTarget.ts", sroot.join("good-link.ts"))?;
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["add", "good-link.ts"])
            .output()?;
        let good_link_fix = Command::new(&binary_path)
            .current_dir(sroot)
            .args(["--staged", "--fix"])
            .output()?;
        assert!(
            good_link_fix.status.success(),
            "expected good-link.ts -> BadTarget.ts to pass --staged --fix, stdout: {}",
            String::from_utf8_lossy(&good_link_fix.stdout)
        );
        assert!(
            sroot.join("BadTarget.ts").is_file(),
            "unchanged BadTarget.ts must not be renamed"
        );
        assert!(
            sroot.join("good-link.ts").exists(),
            "good-link.ts must not become dangling"
        );

        // Staged symlink pointing outside the repo root must still be checked (not skipped).
        let outside = tempfile::tempdir()?;
        let outside_file = outside.path().join("outside-file.ts");
        std::fs::write(&outside_file, "outside")?;
        symlink(&outside_file, sroot.join("BadOutsideLink.ts"))?;
        let _ = Command::new("git")
            .current_dir(sroot)
            .args(["add", "BadOutsideLink.ts"])
            .output()?;
        let out_staged = Command::new(&binary_path)
            .current_dir(sroot)
            .arg("--staged")
            .output()?;
        assert_eq!(out_staged.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out_staged.stdout).contains("BadOutsideLink.ts"),
            "staged symlink pointing outside root must still be linted"
        );
    }

    Ok(())
}
