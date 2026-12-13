//! Tests for the directory walk and rule application: ignore patterns,
//! suffix precedence, path scopes, symlinks and I/O failures.

use anyhow::Result;
use lintp::config::{Config, ParsedConfig};
use lintp::dsl::parser::parse_expression;
use lintp::lint::{run_lint, LintResult};
use std::collections::HashMap;
use std::path::PathBuf;

mod common;
use common::constants::*;

/// Structure to hold both the temporary directory and the path
struct TestDirectory {
    _temp_dir: tempfile::TempDir, // Underscore prefix indicates it's kept for its lifetime
    path: PathBuf,
}

/// Helper function to create a temporary directory structure for testing
fn create_test_directory() -> Result<TestDirectory> {
    let temp_dir = tempfile::tempdir()?;
    let root_path = temp_dir.path().to_path_buf();

    // Create directory structure
    let src_dir = root_path.join("src");
    std::fs::create_dir(&src_dir)?;

    let components_dir = src_dir.join("components");
    std::fs::create_dir(&components_dir)?;

    let utils_dir = src_dir.join("utils");
    std::fs::create_dir(&utils_dir)?;

    let api_dir = src_dir.join("api");
    std::fs::create_dir(&api_dir)?;

    let tests_dir = root_path.join("tests");
    std::fs::create_dir(&tests_dir)?;

    // Create valid test files using standardized naming
    std::fs::write(src_dir.join("index.js"), "// Main entry file")?;
    std::fs::write(src_dir.join("app.js"), "// App file")?;
    std::fs::write(components_dir.join("Button.js"), "// Button component")?;
    std::fs::write(components_dir.join("Card.jsx"), "// Card component")?;
    std::fs::write(utils_dir.join("format-date.js"), "// Date formatting")?;
    std::fs::write(utils_dir.join("helper-utils.js"), "// Helper utilities")?;
    std::fs::write(api_dir.join("userService.js"), "// User service API")?;
    std::fs::write(tests_dir.join("app.test.js"), "// App tests")?;

    // Create directories that should be ignored
    let node_modules_dir = root_path.join("node_modules");
    std::fs::create_dir(&node_modules_dir)?;
    std::fs::write(
        node_modules_dir.join("some-package.js"),
        "// Should be ignored",
    )?;

    let dist_dir = root_path.join("dist");
    std::fs::create_dir(&dist_dir)?;
    std::fs::write(dist_dir.join("bundle.js"), "// Should be ignored")?;

    Ok(TestDirectory {
        _temp_dir: temp_dir,
        path: root_path,
    })
}

/// Helper function to create a test config
fn create_test_config() -> Result<ParsedConfig> {
    // Create config content as YAML
    let config_content = create_standard_test_config();

    // Parse the config string
    let config: Config = serde_norway::from_str(config_content)?;

    // Create custom matchers map
    let mut custom_matchers = HashMap::new();
    for (name, expr) in &config.lintp.custom_matchers {
        custom_matchers.insert(name.clone(), parse_expression(expr)?);
    }

    // Create parsed config
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers: custom_matchers,
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    Ok(parsed_config)
}

/// Helper function to create invalid test files
fn create_invalid_files(test_dir: &TestDirectory) -> Result<()> {
    // Files that violate naming conventions
    std::fs::write(
        test_dir.path.join("src").join("INVALID_CASE.js"),
        "// Invalid naming",
    )?;
    std::fs::write(
        test_dir
            .path
            .join("src")
            .join("components")
            .join("invalidbutton.js"),
        "// Invalid PascalCase for component",
    )?;
    std::fs::write(
        test_dir
            .path
            .join("src")
            .join("utils")
            .join("INVALID_HELPER.js"),
        "// Invalid kebab-case for utility",
    )?;
    std::fs::write(
        test_dir.path.join("src").join("api").join("INVALID-API.js"),
        "// Invalid camelCase for API",
    )?;

    Ok(())
}

/// Helper function to count lint results by type
fn count_results(results: &[LintResult]) -> (usize, usize) {
    let successes = results
        .iter()
        .filter(|r| matches!(r, LintResult::Success(_)))
        .count();
    let failures = results
        .iter()
        .filter(|r| matches!(r, LintResult::Failure { .. }))
        .count();
    (successes, failures)
}

