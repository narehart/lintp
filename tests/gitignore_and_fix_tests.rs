//! Integration tests for `.gitignore` matching, exact-path linting, and `--fix`.

use anyhow::Result;
use lintp::config::{load_config, ParsedConfig};
use lintp::lint::{
    apply_fixes, explain_path_with_gitignore, run_lint, run_lint_paths, run_lint_with_options,
    FixStatus, LintOptions, LintResult,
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
fn test_gitignore_deeper_negation_crlf_and_trailing_spaces() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();

    // Root `.gitignore` ignores `*.gen.ts`, middle-slash anchored `docs/Gen.ts`,
    // plus CRLF trailing-space and escaped-space rules.
    fs::write(
        root.join(".gitignore"),
        "*.gen.ts\r\ndocs/Gen.ts\r\nTrail.ts   \r\nSpace\\ \r\n",
    )?;
    fs::create_dir_all(root.join("pkg/docs"))?;
    fs::create_dir_all(root.join("docs"))?;
    // Deeper `pkg/.gitignore` overrides the root `*.gen.ts` rule for `Keep.gen.ts`.
    fs::write(root.join("pkg/.gitignore"), "!Keep.gen.ts\n")?;

    fs::write(root.join("pkg/Keep.gen.ts"), "")?;
    fs::write(root.join("pkg/Other.gen.ts"), "")?;
    fs::write(root.join("docs/Gen.ts"), "")?;
    fs::write(root.join("pkg/docs/Gen.ts"), "")?;
    fs::write(root.join("Trail.ts"), "")?;

    let config = load_yaml(
        root,
        r#"
lintp:
  respect-gitignore: true
  config:
    .ts: "kebab-case"
    .*: "kebab-case"
  ignore:
    - .gitignore
    - lintp.yml
"#,
    )?;

    let results = run_lint_paths(root, &[root.to_path_buf()], &config, false)?;
    let failed: Vec<String> = results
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

    assert!(
        failed.contains(&"pkg/Keep.gen.ts".to_string()),
        "deeper !Keep.gen.ts must un-ignore pkg/Keep.gen.ts: {failed:?}"
    );
    assert!(
        !failed.contains(&"pkg/Other.gen.ts".to_string()),
        "pkg/Other.gen.ts must stay ignored by root *.gen.ts: {failed:?}"
    );
    assert!(
        !failed.contains(&"Trail.ts".to_string()),
        "Trail.ts must be ignored despite trailing spaces and CRLF: {failed:?}"
    );
    assert!(
        !failed.contains(&"docs/Gen.ts".to_string()),
        "middle-slash pattern docs/Gen.ts must ignore docs/Gen.ts: {failed:?}"
    );
    assert!(
        failed.contains(&"pkg/docs/Gen.ts".to_string()),
        "middle-slash pattern docs/Gen.ts must remain anchored and not ignore pkg/docs/Gen.ts: {failed:?}"
    );

    // Escaped trailing space `Space\ ` ignores `Space ` but not `Space`
    // (tested via explain so it stays portable across Windows and Unix).
    let exp_space_trailing =
        explain_path_with_gitignore(root, &root.join("Space "), &config, false)?;
    assert_eq!(
        exp_space_trailing.ignored_by.as_deref(),
        Some(".gitignore: Space\\ ")
    );
    let exp_space_plain = explain_path_with_gitignore(root, &root.join("Space"), &config, false)?;
    assert_eq!(exp_space_plain.ignored_by, None);

    Ok(())
}

#[test]
fn test_gitignore_worktree_gitdir_and_commondir() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();

    // 1. Submodule-style `.git` file without `commondir` reads `<gitdir>/info/exclude`.
    let submodule_root = root.join("submodule");
    let submodule_gitdir = root.join("actual-gitdir");
    fs::create_dir_all(&submodule_root)?;
    fs::create_dir_all(submodule_gitdir.join("info"))?;
    fs::write(submodule_gitdir.join("info/exclude"), "SubmoduleSkip.ts\n")?;
    fs::write(submodule_root.join(".git"), "gitdir: ../actual-gitdir\n")?;
    fs::write(submodule_root.join("SubmoduleSkip.ts"), "")?;

    let config = load_yaml(
        &submodule_root,
        r#"
lintp:
  respect-gitignore: true
  config:
    .ts: "kebab-case"
"#,
    )?;

    let exp = explain_path_with_gitignore(
        &submodule_root,
        &submodule_root.join("SubmoduleSkip.ts"),
        &config,
        false,
    )?;
    assert_eq!(
        exp.ignored_by.as_deref(),
        Some(".git/info/exclude: SubmoduleSkip.ts")
    );

    // 2. Linked git worktree: `.git` points to `main/.git/worktrees/wt1`, whose
    //    `commondir` points back (`../..`) to `main/.git` where `info/exclude` lives.
    let common_git = root.join("main-repo/.git");
    let wt_gitdir = common_git.join("worktrees/wt1");
    let wt_root = root.join("wt1");
    fs::create_dir_all(common_git.join("info"))?;
    fs::create_dir_all(&wt_gitdir)?;
    fs::create_dir_all(&wt_root)?;
    fs::write(common_git.join("info/exclude"), "WorktreeSkip.ts\n")?;
    fs::write(wt_gitdir.join("commondir"), "../..\n")?;
    fs::write(
        wt_root.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )?;
    fs::write(wt_root.join("WorktreeSkip.ts"), "")?;

    let wt_exp =
        explain_path_with_gitignore(&wt_root, &wt_root.join("WorktreeSkip.ts"), &config, false)?;
    assert_eq!(
        wt_exp.ignored_by.as_deref(),
        Some(".git/info/exclude: WorktreeSkip.ts")
    );
    Ok(())
}

