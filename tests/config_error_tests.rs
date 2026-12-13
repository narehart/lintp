//! Tests for the errors `lintp.yml` loading reports.
//!
//! A config mistake that loads quietly is worse than one that fails: the lint
//! passes while enforcing nothing. Each of these asserts the message names the
//! offending key, so the fix is obvious from the output alone.

use anyhow::Result;
use std::path::PathBuf;

use lintp::config::load_config;

struct Written {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn write(content: &str) -> Result<Written> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("lintp.yml");
    std::fs::write(&path, content)?;

    Ok(Written { _dir: dir, path })
}

/// Load `content` and return the error it produced.
fn load_err(content: &str) -> String {
    let written = write(content).expect("failed to write the temp config");
    match load_config(&written.path) {
        Ok(_) => panic!("expected the config to be rejected:\n{content}"),
        Err(e) => format!("{e:#}"),
    }
}

#[test]
fn rejects_a_config_block_that_is_not_a_map() {
    let err = load_err("lintp:\n  config: \"just a string\"\n");
    assert!(err.contains("Expected a map for config"), "got: {err}");
}

#[test]
fn rejects_non_string_keys() {
    let err = load_err("lintp:\n  config:\n    123: \"true\"\n");
    assert!(err.contains("Config keys must be strings"), "got: {err}");
}

#[test]
fn rejects_a_rule_value_that_is_neither_string_nor_map() {
    let err = load_err("lintp:\n  config:\n    .js: 42\n");
    assert!(
        err.contains("must be a string or a map"),
        "the message should name the accepted shapes, got: {err}"
    );
}

#[test]
fn rejects_an_unknown_option_inside_a_rule_entry() {
    let err =
        load_err("lintp:\n  config:\n    .js:\n      rule: \"true\"\n      colour: \"red\"\n");
    assert!(err.contains("Unknown option 'colour'"), "got: {err}");
    assert!(
        err.contains("'rule', 'message', 'severity', or 'ignore'"),
        "the message should list what is accepted, got: {err}"
    );
}

/// Inside a path scope every mapping is a rule entry, so one without a
/// `rule:` is a mistake rather than a nested scope.
#[test]
fn rejects_a_scoped_rule_entry_with_no_rule_field() {
    let err =
        load_err("lintp:\n  config:\n    \"src/*\":\n      .js:\n        message: \"nope\"\n");
    assert!(err.contains("missing the 'rule' field"), "got: {err}");
}

/// At the top level the distinction is the `rule:` key: a mapping without one
/// is read as a path scope, so its keys are validated as rule keys.
#[test]
fn treats_a_top_level_mapping_without_rule_as_a_path_scope() {
    let err = load_err("lintp:\n  config:\n    .js:\n      message: \"nope\"\n");
    assert!(
        err.contains("Invalid rule key 'message' under path scope '.js'"),
        "got: {err}"
    );
}

#[test]
fn rejects_a_non_string_message() {
    let err = load_err("lintp:\n  config:\n    .js:\n      rule: \"true\"\n      message: 7\n");
    assert!(err.contains("must be a string"), "got: {err}");
}

#[test]
fn rejects_a_path_scope_with_no_rules() {
    let err = load_err("lintp:\n  config:\n    \"src/*\": {}\n");
    assert!(err.contains("has no rules"), "got: {err}");
}

#[test]
fn rejects_a_path_scope_whose_glob_does_not_compile() {
    let err = load_err("lintp:\n  config:\n    \"src/[\":\n      .js: \"true\"\n");
    assert!(
        err.contains("Invalid glob pattern for path scope"),
        "got: {err}"
    );
}

#[test]
fn rejects_a_rule_referring_to_a_matcher_that_does_not_exist() {
    let err = load_err("lintp:\n  config:\n    .js: \"keba-case\"\n");
    assert!(err.contains("Unknown matcher 'keba-case'"), "got: {err}");
}

#[test]
fn rejects_matchers_that_reference_each_other_in_a_cycle() {
    let err = load_err(
        "lintp:\n  custom-matchers:\n    a: \"b\"\n    b: \"a\"\n  config:\n    .js: \"a\"\n",
    );
    assert!(err.contains("Circular reference"), "got: {err}");
}

