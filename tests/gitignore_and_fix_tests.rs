//! Integration tests for `.gitignore` matching, exact-path linting, and `--fix`.

use anyhow::Result;
use lintp::config::{load_config, ParsedConfig};
use lintp::lint::{
    apply_fixes, explain_path_with_gitignore, run_lint_paths, run_lint_with_options, FixStatus,
    LintOptions, LintResult,
};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn load_yaml(dir: &Path, yaml: &str) -> Result<ParsedConfig> {
    let path = dir.join("lintp.yml");
    fs::write(&path, yaml)?;
    Ok(load_config(&path)?)
}

#[test]
fn test_gitignore_negation_nested_dir_only_globs_and_exclude() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();

    fs::write(
        root.join(".gitignore"),
        "# comment\n\
         *.log\n\
         !KeepMe.log\n\
         /RootOnly.ts\n\
         build/\n\
         excluded_dir/\n\
         !excluded_dir/StillIgnored.ts\n\
         **/cache/**\n\
         temp?.ts\n\
         [A-Z]Class.ts\n\
         [!a-z]Neg.ts\n\
         \\#Hash.ts\n",
    )?;

    // Nested .gitignore only affects `pkg/`.
    fs::create_dir_all(root.join("pkg"))?;
    fs::write(root.join("pkg/.gitignore"), "*.gen.ts\n")?;
    fs::create_dir_all(root.join("other"))?;

    // `.git/info/exclude` also applies.
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/exclude"), "LocalOnly.ts\n")?;

    // Root-level files
    fs::write(root.join("Bad.log"), "")?;
    fs::write(root.join("KeepMe.log"), "")?;
    fs::write(root.join("RootOnly.ts"), "")?;
    fs::write(root.join("other/RootOnly.ts"), "")?;
    fs::write(root.join("LocalOnly.ts"), "")?;
    fs::write(root.join("temp1.ts"), "")?;
    fs::write(root.join("AClass.ts"), "")?;
    fs::write(root.join("9Neg.ts"), "")?;
    fs::write(root.join("#Hash.ts"), "")?;

    // Directory-only `build/`: directory is ignored, file `other/build` is NOT ignored.
    fs::create_dir_all(root.join("build"))?;
    fs::write(root.join("build/Bad.ts"), "")?;
    fs::write(root.join("other/build"), "")?;

    // Re-including inside an excluded parent directory must stay ignored.
    fs::create_dir_all(root.join("excluded_dir"))?;
    fs::write(root.join("excluded_dir/StillIgnored.ts"), "")?;

    // `**/cache/**` matches deep nested cache files.
    fs::create_dir_all(root.join("deep/cache/sub"))?;
    fs::write(root.join("deep/cache/sub/Bad.ts"), "")?;

    // Nested `.gitignore`: ignored in `pkg/`, linted in `other/`.
    fs::write(root.join("pkg/Bad.gen.ts"), "")?;
    fs::write(root.join("other/Bad.gen.ts"), "")?;

    let config = load_yaml(
        root,
        r#"
lintp:
  respect-gitignore: true
  config:
    .ts: "kebab-case"
    .log: "kebab-case"
    .*: "kebab-case"
    .dir: "kebab-case"
  ignore:
    - .git
    - .gitignore
    - lintp.yml
"#,
    )?;

    let results = run_lint_paths(root, &[root.to_path_buf()], &config, false)?;
    let failed_paths: Vec<String> = results
        .iter()
        .filter_map(|r| match r {
            LintResult::Failure { path, .. } => Some(
                path.strip_prefix(root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/"),
            ),
            LintResult::Success(_) => None,
        })
        .collect();

    // Expected failures: KeepMe.log (negated), other/RootOnly.ts (root-anchored didn't match),
    // other/Bad.gen.ts (outside pkg/.gitignore).
    assert!(
        failed_paths.contains(&"KeepMe.log".to_string()),
        "negated file should be linted: {failed_paths:?}"
    );
    assert!(
        failed_paths.contains(&"other/RootOnly.ts".to_string()),
        "root-anchored pattern must not ignore nested file: {failed_paths:?}"
    );
    assert!(
        failed_paths.contains(&"other/Bad.gen.ts".to_string()),
        "pkg/.gitignore must not ignore other/: {failed_paths:?}"
    );

    // Expected ignored (not in failures):
    for must_be_ignored in [
        "Bad.log",
        "RootOnly.ts",
        "LocalOnly.ts",
        "build/Bad.ts",
        "excluded_dir/StillIgnored.ts",
        "deep/cache/sub/Bad.ts",
        "pkg/Bad.gen.ts",
        "temp1.ts",
        "AClass.ts",
        "9Neg.ts",
        "#Hash.ts",
    ] {
        assert!(
            !failed_paths.contains(&must_be_ignored.to_string()),
            "expected {must_be_ignored} to be gitignored, failures: {failed_paths:?}"
        );
    }

    // Verify file `other/build` was checked (not ignored by `build/`).
    let checked_other_build = results.iter().any(|r| match r {
        LintResult::Success(p) | LintResult::Failure { path: p, .. } => {
            p.ends_with(std::path::Path::new("other").join("build"))
        }
    });
    assert!(
        checked_other_build,
        "dir-only `build/` must not ignore a regular file named `build`"
    );

    // Explain surfaces exact source label for nested .gitignore and .git/info/exclude.
    let exp_nested =
        explain_path_with_gitignore(root, &root.join("pkg/Bad.gen.ts"), &config, false)?;
    assert_eq!(
        exp_nested.ignored_by.as_deref(),
        Some("pkg/.gitignore: *.gen.ts")
    );

    let exp_exclude =
        explain_path_with_gitignore(root, &root.join("LocalOnly.ts"), &config, false)?;
    assert_eq!(
        exp_exclude.ignored_by.as_deref(),
        Some(".git/info/exclude: LocalOnly.ts")
    );

    Ok(())
}