#[test]
fn test_missing_target_reports_io_failure() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();
    let config = load_yaml(
        root,
        r#"
lintp:
  config:
    .ts: "kebab-case"
"#,
    )?;

    let missing = root.join("does-not-exist.ts");
    let recursive = run_lint(&missing, &config, false)?;
    assert!(
        matches!(
            recursive.as_slice(),
            [LintResult::Failure { rule, .. }] if rule == "io"
        ),
        "expected io failure for missing target in run_lint, got: {recursive:?}"
    );

    let exact = run_lint_with_options(
        root,
        std::slice::from_ref(&missing),
        &config,
        LintOptions {
            recurse_dirs: false,
            ..LintOptions::default()
        },
    )?;
    assert!(
        matches!(
            exact.as_slice(),
            [LintResult::Failure { rule, .. }] if rule == "io"
        ),
        "expected io failure for missing target in exact mode, got: {exact:?}"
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

#[cfg(unix)]
#[test]
fn test_apply_fixes_refuses_to_overwrite_dangling_symlink() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempdir()?;
    let root = temp.path();
    let src = root.join("foo_bar.ts");
    let dangling = root.join("foo-bar.ts");
    fs::write(&src, "keep me")?;
    symlink(root.join("nonexistent-target.ts"), &dangling)?;

    let config = load_yaml(
        root,
        r#"
lintp:
  config:
    .ts: "kebab-case"
  ignore:
    - lintp.yml
"#,
    )?;
    let results = run_lint_paths(root, std::slice::from_ref(&src), &config, false)?;
    let report = apply_fixes(&results, false);

    assert_eq!(report.entries.len(), 1);
    assert_eq!(report.entries[0].status, FixStatus::SkippedCollision);
    assert!(src.exists(), "source file should remain untouched");
    assert!(
        dangling.symlink_metadata()?.file_type().is_symlink(),
        "dangling symlink must not be overwritten"
    );
    Ok(())
}

