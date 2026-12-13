use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_norway::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::dsl::ast::Expression;
use crate::dsl::evaluator::{builtin_matcher, builtin_matcher_names};
use crate::dsl::parser::parse_expression;
use crate::gitignore::GitignoreMatcher;

/// Maximum depth allowed for chained `extends:` config inheritance.
const MAX_EXTENDS_DEPTH: usize = 32;

/// How a failing rule affects linting output and exit codes.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Violation fails the lint run (exit code 1).
    #[default]
    Error,
    /// Violation is reported as a warning and exits 0 unless `--deny-warnings` is set.
    Warn,
}

/// Top-level shape of a `lintp.yml` config file: a single `lintp:` key.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Everything under the `lintp:` key.
    #[serde(rename = "lintp")]
    pub lintp: LintPConfig,
}

/// Contents of the `lintp:` key in the config file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintPConfig {
    /// Optional base config path(s) (`extends:` in YAML) merged before this
    /// file's matchers, rules, and ignore patterns.
    #[serde(default, deserialize_with = "deserialize_extends")]
    pub extends: Vec<String>,

    /// Named DSL expressions (`custom-matchers:` in YAML) that rules can
    /// reference by name instead of repeating the expression inline.
    #[serde(rename = "custom-matchers", default)]
    pub custom_matchers: HashMap<String, String>,

    /// The `config:` block: extension rules, optionally scoped by path glob.
    #[serde(deserialize_with = "deserialize_rule_config")]
    pub config: RuleConfig,

    /// Glob patterns for paths excluded from linting entirely.
    #[serde(default)]
    pub ignore: Vec<String>,

    /// When true, also exclude paths matched by `.gitignore` files (including
    /// nested `.gitignore`, `!` negation, and `.git/info/exclude`).
    #[serde(rename = "respect-gitignore", default)]
    pub respect_gitignore: bool,
}

/// Raw YAML shape used during `extends:` resolution so omitted `config:` and
/// `respect-gitignore:` fields inherit cleanly from parent configs.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfigFile {
    #[serde(rename = "lintp")]
    lintp: RawLintPConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLintPConfig {
    #[serde(default, deserialize_with = "deserialize_extends")]
    extends: Vec<String>,
    #[serde(rename = "custom-matchers", default)]
    custom_matchers: HashMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_optional_rule_config")]
    config: Option<RuleConfig>,
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(rename = "respect-gitignore", default)]
    respect_gitignore: Option<bool>,
}

/// A rule expression plus an optional human-readable message shown instead
/// of the raw expression when the rule fails, its [`Severity`], and optional
/// per-rule `ignore:` glob patterns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleEntry {
    /// The DSL expression a path must satisfy.
    pub rule: String,
    /// Shown instead of the raw expression when the rule fails.
    pub message: Option<String>,
    /// Whether failing this rule is an error (exit 1) or warning (exit 0 unless `--deny-warnings`).
    pub severity: Severity,
    /// Optional glob patterns exempted from this rule only (other rules still apply).
    pub ignore: Vec<String>,
}

/// Parsed form of the `config:` block: rule keys are extension patterns
/// (`.js`, `.dir`, `.*`), optionally nested under a path glob to scope them
/// to part of the tree.
#[derive(Debug, Default)]
pub struct RuleConfig {
    /// Extension rules that apply everywhere (not nested under a path glob).
    pub global_rules: HashMap<String, RuleEntry>,
    /// Extension rules nested under a path glob, keyed by that glob. When a
    /// path matches more than one glob, the most specific pattern wins.
    pub path_rules: HashMap<String, HashMap<String, RuleEntry>>,
}

fn deserialize_extends<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    let raw = Value::deserialize(deserializer)?;
    let list = match raw {
        Value::String(s) => vec![s],
        Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(s) = item else {
                    return Err(D::Error::custom(
                        "'extends' entries must be config file path strings",
                    ));
                };
                out.push(s);
            }
            out
        }
        _ => {
            return Err(D::Error::custom(
                "'extends' must be a string path or a list of string paths",
            ));
        }
    };
    for entry in &list {
        if entry.trim().is_empty() {
            return Err(D::Error::custom("'extends' paths cannot be empty"));
        }
    }
    Ok(list)
}

fn deserialize_optional_rule_config<'de, D>(deserializer: D) -> Result<Option<RuleConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_rule_config(deserializer).map(Some)
}

