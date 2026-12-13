use anyhow::{Context as ErrorContext, Result};
use glob::Pattern;
use regex::Regex;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::dsl::ast::{BinaryOperator, Expression, StringTemplatePart, UnaryOperator};
use crate::dsl::functions;
use crate::util::forward_slashes_cow;

/// Built-in naming-convention matchers available in every config without
/// needing to copy-paste regexes under `custom-matchers:`. Any user-defined
/// entry in `custom-matchers:` with the same name overrides these defaults.
const BUILTIN_MATCHER_DEFS: &[(&str, &str)] = &[
    ("kebab-case", "^[a-z0-9]+(?:-[a-z0-9]+)*$"),
    ("snake-case", "^[a-z0-9]+(?:_[a-z0-9]+)*$"),
    ("snake_case", "^[a-z0-9]+(?:_[a-z0-9]+)*$"),
    ("camel-case", "^[a-z][a-zA-Z0-9]*$"),
    ("camelCase", "^[a-z][a-zA-Z0-9]*$"),
    ("pascal-case", "^[A-Z][a-zA-Z0-9]*$"),
    ("PascalCase", "^[A-Z][a-zA-Z0-9]*$"),
    ("screaming-snake-case", "^[A-Z0-9]+(?:_[A-Z0-9]+)*$"),
    ("SCREAMING_SNAKE_CASE", "^[A-Z0-9]+(?:_[A-Z0-9]+)*$"),
    ("flatcase", "^[a-z0-9]+$"),
    ("dot-case", "^[a-z0-9]+(?:\\.[a-z0-9]+)*$"),
];

/// Look up a built-in naming-convention matcher (`kebab-case`, `camelCase`,
/// `PascalCase`, `snake_case`, `SCREAMING_SNAKE_CASE`, and hyphenated aliases).
pub fn builtin_matcher(name: &str) -> Option<&'static Expression> {
    static BUILTINS: OnceLock<HashMap<&'static str, Expression>> = OnceLock::new();
    let map = BUILTINS.get_or_init(|| {
        BUILTIN_MATCHER_DEFS
            .iter()
            .map(|(k, pattern)| {
                let expr = Expression::FunctionCall {
                    name: "matches".to_string(),
                    args: vec![
                        Expression::Variable("BASENAME".to_string()),
                        Expression::RegexLiteral((*pattern).to_string()),
                    ],
                };
                (*k, expr)
            })
            .collect()
    });
    map.get(name)
}

/// Names of all built-in matchers, used for typo suggestions and docs.
pub fn builtin_matcher_names<'a>() -> impl Iterator<Item = &'a str> {
    BUILTIN_MATCHER_DEFS.iter().map(|(name, _)| *name)
}

/// Pure-ASCII byte validator for separated case conventions
/// (`^[word]+(?:<sep>[word]+)*$`), equivalent to the regex definitions in
/// `BUILTIN_MATCHER_DEFS` without regex-engine or allocation overhead.
fn is_separated_ascii(s: &str, sep: u8, is_word: fn(u8) -> bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes[0] == sep || bytes[bytes.len() - 1] == sep {
        return false;
    }
    let mut prev_sep = false;
    for &b in bytes {
        if b == sep {
            if prev_sep {
                return false;
            }
            prev_sep = true;
        } else if is_word(b) {
            prev_sep = false;
        } else {
            return false;
        }
    }
    true
}

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn is_upper_alnum(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

/// Evaluate a built-in naming-convention matcher directly against a `&str`
/// basename, returning `None` if `name` is not a built-in matcher.
pub(crate) fn matches_builtin_case(name: &str, s: &str) -> Option<bool> {
    let bytes = s.as_bytes();
    let matched = match name {
        "kebab-case" => is_separated_ascii(s, b'-', is_lower_alnum),
        "snake-case" | "snake_case" => is_separated_ascii(s, b'_', is_lower_alnum),
        "screaming-snake-case" | "SCREAMING_SNAKE_CASE" => {
            is_separated_ascii(s, b'_', is_upper_alnum)
        }
        "dot-case" => is_separated_ascii(s, b'.', is_lower_alnum),
        "flatcase" => !bytes.is_empty() && bytes.iter().copied().all(is_lower_alnum),
        "camel-case" | "camelCase" => {
            bytes.first().is_some_and(u8::is_ascii_lowercase)
                && bytes.iter().all(u8::is_ascii_alphanumeric)
        }
        "pascal-case" | "PascalCase" => {
            bytes.first().is_some_and(u8::is_ascii_uppercase)
                && bytes.iter().all(u8::is_ascii_alphanumeric)
        }
        _ => return None,
    };
    Some(matched)
}

/// Built-in `(name, regex_pattern)` definitions, used by `--list-matchers`
/// and `--init` convention detection.
pub fn builtin_matcher_defs() -> &'static [(&'static str, &'static str)] {
    BUILTIN_MATCHER_DEFS
}