#[test]
fn test_fix_skips_dotted_stems_unsatisfied_compound_rules_and_overridden_matchers() -> Result<()> {
    // 1. Dotted stems (index.d.ts, user.test.ts, vite.config.ts) must never get
    //    suggestions or be renamed by --fix.
    let dotted_dir = tempdir()?;
    let root = dotted_dir.path();
    fs::write(root.join("index.d.ts"), "")?;
    fs::write(root.join("user.test.ts"), "")?;
    fs::write(root.join("vite.config.ts"), "")?;
    let dotted_cfg = load_yaml(
        root,
        r#"
lintp:
  config:
    .ts: "kebab-case"
  ignore:
    - lintp.yml
"#,
    )?;
    let dotted_results = run_lint_paths(root, &[root.to_path_buf()], &dotted_cfg, false)?;
    let dotted_fix = apply_fixes(&dotted_results, false);
    assert!(
        dotted_fix.entries.is_empty(),
        "dotted stems must not be renamed: {:?}",
        dotted_fix.entries
    );
    assert_eq!(dotted_fix.unfixable.len(), 3);
    assert!(root.join("index.d.ts").exists());
    assert!(root.join("user.test.ts").exists());
    assert!(root.join("vite.config.ts").exists());

    // 2. Compound rule `kebab-case && !contains($NAME, "temp")`:
    //    `TempFile.ts` -> `temp-file.ts` still violates `!contains($NAME, "temp")`,
    //    so it must NOT be suggested or renamed; `GoodName.ts` -> `good-name.ts`
    //    satisfies the full rule and IS renamed.
    let compound_dir = tempdir()?;
    let croot = compound_dir.path();
    fs::write(croot.join("TempFile.ts"), "")?;
    fs::write(croot.join("GoodName.ts"), "")?;
    let compound_cfg = load_yaml(
        croot,
        r#"
lintp:
  config:
    .ts: 'kebab-case && !contains($NAME, "temp")'
  ignore:
    - lintp.yml
"#,
    )?;
    let compound_results = run_lint_paths(croot, &[croot.to_path_buf()], &compound_cfg, false)?;
    let compound_fix = apply_fixes(&compound_results, false);
    assert_eq!(compound_fix.entries.len(), 1);
    assert_eq!(compound_fix.entries[0].status, FixStatus::Renamed);
    assert_eq!(compound_fix.unfixable.len(), 1);
    assert!(croot.join("TempFile.ts").exists());
    assert!(!croot.join("temp-file.ts").exists());
    assert!(croot.join("good-name.ts").exists());

    // 3. User-overridden `kebab-case` requiring an `app-` prefix:
    //    `BadFile.ts` -> `bad-file.ts` does NOT satisfy the overridden matcher
    //    so it is left unfixable; `AppWidget.ts` -> `app-widget.ts` DOES satisfy
    //    it and is renamed.
    let override_dir = tempdir()?;
    let oroot = override_dir.path();
    fs::write(oroot.join("BadFile.ts"), "")?;
    fs::write(oroot.join("AppWidget.ts"), "")?;
    let override_cfg = load_yaml(
        oroot,
        r#"
lintp:
  custom-matchers:
    kebab-case: "matches($BASENAME, /^app-[a-z-]+$/)"
  config:
    .ts: "kebab-case"
  ignore:
    - lintp.yml
"#,
    )?;
    let override_results = run_lint_paths(oroot, &[oroot.to_path_buf()], &override_cfg, false)?;
    let override_fix = apply_fixes(&override_results, false);
    assert_eq!(override_fix.entries.len(), 1);
    assert_eq!(override_fix.unfixable.len(), 1);
    assert!(oroot.join("BadFile.ts").exists());
    assert!(oroot.join("app-widget.ts").exists());

    // 4. Dotted directory (`MyApp.Tests/`), non-ASCII (`CaféMenu.ts`), and
    //    Python dunder files (`__init__.py`, `__main__.py`) must not be renamed.
    let lossy_dir = tempdir()?;
    let lroot = lossy_dir.path();
    fs::create_dir_all(lroot.join("MyApp.Tests"))?;
    fs::write(lroot.join("CaféMenu.ts"), "")?;
    fs::write(lroot.join("__init__.py"), "")?;
    fs::write(lroot.join("__main__.py"), "")?;
    let lossy_cfg = load_yaml(
        lroot,
        r#"
lintp:
  config:
    .ts: "kebab-case"
    .py: "snake-case"
    .dir: "kebab-case"
  ignore:
    - lintp.yml
"#,
    )?;
    let lossy_results = run_lint_paths(lroot, &[lroot.to_path_buf()], &lossy_cfg, false)?;
    let lossy_fix = apply_fixes(&lossy_results, false);
    assert!(
        lossy_fix.entries.is_empty(),
        "dotted dirs, non-ASCII, and dunder files must not be renamed: {:?}",
        lossy_fix.entries
    );
    assert_eq!(lossy_fix.unfixable.len(), 4);
    assert!(lroot.join("MyApp.Tests").is_dir());
    assert!(lroot.join("CaféMenu.ts").is_file());
    assert!(lroot.join("__init__.py").is_file());
    assert!(lroot.join("__main__.py").is_file());

    // 5. Directory rules with filesystem checks (`exists()`):
    //    - `kebab-case && !exists("*.tmp")` must NOT fix `BadTmpDir/` containing `a.tmp`.
    //    - `kebab-case && exists("index.ts")` MUST fix `BadGoodDir/` containing `index.ts`.
    let fs_dir = tempdir()?;
    let froot = fs_dir.path();
    fs::create_dir_all(froot.join("tmp-check/BadTmpDir"))?;
    fs::write(froot.join("tmp-check/BadTmpDir/a.tmp"), "")?;
    fs::create_dir_all(froot.join("idx-check/BadGoodDir"))?;
    fs::write(froot.join("idx-check/BadGoodDir/index.ts"), "")?;
    let fs_cfg = load_yaml(
        froot,
        r#"
lintp:
  config:
    "tmp-check/*":
      .dir: 'kebab-case && !exists("*.tmp")'
    "idx-check/*":
      .dir: 'kebab-case && exists("index.ts")'
  ignore:
    - lintp.yml
"#,
    )?;
    let fs_results = run_lint_paths(froot, &[froot.to_path_buf()], &fs_cfg, false)?;
    let fs_fix = apply_fixes(&fs_results, false);
    assert_eq!(fs_fix.entries.len(), 1);
    assert_eq!(fs_fix.entries[0].status, FixStatus::Renamed);
    assert_eq!(fs_fix.unfixable.len(), 1);
    assert!(
        froot.join("tmp-check/BadTmpDir").is_dir(),
        "BadTmpDir containing a.tmp must not be renamed"
    );
    assert!(
        froot.join("idx-check/bad-good-dir/index.ts").is_file(),
        "BadGoodDir containing index.ts should be renamed to bad-good-dir"
    );

    Ok(())
}