/// Helper function to count failures for a specific file
fn count_file_failures(results: &[LintResult], filename: &str) -> usize {
    results
        .iter()
        .filter(|r| {
            if let LintResult::Failure { path, .. } = r {
                path.to_string_lossy().contains(filename)
            } else {
                false
            }
        })
        .count()
}

/// Tests for running lint on a valid directory structure
#[test]
fn test_lint_valid_structure() -> Result<()> {
    let test_dir = create_test_directory()?;
    let config = create_test_config()?;

    let results = run_lint(&test_dir.path, &config, false)?;

    // Count successes and failures
    let successes = results
        .iter()
        .filter(|r| matches!(r, LintResult::Success(_)))
        .count();
    let failures = results
        .iter()
        .filter(|r| matches!(r, LintResult::Failure { .. }))
        .count();

    // All files should pass
    assert!(failures == 0, "Expected 0 failures, got {failures}");
    assert!(successes > 0, "Expected more than 0 successes");

    Ok(())
}

/// Tests for running lint with invalid files
#[test]
fn test_lint_invalid_structure() -> Result<()> {
    let test_dir = create_test_directory()?;
    let config = create_test_config()?;

    // Create invalid files
    create_invalid_files(&test_dir)?;

    let results = run_lint(&test_dir.path, &config, false)?;
    let (_, failures) = count_results(&results);

    // Should have at least 4 failures (one for each invalid file)
    assert!(
        failures >= 4,
        "Expected at least 4 failures, got {failures}"
    );

    // Verify specific file failures
    assert_eq!(
        count_file_failures(&results, "INVALID_CASE.js"),
        1,
        "INVALID_CASE.js should fail"
    );
    assert_eq!(
        count_file_failures(&results, "invalidbutton.js"),
        1,
        "invalidbutton.js should fail"
    );
    assert_eq!(
        count_file_failures(&results, "INVALID_HELPER.js"),
        1,
        "INVALID_HELPER.js should fail"
    );
    assert_eq!(
        count_file_failures(&results, "INVALID-API.js"),
        1,
        "INVALID-API.js should fail"
    );

    Ok(())
}

/// Tests for validating ignore patterns
#[test]
fn test_lint_ignore_patterns() -> Result<()> {
    let test_dir = create_test_directory()?;
    let mut config = create_test_config()?;

    // Add additional ignore patterns for testing
    config.raw.lintp.ignore.push("src/**/*.jsx".to_string());
    config.raw.lintp.ignore.push("tests".to_string());

    let results = run_lint(&test_dir.path, &config, false)?;

    // Helper function to check if any results contain a pattern
    let contains_pattern = |pattern: &str| {
        results.iter().any(|r| {
            let path = match r {
                LintResult::Success(path) | LintResult::Failure { path, .. } => path,
            };
            path.to_string_lossy().contains(pattern)
        })
    };

    // Verify ignored patterns are not present in results
    assert!(!contains_pattern(".jsx"), "JSX files should be ignored");
    assert!(
        !contains_pattern("node_modules"),
        "node_modules should be ignored"
    );
    assert!(
        !contains_pattern("dist"),
        "dist directory should be ignored"
    );
    assert!(
        !contains_pattern("tests"),
        "tests directory should be ignored"
    );

    Ok(())
}

/// Tests for finding applicable rules
#[test]
fn test_find_applicable_rules() -> Result<()> {
    let test_dir = create_test_directory()?;
    let config = create_test_config()?;

    let results = run_lint(&test_dir.path, &config, false)?;
    let (successes, failures) = count_results(&results);

    // All valid files should pass their respective rules
    assert_eq!(failures, 0, "No files should fail with valid structure");
    assert!(successes > 0, "Should have successful validations");

    // Helper function to check if a file passed validation
    let file_passed = |filename: &str| {
        results.iter().any(|r| {
            if let LintResult::Success(path) = r {
                path.to_string_lossy().contains(filename)
            } else {
                false
            }
        })
    };

    // Verify specific files pass their rules
    assert!(
        file_passed("Button.js"),
        "Button.js should pass component rules"
    );
    assert!(
        file_passed("format-date.js"),
        "format-date.js should pass utils rules"
    );
    assert!(
        file_passed("userService.js"),
        "userService.js should pass API rules"
    );
    assert!(
        file_passed("app.test.js"),
        "app.test.js should pass test rules"
    );

    Ok(())
}