/// Suggest a conforming filename when `basename` fails one of the built-in
/// naming-convention matchers (`kebab-case`, `snake-case`, `camelCase`,
/// `PascalCase`, `SCREAMING_SNAKE_CASE`, etc.). Returns `None` for dotfiles,
/// names starting or ending with `_` (such as Python `__init__.py` /
/// `__main__.py` or Sass partials), dotted names (such as `index.d.ts`,
/// `user.test.ts`, `vite.config.ts`, or `MyApp.Tests/`), non-ASCII or
/// punctuation-bearing names that would lose characters during splitting,
/// non-case matchers, or inputs that cannot be converted into a valid name.
#[must_use]
pub fn suggest_case_rename(
    basename: &str,
    ext: &str,
    is_dir: bool,
    matcher_name: &str,
) -> Option<String> {
    if basename.is_empty()
        || basename.starts_with('_')
        || basename.ends_with('_')
        || (is_dir && !ext.is_empty())
        || !basename
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' '))
    {
        return None;
    }

    if !BUILTIN_MATCHER_DEFS
        .iter()
        .any(|(name, _)| *name == matcher_name)
    {
        return None;
    }

    let words = split_identifier_words(basename);
    if words.is_empty() {
        return None;
    }

    let capitalize = |w: &str| {
        let mut chars = w.chars();
        match chars.next() {
            Some(first) => {
                format!(
                    "{}{}",
                    first.to_ascii_uppercase(),
                    chars.as_str().to_ascii_lowercase()
                )
            }
            None => String::new(),
        }
    };

    let suggested = match matcher_name {
        "kebab-case" => words
            .iter()
            .map(|w| w.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("-"),
        "snake-case" | "snake_case" => words
            .iter()
            .map(|w| w.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("_"),
        "camel-case" | "camelCase" => words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                if i == 0 {
                    w.to_ascii_lowercase()
                } else {
                    capitalize(w)
                }
            })
            .collect::<String>(),
        "pascal-case" | "PascalCase" => words.iter().map(|w| capitalize(w)).collect::<String>(),
        "screaming-snake-case" | "SCREAMING_SNAKE_CASE" => words
            .iter()
            .map(|w| w.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join("_"),
        "flatcase" => words
            .iter()
            .map(|w| w.to_ascii_lowercase())
            .collect::<String>(),
        "dot-case" => words
            .iter()
            .map(|w| w.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("."),
        _ => return None,
    };

    if suggested == basename || matches_builtin_case(matcher_name, &suggested) != Some(true) {
        return None;
    }

    if !is_dir && !ext.is_empty() {
        Some(format!("{suggested}.{ext}"))
    } else {
        Some(suggested)
    }
}

fn split_identifier_words(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();

    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let split_before = !current.is_empty()
            && c.is_ascii_uppercase()
            && (chars[i - 1].is_ascii_lowercase()
                || chars[i - 1].is_ascii_digit()
                || (chars[i - 1].is_ascii_uppercase()
                    && chars.get(i + 1).is_some_and(char::is_ascii_lowercase)));
        if split_before {
            words.push(std::mem::take(&mut current));
        }
        current.push(c);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// A value produced while evaluating an expression.
///
/// The DSL is dynamically typed: functions check the variants they were
/// handed and report a type error rather than coercing.
#[derive(Debug, Clone)]
pub enum Value {
    /// Text — every built-in variable evaluates to one of these.
    String(String),
    /// A whole number, from a literal or from `count()`.
    Integer(i64),
    /// The result of a comparison, a matcher, or a whole rule.
    Boolean(bool),
    /// A compiled `/pattern/`, only ever an argument to `matches()`.
    Regex(Regex),
    /// The result of `siblings()`, `children()`, `find()`, `map()`, `filter()`.
    List(Vec<Value>),
}

impl Value {
    /// Human-readable type + value summary for runtime DSL diagnostics.
    pub(crate) fn describe(&self) -> String {
        match self {
            Value::String(s) => format!("string \"{s}\""),
            Value::Integer(i) => format!("integer {i}"),
            Value::Boolean(b) => format!("boolean {b}"),
            Value::Regex(r) => format!("regex /{}/", r.as_str()),
            Value::List(items) => format!("list ({} items)", items.len()),
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::String(s) => write!(f, "{s}"),
            Value::Integer(i) => write!(f, "{i}"),
            Value::Boolean(b) => write!(f, "{b}"),
            Value::Regex(r) => write!(f, "/{}/", r.as_str()),
            Value::List(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::String(a), Value::String(b)) => a == b,
            (Value::Integer(a), Value::Integer(b)) => a == b,
            (Value::Boolean(a), Value::Boolean(b)) => a == b,
            (Value::Regex(a), Value::Regex(b)) => a.as_str() == b.as_str(),
            (Value::List(a), Value::List(b)) => a == b,
            _ => false,
        }
    }
}

/// Cache of glob results shared across a lint run so the collection
/// functions (siblings/children/exists/find) don't re-read the same
/// directory for every file they are evaluated against.
pub type FsCache = RefCell<HashMap<String, Vec<PathBuf>>>;

/// Cache of compiled regexes shared across a lint run so a `/pattern/`
/// literal used in a rule is compiled once, not once per file evaluated
/// against that rule.
pub type RegexCache = RefCell<HashMap<String, Regex>>;

/// Cache of sorted directory entry names keyed by directory path, shared across
/// a lint run so single-level `siblings()`, `children()`, and `exists()` calls
/// read each directory once and match in memory.
pub(crate) type DirCache = RefCell<HashMap<PathBuf, Rc<[String]>>>;

/// Cache of compiled `glob::Pattern` values shared across a lint run so
/// `matches(s, "glob*")` and single-level glob filters compile each pattern once.
pub(crate) type GlobCache = RefCell<HashMap<String, Rc<Pattern>>>;

/// Everything an expression can see while it is being evaluated against one
/// file or directory.
pub struct EvaluationContext<'a> {
    /// The built-in variables (`NAME`, `EXT`, `PATH`, ...) keyed without the
    /// leading `$`.
    pub variables: HashMap<String, Value>,
    /// The path currently being checked; the anchor for `siblings()`,
    /// `children()` and `exists()`.
    pub path: &'a Path,
    /// Named expressions from `custom-matchers`, resolved when an
    /// [`Expression::Reference`] is evaluated.
    pub custom_matchers: &'a HashMap<String, Expression>,
    /// The value bound to `$item` inside `any()`, `all()`, `map()` and
    /// `filter()`; `None` outside a lambda.
    pub item_context: Option<Value>,
    /// Directory listings shared across the run, so a `siblings()` rule reads
    /// each directory once rather than once per file in it.
    pub fs_cache: Option<&'a FsCache>,
    /// Compiled regexes shared across the run, so a pattern is compiled once
    /// rather than once per file it is tested against.
    pub regex_cache: Option<&'a RegexCache>,
}

/// Convert `path` into a forward-slash string, borrowing with zero allocations
/// on Unix when `path` is valid UTF-8 and contains no backslashes.
pub(crate) fn path_to_forward_slashes(path: &Path) -> Cow<'_, str> {
    match path.to_str() {
        Some(s) => forward_slashes_cow(s),
        None => Cow::Owned(crate::util::forward_slashes(&path.display().to_string())),
    }
}