#[test]
fn test_gitignore_worktree_gitdir_file() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();

    // Simulate a git worktree where `.git` is a file pointing to a real gitdir.
    let gitdir = root.join("actual-gitdir");
    fs::create_dir_all(gitdir.join("info"))?;
    fs::write(gitdir.join("info/exclude"), "WorktreeSkip.ts\n")?;
    fs::write(root.join(".git"), "gitdir: actual-gitdir\n")?;
    fs::write(root.join("WorktreeSkip.ts"), "")?;

    let config = load_yaml(
        root,
        r#"
lintp:
  respect-gitignore: true
  config:
    .ts: "kebab-case"
"#,
    )?;

    let exp = explain_path_with_gitignore(root, &root.join("WorktreeSkip.ts"), &config, false)?;
    assert_eq!(
        exp.ignored_by.as_deref(),
        Some(".git/info/exclude: WorktreeSkip.ts")
    );
    Ok(())
}

#[test]
fn test_run_lint_exact_paths_checks_dirs_without_recursing() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();
    fs::create_dir_all(root.join("src/BadDir"))?;
    fs::write(root.join("src/BadDir/good-file.ts"), "")?;
    fs::write(root.join("src/UntouchedBad.ts"), "")?;

    let config = load_yaml(
        root,
        r#"
lintp:
  config:
    .ts: "kebab-case"
    .dir: "kebab-case"
"#,
    )?;

    let targets = vec![
        root.join("src"),
        root.join("src/BadDir"),
        root.join("src/BadDir/good-file.ts"),
    ];
    let results = run_lint_with_options(
        root,
        &targets,
        &config,
        LintOptions {
            recurse_dirs: false,
            ..LintOptions::default()
        },
    )?;
    assert_eq!(results.len(), 3);

    let failures: Vec<_> = results
        .iter()
        .filter_map(|r| match r {
            LintResult::Failure { path, rule, .. } => Some((path.clone(), rule.clone())),
            LintResult::Success(_) => None,
        })
        .collect();
    assert_eq!(
        failures,
        vec![(root.join("src/BadDir"), ".dir".to_string())]
    );
    Ok(())
}

#[test]
fn test_apply_fixes_nested_case_only_collisions_and_dry_run() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();

    fs::create_dir_all(root.join("BadDir"))?;
    fs::write(root.join("BadDir/BadFile.ts"), "nested")?;
    fs::write(root.join("Caseonly.ts"), "case-only")?;
    fs::write(root.join("CollideMe.ts"), "source")?;
    fs::write(root.join("collide-me.ts"), "existing")?;
    fs::write(root.join("DupName.ts"), "dup1")?;
    fs::write(root.join("dup_name.ts"), "dup2")?;
    fs::write(root.join("x.py"), "unfixable")?;

    let cfg_path = root.join("lintp.yml");
    fs::write(
        &cfg_path,
        r#"
lintp:
  config:
    .ts: "kebab-case"
    .dir: "kebab-case"
    .py: "count($BASENAME) >= 4"
  ignore:
    - lintp.yml
"#,
    )?;
    let config = load_config(&cfg_path)?;
    let results = run_lint_paths(root, &[root.to_path_buf()], &config, false)?;

    // 1. Dry-run reports planned renames & collisions without modifying disk.
    let dry = apply_fixes(&results, true);
    assert!(dry.dry_run);
    assert!(root.join("BadDir/BadFile.ts").exists());
    assert!(root.join("Caseonly.ts").exists());
    assert_eq!(dry.unfixable.len(), 1);
    assert!(dry
        .entries
        .iter()
        .any(|e| e.status == FixStatus::SkippedCollision));

    // 2. Real --fix renames deepest-first, handles case-only safely, skips collisions.
    let applied = apply_fixes(&results, false);
    assert!(!applied.dry_run);
    assert_eq!(applied.unfixable.len(), 1);

    // Nested file AND parent dir both renamed cleanly!
    assert!(root.join("bad-dir/bad-file.ts").exists());
    assert_eq!(
        fs::read_to_string(root.join("bad-dir/bad-file.ts"))?,
        "nested"
    );

    // Case-only rename succeeded and preserved contents (verify exact on-disk name).
    let root_names: Vec<String> = fs::read_dir(root)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        root_names.contains(&"caseonly.ts".to_string()),
        "expected exact lowercase filename on disk, got: {root_names:?}"
    );
    assert_eq!(fs::read_to_string(root.join("caseonly.ts"))?, "case-only");

    // Collision target was NOT overwritten!
    assert_eq!(fs::read_to_string(root.join("collide-me.ts"))?, "existing");
    assert!(root.join("CollideMe.ts").exists());

    // Two files wanting `dup-name.ts`: one renamed, one skipped.
    let dup_skipped = applied
        .entries
        .iter()
        .filter(|e| {
            e.to.file_name()
                .is_some_and(|n| n.to_string_lossy() == "dup-name.ts")
                && e.status == FixStatus::SkippedCollision
        })
        .count();
    assert_eq!(dup_skipped, 1);

    Ok(())
}