/// Tests for handling directory validation
#[test]
fn test_directory_validation() -> Result<()> {
    let test_dir = create_test_directory()?;
    let config = create_test_config()?;

    // Create directories with invalid names
    std::fs::create_dir(test_dir.path.join("INVALID-dir-case"))?;
    std::fs::create_dir(test_dir.path.join("src").join("bad_Dir_Name"))?;

    let results = run_lint(&test_dir.path, &config, false)?;
    let (_, failures) = count_results(&results);

    // Should have failures for invalid directory names
    assert!(
        failures >= 2,
        "Should have failures for invalid directory names"
    );

    // Verify specific directory failures
    assert_eq!(
        count_file_failures(&results, "INVALID-dir-case"),
        1,
        "INVALID-dir-case should fail"
    );
    assert_eq!(
        count_file_failures(&results, "bad_Dir_Name"),
        1,
        "bad_Dir_Name should fail"
    );

    Ok(())
}

/// A per-entry `WalkDir` error (e.g. a permission-denied subdirectory) must
/// be reported as a per-path failure and must not abort the whole lint run:
/// readable files elsewhere in the tree still get reported.
#[cfg(unix)]
#[test]
fn test_lint_reports_unreadable_directory_without_aborting() -> Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    // Restore permissions on the way out (even on panic) so tempfile can
    // delete the directory during its own Drop.
    struct RestorePerms(PathBuf, std::fs::Permissions);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, self.1.clone());
        }
    }

    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();

    // A readable file that should still be linted successfully
    std::fs::write(root.join("good.txt"), "fine")?;

    // A subdirectory we lock down so WalkDir can't read its contents
    let locked_dir = root.join("locked");
    std::fs::create_dir(&locked_dir)?;
    std::fs::write(locked_dir.join("secret.txt"), "unreachable")?;

    let original_perms = fs::metadata(&locked_dir)?.permissions();
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000))?;
    let _restore = RestorePerms(locked_dir.clone(), original_perms);

    let config_content = r#"
lintp:
  config:
    .*: "true"
    .dir: "true"
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers: HashMap::new(),
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    // Root is unreadable-as-non-root (e.g. CI running as root) would make
    // this a no-op; skip in that case rather than produce a false pass/fail.
    if fs::read_dir(&locked_dir).is_ok() {
        eprintln!(
            "skipping test_lint_reports_unreadable_directory_without_aborting: \
             running with privileges that bypass directory permissions"
        );
        return Ok(());
    }

    let results = run_lint(root, &parsed_config, false)?;

    assert!(
        results
            .iter()
            .any(|r| matches!(r, LintResult::Success(path) if path.ends_with("good.txt"))),
        "Expected good.txt to still be linted: {results:?}"
    );

    assert!(
        results.iter().any(|r| matches!(
            r,
            LintResult::Failure { path, rule, .. }
                if path.ends_with("locked") && rule == "io"
        )),
        "Expected a failure reported for the unreadable 'locked' directory: {results:?}"
    );

    Ok(())
}

/// A symlink whose target is a directory must be checked against `.dir`
/// naming rules using the symlink's own name (previously a silent gap:
/// `entry.file_type().is_dir()` is false for a symlink), while its
/// contents are still never traversed — `WalkDir`'s no-follow behavior is
/// unchanged. A broken symlink (missing target) falls back to being
/// treated as a file rather than a directory, without panicking.
#[cfg(unix)]
#[test]
fn test_symlinked_directory_checked_against_dir_rule_but_not_traversed() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();

    // The symlink's target lives entirely outside the linted root, so any
    // result path under it would prove its contents were (wrongly) walked.
    let target_dir = tempfile::tempdir()?;
    std::fs::create_dir(target_dir.path().join("BadTarget"))?;
    std::fs::write(
        target_dir
            .path()
            .join("BadTarget")
            .join("should-not-be-linted.js"),
        "// must never be visited",
    )?;

    // A real directory that violates the naming rule
    std::fs::create_dir(root.join("BadDir"))?;
    std::fs::write(
        root.join("BadDir").join("file.js"),
        "// inside real bad dir",
    )?;

    // A symlink to a directory, itself violating the naming rule
    symlink(target_dir.path().join("BadTarget"), root.join("LinkBAD"))?;

    // A symlink whose target does not exist
    symlink(root.join("does-not-exist"), root.join("BrokenLink"))?;

    let config_content = r#"