/// Directory nesting depth relative to the linted root:
/// root entries (`README.md`, `src`) have depth `0`, `src/main.rs` has depth `1`, etc.
pub(crate) fn compute_path_depth(rel_path: &Path) -> i64 {
    let normal_count = rel_path
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    i64::try_from(normal_count.saturating_sub(1)).unwrap_or(i64::MAX)
}

/// Borrowed variable lookup backing [`EvalContext`].
///
/// The lint hot loop uses [`EvalVars::File`] to avoid allocating a `HashMap`
/// (and owned `String` keys/values) for every file and every lambda iteration,
/// computing `$PATH`, `$PARENT`, and `$DEPTH` lazily only when a rule reads
/// them. External callers of [`evaluate`] pass [`EvalVars::Map`].
#[derive(Copy, Clone)]
pub(crate) enum EvalVars<'a> {
    File {
        name: &'a str,
        basename: &'a str,
        ext: &'a str,
        eval_path: &'a Path,
        rel_path: &'a Path,
    },
    Map(&'a HashMap<String, Value>),
}

/// Borrowed variable value returned by [`EvalVars::resolve`] so hot-path
/// string predicates avoid allocating `Value::String`.
pub(crate) enum VarRef<'a> {
    Str(Cow<'a, str>),
    Int(i64),
    Value(&'a Value),
}

impl<'a> VarRef<'a> {
    fn into_str(self) -> Option<Cow<'a, str>> {
        match self {
            Self::Str(s) => Some(s),
            Self::Value(Value::String(s)) => Some(Cow::Borrowed(s.as_str())),
            Self::Int(_) | Self::Value(_) => None,
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::Str(s) => Value::String(s.into_owned()),
            Self::Int(i) => Value::Integer(i),
            Self::Value(v) => v.clone(),
        }
    }
}