/// Expand glob-style brace alternation: `.{png,jpg}` → `[".png", ".jpg"]`,
/// `src/{a,b}/*` → `["src/a/*", "src/b/*"]`. Multiple groups expand as a
/// cartesian product; nesting is not supported. Returns the input
/// unchanged when it contains no braces.
fn expand_braces<E: serde::de::Error>(key: &str) -> Result<Vec<String>, E> {
    let (Some(open), Some(close)) = (key.find('{'), key.find('}')) else {
        if key.contains('{') || key.contains('}') {
            return Err(E::custom(format!("Invalid key '{key}': unbalanced braces")));
        }
        return Ok(vec![key.to_string()]);
    };
    if close < open {
        return Err(E::custom(format!("Invalid key '{key}': unbalanced braces")));
    }
    let inner = &key[open + 1..close];
    if inner.contains('{') {
        return Err(E::custom(format!(
            "Invalid key '{key}': nested braces are not supported"
        )));
    }
    let (prefix, suffix) = (&key[..open], &key[close + 1..]);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for alt in inner.split(',') {
        let alt = alt.trim();
        if alt.is_empty() {
            return Err(E::custom(format!(
                "Invalid key '{key}': empty alternative in braces"
            )));
        }
        if !seen.insert(alt) {
            return Err(E::custom(format!(
                "Invalid key '{key}': duplicate alternative '{alt}' in braces"
            )));
        }
        // suffix may contain further brace groups: expand recursively
        for rest in expand_braces::<E>(suffix)? {
            out.push(format!("{prefix}{alt}{rest}"));
        }
    }
    Ok(out)
}

/// A rule key may group suffixes with brace alternation
/// (".{png,jpg}: camelCase"); each expansion gets the same rule entry.
///
/// Every expansion must be an extension pattern starting with '.'; anything
/// else would never match a file (the rule-key lookup filters on the leading
/// dot) and so would be silently inert — the classic case being a path scope
/// mis-indented so its 'rule:' key turns the whole scope into a rule entry.
fn expand_rule_keys<E: serde::de::Error>(key: &str, scope: Option<&str>) -> Result<Vec<String>, E> {
    let parts = expand_braces::<E>(key)?;

    for part in &parts {
        if part.starts_with('.') {
            continue;
        }

        let location = match scope {
            Some(path) => format!(" under path scope '{path}'"),
            None => String::new(),
        };
        let hint = if part.contains('/') || part.contains('*') {
            format!(
                " — if '{part}' is meant to scope rules to a path, nest extension rules under it (e.g. \"{part}\": {{ .js: ... }})"
            )
        } else {
            String::new()
        };

        return Err(E::custom(format!(
            "Invalid rule key '{part}'{location}: rule keys are extension patterns starting with '.' (.js, .test.ts, .dir, .*){hint}"
        )));
    }

    Ok(parts)
}

// Custom deserializer for RuleConfig that rejects invalid values
fn deserialize_rule_config<'de, D>(deserializer: D) -> Result<RuleConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    // Deserialize into a serde_norway::Value
    let raw_value = Value::deserialize(deserializer)?;

    // Only accept map values at the top level
    let Value::Mapping(raw_map) = raw_value else {
        return Err(D::Error::custom("Expected a map for config"));
    };

    // Process the raw map into our structured RuleConfig
    let mut global_rules = HashMap::new();
    let mut path_rules = HashMap::new();

    for (key_value, value) in raw_map {
        // Extract the key as a string
        let Value::String(key) = key_value else {
            return Err(D::Error::custom("Config keys must be strings"));
        };

        // Process the value based on its type
        match value {
            Value::String(s) => {
                for part in expand_rule_keys::<D::Error>(&key, None)? {
                    global_rules.insert(
                        part,
                        RuleEntry {
                            rule: s.clone(),
                            message: None,
                            severity: Severity::Error,
                            ignore: Vec::new(),
                        },
                    );
                }
            }
            Value::Mapping(nested_map) => {
                // A mapping with a `rule` key is a rule with options
                // (`{rule: ..., message: ...}`); any other mapping is a
                // path-scoped block of extension rules.
                if nested_map.contains_key(Value::String("rule".to_string())) {
                    let entry = rule_entry_from_mapping::<D>(&key, nested_map)?;
                    for part in expand_rule_keys::<D::Error>(&key, None)? {
                        global_rules.insert(part, entry.clone());
                    }
                    continue;
                }

                // The key is a path scope. Braces expand first ("src/{a,b}/*"
                // becomes two scopes), then each glob must be relative and
                // compile; an empty scope is a mistake, not a no-op.
                let scope_keys = expand_braces::<D::Error>(&key)?;
                for scope_key in &scope_keys {
                    if let Some(stripped) = scope_key
                        .strip_prefix("./")
                        .or_else(|| scope_key.strip_prefix('/'))
                    {
                        return Err(D::Error::custom(format!(
                            "Invalid path scope '{scope_key}': path scopes match relative paths without a leading './' or '/' (use '{stripped}')"
                        )));
                    }
                    if let Err(e) = glob::Pattern::new(scope_key) {
                        return Err(D::Error::custom(format!(
                            "Invalid glob pattern for path scope '{scope_key}': {e}"
                        )));
                    }
                }
                if nested_map.is_empty() {
                    return Err(D::Error::custom(format!("Path scope '{key}' has no rules")));
                }

                let mut rule_map = HashMap::new();

                for (nested_key_value, nested_value) in nested_map {
                    // Extract the nested key as a string
                    let Value::String(nested_key) = nested_key_value else {
                        return Err(D::Error::custom("Config keys must be strings"));
                    };

                    // Extract the nested value: a rule string or {rule, message, severity}
                    let entry = match nested_value {
                        Value::String(s) => RuleEntry {
                            rule: s,
                            message: None,
                            severity: Severity::Error,
                            ignore: Vec::new(),
                        },
                        Value::Mapping(rule_map_value) => {
                            rule_entry_from_mapping::<D>(&nested_key, rule_map_value)?
                        }
                        _ => {
                            return Err(D::Error::custom(format!(
                                "Value for '{nested_key}' must be a string or a map"
                            )));
                        }
                    };

                    for part in expand_rule_keys::<D::Error>(&nested_key, Some(&key))? {
                        rule_map.insert(part, entry.clone());
                    }
                }

                for scope_key in scope_keys {
                    path_rules.insert(scope_key, rule_map.clone());
                }
            }
            _ => {
                return Err(D::Error::custom(format!(
                    "Value for '{key}' must be a string or a map"
                )));
            }
        }
    }

    Ok(RuleConfig {
        global_rules,
        path_rules,
    })
}