#[test]
fn test_watch_matcher_caches_and_refreshes_on_gitignore_change() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();
    fs::write(root.join(".gitignore"), "*.tmp\n")?;
    fs::write(root.join("keep.ts"), "")?;
    fs::write(root.join("skip.tmp"), "")?;
    fs::write(root.join("extra.bak"), "")?;

    let config = load_yaml(
        root,
        r#"
lintp:
  respect-gitignore: true
  config:
    .ts: "kebab-case"
  ignore:
    - lintp.yml
"#,
    )?;

    let targets = vec![root.to_path_buf()];
    let mut matcher = lintp::lint::WatchMatcher::new(root, &config, true, &[])?;

    let first = matcher.collect_entries(root, &targets);
    assert!(first.iter().any(|(p, _)| p.ends_with("keep.ts")));
    assert!(first.iter().any(|(p, _)| p.ends_with("extra.bak")));
    assert!(!first.iter().any(|(p, _)| p.ends_with("skip.tmp")));

    // Second tick reuses cached matchers and produces identical entries.
    let second = matcher.collect_entries(root, &targets);
    assert_eq!(first, second);

    // Editing `.gitignore` changes its size/mtime, forcing an automatic refresh.
    fs::write(root.join(".gitignore"), "*.tmp\n*.bak\n")?;
    let third = matcher.collect_entries(root, &targets);
    assert!(third.iter().any(|(p, _)| p.ends_with("keep.ts")));
    assert!(!third.iter().any(|(p, _)| p.ends_with("extra.bak")));
    assert!(!third.iter().any(|(p, _)| p.ends_with("skip.tmp")));

    Ok(())
}

#[test]
fn test_fast_path_collection_and_string_rules_parity() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path();
    fs::create_dir_all(root.join("comp/sub"))?;
    fs::write(root.join("comp/button.ts"), "")?;
    fs::write(root.join("comp/button.test.ts"), "")?;
    fs::write(root.join("comp/notes.txt"), "")?;
    fs::write(root.join("comp/sub/nested.ts"), "")?;

    let config = load_yaml(
        root,
        r#"
lintp:
  config:
    .ts: 'kebab-case && count(siblings("*")) >= 3 && in("button.test.ts", siblings("*.ts")) && any(siblings("*"), endsWith($item, ".test.ts")) && all(siblings("*.ts"), contains($item, "button")) && count(map(siblings("*.ts"), lower($item))) == 2 && count(filter(siblings("*"), startsWith($item, "button"))) == 2 && in($NAME, ["button.ts", "nested.ts"])'
    .test.ts: 'count(siblings("button.ts")) == 1 && count(siblings("missing.ts")) == 0 && count(find("comp", "**/*.ts")) == 3 && in("nested.ts", find("comp", "**/*.ts")) && any(find("comp", "**/*.ts"), $item == "nested.ts") && !in(42, siblings("*"))'
    .txt: 'count($BASENAME) == 5 && $BASENAME >= "a" && $BASENAME <= "z" && matches($NAME, "*.txt")'
    .dir: 'count(children("*")) >= 1 && any(children("*"), endsWith($item, ".ts"))'
  ignore:
    - lintp.yml
"#,
    )?;

    let results = run_lint(root, &config, false)?;
    let failures: Vec<_> = results
        .iter()
        .filter(|r| matches!(r, LintResult::Failure { .. }))
        .collect();
    // `comp/sub/nested.ts` does not have `button.test.ts` as a sibling, while
    // `comp/button.ts`, `comp/button.test.ts`, `comp/notes.txt`, `comp`, and `comp/sub` pass.
    assert_eq!(
        failures.len(),
        1,
        "expected only comp/sub/nested.ts to fail, got: {failures:?}"
    );
    assert!(matches!(
        failures[0],
        LintResult::Failure { path, .. } if path.ends_with("nested.ts")
    ));
    Ok(())
}