impl<'a> EvalVars<'a> {
    pub(crate) fn resolve(&self, name: &str) -> Option<VarRef<'a>> {
        match self {
            Self::File {
                name: file_name,
                basename,
                ext,
                eval_path,
                rel_path,
            } => match name {
                "NAME" => Some(VarRef::Str(Cow::Borrowed(*file_name))),
                "BASENAME" => Some(VarRef::Str(Cow::Borrowed(*basename))),
                "EXT" => Some(VarRef::Str(Cow::Borrowed(*ext))),
                "PATH" => Some(VarRef::Str(path_to_forward_slashes(eval_path))),
                "PARENT" => eval_path
                    .parent()
                    .map(|p| VarRef::Str(path_to_forward_slashes(p))),
                "DEPTH" => Some(VarRef::Int(compute_path_depth(rel_path))),
                _ => None,
            },
            Self::Map(map) => map.get(name).map(VarRef::Value),
        }
    }
}

/// The value bound to `$item` inside `any()`, `all()`, `map()`, and `filter()`.
///
/// Storing a borrowed `&str` for directory-entry iterations lets `any(siblings("*"), ...)`
/// short-circuit without allocating a `Vec<Value>` or cloning entry filenames.
#[derive(Copy, Clone)]
pub(crate) enum ItemContext<'a> {
    Value(&'a Value),
    Str(&'a str),
}

impl<'a> ItemContext<'a> {
    fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Value(Value::String(s)) => Some(s.as_str()),
            Self::Value(_) => None,
            Self::Str(s) => Some(s),
        }
    }

    pub(crate) fn to_value(self) -> Value {
        match self {
            Self::Value(v) => v.clone(),
            Self::Str(s) => Value::String(s.to_string()),
        }
    }
}

/// Zero-allocation crate-internal evaluation context.
///
/// Copying an `EvalContext` to bind `$item` inside `any()`/`all()`/`map()`/
/// `filter()` is a cheap stack copy rather than cloning a `HashMap`.
#[derive(Copy, Clone)]
pub(crate) struct EvalContext<'a> {
    pub vars: EvalVars<'a>,
    pub path: &'a Path,
    pub is_dir: Option<bool>,
    pub root_dir: Option<&'a Path>,
    pub custom_matchers: &'a HashMap<String, Expression>,
    pub item_context: Option<ItemContext<'a>>,
    pub fs_cache: Option<&'a FsCache>,
    pub dir_cache: Option<&'a DirCache>,
    pub regex_cache: Option<&'a RegexCache>,
    pub glob_cache: Option<&'a GlobCache>,
}

impl<'a> EvalContext<'a> {
    pub(crate) fn from_public(ctx: &'a EvaluationContext<'a>) -> Self {
        Self {
            vars: EvalVars::Map(&ctx.variables),
            path: ctx.path,
            is_dir: None,
            root_dir: None,
            custom_matchers: ctx.custom_matchers,
            item_context: ctx.item_context.as_ref().map(ItemContext::Value),
            fs_cache: ctx.fs_cache,
            dir_cache: None,
            regex_cache: ctx.regex_cache,
            glob_cache: None,
        }
    }

    pub(crate) fn path_is_dir(&self) -> bool {
        self.is_dir.unwrap_or_else(|| self.path.is_dir())
    }
}

/// Resolve an expression directly as a borrowed string when it is a string
/// literal or a string-valued variable (`$BASENAME`, `$NAME`, `$item`, ...),
/// avoiding `Value::String` heap allocations in hot-path predicates.
pub(crate) fn eval_borrowed_str<'a>(
    expr: &'a Expression,
    context: &'a EvalContext<'a>,
) -> Option<Cow<'a, str>> {
    match expr {
        Expression::StringLiteral(s) => Some(Cow::Borrowed(s.as_str())),
        Expression::Variable(name) => {
            if let Some(var) = context.vars.resolve(name) {
                return var.into_str();
            }
            if name == "item" {
                return context
                    .item_context
                    .and_then(ItemContext::as_str)
                    .map(Cow::Borrowed);
            }
            None
        }
        _ => None,
    }
}