fn rule_entry_from_mapping<'de, D>(
    key: &str,
    mapping: serde_norway::Mapping,
) -> Result<RuleEntry, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    let mut rule = None;
    let mut message = None;
    let mut severity = Severity::Error;
    let mut ignore = Vec::new();

    for (option_key, option_value) in mapping {
        let Value::String(option_name) = option_key else {
            return Err(D::Error::custom("Config keys must be strings"));
        };

        if option_name == "ignore" {
            match option_value {
                Value::Sequence(items) => {
                    for item in items {
                        let Value::String(pat) = item else {
                            return Err(D::Error::custom(format!(
                                "'ignore' entries for rule '{key}' must be non-empty strings"
                            )));
                        };
                        if pat.trim().is_empty() {
                            return Err(D::Error::custom(format!(
                                "'ignore' entries for rule '{key}' must be non-empty strings"
                            )));
                        }
                        ignore.push(pat);
                    }
                }
                _ => {
                    return Err(D::Error::custom(format!(
                        "'ignore' for rule '{key}' must be a list of strings"
                    )));
                }
            }
            continue;
        }

        let Value::String(option_string) = option_value else {
            return Err(D::Error::custom(format!(
                "'{option_name}' for rule '{key}' must be a string"
            )));
        };

        match option_name.as_str() {
            "rule" => rule = Some(option_string),
            "message" => message = Some(option_string),
            "severity" => {
                severity = match option_string.as_str() {
                    "error" => Severity::Error,
                    "warn" => Severity::Warn,
                    other => {
                        return Err(D::Error::custom(format!(
                            "Invalid severity '{other}' for rule '{key}': expected 'error' or 'warn'"
                        )));
                    }
                };
            }
            other => {
                return Err(D::Error::custom(format!(
                    "Unknown option '{other}' for rule '{key}': expected 'rule', 'message', 'severity', or 'ignore'"
                )));
            }
        }
    }

    let rule =
        rule.ok_or_else(|| D::Error::custom(format!("Rule '{key}' is missing the 'rule' field")))?;

    Ok(RuleEntry {
        rule,
        message,
        severity,
        ignore,
    })
}

/// Read and recursively resolve `extends:` chains starting from `path`,
/// merging base configs left-to-right with the child winning on conflicts.
fn load_merged_config(
    path: &Path,
    visiting: &mut Vec<PathBuf>,
    loaded_files: &mut Vec<PathBuf>,
) -> std::result::Result<RawLintPConfig, crate::Error> {
    if visiting.len() >= MAX_EXTENDS_DEPTH {
        return Err(crate::Error::Dsl(format!(
            "Config extends chain exceeded maximum depth of {MAX_EXTENDS_DEPTH} at '{}'",
            path.display()
        )));
    }

    let canonical_key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if visiting.contains(&canonical_key) {
        let chain = visiting
            .iter()
            .chain(std::iter::once(&canonical_key))
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        return Err(crate::Error::Dsl(format!(
            "Circular config extends detected: {chain}"
        )));
    }

    let config_str = std::fs::read_to_string(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            crate::Error::ConfigNotFound {
                path: path.to_path_buf(),
            }
        } else {
            crate::Error::Io {
                path: path.to_path_buf(),
                source: e,
            }
        }
    })?;

    let raw_file: RawConfigFile =
        serde_norway::from_str(&config_str).map_err(|e| crate::Error::ConfigParse {
            path: path.to_path_buf(),
            source: e,
        })?;
    let child = raw_file.lintp;

    if child.config.is_none() && child.extends.is_empty() {
        // Re-parse into strict `Config` to surface the standard serde missing-field error.
        let _: Config =
            serde_norway::from_str(&config_str).map_err(|e| crate::Error::ConfigParse {
                path: path.to_path_buf(),
                source: e,
            })?;
    }

    if !loaded_files.iter().any(|existing| {
        existing.canonicalize().unwrap_or_else(|_| existing.clone()) == canonical_key
    }) {
        loaded_files.push(path.to_path_buf());
    }
    visiting.push(canonical_key);

    let mut merged = RawLintPConfig {
        extends: child.extends.clone(),
        custom_matchers: HashMap::new(),
        config: Some(RuleConfig::default()),
        ignore: Vec::new(),
        respect_gitignore: None,
    };
    let mut seen_ignores = HashSet::new();

    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    for ext_ref in &child.extends {
        let ext_path = if Path::new(ext_ref).is_absolute() {
            PathBuf::from(ext_ref)
        } else {
            base_dir.join(ext_ref)
        };
        let parent_cfg = load_merged_config(&ext_path, visiting, loaded_files)?;
        merge_raw_layer(&mut merged, parent_cfg, &mut seen_ignores);
    }

    merge_raw_layer(&mut merged, child, &mut seen_ignores);
    visiting.pop();

    Ok(merged)
}