lintp:
  config:
    .dir: "matches($NAME, /^[a-z][a-z-]*$/)"
    .*: "true"
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers: HashMap::new(),
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    let results = run_lint(root, &parsed_config, false)?;

    // The real bad directory fails .dir
    assert!(
        results.iter().any(|r| matches!(
            r,
            LintResult::Failure { path, rule, .. } if path.ends_with("BadDir") && rule == ".dir"
        )),
        "Expected 'BadDir' to fail the .dir rule: {results:?}"
    );

    // The symlinked directory is now also checked against .dir, and fails
    assert!(
        results.iter().any(|r| matches!(
            r,
            LintResult::Failure { path, rule, .. } if path.ends_with("LinkBAD") && rule == ".dir"
        )),
        "Expected symlinked directory 'LinkBAD' to fail the .dir rule: {results:?}"
    );

    // The broken symlink does not panic and is handled as a file (falls
    // through to the `.*` rule, which passes) rather than a `.dir` failure.
    assert!(
        results
            .iter()
            .any(|r| matches!(r, LintResult::Success(path) if path.ends_with("BrokenLink"))),
        "Expected broken symlink 'BrokenLink' to be handled as a file without panicking: {results:?}"
    );

    // The symlinked directory's contents are never visited: no result
    // exists for anything under it.
    assert!(
        !results.iter().any(|r| {
            let path = match r {
                LintResult::Success(p) => p,
                LintResult::Failure { path, .. } => path,
            };
            path.to_string_lossy().contains("should-not-be-linted")
        }),
        "The symlinked directory's contents must not be traversed: {results:?}"
    );

    // The file inside the real 'BadDir' is reported exactly once (via the
    // real directory), not duplicated.
    let file_js_count = results
        .iter()
        .filter(|r| {
            let path = match r {
                LintResult::Success(p) => p,
                LintResult::Failure { path, .. } => path,
            };
            path.ends_with("file.js")
        })
        .count();
    assert_eq!(
        file_js_count, 1,
        "file.js inside BadDir should be reported exactly once: {results:?}"
    );

    Ok(())
}

/// Tests for handling errors during linting
#[test]
fn test_lint_error_handling() -> Result<()> {
    let test_dir = create_test_directory()?;
    let mut config = create_test_config()?;

    // Create a rule with an invalid expression
    config.raw.lintp.config.global_rules.insert(
        ".test".to_string(),
        lintp::config::RuleEntry {
            rule: "invalid expression syntax".to_string(),
            message: None,
            severity: lintp::config::Severity::Error,
            ignore: Vec::new(),
        },
    );

    // Create a file that would match this rule
    std::fs::write(
        test_dir.path.join("test.test"),
        "// Test file with invalid rule",
    )?;

    // This should return an error due to invalid expression
    let result = run_lint(&test_dir.path, &config, false);
    assert!(
        result.is_err(),
        "Should fail with invalid expression syntax"
    );

    Ok(())
}

/// Tests for linting with verbose output
#[test]
fn test_lint_verbose_output() -> Result<()> {
    let test_dir = create_test_directory()?;
    let config = create_test_config()?;

    // Run with verbose flag - this doesn't really test the output
    // but makes sure the function runs without error
    let results = run_lint(&test_dir.path, &config, true)?;

    assert!(!results.is_empty(), "Expected results from linting");

    Ok(())
}

/// Compound-extension rules must be selected deterministically: the longest
/// matching suffix wins, regardless of rule map iteration order.
#[test]
fn test_compound_extension_rule_precedence_is_deterministic() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();
    std::fs::write(root.join("Button.test.tsx"), "// test file")?;

    let config_content = r#"
lintp:
  config:
    .tsx: "false"
    .test.tsx: "true"
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers: HashMap::new(),
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    // Before the longest-suffix fix the winner depended on HashMap iteration
    // order, so a single run could pass or fail at random. Run repeatedly to
    // guard against that nondeterminism creeping back in.
    for _ in 0..20 {
        let results = run_lint(root, &parsed_config, false)?;
        assert_eq!(results.len(), 1, "Expected exactly one linted file");
        assert!(
            matches!(results[0], LintResult::Success(_)),
            "The .test.tsx rule (true) must win over the .tsx rule (false)"
        );
    }

    Ok(())
}