/// Test `text` against a regex `pattern`, borrowing the compiled `Regex`
/// directly from `regex_cache` without cloning it on cache hits.
fn match_regex_cached(pattern: &str, text: &str, regex_cache: Option<&RegexCache>) -> Result<bool> {
    if let Some(cache) = regex_cache {
        if let Some(regex) = cache.borrow().get(pattern) {
            return Ok(regex.is_match(text));
        }
    }

    let regex = Regex::new(pattern).with_context(|| format!("Invalid regex pattern: {pattern}"))?;
    let matched = regex.is_match(text);

    if let Some(cache) = regex_cache {
        cache.borrow_mut().insert(pattern.to_string(), regex);
    }

    Ok(matched)
}

/// Evaluates a parsed rule or custom-matcher expression against `context`.
///
/// # Errors
///
/// Returns [`crate::Error::Dsl`] if the expression references an unknown
/// variable, matcher, or custom-matcher reference; calls a built-in
/// function with the wrong argument count or type; or otherwise fails to
/// evaluate to the expected type (e.g. a non-boolean operand to `&&`).
pub fn evaluate(
    expr: &Expression,
    context: &EvaluationContext,
) -> std::result::Result<Value, crate::Error> {
    let internal = EvalContext::from_public(context);
    evaluate_impl(expr, &internal).map_err(|e| crate::Error::Dsl(format!("{e:#}")))
}

/// Compare two integers or two strings with `predicate`, reporting the actual
/// operand types and values when types don't match.
fn compare_ordered(
    op_name: &str,
    left: &Value,
    right: &Value,
    predicate: fn(std::cmp::Ordering) -> bool,
) -> Result<Value> {
    match (left, right) {
        (Value::Integer(l), Value::Integer(r)) => Ok(Value::Boolean(predicate(l.cmp(r)))),
        (Value::String(l), Value::String(r)) => Ok(Value::Boolean(predicate(l.cmp(r)))),
        _ => Err(anyhow::anyhow!(
            "{op_name} operator requires integer or string operands, got {} and {}",
            left.describe(),
            right.describe()
        )),
    }
}

/// Zero-allocation fast paths for hot built-in function calls. Returns `None`
/// to fall through to general argument evaluation and dispatch.
fn try_eval_fast_call(
    name: &str,
    args: &[Expression],
    context: &EvalContext,
) -> Option<Result<Value>> {
    match (name, args) {
        // The collection functions take a lambda as their second argument.
        // It must NOT be evaluated eagerly: `$item` is only bound while
        // iterating, so the lambda is passed through as an expression.
        ("any" | "all" | "map" | "filter", [collection_expr, lambda_expr]) => {
            if let Expression::FunctionCall {
                name: fs_name,
                args: fs_args,
            } = collection_expr
            {
                if matches!(fs_name.as_str(), "siblings" | "children" | "find") {
                    return Some(functions::eval_fs_fast_op(
                        functions::FsFastOp::Lambda {
                            name,
                            body: lambda_expr,
                        },
                        fs_name,
                        fs_args,
                        context,
                    ));
                }
            }
            let collection = match evaluate_impl(collection_expr, context) {
                Ok(c) => c,
                Err(e) => return Some(Err(e)),
            };
            Some(functions::call_lambda_function_impl(
                name,
                &collection,
                lambda_expr,
                context,
            ))
        }
        ("matches", [text_expr, Expression::RegexLiteral(pattern)]) => {
            let text = eval_borrowed_str(text_expr, context)?;
            Some(match_regex_cached(pattern, &text, context.regex_cache).map(Value::Boolean))
        }
        ("matches", [text_expr, pat_expr]) => {
            let text = eval_borrowed_str(text_expr, context)?;
            let pat = eval_borrowed_str(pat_expr, context)?;
            Some(functions::match_glob_cached(&pat, &text, context.glob_cache).map(Value::Boolean))
        }
        ("startsWith" | "endsWith" | "contains", [haystack_expr, needle_expr]) => {
            let haystack = eval_borrowed_str(haystack_expr, context)?;
            let needle = eval_borrowed_str(needle_expr, context)?;
            let matched = match name {
                "startsWith" => haystack.starts_with(needle.as_ref()),
                "endsWith" => haystack.ends_with(needle.as_ref()),
                _ => haystack.contains(needle.as_ref()),
            };
            Some(Ok(Value::Boolean(matched)))
        }
        (
            "count",
            [Expression::FunctionCall {
                name: fs_name,
                args: fs_args,
            }],
        ) if matches!(fs_name.as_str(), "siblings" | "children" | "find") => Some(
            functions::eval_fs_fast_op(functions::FsFastOp::Count, fs_name, fs_args, context),
        ),
        ("count", [arg_expr]) => {
            let text = eval_borrowed_str(arg_expr, context)?;
            let count = i64::try_from(text.chars().count()).unwrap_or(i64::MAX);
            Some(Ok(Value::Integer(count)))
        }
        (
            "in",
            [needle_expr, Expression::FunctionCall {
                name: fs_name,
                args: fs_args,
            }],
        ) if matches!(fs_name.as_str(), "siblings" | "children" | "find") => {
            Some(functions::eval_fs_fast_op(
                functions::FsFastOp::Contains(needle_expr),
                fs_name,
                fs_args,
                context,
            ))
        }
        ("in", [needle_expr, Expression::ListLiteral(items)])
            if items
                .iter()
                .all(|item| matches!(item, Expression::StringLiteral(_))) =>
        {
            let needle = eval_borrowed_str(needle_expr, context)?;
            let found = items.iter().any(|item| {
                matches!(item, Expression::StringLiteral(s) if s.as_str() == needle.as_ref())
            });
            Some(Ok(Value::Boolean(found)))
        }
        _ => None,
    }
}