fn merge_raw_layer(
    target: &mut RawLintPConfig,
    layer: RawLintPConfig,
    seen_ignores: &mut HashSet<String>,
) {
    target.custom_matchers.extend(layer.custom_matchers);

    if let (Some(target_cfg), Some(layer_cfg)) = (target.config.as_mut(), layer.config) {
        target_cfg.global_rules.extend(layer_cfg.global_rules);
        for (scope, rules) in layer_cfg.path_rules {
            target_cfg
                .path_rules
                .entry(scope)
                .or_default()
                .extend(rules);
        }
    }

    for pattern in layer.ignore {
        if seen_ignores.insert(pattern.clone()) {
            target.ignore.push(pattern);
        }
    }

    if layer.respect_gitignore.is_some() {
        target.respect_gitignore = layer.respect_gitignore;
    }
}

/// Load and validate a `lintp.yml` config file at `path`.
///
/// Resolves any `extends:` base configs recursively (relative to each declaring
/// config file), merges them left-to-right with the child overriding parent
/// definitions, and validates every rule, custom matcher, and ignore pattern up
/// front so configuration mistakes surface here instead of mid-lint.
///
/// # Errors
///
/// Returns [`crate::Error::ConfigNotFound`] if `path` (or an extended file)
/// does not exist, [`crate::Error::Io`] if it exists but can't be read,
/// [`crate::Error::ConfigParse`] if it is not valid YAML or doesn't match
/// the expected `lintp.yml` shape, [`crate::Error::Glob`] if an `ignore:`
/// pattern fails to compile, or [`crate::Error::Dsl`] if a matcher name is
/// shadowed by a boolean literal, an `extends:` cycle is detected, a rule or
/// custom-matcher expression fails to parse, or a rule references an undefined
/// custom matcher.
pub fn load_config(path: &Path) -> std::result::Result<ParsedConfig, crate::Error> {
    let mut visiting = Vec::new();
    let mut loaded_files = Vec::new();
    let merged = load_merged_config(path, &mut visiting, &mut loaded_files)?;

    let config = Config {
        lintp: LintPConfig {
            extends: merged.extends,
            custom_matchers: merged.custom_matchers,
            config: merged.config.unwrap_or_default(),
            ignore: merged.ignore,
            respect_gitignore: merged.respect_gitignore.unwrap_or(false),
        },
    };

    // Validate global and per-rule ignore patterns up front so a bad pattern
    // fails at load time with the config location.
    let rule_ignores = config
        .lintp
        .config
        .global_rules
        .values()
        .chain(
            config
                .lintp
                .config
                .path_rules
                .values()
                .flat_map(HashMap::values),
        )
        .flat_map(|entry| entry.ignore.iter());
    for pattern in config.lintp.ignore.iter().chain(rule_ignores) {
        glob::Pattern::new(pattern).map_err(|e| crate::Error::Glob {
            kind: "ignore pattern",
            pattern: pattern.clone(),
            source: e,
        })?;
    }

    // A matcher named after a boolean literal can never be referenced —
    // the parser resolves 'true'/'false' to booleans first
    for name in config.lintp.custom_matchers.keys() {
        if name == "true" || name == "false" {
            return Err(crate::Error::Dsl(format!(
                "Invalid matcher name '{name}': shadowed by the boolean literal"
            )));
        }
    }

    // Parse and statically validate custom matchers
    let parsed_matchers = parse_custom_matchers(&config.lintp.custom_matchers)
        .map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

    // Parse and validate every rule up front so config errors surface at
    // startup instead of when a matching file first appears
    let parsed_rules =
        parse_rules(&config, &parsed_matchers).map_err(|e| crate::Error::Dsl(format!("{e:#}")))?;

    Ok(ParsedConfig {
        raw: config,
        parsed_matchers,
        parsed_rules,
        loaded_files,
    })
}

