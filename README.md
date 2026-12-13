# lintp - File System Linter with DSL

[![CI](https://github.com/narehart/lintp/actions/workflows/pr-checks.yml/badge.svg)](https://github.com/narehart/lintp/actions/workflows/pr-checks.yml)
[![crates.io](https://img.shields.io/crates/v/lintp)](https://crates.io/crates/lintp)
[![npm](https://img.shields.io/npm/v/lintp-cli)](https://www.npmjs.com/package/lintp-cli)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A powerful file system linter that validates directory structures and file naming conventions using a custom Domain-Specific Language (DSL) defined in YAML configuration files.

<!-- site:sub Install lintp, write your first lintp.yml, and run it against a project — plus configuration, CLI flags, and troubleshooting. -->

![lintp demo: failing files are flagged with exact rule conditions and auto-renamed with lintp --fix](https://raw.githubusercontent.com/narehart/lintp/main/docs/assets/demo.gif)

## Why lintp? <!-- note: relational rules, vs name-only linters -->

File-naming linters already exist — [ls-lint](https://ls-lint.org/) is a good one, and if your conventions are purely "this extension uses this case style", it may be all you need. lintp is for the conventions a name-only check can't express, where a rule depends on what exists _around_ a file:

```yaml title="lintp.yml — a relational rule"
lintp:
  config:
    # every component is PascalCase (built-in) and has a test file sitting next to it
    .tsx:
      rule: 'pascal-case && in("${$BASENAME}.test.tsx", siblings("*.test.tsx"))'
    # longest suffix wins: test files match .test.tsx, not the component rule
    .test.tsx: 'matches($BASENAME, /^[A-Z][a-zA-Z0-9]*\.test$/)'
```

Rules are expressions in a small DSL with functions like `siblings()`, `children()`, `find()`, and `exists()`, so a rule can look at a file's context — not just its name.

## Installation <!-- note: npm, from source -->

npm ships a prebuilt binary for macOS, Linux, and Windows (x64/arm64) via `optionalDependencies`. On Windows ARM64, the x64 binary runs through Windows' built-in emulation layer. If no prebuilt package matches your platform, the launcher falls back to a checksum-verified binary from the GitHub release (the checksum guards download integrity, not tamper-proof supply-chain verification). The npm package is named `lintp-cli` (npm reserves the bare name) — the installed command is `lintp`.

```bash title="shell — install via npm"
# run without installing
npx lintp-cli

# or install globally — the command is `lintp`
npm install -g lintp-cli
```

### From crates.io

```bash title="shell — install via cargo"
cargo binstall lintp           # downloads the prebuilt release binary (fastest)
cargo install lintp            # compiles with your Rust toolchain (1.85+)
cargo install lintp --locked   # exact tested dependency versions
```

### GitHub Action

Run `lintp` directly in GitHub Actions without installing Node or Rust — the composite action downloads and SHA-256-verifies the prebuilt binary:

```yaml title=".github/workflows/lintp.yml"
- uses: actions/checkout@v4
- uses: narehart/lintp@v0
  with:
    format: github # or "sarif" with sarif-file: lintp.sarif
    respect-gitignore: true
```

### Pre-commit

Use [pre-commit](https://pre-commit.com/) with the hooks shipped in `.pre-commit-hooks.yaml`:

```yaml title=".pre-commit-config.yaml"
repos:
  - repo: https://github.com/narehart/lintp
    rev: v0.13.0 # or latest tag (>= v0.13.0)
    hooks:
      - id: lintp-staged # checks staged files and their ancestor directories
```

Use `id: lintp` instead if you prefer pre-commit to pass filenames directly (`pass_filenames: true`).

### Environment variables

When invoking via the npm wrapper (`lintp-cli`), set `LINTP_BINARY=/path/to/lintp` to point at an explicit binary (useful for air-gapped CI, Nix/Homebrew installs, or testing a local build).

### From source

The project uses [asdf](https://asdf-vm.com/) to pin Node.js and Rust versions.

```bash title="shell — build from source"
git clone https://github.com/narehart/lintp.git
cd lintp
asdf install          # required Node.js + Rust versions
cargo build --release
./target/release/lintp --help
```

## Quick Start <!-- note: first config, first run -->

Run `lintp --init` to generate a starter `lintp.yml` tailored to your repo — it inspects existing files to infer your dominant naming conventions per extension and falls back to language defaults. Both `lintp.yml` and `lintp.yaml` are auto-discovered. Common case styles — `kebab-case`, `snake-case`, `camel-case`, `pascal-case`, `screaming-snake-case`, `flatcase`, and `dot-case` (plus `snake_case`, `camelCase`, `PascalCase`, `SCREAMING_SNAKE_CASE`) — are built in (run `lintp --list-matchers` to view all built-ins) and can be overridden under `custom-matchers`:

```yaml title="lintp.yml"
# yaml-language-server: $schema=https://narehart.github.io/lintp/lintp.schema.json
lintp:
  # optional: define reusable patterns (or override built-in case matchers)
  custom-matchers:
    js-file: '$EXT == "js"'
    ts-file: '$EXT == "ts"'

  # rules per file type
  config:
    .js: "kebab-case && js-file"
    .ts: "PascalCase && ts-file"
    .dir: "kebab-case || PascalCase"

  respect-gitignore: true
  ignore:
    - node_modules
    - .git
    - dist
```

Run it. Every file and directory is checked against the longest-matching suffix rule; failures pinpoint the exact condition that failed and suggest a conforming filename for built-in case rules.

```text title="shell — first run"
$ lintp
✗ src/badFile.js (.js)  expected kebab-case && js-file (failed: kebab-case) (e.g. bad-file.js)

✗ 1 of 12 failed
```

Only failures are printed. Pass `--verbose` to see every path that was checked.

Rules combine **variables** ($NAME, $EXT…), **operators** (&&, ||, !, ==…), **functions** (matches, contains, startsWith…) and **collections** (siblings, children, find). The complete language lives in the [dsl-reference](docs/DSL_REFERENCE.md); reusable recipes in [common-patterns](docs/COMMON_PATTERNS.md).

## Built-in Variables <!-- note: $NAME, $EXT, $PATH, $item… -->

Every DSL expression has access to the file being checked:

```text title="variables — file & context"
$NAME      # full filename incl. extension   "index.test.js"
$BASENAME  # filename without extension      "index.test"
$EXT       # extension without the dot       "js"
$PATH      # full file path                  "./src/index.test.js"
$PARENT    # parent directory path           "./src"
$DEPTH     # nesting depth under root (int)  1
$item      # current item inside any(), all(), map(), filter()
```

```yaml title="lintp.yml — variables in matchers"
lintp:
  custom-matchers:
    js-file: '$EXT == "js"'
    in-src: 'contains($PATH, "/src/")'
    has-js-sibling: 'any(siblings("*"), endsWith($item, ".js"))'
```

## Configuration <!-- note: rules, messages, ignore -->

Rule keys are **suffix patterns**, not just extensions: a file matches every key its path ends with, and the longest matching suffix wins. `Button.test.tsx` matches both `.tsx` and `.test.tsx`, and the `.test.tsx` rule applies. `.*` applies only when no other key matches; `.dir` targets directories.

A key can group several suffixes with brace alternation — each expansion gets the same rule and message:

```yaml title="lintp.yml — grouped suffixes"
lintp:
  config:
    ".{png,jpg,jpeg,gif,webp,svg}":
      rule: "camelCase"
      message: "image files are camelCase"
```

Suffix matching has one subtlety with dotfiles: a file literally named `.rules` also matches a `.rules:` key, but as a dotfile its `$EXT` is `""` and its `$BASENAME` is the full dotted name. Write `$EXT == "rules"` when a rule should apply only to real `.rules` extensions — or use the behavior deliberately: `.gitignore:` is a valid key for targeting that exact file.

### Directory-scoped rules

A top-level key that is a glob pattern holds its own suffix→rule map, applied only to matching paths — and it **overrides** the global rule for the same suffix there. Globs match the path relative to the linted directory, and `*` crosses `/`, so `src/ui/*` covers the whole subtree. When several scopes match the same path, the most specific (longest pattern) wins: `src/ui/*` beats `src/*` for files under `src/ui/`. Braces expand in scope keys too: `"api/{auth,billing}/*"` is two scopes sharing one rule map.

```yaml title="lintp.yml — per-directory conventions"
lintp:
  config:
    .ts: "false" # default-deny: a .ts file must live in a listed location
    "src/ecs/systems/*":
      .ts:
        rule: 'matches($BASENAME, /^[a-z][a-zA-Z0-9]*System$/) && exists("${$BASENAME}.test.ts")'
        message: "systems are camelCase, end in System, and need a sibling test"
    "src/hooks/*":
      .ts:
        rule: "matches($BASENAME, /^use[A-Z][a-zA-Z0-9]*$/)"
        message: "hooks are named useX"
```

Prefer this over one global rule that chains `($PARENT == "./src/x" && ...) || ...` branches: each location gets its own message, and failures point at the one rule that applies instead of printing the whole chain.

```yaml title="lintp.yml — full structure"
lintp:
  custom-matchers: # reusable pattern definitions
    kebab-case: "matches($BASENAME, /^[a-z0-9]+(?:-[a-z0-9]+)*$/)"
    pascal-case: "matches($BASENAME, /^[A-Z][a-zA-Z0-9]*$/)"
  config: # suffix pattern → rule
    .test.js: 'matches($BASENAME, /^[a-z0-9-]+\.test$/)'
    .js: "kebab-case"
    .dir: "kebab-case || pascal-case"
    .*: '!contains($NAME, " ")'
  ignore: # glob patterns to skip
    - node_modules
    - "build/**"
    - "*.tmp"
```

### Custom failure messages, severity & per-rule ignore

Any rule can be a map with a `message` that replaces the raw expression in failure output, an optional `severity` (`error` by default, or `warn`), and an optional `ignore` list of glob patterns exempted from that rule only. `severity: warn` reports violations as warnings and still exits `0` unless `--deny-warnings` is passed — ideal for rolling out new conventions gradually.

```yaml title="lintp.yml — custom message, severity & per-rule ignore"
lintp:
  custom-matchers:
    component-file: "matches($BASENAME, /^[A-Z][a-zA-Z0-9]*$/)"
  config:
    .tsx:
      rule: "component-file"
      message: "Components must be PascalCase (see CONTRIBUTING.md)"
      ignore:
        - "src/legacy/*"
    .md:
      rule: "kebab-case"
      severity: warn
```

```text title="shell — failure output"
✗ src/badName.tsx (.tsx)  Components must be PascalCase (see CONTRIBUTING.md)
```

### Config inheritance (`extends`)

Share base conventions across packages in a monorepo with `extends:` (a single path or a list of paths, resolved relative to the declaring config file). Layers merge left-to-right so child configs override matching custom matchers, global rules, and scoped rules while inheriting the rest. A config that sets `extends:` can omit `config:`.

```yaml title="packages/web/lintp.yml — extending a base config"
lintp:
  extends: ../../lintp.base.yml
  config:
    .tsx: "pascal-case"
```

## DSL at a Glance <!-- site:skip -->

The built-in functions (full documentation with examples in the [DSL Reference](docs/DSL_REFERENCE.md)):

| Function                   | Purpose                                           |
| -------------------------- | ------------------------------------------------- |
| `matches(s, /re/ or glob)` | Test against a regex or glob pattern              |
| `contains(s, sub)`         | String contains a substring                       |
| `startsWith(s, prefix)`    | String starts with prefix                         |
| `endsWith(s, suffix)`      | String ends with suffix                           |
| `without(s, suffix)`       | Remove a suffix if present                        |
| `withoutPrefix(s, prefix)` | Remove a prefix if present                        |
| `replace(s, from, to)`     | Replace all occurrences of `from` with `to`       |
| `lower(s)` / `upper(s)`    | Convert a string to lowercase / uppercase         |
| `count(s or list)`         | Length of a string (characters) or list           |
| `in(item, list)`           | List membership                                   |
| `any(list, expr)`          | True if any item satisfies `expr` (binds `$item`) |
| `all(list, expr)`          | True if all items satisfy `expr` (binds `$item`)  |
| `map(list, expr)`          | Transform each item                               |
| `filter(list, expr)`       | Keep items satisfying `expr`                      |
| `siblings(glob)`           | Files in the same directory                       |
| `children(glob)`           | Files inside this directory                       |
| `find(path, glob)`         | Files matching glob under a path                  |
| `exists(glob[, min, max])` | Files matching glob exist (optionally bounded)    |

## CLI Reference <!-- note: flags, exit codes, output -->

```text title="shell — usage"
lintp                              # lint cwd with ./lintp.yml (or lintp.yaml)
lintp /path/to/project             # lint a specific directory (auto-discovers its config)
lintp src/a.ts src/b.ts            # lint specific files (great for lint-staged / pre-commit)
lintp --staged                     # lint staged git files and their ancestor directories
lintp --diff origin/main           # lint files changed since a git ref (plus ancestor directories)
lintp --stdin                      # read target paths from stdin (one per line)
lintp --stdin --stdin-null         # read NUL-delimited paths from stdin (-0; pairs with git diff -z / fd -0)
lintp --fix                        # auto-rename failing files/dirs with built-in case suggestions
lintp --fix --dry-run              # preview --fix renames without modifying files on disk
lintp --watch                      # re-lint automatically when files, dirs, or config change
lintp --watch --watch-interval 500 # customize --watch poll interval in ms (default 300, min 50)
lintp --write-baseline base.json   # snapshot existing violations into a baseline file (exits 0)
lintp --baseline base.json         # suppress baselined violations; fail only on new ones
lintp --stats                      # print per-rule match/outcome counts and unmatched totals
lintp --ignore "legacy/**"         # add extra ignore glob pattern(s) for this run (repeatable)
lintp --init                       # generate a starter lintp.yml (infers conventions; honors --config)
lintp --config custom.yml          # custom config file
lintp --verbose                    # list passing files + timing (or config summary with --check-config)
lintp --quiet                      # exit code only, no stdout
lintp --deny-warnings              # fail (exit 1) when any severity: warn rule is violated
lintp --max-errors 20              # cap printed failures in human output
lintp --format json                # machine-readable output
lintp --format github              # GitHub Actions PR diff annotations (::error / ::warning)
lintp --format sarif               # SARIF 2.1.0 JSON (GitHub Code Scanning, VS Code, GitLab)
lintp --color always               # control ANSI colors (auto | always | never)
lintp --respect-gitignore          # honor .gitignore files (including nested, !negation, .git/info/exclude)
lintp --check-config               # validate config and report warnings without walking
lintp --check-config --strict      # fail (exit 2) if config validation emits any warnings
lintp --check-config --verbose     # also print loaded matchers, rules, scopes, and ignore summary
lintp --explain a.ts b.ts          # inspect scope, rule, matchers, variables, and outcome for 1+ paths
lintp --list-matchers              # list built-in matchers, variables, functions (plus custom matchers)
lintp --completions zsh            # print shell completion script (bash | zsh | fish | powershell)
```

Exit code `0` when everything passes (including warn-only runs unless `--deny-warnings` is set), `1` on lint violations (or unfixed/dry-run violations under `--fix`), and `2` on configuration, usage, or runtime errors — so CI can distinguish rule failures from broken configs.

### Auto-fixing case violations

`lintp --fix` safely renames files and directories whose failing rule has a built-in case suggestion (`kebab-case`, `snake-case`, `camel-case`, `pascal-case`, `screaming-snake-case`):

- Renames deepest paths first so nested files move before their parent directory.
- Uses a two-step temporary rename for case-only renames (e.g. `BadFile.js` → `badFile.js`) so macOS and Windows filesystems update casing reliably.
- Refuses to overwrite existing targets or colliding renames (reported as skipped).
- Preview planned renames without touching disk via `lintp --fix --dry-run`.

### JSON & SARIF output

`--format json` writes a single JSON document to stdout and nothing else, so
it can be piped straight into a parser. `summary` always describes the whole
run; `results` lists the failures and warnings, plus the passing paths when
`--verbose` is given. Failures include `severity` (`"error"` or `"warn"`), plus
optional `scope` (when a path-scoped rule won) and `suggestion` (when a
built-in case rename applies) fields:

```json title="shell — lintp --format json"
{
  "summary": { "checked": 128, "passed": 127, "failed": 1, "warnings": 0 },
  "results": [
    {
      "status": "failure",
      "path": "./src/badFile.js",
      "rule": ".js",
      "severity": "error",
      "scope": "src/*",
      "suggestion": "bad-file.js",
      "message": "expected kebab-case (e.g. bad-file.js)"
    }
  ]
}
```

Use `--format sarif` to emit a SARIF 2.1.0 JSON report suitable for GitHub Code Scanning (`github/codeql-action/upload-sarif`), VS Code SARIF Viewer, and GitLab SAST.

Paths use forward slashes on every platform. On normal lint runs, a configuration error reports on stderr and exits `2`, leaving stdout empty rather than emitting a partial document; with `--check-config --format json`, invalid configs emit `{ "valid": false, "config": "...", "error": "..." }` on stdout and exit `2`. When a rule is a chain of `&&` conditions, the failing condition(s) are listed in the `(failed: …)` suffix, and built-in case rules include an `(e.g. …)` rename hint.

**Symlinks:** lintp does not follow symlinks. A symlinked directory's name IS checked against `.dir` rules, but its contents are not traversed.

## Best Practices <!-- note: composing rules that scale -->

- **Start simple.** One kebab-case matcher and two config keys; add complexity as conventions solidify.
- **Name matchers descriptively.** `react-component`, not `rule1`.
- **Compose.** Build base patterns (`kebab-case`, `js-file`), then combine them: `"kebab-case && js-file"`.
- **Test your rules.** Touch a good file and a bad file, run `lintp --verbose`, verify both outcomes.
- **Ignore aggressively.** `node_modules`, build output, generated files — specific names beat broad wildcards for speed.
- **Keep checks local.** `siblings()`/`children()` are cheap; `find(".", "**/*")` re-scans the project for every file.

## Troubleshooting <!-- note: common errors, debug tips -->

```text title="common errors — cause → fix"
✗ error: No config file found
  → run `lintp --init` to create lintp.yml, or pass --config path/to/config.yml

✗ error: Failed to parse config file: mapping values are not allowed in this context at line 3
  → quote DSL expressions:  rule: '$NAME == "test"'

✗ error: Failed to parse rule '.js': ...
  hint: use '==' for equality comparison, not '='
  → follow the caret and hint to fix the DSL syntax error

✗ error: Unknown matcher 'keba-case' referenced by rule '.js' — did you mean 'kebab-case'?
  → fix the typo or define the matcher under custom-matchers (validated at startup)

✗ error: Circular reference detected for matcher: rule-a
  → matchers may not reference each other in a cycle
```

Debugging a rule: run `lintp --explain <path>...` to inspect the matched scope, rule, bound variables, and outcome for one or more paths (works even for paths that don't exist yet), `lintp --list-matchers` to see all built-in and custom matchers, or `lintp --check-config --verbose` to validate your config and inspect loaded rules.

## Additional Resources <!-- site:skip -->

- **[Docs site](https://narehart.github.io/lintp/)** — this content plus the full reference, rendered
- **[DSL Reference](docs/DSL_REFERENCE.md)** — complete language reference with all operators, functions, and variables
- **[Common Patterns](docs/COMMON_PATTERNS.md)** — reusable patterns for naming conventions and validation rules
- **[Examples](docs/EXAMPLES.md)** — real-world configuration examples for different project types

## Contributing <!-- site:skip -->

1. Fork the repository
2. Create a feature branch
3. Add tests for new functionality
4. Ensure all tests pass: `cargo test`
5. Submit a pull request

See [CONTRIBUTING.md](CONTRIBUTING.md) for commit conventions, the release process, and the docs-site workflow.

## License <!-- site:skip -->

MIT License - see LICENSE file for details.
