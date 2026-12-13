//! Documentation drift guardrails: verifies that README.md, docs/*.md,
//! and docs/lintp.schema.json stay in sync with the compiled CLI binary,
//! built-in matchers/variables/functions, config parser, and exit codes.

use anyhow::Result;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use lintp::config::{builtin_function_names, builtin_var_names, load_config};
use lintp::dsl::evaluator::builtin_matcher_names;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

/// Extract all fenced YAML code blocks from a markdown document.
fn extract_yaml_blocks(md: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut in_yaml = false;
    let mut start_line = 0;
    let mut buf = String::new();

    for (idx, line) in md.lines().enumerate() {
        let trimmed = line.trim();
        if !in_yaml {
            if trimmed.starts_with("```yaml") || trimmed.starts_with("```yml") {
                in_yaml = true;
                start_line = idx + 1;
                buf.clear();
            }
        } else if trimmed == "```" {
            blocks.push((start_line, std::mem::take(&mut buf)));
            in_yaml = false;
        } else {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    blocks
}

/// Every long CLI flag exposed by `lintp --help` (besides --help/--version)
/// must be documented in README.md.
#[test]
fn readme_documents_every_cli_flag() -> Result<()> {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));
    let output = Command::new(&binary).arg("--help").output()?;
    assert!(output.status.success(), "lintp --help failed");
    let help = String::from_utf8_lossy(&output.stdout);

    let mut flags = BTreeSet::new();
    for line in help.lines() {
        for token in line.split_whitespace() {
            if let Some(rest) = token.strip_prefix("--") {
                let flag: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect();
                if !flag.is_empty() && flag != "help" && flag != "version" {
                    flags.insert(format!("--{flag}"));
                }
            }
        }
    }
    assert!(!flags.is_empty(), "expected CLI flags from --help:\n{help}");

    let readme = read_repo_file("README.md");
    for flag in &flags {
        assert!(
            readme.contains(flag.as_str()),
            "CLI flag `{flag}` is in `lintp --help` but missing from README.md"
        );
    }

    Ok(())
}

/// Every built-in matcher, variable, and function must be documented in both
/// `README.md` and `docs/DSL_REFERENCE.md` (and matchers in `docs/COMMON_PATTERNS.md`).
#[test]
fn docs_cover_all_builtin_matchers_variables_and_functions() {
    let readme = read_repo_file("README.md");
    let dsl_ref = read_repo_file("docs/DSL_REFERENCE.md");
    let patterns = read_repo_file("docs/COMMON_PATTERNS.md");

    for matcher in builtin_matcher_names() {
        assert!(
            readme.contains(matcher),
            "built-in matcher `{matcher}` missing from README.md"
        );
        assert!(
            dsl_ref.contains(matcher),
            "built-in matcher `{matcher}` missing from docs/DSL_REFERENCE.md"
        );
        assert!(
            patterns.contains(matcher),
            "built-in matcher `{matcher}` missing from docs/COMMON_PATTERNS.md"
        );
    }

    for var in builtin_var_names() {
        let needle = format!("${var}");
        assert!(
            readme.contains(&needle),
            "built-in variable `{needle}` missing from README.md"
        );
        assert!(
            dsl_ref.contains(&needle),
            "built-in variable `{needle}` missing from docs/DSL_REFERENCE.md"
        );
    }

    for func in builtin_function_names() {
        let needle = format!("{func}(");
        assert!(
            readme.contains(&needle),
            "built-in function `{needle}` missing from README.md"
        );
        assert!(
            dsl_ref.contains(&needle),
            "built-in function `{needle}` missing from docs/DSL_REFERENCE.md"
        );
    }
}

/// Stub out any relative `extends:` files referenced by a standalone doc snippet
/// so `load_config` can validate the snippet's own rules, matchers, and schema.
fn stub_doc_extends(cfg_dir: &Path, yaml: &str) -> Result<()> {
    let Ok(val) = serde_norway::from_str::<serde_norway::Value>(yaml) else {
        return Ok(());
    };
    let Some(ext) = val.get("lintp").and_then(|l| l.get("extends")) else {
        return Ok(());
    };
    let paths: Vec<&str> = match ext {
        serde_norway::Value::String(s) => vec![s.as_str()],
        serde_norway::Value::Sequence(seq) => seq.iter().filter_map(|v| v.as_str()).collect(),
        _ => Vec::new(),
    };
    for rel in paths {
        let target = cfg_dir.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, "lintp:\n  config: {}\n")?;
    }
    Ok(())
}