/// A loaded `lintp.yml`, with matchers and rules pre-parsed into DSL
/// expressions so linting doesn't re-parse the same strings per file.
pub struct ParsedConfig {
    /// The deserialized (and merged, if `extends:` was used) config.
    pub raw: Config,
    /// Custom matchers (`custom-matchers:`), parsed into expressions and
    /// keyed by name.
    pub parsed_matchers: HashMap<String, Expression>,
    /// Every distinct rule string, pre-parsed. Populated by `load_config`;
    /// rules missing from this map are parsed lazily during linting.
    pub parsed_rules: HashMap<String, Expression>,
    /// All config file paths read while loading (root config plus any `extends:`
    /// parents), used by `--watch` to reload on config edits.
    pub loaded_files: Vec<PathBuf>,
}

/// Eagerly parse all global and path-scoped rules and check that every
/// matcher reference resolves, so typos fail at load time with the rule
/// location instead of surfacing mid-lint.
fn parse_rules(
    config: &Config,
    matchers: &HashMap<String, Expression>,
) -> Result<HashMap<String, Expression>> {
    let mut parsed = HashMap::new();

    let global = config
        .lintp
        .config
        .global_rules
        .iter()
        .map(|(key, entry)| (format!("rule '{key}'"), &entry.rule));
    let scoped = config
        .lintp
        .config
        .path_rules
        .iter()
        .flat_map(|(path, rules)| {
            rules
                .iter()
                .map(move |(key, entry)| (format!("rule '{key}' under '{path}'"), &entry.rule))
        });

    for (location, rule_str) in global.chain(scoped) {
        if parsed.contains_key(rule_str) {
            continue;
        }

        let expr =
            parse_expression(rule_str).with_context(|| format!("Failed to parse {location}"))?;

        validate_expression(&expr, &location, matchers, false)?;

        parsed.insert(rule_str.clone(), expr);
    }

    Ok(parsed)
}

fn parse_custom_matchers(
    matchers: &HashMap<String, String>,
) -> Result<HashMap<String, Expression>> {
    let mut result = HashMap::new();
    let mut processed = std::collections::HashSet::new();
    let mut in_progress = std::collections::HashSet::new();

    for name in matchers.keys() {
        if !result.contains_key(name) && !processed.contains(name) {
            parse_matcher_recursive(
                name,
                matchers,
                &mut result,
                &mut processed,
                &mut in_progress,
            )?;
        }
    }

    // Validate every custom matcher once all names are registered. `$item` is
    // permitted in custom matchers because a matcher may be invoked inside
    // any()/all()/map()/filter().
    for (name, expr) in &result {
        let location = format!("matcher '{name}'");
        validate_expression(expr, &location, &result, true)?;
    }

    Ok(result)
}

fn parse_matcher_recursive(
    name: &str,
    matchers: &HashMap<String, String>,
    result: &mut HashMap<String, Expression>,
    processed: &mut std::collections::HashSet<String>,
    in_progress: &mut std::collections::HashSet<String>,
) -> Result<()> {
    // Check for circular references
    if in_progress.contains(name) {
        return Err(anyhow::anyhow!(
            "Circular reference detected for matcher: {name}"
        ));
    }

    // Skip already processed matchers
    if processed.contains(name) {
        return Ok(());
    }

    // Mark as in progress for cycle detection
    in_progress.insert(name.to_string());

    if let Some(expr_str) = matchers.get(name) {
        // Parse the expression
        let expr = parse_expression(expr_str)
            .with_context(|| format!("Failed to parse matcher: {name}"))?;

        // Look for references to other matchers and process them first
        let references = find_references_in_expression(&expr);
        for reference in references {
            if !matchers.contains_key(&reference) && builtin_matcher(&reference).is_none() {
                let suggestion = format_suggestion(
                    &reference,
                    "",
                    "",
                    matchers
                        .keys()
                        .map(String::as_str)
                        .chain(builtin_matcher_names()),
                );
                return Err(anyhow::anyhow!(
                    "Unknown matcher '{reference}' referenced by matcher '{name}': {expr_str}{suggestion}"
                ));
            }
            if matchers.contains_key(&reference) && !processed.contains(&reference) {
                parse_matcher_recursive(&reference, matchers, result, processed, in_progress)?;
            }
        }

        // Store the parsed expression
        result.insert(name.to_string(), expr);
    }

    // Matcher is now fully processed
    processed.insert(name.to_string());
    in_progress.remove(name);

    Ok(())
}

/// Built-in variable names valid in every rule expression.
const BUILTIN_VARS: &[&str] = &["NAME", "BASENAME", "EXT", "PATH", "PARENT", "DEPTH"];

