# AGENTS.md

Instructions for AI coding agents and contributors working in `lintp`.

## Architecture

- **Rust core (`src/`)**: CLI (`src/main.rs`, `src/report.rs`), config parser & static validator (`src/config.rs`), filesystem walker & evaluator (`src/lint.rs`), and Pest-based DSL (`src/dsl/`).
- **Node/TS wrapper (`src/index.ts`, `bin/lintp`)**: resolves the platform binary from `optionalDependencies` (or falls back to a checksum-verified GitHub release download) and forwards args/signals/exit codes.
- **Docs site (`scripts/build-docs.ts`, `docs/`, `README.md`)**: builds `_site/` (including `llms.txt` and `lintp.schema.json`) deployed automatically by `.github/workflows/deploy-docs.yml`.

## Mandatory Sync Rules

When changing **CLI flags, exit codes, output format, built-in matchers, DSL functions/variables, or config schema**:

1. Update `README.md`, `docs/DSL_REFERENCE.md`, `docs/COMMON_PATTERNS.md`, `docs/EXAMPLES.md`, and `docs/lintp.schema.json` in the same PR.
2. Run `cargo test --test docs_sync_tests` — this enforces CLI flag coverage, built-in matcher/variable/function coverage, valid YAML doc examples, JSON Schema keys, and CLI exit code (`0`/`1`/`2`) + output contracts.
3. If terminal output changed, run `npm run demo:record` (requires `vhs`) to refresh `docs/assets/demo.gif`, or let `.github/workflows/update-demo.yml` open a follow-up PR after merge.

## Quality Gates & Conventions

- **Local checks** (also enforced in CI and Husky `pre-push`):
  - `npm run check` (`tsc --noEmit` + `cargo check`)
  - `npm run lint` (`eslint --max-warnings 0` + `cargo clippy --all-targets -- -D warnings`, pedantic tier + `#![deny(missing_docs)]`)
  - `npm run format:check` (`prettier --check .` + `cargo fmt -- --check`)
  - `npm run coverage` (Vitest + `cargo llvm-cov`, both >= 90% line coverage)
  - `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features`
  - `./scripts/check-file-size.sh` (all tracked files <= 1024 KB)
- **MSRV**: `Cargo.toml` declares `rust-version = "1.85"` (checked in CI); `.tool-versions` pins Rust `1.86.0` and Node `22.21.1`.
- **No copy-pasted blocks**: CI runs `similarity-rs` (`src`) and `similarity-ts` (`src scripts`) with `--min-lines 5 --fail-on-duplicates`.
- **File structure**: this repo dogfoods `lintp` via `lintp.yml` (Rust `snake_case`, TS `kebab-case`, tests end in `_tests.rs`, root `.md` files must be in `allowed-root-md`).
- **Commits & PR titles**: Conventional Commits with lowercase subject and no trailing period (`commitlint.config.ts`). Never edit `CHANGELOG.md` manually (managed by Release Please).