#[test]
fn rejects_a_matcher_named_after_a_boolean_literal() {
    let err = load_err(
        "lintp:\n  custom-matchers:\n    true: \"$EXT == \\\"js\\\"\"\n  config:\n    .js: \"true\"\n",
    );
    assert!(
        err.contains("shadowed by the boolean literal"),
        "got: {err}"
    );
}

#[test]
fn rejects_a_rule_that_does_not_parse() {
    let err = load_err("lintp:\n  config:\n    .js: \"kebab-case &&\"\n");
    assert!(err.contains("Failed to parse"), "got: {err}");
}

#[test]
fn rejects_a_matcher_that_does_not_parse() {
    let err = load_err(
        "lintp:\n  custom-matchers:\n    broken: \"matches($NAME\"\n  config:\n    .js: \"broken\"\n",
    );
    assert!(
        err.contains("Failed to parse matcher: broken"),
        "got: {err}"
    );
}

#[test]
fn reports_a_missing_config_file_rather_than_defaulting() {
    let dir = tempfile::tempdir().expect("temp dir");
    let missing = dir.path().join("nope.yml");

    let err = match load_config(&missing) {
        Ok(_) => panic!("a missing config file should not load"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("No config file found") || err.contains("not found"),
        "a missing file gets its own error, not a read failure, got: {err}"
    );
}

#[test]
fn rejects_yaml_that_is_not_valid() {
    let err = load_err("lintp:\n  config:\n    .js: 'unterminated\n");
    assert!(err.contains("Failed to parse config file"), "got: {err}");
}

#[test]
fn rejects_unknown_top_level_fields() {
    let err = load_err("lintp:\n  config:\n    .js: \"true\"\n  extra: 1\n");
    assert!(err.contains("Failed to parse config file"), "got: {err}");
}

#[test]
fn rejects_unknown_matcher_referenced_inside_custom_matcher() {
    let err = load_err(
        "lintp:\n  custom-matchers:\n    outer: 'missing-inner && $EXT == \"js\"'\n  config:\n    .js: \"outer\"\n",
    );
    assert!(
        err.contains("Unknown matcher 'missing-inner'"),
        "got: {err}"
    );
}

#[test]
fn rejects_invalid_regex_at_config_load() {
    let err = load_err("lintp:\n  config:\n    .rs: 'matches($BASENAME, /[unclosed/)'\n");
    assert!(err.contains("Invalid regex pattern"), "got: {err}");
}

#[test]
fn rejects_unknown_variable_at_config_load() {
    let err = load_err("lintp:\n  config:\n    .rs: '$BASENME == \"foo\"'\n");
    assert!(err.contains("Unknown variable '$BASENME'"), "got: {err}");
}

#[test]
fn rejects_unknown_function_at_config_load() {
    let err = load_err("lintp:\n  config:\n    .rs: 'matchess($BASENAME, /a/)'\n");
    assert!(err.contains("Unknown function 'matchess()'"), "got: {err}");
}

#[test]
fn rejects_invalid_glob_literal_in_matches_at_config_load() {
    let err = load_err("lintp:\n  config:\n    .rs: 'matches($BASENAME, \"[unclosed\")'\n");
    assert!(err.contains("Invalid glob pattern"), "got: {err}");
}

#[test]
fn rejects_invalid_string_lambda_at_config_load() {
    let err = load_err("lintp:\n  config:\n    .rs: 'any(siblings(\"*\"), \"$BAD_VAR == 1\")'\n");
    assert!(err.contains("Unknown variable '$BAD_VAR'"), "got: {err}");
}

#[test]
fn rejects_leading_dot_slash_or_slash_in_path_scopes() {
    let err_dot = load_err("lintp:\n  config:\n    \"./src/*\":\n      .rs: \"true\"\n");
    assert!(err_dot.contains("use 'src/*'"), "got: {err_dot}");

    let err_slash = load_err("lintp:\n  config:\n    \"/src/*\":\n      .rs: \"true\"\n");
    assert!(err_slash.contains("use 'src/*'"), "got: {err_slash}");
}

#[test]
fn rejects_duplicate_alternatives_in_braces() {
    let err = load_err("lintp:\n  config:\n    \".{ts,ts}\": \"true\"\n");
    assert!(err.contains("duplicate alternative 'ts'"), "got: {err}");
}

#[test]
fn rejects_wrong_function_arity_and_list_contains_at_load() {
    let err_arity = load_err("lintp:\n  config:\n    .rs: 'matches($BASENAME)'\n");
    assert!(
        err_arity.contains("requires 2 arguments, got 1"),
        "got: {err_arity}"
    );

    let err_exists = load_err("lintp:\n  config:\n    .rs: 'exists(\"a\", 1, 2, 3)'\n");
    assert!(
        err_exists.contains("requires 1-3 arguments, got 4"),
        "got: {err_exists}"
    );

    let err_contains =
        load_err("lintp:\n  config:\n    .rs: 'contains([\"a\", \"b\"], $BASENAME)'\n");
    assert!(
        err_contains.contains("in(item, list)"),
        "got: {err_contains}"
    );
}

#[test]
fn suggests_closest_matcher_variable_and_function_on_typos() {
    let err_matcher = load_err("lintp:\n  config:\n    .rs: \"keba-case\"\n");
    assert!(
        err_matcher.contains("did you mean 'kebab-case'?"),
        "got: {err_matcher}"
    );

    let err_var = load_err("lintp:\n  config:\n    .rs: '$BASENME == \"a\"'\n");
    assert!(
        err_var.contains("did you mean '$BASENAME'?"),
        "got: {err_var}"
    );

    let err_fn = load_err("lintp:\n  config:\n    .rs: 'endWith($NAME, \".rs\")'\n");
    assert!(
        err_fn.contains("did you mean 'endsWith()'?"),
        "got: {err_fn}"
    );
}

#[test]
fn provides_parse_hints_for_common_js_mistakes() {
    let err_flags = load_err("lintp:\n  config:\n    .rs: 'matches($BASENAME, /^[a-z]+$/i)'\n");
    assert!(err_flags.contains("(?i)"), "got: {err_flags}");

    let err_eq = load_err("lintp:\n  config:\n    .rs: '$EXT = \"rs\"'\n");
    assert!(err_eq.contains("use '=='"), "got: {err_eq}");

    let err_and = load_err("lintp:\n  config:\n    .rs: 'true & false'\n");
    assert!(err_and.contains("use '&&'"), "got: {err_and}");

    let err_or = load_err("lintp:\n  config:\n    .rs: 'true | false'\n");
    assert!(err_or.contains("use '||'"), "got: {err_or}");
}

#[test]
fn lint_config_warns_on_empty_config_and_unused_matchers() -> Result<()> {
    let written = write("lintp:\n  custom-matchers:\n    dead-rule: \"true\"\n  config: {}\n")?;
    let parsed = load_config(&written.path)?;
    let warnings = lintp::config::lint_config(&parsed);
    assert!(
        warnings.iter().any(|w| w.contains("has no rules")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("dead-rule")),
        "{warnings:?}"
    );
    Ok(())
}

#[test]
fn rejects_invalid_exists_bounds_at_config_load() {
    let err_neg = load_err("lintp:\n  config:\n    .rs: 'exists(\"*.rs\", -1)'\n");
    assert!(err_neg.contains("non-negative bounds"), "got: {err_neg}");

    let err_inv = load_err("lintp:\n  config:\n    .rs: 'exists(\"*.rs\", 5, 2)'\n");
    assert!(
        err_inv.contains("min (5) greater than max (2)"),
        "got: {err_inv}"
    );
}

#[test]
fn lint_config_in_dir_warns_on_redundant_builtin_and_dead_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("src"))?;
    std::fs::write(dir.path().join("src/a.ts"), "")?;
    let cfg = dir.path().join("lintp.yml");
    std::fs::write(
        &cfg,
        "lintp:\n  custom-matchers:\n    kebab-case: \"matches($BASENAME, /^[a-z0-9]+(?:-[a-z0-9]+)*$/)\"\n  config:\n    \"src/*\":\n      .ts: \"kebab-case\"\n    \"src/componets/*\":\n      .tsx: \"PascalCase\"\n",
    )?;
    let parsed = load_config(&cfg)?;
    let warnings = lintp::config::lint_config_in_dir(&parsed, dir.path());
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("kebab-case") && w.contains("built-in")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("src/componets/*") && w.contains("does not match")),
        "{warnings:?}"
    );
    Ok(())
}