/// The documented lambda syntax — any(siblings("*"), endsWith($item, ".js"))
/// with the lambda unquoted — must work end-to-end. It previously failed
/// with "Unknown variable: item" because lambdas were evaluated eagerly.
#[test]
fn test_documented_lambda_syntax_works() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();
    std::fs::write(root.join("app.js"), "// js")?;
    std::fs::write(root.join("util.js"), "// js")?;
    std::fs::write(root.join("readme.md"), "# md")?;

    let config_content = r#"
lintp:
  custom-matchers:
    has-js-sibling: 'any(siblings("*"), endsWith($item, ".js"))'
    no-py-sibling: '!any(siblings("*"), endsWith($item, ".py"))'
  config:
    .js: "has-js-sibling && no-py-sibling"
    .md: 'all(siblings("*.js"), matches($item, /^[a-z]+\.js$/))'
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let mut parsed_matchers = HashMap::new();
    for (name, expr) in &config.lintp.custom_matchers {
        parsed_matchers.insert(name.clone(), parse_expression(expr)?);
    }
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers,
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    let results = run_lint(root, &parsed_config, false)?;
    assert_eq!(results.len(), 3);
    for result in &results {
        assert!(
            matches!(result, LintResult::Success(_)),
            "Expected success, got: {result:?}"
        );
    }

    Ok(())
}

/// Failure messages must name the specific conjunct(s) that failed so
/// users don't have to bisect composed rules by hand.
#[test]
fn test_failure_message_explains_failed_conjunct() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();
    std::fs::write(root.join("BadName.js"), "// js")?;

    let config_content = r#"
lintp:
  custom-matchers:
    kebab-case: "matches($BASENAME, /^[a-z0-9]+(?:-[a-z0-9]+)*$/)"
    js-file: '$EXT == "js"'
  config:
    .js: "kebab-case && js-file"
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let mut parsed_matchers = HashMap::new();
    for (name, expr) in &config.lintp.custom_matchers {
        parsed_matchers.insert(name.clone(), parse_expression(expr)?);
    }
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers,
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    let results = run_lint(root, &parsed_config, false)?;
    assert_eq!(results.len(), 1);
    match &results[0] {
        LintResult::Failure { message, .. } => {
            assert!(
                message.contains("(failed: kebab-case)"),
                "Expected the failing conjunct to be named, got: {message}"
            );
            assert!(
                !message.contains("js-file)"),
                "The passing conjunct must not be reported as failed: {message}"
            );
        }
        other @ LintResult::Success(_) => panic!("Expected failure, got: {other:?}"),
    }

    Ok(())
}

/// Rules configured as `{rule: ..., message: ...}` report the custom
/// message instead of the raw expression.
#[test]
fn test_custom_rule_message() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();
    std::fs::write(root.join("badName.tsx"), "// tsx")?;

    let config_content = r#"
lintp:
  custom-matchers:
    PascalCase: "matches($BASENAME, /^[A-Z][a-zA-Z0-9]*$/)"
  config:
    .tsx:
      rule: "PascalCase"
      message: "Component files must be PascalCase (see CONTRIBUTING.md)"
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let mut parsed_matchers = HashMap::new();
    for (name, expr) in &config.lintp.custom_matchers {
        parsed_matchers.insert(name.clone(), parse_expression(expr)?);
    }
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers,
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    let results = run_lint(root, &parsed_config, false)?;
    assert_eq!(results.len(), 1);
    match &results[0] {
        LintResult::Failure { message, .. } => {
            assert!(
                message.contains("Component files must be PascalCase"),
                "Expected the custom message, got: {message}"
            );
            assert!(
                !message.contains("Does not match rule"),
                "Custom message should replace the default text: {message}"
            );
        }
        other @ LintResult::Success(_) => panic!("Expected failure, got: {other:?}"),
    }

    Ok(())
}

/// $PATH and $PARENT are strings: the documented location patterns —
/// contains($PATH, "/dir/") and $PARENT == "." — must work.
#[test]
fn test_path_variables_support_string_operations() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();
    std::fs::create_dir(root.join("tests"))?;
    std::fs::write(root.join("tests/foo_tests.rs"), "// test")?;
    std::fs::write(root.join("root_file.rs"), "// root")?;

    let config_content = r#"
