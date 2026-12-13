use anyhow::{Context as ErrorContext, Result};
use glob::Pattern;
use regex::Regex;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::dsl::ast::{BinaryOperator, Expression, StringTemplatePart, UnaryOperator};
use crate::dsl::functions;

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

    let (_, pattern) = BUILTIN_MATCHER_DEFS
        .iter()
        .find(|(name, _)| *name == matcher_name)?;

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

    if suggested == basename || !Regex::new(pattern).is_ok_and(|re| re.is_match(&suggested)) {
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
pub(crate) type GlobCache = RefCell<HashMap<String, Pattern>>;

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

/// Borrowed variable lookup backing [`EvalContext`].
///
/// The lint hot loop uses [`EvalVars::File`] to avoid allocating a `HashMap`
/// (and five owned `String` keys/values) for every file and every lambda
/// iteration, while external callers of [`evaluate`] pass [`EvalVars::Map`].
#[derive(Copy, Clone)]
pub(crate) enum EvalVars<'a> {
    File {
        name: &'a str,
        path: &'a str,
        parent: Option<&'a str>,
        ext: &'a str,
        basename: &'a str,
        depth: i64,
    },
    Map(&'a HashMap<String, Value>),
}

impl EvalVars<'_> {
    fn get(&self, name: &str) -> Option<Value> {
        match self {
            Self::File {
                name: file_name,
                path,
                parent,
                ext,
                basename,
                depth,
            } => match name {
                "NAME" => Some(Value::String((*file_name).to_string())),
                "PATH" => Some(Value::String((*path).to_string())),
                "PARENT" => parent.map(|p| Value::String(p.to_string())),
                "EXT" => Some(Value::String((*ext).to_string())),
                "BASENAME" => Some(Value::String((*basename).to_string())),
                "DEPTH" => Some(Value::Integer(*depth)),
                _ => None,
            },
            Self::Map(map) => map.get(name).cloned(),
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
    pub item_context: Option<&'a Value>,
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
            item_context: ctx.item_context.as_ref(),
            fs_cache: ctx.fs_cache,
            dir_cache: None,
            regex_cache: ctx.regex_cache,
            glob_cache: None,
        }
    }

    pub(crate) fn with_item(self, item: &'a Value) -> Self {
        Self {
            item_context: Some(item),
            ..self
        }
    }

    pub(crate) fn path_is_dir(&self) -> bool {
        self.is_dir.unwrap_or_else(|| self.path.is_dir())
    }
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

/// Implementation behind [`evaluate`]; kept separate (and anyhow-based)
/// because it recurses into itself and into `dsl::functions`, where the
/// surrounding `anyhow::Context` chaining is more convenient than
/// converting back and forth through [`crate::Error`] on every call.
pub(crate) fn evaluate_impl(expr: &Expression, context: &EvalContext) -> Result<Value> {
    match expr {
        Expression::Variable(name) => {
            if let Some(value) = context.vars.get(name) {
                Ok(value)
            } else if name == "item" {
                if let Some(item) = context.item_context {
                    Ok(item.clone())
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
            // The collection functions take a lambda as their second argument.
            // It must NOT be evaluated eagerly: `$item` is only bound while
            // iterating, so the lambda is passed through as an expression.
            if matches!(name.as_str(), "any" | "all" | "map" | "filter") && args.len() == 2 {
                let collection = evaluate_impl(&args[0], context)?;
                return functions::call_lambda_function_impl(name, &collection, &args[1], context);
            }

            let mut arg_values = Vec::new();

            for arg in args {
                let value = evaluate_impl(arg, context)?;
                arg_values.push(value);
            }

            functions::call_function_impl(name, &arg_values, context)
        }

        Expression::Reference(name) => {
            if let Some(expr) = context
                .custom_matchers
                .get(name)
                .or_else(|| builtin_matcher(name))
            {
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
}