/// Implementation behind [`evaluate`]; kept separate (and anyhow-based)
/// because it recurses into itself and into `dsl::functions`, where the
/// surrounding `anyhow::Context` chaining is more convenient than
/// converting back and forth through [`crate::Error`] on every call.
pub(crate) fn evaluate_impl(expr: &Expression, context: &EvalContext) -> Result<Value> {
    match expr {
        Expression::Variable(name) => {
            if let Some(var) = context.vars.resolve(name) {
                Ok(var.into_value())
            } else if name == "item" {
                if let Some(item) = context.item_context {
                    Ok(item.to_value())
                } else {
                    Err(anyhow::anyhow!("Unknown variable: {name}"))
                }
            } else {
                Err(anyhow::anyhow!("Unknown variable: {name}"))
            }
        }

        Expression::StringLiteral(s) => Ok(Value::String(s.clone())),
        Expression::IntegerLiteral(i) => Ok(Value::Integer(*i)),
        Expression::BooleanLiteral(b) => Ok(Value::Boolean(*b)),

        Expression::RegexLiteral(pattern) => {
            // Regexes are compiled once per distinct pattern and reused for
            // every file evaluated against a rule, instead of recompiling
            // the same pattern on every single evaluation.
            if let Some(cache) = context.regex_cache {
                if let Some(regex) = cache.borrow().get(pattern) {
                    return Ok(Value::Regex(regex.clone()));
                }
            }

            let regex =
                Regex::new(pattern).with_context(|| format!("Invalid regex pattern: {pattern}"))?;

            if let Some(cache) = context.regex_cache {
                cache.borrow_mut().insert(pattern.clone(), regex.clone());
            }

            Ok(Value::Regex(regex))
        }

        Expression::ListLiteral(items) => {
            let mut values = Vec::new();

            for item in items {
                let value = evaluate_impl(item, context)?;
                values.push(value);
            }

            Ok(Value::List(values))
        }

        Expression::BinaryOp { op, left, right } => {
            // Zero-allocation fast path when both operands are borrowed strings
            // (e.g. `$EXT == "ts"`, `$BASENAME != "index"`).
            if !matches!(op, BinaryOperator::And | BinaryOperator::Or) {
                if let (Some(l), Some(r)) = (
                    eval_borrowed_str(left, context),
                    eval_borrowed_str(right, context),
                ) {
                    let cmp = l.as_ref().cmp(r.as_ref());
                    let matched = match op {
                        BinaryOperator::Equal => cmp.is_eq(),
                        BinaryOperator::NotEqual => cmp.is_ne(),
                        BinaryOperator::LessThan => cmp.is_lt(),
                        BinaryOperator::GreaterThan => cmp.is_gt(),
                        BinaryOperator::LessThanOrEqual => cmp.is_le(),
                        BinaryOperator::GreaterThanOrEqual => cmp.is_ge(),
                        BinaryOperator::And | BinaryOperator::Or => unreachable!(),
                    };
                    return Ok(Value::Boolean(matched));
                }
            }

            let left_value = evaluate_impl(left, context)?;

            // Short-circuit evaluation for logical operators
            match op {
                BinaryOperator::And => {
                    if let Value::Boolean(false) = left_value {
                        return Ok(Value::Boolean(false));
                    }
                }
                BinaryOperator::Or => {
                    if let Value::Boolean(true) = left_value {
                        return Ok(Value::Boolean(true));
                    }
                }
                _ => {}
            }

            let right_value = evaluate_impl(right, context)?;

            match op {
                BinaryOperator::And => match (left_value, right_value) {
                    (Value::Boolean(l), Value::Boolean(r)) => Ok(Value::Boolean(l && r)),
                    (l, r) => Err(anyhow::anyhow!(
                        "AND operator requires boolean operands, got {} and {}",
                        l.describe(),
                        r.describe()
                    )),
                },
                BinaryOperator::Or => match (left_value, right_value) {
                    (Value::Boolean(l), Value::Boolean(r)) => Ok(Value::Boolean(l || r)),
                    (l, r) => Err(anyhow::anyhow!(
                        "OR operator requires boolean operands, got {} and {}",
                        l.describe(),
                        r.describe()
                    )),
                },
                BinaryOperator::Equal => Ok(Value::Boolean(left_value == right_value)),
                BinaryOperator::NotEqual => Ok(Value::Boolean(left_value != right_value)),
                BinaryOperator::LessThan => compare_ordered(
                    "Less than",
                    &left_value,
                    &right_value,
                    std::cmp::Ordering::is_lt,
                ),
                BinaryOperator::GreaterThan => compare_ordered(
                    "Greater than",
                    &left_value,
                    &right_value,
                    std::cmp::Ordering::is_gt,
                ),
                BinaryOperator::LessThanOrEqual => compare_ordered(
                    "Less than or equal",
                    &left_value,
                    &right_value,
                    std::cmp::Ordering::is_le,
                ),
                BinaryOperator::GreaterThanOrEqual => compare_ordered(
                    "Greater than or equal",
                    &left_value,
                    &right_value,
                    std::cmp::Ordering::is_ge,
                ),
            }
        }

        Expression::UnaryOp { op, expr } => {
            let value = evaluate_impl(expr, context)?;

            match op {
                UnaryOperator::Not => match value {
                    Value::Boolean(b) => Ok(Value::Boolean(!b)),
                    other => Err(anyhow::anyhow!(
                        "NOT operator requires a boolean operand, got {}",
                        other.describe()
                    )),
                },
                UnaryOperator::Minus => match value {
                    Value::Integer(i) => Ok(Value::Integer(-i)),
                    other => Err(anyhow::anyhow!(
                        "Minus operator requires an integer operand, got {}",
                        other.describe()
                    )),
                },
            }
        }

        Expression::FunctionCall { name, args } => {
            if let Some(fast) = try_eval_fast_call(name, args, context) {
                return fast;
            }

            // Stack-allocate arguments for the common 0-3 arg functions so
            // calling a built-in never heap-allocates a Vec<Value>.
            match args.as_slice() {
                [] => functions::call_function_impl(name, &[], context),
                [a] => {
                    let v0 = evaluate_impl(a, context)?;
                    functions::call_function_impl(name, &[v0], context)
                }
                [a, b] => {
                    let v0 = evaluate_impl(a, context)?;
                    let v1 = evaluate_impl(b, context)?;
                    functions::call_function_impl(name, &[v0, v1], context)
                }
                [a, b, c] => {
                    let v0 = evaluate_impl(a, context)?;
                    let v1 = evaluate_impl(b, context)?;
                    let v2 = evaluate_impl(c, context)?;
                    functions::call_function_impl(name, &[v0, v1, v2], context)
                }
                _ => {
                    let mut arg_values = Vec::with_capacity(args.len());
                    for arg in args {
                        arg_values.push(evaluate_impl(arg, context)?);
                    }
                    functions::call_function_impl(name, &arg_values, context)
                }
            }
        }

        Expression::Reference(name) => {
            if let Some(expr) = context.custom_matchers.get(name) {
                return evaluate_impl(expr, context);
            }
            if let Some(basename) = context.vars.resolve("BASENAME").and_then(VarRef::into_str) {
                if let Some(matched) = matches_builtin_case(name, &basename) {
                    return Ok(Value::Boolean(matched));
                }
            }
            if let Some(expr) = builtin_matcher(name) {
                evaluate_impl(expr, context)
            } else {
                Err(anyhow::anyhow!("Unknown reference: {name}"))
            }
        }

        Expression::StringTemplate(parts) => {
            let mut result = String::new();

            for part in parts {
                match part {
                    StringTemplatePart::Literal(s) => {
                        result.push_str(s);
                    }
                    StringTemplatePart::Expression(expr) => {
                        let value = evaluate_impl(expr, context)?;
                        let _ = write!(result, "{value}");
                    }
                }
            }

            Ok(Value::String(result))
        }

        Expression::Index { expr, index } => {
            let expr_value = evaluate_impl(expr, context)?;
            let index_value = evaluate_impl(index, context)?;

            match (&expr_value, &index_value) {
                (Value::List(items), Value::Integer(i)) => {
                    // try_from rejects negatives outright, so a negative
                    // index can never wrap into a huge usize and index past
                    // the end of the list
                    match usize::try_from(*i).ok().and_then(|idx| items.get(idx)) {
                        Some(item) => Ok(item.clone()),
                        None => Err(anyhow::anyhow!(
                            "Index out of bounds: {i} for list of length {}",
                            items.len()
                        )),
                    }
                }
                (Value::String(s), Value::Integer(i)) => {
                    match usize::try_from(*i).ok().and_then(|idx| s.chars().nth(idx)) {
                        Some(c) => Ok(Value::String(c.to_string())),
                        None => Err(anyhow::anyhow!(
                            "Index out of bounds: {i} for string of length {}",
                            s.chars().count()
                        )),
                    }
                }
                _ => Err(anyhow::anyhow!(
                    "Cannot index into {expr_value:?} with {index_value:?}"
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsl::ast::Expression;
    use std::path::Path;

    /// Regression test: a `/pattern/` regex literal evaluated repeatedly
    /// (as happens once per file linted with the same rule) must compile
    /// the pattern once and reuse it from `regex_cache`, not recompile it
    /// on every call.
    #[test]
    fn test_regex_literal_uses_and_populates_cache() {
        let path = Path::new("/tmp/test.js");
        let custom_matchers = HashMap::new();
        let regex_cache: RegexCache = RegexCache::default();

        let context = EvaluationContext {
            variables: HashMap::new(),
            path,
            custom_matchers: &custom_matchers,
            item_context: None,
            fs_cache: None,
            regex_cache: Some(&regex_cache),
        };

        let expr = Expression::RegexLiteral("^test-[0-9]+$".to_string());

        // Cache starts empty
        assert_eq!(regex_cache.borrow().len(), 0);

        let first = evaluate(&expr, &context).unwrap();
        assert!(matches!(first, Value::Regex(_)));
        assert_eq!(regex_cache.borrow().len(), 1);

        // Evaluating the same pattern again must reuse the cached entry
        // rather than inserting a second one.
        let second = evaluate(&expr, &context).unwrap();
        assert!(matches!(second, Value::Regex(_)));
        assert_eq!(regex_cache.borrow().len(), 1);
    }

    /// Every pure-ASCII built-in case validator must agree 100% with the
    /// canonical regex in `BUILTIN_MATCHER_DEFS` across normal and edge inputs.
    #[test]
    fn test_matches_builtin_case_parity_with_regex_defs() {
        let samples = [
            "",
            "a",
            "A",
            "0",
            "foo",
            "FOO",
            "foo-bar",
            "foo-bar-2",
            "-foo",
            "foo-",
            "foo--bar",
            "foo_bar",
            "foo_bar_2",
            "_foo",
            "foo_",
            "foo__bar",
            "FOO_BAR",
            "FOO_BAR_2",
            "FOO__BAR",
            "fooBar",
            "fooBar2",
            "FooBar",
            "FooBar2",
            "flat123",
            "foo.bar",
            "foo.bar.2",
            ".foo",
            "foo.",
            "foo..bar",
            "café",
            "foo bar",
        ];

        for &(name, pattern) in BUILTIN_MATCHER_DEFS {
            let re = Regex::new(pattern).unwrap();
            for sample in samples {
                assert_eq!(
                    matches_builtin_case(name, sample),
                    Some(re.is_match(sample)),
                    "mismatch for matcher '{name}' on sample {sample:?}"
                );
            }
        }
        assert_eq!(matches_builtin_case("unknown-matcher", "foo"), None);
    }

    #[test]
    fn test_count_fast_path_counts_unicode_chars_not_bytes() {
        let path = Path::new("/tmp/café.js");
        let custom_matchers = HashMap::new();
        let mut variables = HashMap::new();
        variables.insert("BASENAME".to_string(), Value::String("café".to_string()));
        let context = EvaluationContext {
            variables,
            path,
            custom_matchers: &custom_matchers,
            item_context: None,
            fs_cache: None,
            regex_cache: None,
        };

        let literal_call = Expression::FunctionCall {
            name: "count".to_string(),
            args: vec![Expression::StringLiteral("café".to_string())],
        };
        assert_eq!(
            evaluate(&literal_call, &context).unwrap(),
            Value::Integer(4)
        );

        let var_call = Expression::FunctionCall {
            name: "count".to_string(),
            args: vec![Expression::Variable("BASENAME".to_string())],
        };
        assert_eq!(evaluate(&var_call, &context).unwrap(), Value::Integer(4));
    }
}