/// Built-in functions and their inclusive `(min, max)` argument counts.
const BUILTIN_FUNCTION_ARITIES: &[(&str, usize, usize)] = &[
    ("matches", 2, 2),
    ("in", 2, 2),
    ("without", 2, 2),
    ("withoutPrefix", 2, 2),
    ("replace", 3, 3),
    ("contains", 2, 2),
    ("startsWith", 2, 2),
    ("endsWith", 2, 2),
    ("lower", 1, 1),
    ("upper", 1, 1),
    ("exists", 1, 3),
    ("siblings", 1, 1),
    ("children", 1, 1),
    ("find", 2, 2),
    ("any", 2, 2),
    ("all", 2, 2),
    ("map", 2, 2),
    ("filter", 2, 2),
    ("count", 1, 1),
];

/// Names of all built-in file variables (`NAME`, `BASENAME`, `EXT`, `PATH`, `PARENT`, `DEPTH`).
pub fn builtin_var_names() -> impl Iterator<Item = &'static str> {
    BUILTIN_VARS.iter().copied()
}

/// Names of all built-in DSL functions (`matches`, `in`, `siblings`, etc.).
pub fn builtin_function_names() -> impl Iterator<Item = &'static str> {
    BUILTIN_FUNCTION_ARITIES.iter().map(|(name, _, _)| *name)
}

/// Compute Levenshtein edit distance between two strings for typo suggestions.
fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];

    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[b_chars.len()]
}

/// Find the closest candidate within a small edit distance (case-insensitively),
/// returning `" — did you mean '<prefix><cand><suffix>'?"` when one exists.
fn format_suggestion<'a>(
    needle: &str,
    prefix: &str,
    suffix: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> String {
    let needle_lower = needle.to_ascii_lowercase();
    let max_dist = if needle_lower.len() <= 4 { 1 } else { 2 };

    let best = candidates
        .map(|cand| {
            (
                edit_distance(&needle_lower, &cand.to_ascii_lowercase()),
                cand,
            )
        })
        .filter(|(dist, _)| *dist <= max_dist)
        .min_by_key(|(dist, cand)| (*dist, *cand));

    match best {
        Some((_, cand)) => format!(" — did you mean '{prefix}{cand}{suffix}'?"),
        None => String::new(),
    }
}

/// Visit immediate child expressions of `expr`, short-circuiting on error.
pub(crate) fn try_for_each_child(
    expr: &Expression,
    f: &mut impl FnMut(&Expression) -> Result<()>,
) -> Result<()> {
    match expr {
        Expression::BinaryOp { left, right, .. } => {
            f(left)?;
            f(right)
        }
        Expression::UnaryOp { expr, .. } => f(expr),
        Expression::Index { expr, index } => {
            f(expr)?;
            f(index)
        }
        Expression::FunctionCall { args, .. } | Expression::ListLiteral(args) => {
            for arg in args {
                f(arg)?;
            }
            Ok(())
        }
        Expression::StringTemplate(parts) => {
            for part in parts {
                if let crate::dsl::ast::StringTemplatePart::Expression(inner) = part {
                    f(inner)?;
                }
            }
            Ok(())
        }
        Expression::Variable(_)
        | Expression::StringLiteral(_)
        | Expression::IntegerLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::RegexLiteral(_)
        | Expression::Reference(_) => Ok(()),
    }
}