lintp:
  custom-matchers:
    in-tests: 'contains($PATH, "/tests/")'
  config:
    .rs: 'in-tests || endsWith($PARENT, "root-probe")'
  ignore: []
"#;
    // Give the temp root a knowable suffix for the PARENT assertion
    let probe = root.join("root-probe");
    std::fs::create_dir(&probe)?;
    std::fs::rename(root.join("root_file.rs"), probe.join("root_file.rs"))?;
    std::fs::rename(root.join("tests"), probe.join("tests"))?;

    let config: Config = serde_norway::from_str(config_content)?;
    let mut parsed_matchers = HashMap::new();
    for (name, expr) in &config.lintp.custom_matchers {
        parsed_matchers.insert(name.clone(), parse_expression(expr)?);
    }
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers,
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    let results = run_lint(&probe, &parsed_config, false)?;
    for result in &results {
        assert!(
            matches!(result, LintResult::Success(_)),
            "PATH/PARENT string ops failed: {result:?}"
        );
    }

    Ok(())
}

/// $EXT must be an empty string (not an unknown variable) for
/// extensionless files like LICENSE — a rule referencing $EXT would
/// otherwise abort the entire run when it hits one.
#[test]
fn test_ext_is_empty_string_for_extensionless_files() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path();
    std::fs::write(root.join("LICENSE"), "text")?;
    std::fs::write(root.join("a.js"), "code")?;

    let config_content = r#"
lintp:
  config:
    .js: '$EXT == "js"'
    .*: '$EXT == ""'
  ignore: []
"#;
    let config: Config = serde_norway::from_str(config_content)?;
    let parsed_config = ParsedConfig {
        raw: config,
        parsed_matchers: HashMap::new(),
        parsed_rules: HashMap::new(),
        loaded_files: Vec::new(),
    };

    let results = run_lint(root, &parsed_config, false)?;
    assert_eq!(results.len(), 2);
    for result in &results {
        assert!(
            matches!(result, LintResult::Success(_)),
            "expected success, got: {result:?}"
        );
    }

    Ok(())
}

/// Overlapping path scopes must resolve deterministically with the most
/// specific (longest) pattern winning — previously map iteration order
/// made the winner random per run.
#[test]
fn test_overlapping_scopes_most_specific_wins() -> Result<()> {
    // Both declaration orders, many iterations: same verdicts every time
    for config_content in [
        r#"
lintp:
  config:
    .tsx: "false"
    "src/*":
      .tsx: 'matches($BASENAME, /^[a-z]+$/)'
    "src/ui/*":
      .tsx: 'matches($BASENAME, /^[A-Z][a-zA-Z0-9]*$/)'
  ignore: []
"#,
        r#"
lintp:
  config:
    .tsx: "false"
    "src/ui/*":
      .tsx: 'matches($BASENAME, /^[A-Z][a-zA-Z0-9]*$/)'
    "src/*":
      .tsx: 'matches($BASENAME, /^[a-z]+$/)'
  ignore: []
"#,
    ] {
        for _ in 0..20 {
            let temp_dir = tempfile::tempdir()?;
            let root = temp_dir.path();
            std::fs::create_dir_all(root.join("src/ui"))?;
            // Passes src/ui/* (PascalCase), fails src/* (lowercase):
            // only the more specific scope may judge it
            std::fs::write(root.join("src/ui/App.tsx"), "")?;
            // And a file only src/* matches, judged by src/*
            std::fs::write(root.join("src/legacy.tsx"), "")?;

            let config: Config = serde_norway::from_str(config_content)?;
            let parsed_config = ParsedConfig {
                raw: config,
                parsed_matchers: HashMap::new(),
                parsed_rules: HashMap::new(),
                loaded_files: Vec::new(),
            };

            let results = run_lint(root, &parsed_config, false)?;
            for result in results {
                match result {
                    LintResult::Success(_) => {}
                    LintResult::Failure { path, .. } => {
                        panic!("unexpected failure for {path:?}")
                    }
                }
            }
        }
    }

    Ok(())
}

