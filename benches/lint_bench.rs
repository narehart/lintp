//! Benchmarks for full lint runs across common real-world configurations.

// criterion_group! generates an undocumented harness fn.
#![allow(missing_docs)]

use criterion::{criterion_group, criterion_main, Criterion};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

use lintp::config::load_config;
use lintp::lint::{run_lint, run_lint_paths};

const CONFIG: &str = r#"
lintp:
  custom-matchers:
    kebab-case: "matches($BASENAME, /^[a-z0-9]+(?:-[a-z0-9]+)*$/)"
    PascalCase: "matches($BASENAME, /^[A-Z][a-zA-Z0-9]*$/)"
    js-file: '$EXT == "js"'
    ts-file: '$EXT == "ts"'

  config:
    .js: "kebab-case && js-file"
    .ts: "PascalCase && ts-file"
    .dir: "kebab-case || PascalCase"

  ignore:
    - node_modules
"#;

const BUILTIN_SCOPED_CONFIG: &str = r#"
lintp:
  config:
    .js: "kebab-case"
    .ts: "PascalCase"
    .test.ts: "PascalCase || kebab-case"
    .d.ts: "kebab-case"
    .rs: "snake-case"
    .py: "snake-case"
    .md: "kebab-case"
    .json: "kebab-case"
    .dir: "kebab-case"
    "module-1*/*":
      .ts: "PascalCase"
      .js: "kebab-case"
    "module-2*/*":
      .ts: "PascalCase"

  ignore:
    - node_modules
    - target
    - dist
    - "*.log"
"#;

const SIBLINGS_CONFIG: &str = r#"
lintp:
  custom-matchers:
    kebab-case: "matches($BASENAME, /^[a-z0-9]+(?:-[a-z0-9]+)*$/)"
    has-siblings: 'count(siblings("*")) > 0'

  config:
    .js: "kebab-case && has-siblings"
    .ts: "has-siblings"

  ignore:
    - node_modules
"#;

const ANY_SIBLINGS_CONFIG: &str = r#"
lintp:
  config:
    .js: 'kebab-case && any(siblings("*"), endsWith($item, ".ts"))'
    .ts: 'PascalCase && in("some-file-0.js", siblings("*"))'

  ignore:
    - node_modules
"#;

const GITIGNORE_CONTENT: &str = r"
# Build outputs
target/
dist/
build/
out/
coverage/
.next/
.nuxt/
.turbo/
.cache/
# Dependencies
node_modules/
vendor/
.venv/
__pycache__/
# Logs and temp
*.log
*.tmp
*.bak
*.swp
*.swo
*.orig
*.pid
*.seed
npm-debug.log*
yarn-debug.log*
yarn-error.log*
pnpm-debug.log*
# OS files
.DS_Store
Thumbs.db
Desktop.ini
# Editors
.vscode/
.idea/
*.iml
*.sublime-workspace
# Env and secrets
.env
.env.local
.env.*.local
*.pem
*.key
# Re-include important files
!.env.example
!dist/keep.txt
";

/// Build a fixture tree: `dirs` directories, each containing `files_per_dir`
/// .js and .ts files, so `run_lint` visits dirs * `files_per_dir` * 2 files.
fn build_fixture(root: &Path, dirs: usize, files_per_dir: usize) {
    for d in 0..dirs {
        let dir = root.join(format!("module-{d}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..files_per_dir {
            fs::write(dir.join(format!("some-file-{f}.js")), "").unwrap();
            fs::write(dir.join(format!("SomeType{f}.ts")), "").unwrap();
        }
    }
}

fn bench_run_lint(c: &mut Criterion) {
    let temp = TempDir::new().unwrap();
    build_fixture(temp.path(), 20, 10);

    let config_path = temp.path().join("lintp.yml");
    fs::write(&config_path, CONFIG).unwrap();
    let config = load_config(&config_path).unwrap();

    c.bench_function("run_lint 400 files", |b| {
        b.iter(|| run_lint(temp.path(), &config, false).unwrap());
    });
}

/// Exercises the per-run glob cache: every file's rule lists its directory,
/// which is O(n^2) filesystem reads per directory without caching.
fn bench_run_lint_siblings(c: &mut Criterion) {
    let temp = TempDir::new().unwrap();
    build_fixture(temp.path(), 20, 10);

    let config_path = temp.path().join("lintp.yml");
    fs::write(&config_path, SIBLINGS_CONFIG).unwrap();
    let config = load_config(&config_path).unwrap();

    c.bench_function("run_lint 400 files with siblings() rule", |b| {
        b.iter(|| run_lint(temp.path(), &config, false).unwrap());
    });
}

fn bench_run_lint_builtin_scoped(c: &mut Criterion) {
    let temp = TempDir::new().unwrap();
    build_fixture(temp.path(), 20, 10);

    let config_path = temp.path().join("lintp.yml");
    fs::write(&config_path, BUILTIN_SCOPED_CONFIG).unwrap();
    let config = load_config(&config_path).unwrap();

    c.bench_function("run_lint 400 files builtin+scoped", |b| {
        b.iter(|| run_lint(temp.path(), &config, false).unwrap());
    });
}

fn bench_run_lint_any_siblings(c: &mut Criterion) {
    let temp = TempDir::new().unwrap();
    build_fixture(temp.path(), 10, 20);

    let config_path = temp.path().join("lintp.yml");
    fs::write(&config_path, ANY_SIBLINGS_CONFIG).unwrap();
    let config = load_config(&config_path).unwrap();

    c.bench_function("run_lint 400 files any/in siblings()", |b| {
        b.iter(|| run_lint(temp.path(), &config, false).unwrap());
    });
}

fn bench_run_lint_gitignore(c: &mut Criterion) {
    let temp = TempDir::new().unwrap();
    build_fixture(temp.path(), 20, 10);
    fs::write(temp.path().join(".gitignore"), GITIGNORE_CONTENT).unwrap();
    fs::write(temp.path().join("module-0/.gitignore"), "*.generated.ts\n").unwrap();

    let config_path = temp.path().join("lintp.yml");
    fs::write(&config_path, BUILTIN_SCOPED_CONFIG).unwrap();
    let config = load_config(&config_path).unwrap();
    let targets = vec![temp.path().to_path_buf()];

    c.bench_function("run_lint 400 files respect_gitignore", |b| {
        b.iter(|| run_lint_paths(temp.path(), &targets, &config, true).unwrap());
    });
}

fn bench_run_lint_4000(c: &mut Criterion) {
    let temp = TempDir::new().unwrap();
    build_fixture(temp.path(), 100, 20);

    let config_path = temp.path().join("lintp.yml");
    fs::write(&config_path, BUILTIN_SCOPED_CONFIG).unwrap();
    let config = load_config(&config_path).unwrap();

    c.bench_function("run_lint 4000 files builtin+scoped", |b| {
        b.iter(|| run_lint(temp.path(), &config, false).unwrap());
    });
}

criterion_group!(
    benches,
    bench_run_lint,
    bench_run_lint_siblings,
    bench_run_lint_builtin_scoped,
    bench_run_lint_any_siblings,
    bench_run_lint_gitignore,
    bench_run_lint_4000
);
criterion_main!(benches);