/// Statically validate an expression at config-load time so typos in matcher
/// names, built-in variables, function names/arities, regexes, and glob
/// literals fail up front with the rule/matcher location instead of mid-lint.
fn validate_expression(
    expr: &Expression,
    location: &str,
    matchers: &HashMap<String, Expression>,
    allow_item: bool,
) -> Result<()> {
    match expr {
        Expression::Reference(name) => {
            if !matchers.contains_key(name) && builtin_matcher(name).is_none() {
                let suggestion = format_suggestion(
                    name,
                    "",
                    "",
                    matchers
                        .keys()
                        .map(String::as_str)
                        .chain(builtin_matcher_names()),
                );
                return Err(anyhow::anyhow!(
                    "Unknown matcher '{name}' referenced by {location}{suggestion}"
                ));
            }
            Ok(())
        }
        Expression::Variable(name) => {
            let valid = BUILTIN_VARS.contains(&name.as_str()) || (allow_item && name == "item");
            if !valid {
                let suggestion = format_suggestion(
                    name,
                    "$",
                    "",
                    BUILTIN_VARS
                        .iter()
                        .copied()
                        .chain(allow_item.then_some("item")),
                );
                let tail = if suggestion.is_empty() {
                    format!(
                        " (known variables: $NAME, $BASENAME, $EXT, $PATH, $PARENT, $DEPTH{})",
                        if allow_item { ", $item" } else { "" }
                    )
                } else {
                    suggestion
                };
                return Err(anyhow::anyhow!(
                    "Unknown variable '${name}' in {location}{tail}"
                ));
            }
            Ok(())
        }
        Expression::RegexLiteral(pattern) => {
            regex::Regex::new(pattern)
                .with_context(|| format!("Invalid regex pattern /{pattern}/ in {location}"))?;
            Ok(())
        }
        Expression::FunctionCall { name, args } => {
            let Some(&(_, min_args, max_args)) = BUILTIN_FUNCTION_ARITIES
                .iter()
                .find(|(fn_name, _, _)| *fn_name == name.as_str())
            else {
                let suggestion = format_suggestion(
                    name,
                    "",
                    "()",
                    BUILTIN_FUNCTION_ARITIES.iter().map(|(n, _, _)| *n),
                );
                return Err(anyhow::anyhow!(
                    "Unknown function '{name}()' in {location}{suggestion}"
                ));
            };
            if args.len() < min_args || args.len() > max_args {
                let expected = if min_args == max_args {
                    format!(
                        "{min_args} argument{}",
                        if min_args == 1 { "" } else { "s" }
                    )
                } else {
                    format!("{min_args}-{max_args} arguments")
                };
                return Err(anyhow::anyhow!(
                    "{name}() in {location} requires {expected}, got {}",
                    args.len()
                ));
            }
            if name == "contains" && matches!(args.first(), Some(Expression::ListLiteral(_))) {
                return Err(anyhow::anyhow!(
                    "contains() in {location} checks substrings; for list membership use in(item, list)"
                ));
            }
            if matches!(name.as_str(), "any" | "all" | "map" | "filter") {
                validate_expression(&args[0], location, matchers, allow_item)?;
                if let Expression::StringLiteral(s) = &args[1] {
                    let parsed = parse_expression(s).with_context(|| {
                        format!("Failed to parse lambda expression '{s}' in {location}")
                    })?;
                    return validate_expression(&parsed, location, matchers, true);
                }
                return validate_expression(&args[1], location, matchers, true);
            }
            if name == "exists" {
                let bound = |expr: &Expression| match expr {
                    Expression::IntegerLiteral(n) => Some(*n),
                    Expression::UnaryOp {
                        op: crate::dsl::ast::UnaryOperator::Minus,
                        expr,
                    } => match expr.as_ref() {
                        Expression::IntegerLiteral(n) => Some(-n),
                        _ => None,
                    },
                    _ => None,
                };
                let min = args.get(1).and_then(bound);
                let max = args.get(2).and_then(bound);
                if let Some(v) = min.filter(|&v| v < 0).or_else(|| max.filter(|&v| v < 0)) {
                    return Err(anyhow::anyhow!(
                        "exists() in {location} requires non-negative bounds, got {v}"
                    ));
                }
                if let (Some(lo), Some(hi)) = (min, max) {
                    if lo > hi {
                        return Err(anyhow::anyhow!(
                            "exists() in {location} has min ({lo}) greater than max ({hi})"
                        ));
                    }
                }
            }
            if name == "matches" {
                if let Expression::StringLiteral(pat) = &args[1] {
                    glob::Pattern::new(pat)
                        .with_context(|| format!("Invalid glob pattern '{pat}' in {location}"))?;
                }
            }
            try_for_each_child(expr, &mut |child| {
                validate_expression(child, location, matchers, allow_item)
            })
        }
        _ => try_for_each_child(expr, &mut |child| {
            validate_expression(child, location, matchers, allow_item)
        }),
    }
}

/// Inspect a loaded [`ParsedConfig`] for non-fatal hygiene warnings (such as
/// an empty `config:` block or unused `custom-matchers`), surfaced by
/// `lintp --check-config`.
#[must_use]
pub fn lint_config(config: &ParsedConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    let rule_cfg = &config.raw.lintp.config;

    if rule_cfg.global_rules.is_empty() && rule_cfg.path_rules.is_empty() {
        warnings.push("config block has no rules; nothing will be checked".to_string());
    }

    let mut used = HashSet::new();
    let mut stack: Vec<String> = config
        .parsed_rules
        .values()
        .flat_map(find_references_in_expression)
        .collect();

    while let Some(name) = stack.pop() {
        if used.insert(name.clone()) {
            if let Some(expr) = config.parsed_matchers.get(&name) {
                stack.extend(find_references_in_expression(expr));
            }
        }
    }

    let mut unused: Vec<&String> = config
        .raw
        .lintp
        .custom_matchers
        .keys()
        .filter(|name| !used.contains(*name))
        .collect();
    unused.sort();
    for name in unused {
        warnings.push(format!("custom matcher '{name}' is defined but never used"));
    }

    let mut redundant: Vec<&String> = config
        .parsed_matchers
        .iter()
        .filter(|(name, expr)| {
            builtin_matcher(name).is_some_and(|builtin| expr.to_string() == builtin.to_string())
        })
        .map(|(name, _)| name)
        .collect();
    redundant.sort();
    for name in redundant {
        warnings.push(format!(
            "custom matcher '{name}' duplicates the built-in matcher and can be removed"
        ));
    }

    let mut duplicate_scoped: Vec<(&str, &str)> = rule_cfg
        .path_rules
        .iter()
        .flat_map(|(scope, rules)| {
            rules.iter().filter_map(move |(key, entry)| {
                let shadowed_by_shorter_scope =
                    rule_cfg.path_rules.iter().any(|(other, other_rules)| {
                        other.as_str() != scope.as_str()
                            && (other.len(), other.as_str()) < (scope.len(), scope.as_str())
                            && other_rules.contains_key(key)
                    });
                (!shadowed_by_shorter_scope && rule_cfg.global_rules.get(key) == Some(entry))
                    .then_some((scope.as_str(), key.as_str()))
            })
        })
        .collect();
    duplicate_scoped.sort_unstable();
    for (scope, key) in duplicate_scoped {
        warnings.push(format!(
            "path scope '{scope}' duplicates the global '{key}' rule and can be removed"
        ));
    }

    warnings
}