/// Directories with glob metacharacters (Next.js `[id]`, `SvelteKit` `[...slug]`)
/// must work with `exists()`, `siblings()`, and multi-level globs instead of
/// interpreting `[id]` as a glob character class.
#[test]
fn test_glob_metacharacters_in_directory_names() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let route_dir = temp.path().join("app").join("[id]");
    let nested_dir = route_dir.join("sub");
    std::fs::create_dir_all(&nested_dir)?;
    std::fs::write(route_dir.join("page.tsx"), "")?;
    std::fs::write(route_dir.join("layout.tsx"), "")?;
    std::fs::write(nested_dir.join("helper.ts"), "")?;

    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .tsx: 'exists("layout.tsx") && count(siblings("*.tsx")) >= 1'
    "app/*":
      .tsx: 'exists("layout.tsx") && exists("sub/*.ts")'
  ignore:
    - lintp.yml
"#,
    )?;
    let config = lintp::config::load_config(&cfg_path)?;
    let results = run_lint(temp.path(), &config, false)?;
    let (_, failures) = count_results(&results);
    assert_eq!(failures, 0, "got failures: {results:?}");

    Ok(())
}

/// Regular files ending in `.dir` must not be matched by the `.dir` directory rule.
#[test]
fn test_regular_file_ending_in_dot_dir_does_not_match_dir_rule() -> Result<()> {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("BadName.dir"), "")?;
    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r"
lintp:
  config:
    .dir: 'matches($BASENAME, /^[a-z]+$/)'
  ignore:
    - lintp.yml
",
    )?;
    let config = lintp::config::load_config(&cfg_path)?;
    let results = run_lint(temp.path(), &config, false)?;
    let (_, failures) = count_results(&results);
    assert_eq!(
        failures, 0,
        "regular .dir file should not match .dir rule: {results:?}"
    );

    Ok(())
}

/// Bare ignore entries like `node_modules` ignore nested directories too.
#[test]
fn test_bare_ignore_pattern_matches_nested_directories() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let nested = temp.path().join("pkg").join("node_modules");
    std::fs::create_dir_all(&nested)?;
    std::fs::write(nested.join("BadFile.js"), "")?;
    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r"
lintp:
  config:
    .js: 'matches($BASENAME, /^[a-z]+$/)'
  ignore:
    - node_modules
    - lintp.yml
",
    )?;
    let config = lintp::config::load_config(&cfg_path)?;
    let results = run_lint(temp.path(), &config, false)?;
    let (_, failures) = count_results(&results);
    assert_eq!(
        failures, 0,
        "nested node_modules should be ignored: {results:?}"
    );

    Ok(())
}

/// Passing a single file to `run_lint` lints that file instead of returning 0 results.
#[test]
fn test_run_lint_on_single_file() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let bad = temp.path().join("BadFile.js");
    std::fs::write(&bad, "")?;
    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r"
lintp:
  config:
    .js: 'matches($BASENAME, /^[a-z]+$/)'
",
    )?;
    let config = lintp::config::load_config(&cfg_path)?;
    let results = run_lint(&bad, &config, false)?;
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], LintResult::Failure { rule, .. } if rule == ".js"));

    Ok(())
}

/// `find(".", ...)` resolves relative to the linted root directory, not CWD.
#[test]
fn test_find_resolves_relative_to_linted_root() -> Result<()> {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("marker.txt"), "")?;
    std::fs::write(temp.path().join("app.js"), "")?;
    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .js: 'in("marker.txt", find(".", "*.txt"))'
  ignore:
    - lintp.yml
"#,
    )?;
    let config = lintp::config::load_config(&cfg_path)?;
    let results = run_lint(temp.path(), &config, false)?;
    let (_, failures) = count_results(&results);
    assert_eq!(
        failures, 0,
        "find(\".\", ...) should search temp root: {results:?}"
    );

    Ok(())
}