/// Every full `lintp:` YAML config block in README.md and docs/*.md must parse
/// and pass static config validation via `load_config`.
#[test]
fn all_documented_lintp_yaml_configs_are_valid() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let nested_dir = temp.path().join("a/b/c");
    std::fs::create_dir_all(&nested_dir)?;
    let mut checked = 0usize;

    for rel in [
        "README.md",
        "docs/COMMON_PATTERNS.md",
        "docs/EXAMPLES.md",
        "docs/DSL_REFERENCE.md",
    ] {
        let content = read_repo_file(rel);
        for (line, yaml) in extract_yaml_blocks(&content) {
            let trimmed = yaml.trim_start();
            if !trimmed.starts_with("lintp:") && !trimmed.contains("\nlintp:") {
                continue;
            }
            // Partial snippets showing only `custom-matchers:` still get their
            // matcher DSL expressions validated by supplying an empty `config:`.
            let full_yaml = if yaml.contains("\n  config:") || yaml.contains("\n  extends:") {
                yaml.clone()
            } else {
                format!("{yaml}  config: {{}}\n")
            };
            stub_doc_extends(&nested_dir, &full_yaml)?;
            let cfg_path = nested_dir.join(format!("doc_{checked}.yml"));
            std::fs::write(&cfg_path, &full_yaml)?;
            if let Err(err) = load_config(&cfg_path) {
                panic!("Invalid lintp YAML example in {rel}:{line}:\n{err}\n---\n{yaml}");
            }
            checked += 1;
        }
    }

    assert!(
        checked >= 15,
        "expected to validate at least 15 full lintp YAML examples across docs, got {checked}"
    );
    Ok(())
}

/// `docs/lintp.schema.json` must stay valid JSON and cover every top-level
/// `lintp:` key and rule-entry option supported by `src/config.rs`.
#[test]
fn json_schema_matches_supported_config_keys() -> Result<()> {
    let raw = read_repo_file("docs/lintp.schema.json");
    let schema: serde_json::Value = serde_json::from_str(&raw)?;

    let lintp_props = schema["properties"]["lintp"]["properties"]
        .as_object()
        .expect("schema.properties.lintp.properties object");
    for key in [
        "extends",
        "custom-matchers",
        "config",
        "ignore",
        "respect-gitignore",
    ] {
        assert!(
            lintp_props.contains_key(key),
            "docs/lintp.schema.json is missing lintp.{key}"
        );
    }

    let rule_obj = &schema["definitions"]["ruleValue"]["oneOf"][1]["properties"];
    for key in ["rule", "message", "severity", "ignore"] {
        assert!(
            rule_obj.get(key).is_some(),
            "docs/lintp.schema.json ruleValue is missing `{key}`"
        );
    }

    // Repo's own lintp.yml must remain valid too.
    let repo_cfg = Path::new(env!("CARGO_MANIFEST_DIR")).join("lintp.yml");
    load_config(&repo_cfg)?;

    Ok(())
}

/// Verify README's documented exit codes (0/1/2), failure output format, and
/// JSON shapes match the actual compiled binary.
#[test]
fn readme_cli_output_and_exit_codes_match_binary() -> Result<()> {
    let readme = read_repo_file("README.md");
    assert!(
        readme.contains("Exit code `0`")
            && readme.contains("`1` on lint violations")
            && readme.contains("`2` on configuration"),
        "README.md should document exit codes 0, 1, and 2"
    );

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_lintp"));

    std::fs::write(
        root.join("lintp.yml"),
        "lintp:\n  config:\n    .js: kebab-case\n",
    )?;
    std::fs::write(root.join("badFile.js"), "")?;

    // Violation exits 1 and uses concise format with rename hint.
    let fail = Command::new(&binary).current_dir(root).output()?;
    assert_eq!(fail.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&fail.stdout);
    assert!(
        stdout.contains("✗ badFile.js (.js)  expected kebab-case (e.g. bad-file.js)"),
        "CLI human output drifted from README contract: {stdout}"
    );
    assert!(readme.contains("(e.g. bad-file.js)"));

    // JSON format matches README fields.
    let json_out = Command::new(&binary)
        .current_dir(root)
        .args(["--format", "json"])
        .output()?;
    assert_eq!(json_out.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert!(parsed["summary"]["checked"].is_number());
    assert!(parsed["summary"]["passed"].is_number());
    assert!(parsed["summary"]["failed"].is_number());
    assert!(parsed["summary"]["warnings"].is_number());
    assert_eq!(parsed["results"][0]["status"], "failure");
    assert_eq!(parsed["results"][0]["severity"], "error");
    assert_eq!(parsed["results"][0]["rule"], ".js");
    assert!(parsed["results"][0]["message"]
        .as_str()
        .unwrap()
        .contains("expected kebab-case (e.g. bad-file.js)"));

    // Clean run exits 0.
    std::fs::rename(root.join("badFile.js"), root.join("good-file.js"))?;
    let pass = Command::new(&binary).current_dir(root).output()?;
    assert_eq!(pass.status.code(), Some(0));

    // Config error exits 2.
    std::fs::write(root.join("lintp.yml"), "lintp:\n  config:\n    .js: nope\n")?;
    let err = Command::new(&binary).current_dir(root).output()?;
    assert_eq!(err.status.code(), Some(2));

    Ok(())
}