/// Like [`lint_config`], and additionally checks whether every path scope glob
/// in `config:` matches at least one existing entry under `root` (respecting
/// configured `ignore:` and `respect-gitignore` rules) so typos like
/// `"src/componets/*"` surface.
#[must_use]
pub fn lint_config_in_dir(config: &ParsedConfig, root: &Path) -> Vec<String> {
    lint_config_in_dir_with_gitignore(config, root, false)
}

/// Like [`lint_config_in_dir`], with an explicit `respect_gitignore` override
/// mirroring the CLI `--respect-gitignore` flag.
#[must_use]
pub fn lint_config_in_dir_with_gitignore(
    config: &ParsedConfig,
    root: &Path,
    respect_gitignore: bool,
) -> Vec<String> {
    lint_config_in_dir_with_ignores(config, root, respect_gitignore, &[])
}

/// Like [`lint_config_in_dir_with_gitignore`], additionally honoring extra CLI
/// `--ignore` glob patterns when checking whether path scopes match files.
#[must_use]
pub fn lint_config_in_dir_with_ignores(
    config: &ParsedConfig,
    root: &Path,
    respect_gitignore: bool,
    extra_ignore: &[String],
) -> Vec<String> {
    let mut warnings = lint_config(config);
    let path_rules = &config.raw.lintp.config.path_rules;
    if path_rules.is_empty() || !root.is_dir() {
        return warnings;
    }

    let ignores: Vec<(bool, glob::Pattern)> = config
        .raw
        .lintp
        .ignore
        .iter()
        .chain(extra_ignore.iter())
        .filter_map(|raw| glob::Pattern::new(raw).ok().map(|p| (raw.contains('/'), p)))
        .collect();
    let gitignore = (respect_gitignore || config.raw.lintp.respect_gitignore)
        .then(|| GitignoreMatcher::new(root));
    let scopes: Vec<(&str, glob::Pattern)> = path_rules
        .keys()
        .filter_map(|s| glob::Pattern::new(s).ok().map(|p| (s.as_str(), p)))
        .collect();
    let mut matched = HashSet::new();

    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            let rel = e.path().strip_prefix(root).unwrap_or(e.path());
            let name = rel.file_name().map(|n| n.to_string_lossy());
            let ignored_by_config = ignores.iter().any(|(anchored, pat)| {
                pat.matches_path(rel)
                    || (!anchored && name.as_deref().is_some_and(|n| pat.matches(n)))
            });
            if ignored_by_config {
                return false;
            }
            let is_dir = e.file_type().is_dir() || (e.path_is_symlink() && e.path().is_dir());
            gitignore
                .as_ref()
                .is_none_or(|gi| gi.matched_rule(rel, is_dir, false).is_none())
        })
        .flatten()
    {
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        for (raw, pat) in &scopes {
            if !matched.contains(*raw) && pat.matches_path(rel) {
                matched.insert(*raw);
            }
        }
        if matched.len() == scopes.len() {
            break;
        }
    }

    let mut unmatched: Vec<&str> = scopes
        .iter()
        .map(|(raw, _)| *raw)
        .filter(|raw| !matched.contains(*raw))
        .collect();
    unmatched.sort_unstable();
    for scope in unmatched {
        warnings.push(format!(
            "path scope '{scope}' does not match any existing path"
        ));
    }

    warnings
}

/// Collect all custom-matcher reference names within `expr`.
fn find_references_in_expression(expr: &Expression) -> Vec<String> {
    fn collect(expr: &Expression, out: &mut Vec<String>) {
        if let Expression::Reference(name) = expr {
            out.push(name.clone());
        }
        let _ = try_for_each_child(expr, &mut |child| {
            collect(child, out);
            Ok(())
        });
    }

    let mut references = Vec::new();
    collect(expr, &mut references);
    references
}