/// Composed custom matchers (`rule: "composed"` where `composed: "a && b"`)
/// expand their failing conjuncts in `(failed: ...)`, and `explain_path`
/// reports scope, rule, variables, and ignored status accurately.
#[test]
fn test_explain_failure_unwraps_composed_matcher_and_explain_path() -> Result<()> {
    let temp = tempfile::tempdir()?;
    std::fs::create_dir_all(temp.path().join("src"))?;
    let bad = temp.path().join("src").join("BadName.js");
    std::fs::write(&bad, "")?;
    let ignored_dir = temp.path().join("dist");
    std::fs::create_dir_all(&ignored_dir)?;
    let ignored_file = ignored_dir.join("out.js");
    std::fs::write(&ignored_file, "")?;

    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r#"
lintp:
  custom-matchers:
    lower: 'matches($BASENAME, /^[a-z]+$/)'
    js-ext: '$EXT == "js"'
    composed: 'lower && js-ext'
  config:
    "src/*":
      .js: "composed"
  ignore:
    - dist
    - lintp.yml
"#,
    )?;
    let config = lintp::config::load_config(&cfg_path)?;

    let exp = lintp::lint::explain_path(temp.path(), &bad, &config)?;
    assert_eq!(exp.matched_scope.as_deref(), Some("src/*"));
    assert_eq!(exp.rule_key.as_deref(), Some(".js"));
    match exp.result {
        Some(LintResult::Failure { message, .. }) => {
            assert!(
                message.contains("(failed: lower)"),
                "composed matcher should report failing conjunct, got: {message}"
            );
        }
        other => panic!("expected failure, got: {other:?}"),
    }

    let ign = lintp::lint::explain_path(temp.path(), &ignored_file, &config)?;
    assert_eq!(ign.ignored_by.as_deref(), Some("dist"));
    assert!(ign.result.is_none());

    Ok(())
}

/// Built-in case matchers (`kebab-case`, `pascal-case`, `snake-case`, etc.)
/// work without `custom-matchers:`, and user-defined entries override them.
#[test]
fn test_builtin_case_matchers_and_override() -> Result<()> {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("good-file.js"), "")?;
    std::fs::write(temp.path().join("BadFile.js"), "")?;
    std::fs::write(temp.path().join("MyComponent.tsx"), "")?;
    std::fs::write(temp.path().join("snake_mod.rs"), "")?;

    let cfg_path = temp.path().join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .js: "kebab-case"
    .tsx: "pascal-case"
    .rs: "snake-case"
  ignore:
    - lintp.yml
"#,
    )?;
    let config = lintp::config::load_config(&cfg_path)?;
    let results = run_lint(temp.path(), &config, false)?;
    assert_eq!(count_file_failures(&results, "BadFile.js"), 1);
    assert_eq!(
        count_results(&results).1,
        1,
        "only BadFile.js should fail: {results:?}"
    );

    // User-defined custom matcher overrides the built-in default.
    std::fs::write(
        &cfg_path,
        r#"
lintp:
  custom-matchers:
    kebab-case: "true"
  config:
    .js: "kebab-case"
  ignore:
    - lintp.yml
"#,
    )?;
    let overridden = lintp::config::load_config(&cfg_path)?;
    let results2 = run_lint(temp.path(), &overridden, false)?;
    assert_eq!(count_results(&results2).1, 0);

    Ok(())
}

/// `run_lint_paths` checks multiple files while preserving project-relative
/// path scopes (`"src/components/*"`), and honors `.gitignore` when enabled.
#[test]
fn test_run_lint_paths_preserves_scopes_and_respects_gitignore() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    std::fs::create_dir_all(root.join("src/components"))?;
    std::fs::create_dir_all(root.join("generated"))?;

    let bad_comp = root.join("src/components/bad.tsx");
    let good_comp = root.join("src/components/Good.tsx");
    let ignored_gen = root.join("generated/Bad.tsx");
    std::fs::write(&bad_comp, "")?;
    std::fs::write(&good_comp, "")?;
    std::fs::write(&ignored_gen, "")?;
    std::fs::write(
        root.join(".gitignore"),
        "# comment\n!keep.tsx\ngenerated/\n",
    )?;

    let cfg_path = root.join("lintp.yml");
    std::fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    "src/components/*":
      .tsx: "pascal-case"
    .tsx: "true"
  respect-gitignore: true
  ignore:
    - lintp.yml
"#,
    )?;
    let config = lintp::config::load_config(&cfg_path)?;

    let results =
        lintp::lint::run_lint_paths(root, &[good_comp, bad_comp, ignored_gen], &config, false)?;
    // generated/Bad.tsx is skipped by .gitignore; only bad.tsx fails under src/components/*
    assert_eq!(results.len(), 2, "got: {results:?}");
    assert_eq!(count_file_failures(&results, "bad.tsx"), 1);

    Ok(())
}
