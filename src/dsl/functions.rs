use anyhow::{Context, Result};
use glob::Pattern;
use std::borrow::Cow;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::dsl::ast::Expression;
use crate::dsl::evaluator::{
    eval_borrowed_str, evaluate_impl, DirCache, EvalContext, EvaluationContext, GlobCache,
    ItemContext, Value,
};
use crate::dsl::parser::parse_expression_impl;
use crate::util::forward_slashes_cow;

fn run_lambda(
    name: &str,
    lambda: &Expression,
    context: &EvalContext,
    drive: impl FnOnce(&mut dyn FnMut(ItemContext<'_>) -> Result<ControlFlow<()>>) -> Result<()>,
) -> Result<Value> {
    // Legacy form: the lambda written as a quoted string ('endsWith($item, ..)')
    // is parsed as an expression rather than treated as a literal.
    let parsed;
    let lambda = if let Expression::StringLiteral(s) = lambda {
        parsed = parse_expression_impl(s).context(format!("Failed to parse expression: {s}"))?;
        &parsed
    } else {
        lambda
    };

    match name {
        // Both stop at the first item that settles the answer, so a lambda
        // that would error on a later item never runs. A non-boolean result
        // decides nothing and the search continues.
        "any" | "all" => {
            let decisive = name == "any";
            let mut decided = None;
            drive(&mut |item| {
                let item_ctx = EvalContext {
                    item_context: Some(item),
                    ..*context
                };
                if matches!(evaluate_impl(lambda, &item_ctx)?, Value::Boolean(b) if b == decisive) {
                    decided = Some(decisive);
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(()))
            })?;
            Ok(Value::Boolean(decided.unwrap_or(!decisive)))
        }
        // map keeps what the lambda returned; filter keeps the item the
        // lambda approved of.
        "map" | "filter" => {
            let keep_result = name == "map";
            let mut result = Vec::new();
            drive(&mut |item| {
                let item_ctx = EvalContext {
                    item_context: Some(item),
                    ..*context
                };
                let value = evaluate_impl(lambda, &item_ctx)?;
                if keep_result {
                    result.push(value);
                } else if matches!(value, Value::Boolean(true)) {
                    result.push(item.to_value());
                }
                Ok(ControlFlow::Continue(()))
            })?;
            Ok(Value::List(result))
        }
        _ => Err(anyhow::anyhow!("Unknown lambda function: {name}")),
    }
}

/// Applies a collection function (any/all/map/filter), whose lambda argument
/// arrives unevaluated so `$item` can be bound per element.
///
/// anyhow-based and crate-internal because it is mutually recursive with
/// `dsl::evaluator`, where `anyhow::Context` chaining is more convenient than
/// converting through [`crate::Error`] on every call.
pub(crate) fn call_lambda_function_impl(
    name: &str,
    collection: &Value,
    lambda: &Expression,
    context: &EvalContext,
) -> Result<Value> {
    let Value::List(list) = collection else {
        return Err(anyhow::anyhow!("{name}() first argument must be a list"));
    };
    run_lambda(name, lambda, context, |visit| {
        for item in list {
            if visit(ItemContext::Value(item))?.is_break() {
                break;
            }
        }
        Ok(())
    })
}

/// Direct evaluation operations on `siblings()`/`children()`/`find()` that avoid
/// cloning every directory entry into an intermediate `Vec<Value>`.
#[derive(Copy, Clone)]
pub(crate) enum FsFastOp<'a> {
    Count,
    Contains(&'a Expression),
    Lambda { name: &'a str, body: &'a Expression },
}

/// Evaluate `count(...)`, `in(needle, ...)`, or `any`/`all`/`map`/`filter`
/// directly against a `siblings()`/`children()`/`find()` call without allocating
/// an intermediate `Vec<Value>`.
pub(crate) fn eval_fs_fast_op(
    op: FsFastOp<'_>,
    fs_name: &str,
    fs_args: &[Expression],
    context: &EvalContext,
) -> Result<Value> {
    match op {
        FsFastOp::Count => {
            let count = FsMatch::resolve_call_expr(fs_name, fs_args, context)?.count_names();
            Ok(Value::Integer(i64::try_from(count).unwrap_or(i64::MAX)))
        }
        FsFastOp::Contains(needle_expr) => {
            let needle = if let Some(s) = eval_borrowed_str(needle_expr, context) {
                Some(s)
            } else {
                match evaluate_impl(needle_expr, context)? {
                    Value::String(s) => Some(Cow::Owned(s)),
                    _ => None,
                }
            };
            let fs_match = FsMatch::resolve_call_expr(fs_name, fs_args, context)?;
            Ok(Value::Boolean(
                needle.is_some_and(|n| fs_match.contains_name(&n)),
            ))
        }
        FsFastOp::Lambda { name, body } => {
            let fs_match = FsMatch::resolve_call_expr(fs_name, fs_args, context)?;
            run_lambda(name, body, context, |visit| {
                fs_match.for_each_name(|item_name| visit(ItemContext::Str(item_name)))
            })
        }
    }
}

/// Compile a glob pattern, reusing the per-run cache when available so
/// `matches(s, "glob*")` and directory-entry filters don't recompile on every file.
fn compile_glob(pattern: &str, cache: Option<&GlobCache>) -> Result<Rc<Pattern>> {
    if let Some(cache) = cache {
        if let Some(compiled) = cache.borrow().get(pattern) {
            return Ok(Rc::clone(compiled));
        }
    }

    let compiled =
        Rc::new(Pattern::new(pattern).map_err(|e| anyhow::anyhow!("Invalid glob pattern: {e}"))?);

    if let Some(cache) = cache {
        cache
            .borrow_mut()
            .insert(pattern.to_string(), Rc::clone(&compiled));
    }

    Ok(compiled)
}

/// Test `text` against a glob `pattern`, borrowing the cached `Pattern` on hits.
pub(crate) fn match_glob_cached(
    pattern: &str,
    text: &str,
    cache: Option<&GlobCache>,
) -> Result<bool> {
    if let Some(cache) = cache {
        if let Some(compiled) = cache.borrow().get(pattern) {
            return Ok(compiled.matches(text));
        }
    }
    let compiled = compile_glob(pattern, cache)?;
    Ok(compiled.matches(text))
}

/// True when `pattern` matches direct entries of a single directory (no path
/// separators, no recursive `**`, and not `.`/`..`).
fn is_single_level_pattern(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern.contains(['/', '\\'])
        && !pattern.contains("**")
        && pattern != "."
        && pattern != ".."
}

/// Read and sort a directory's immediate UTF-8 entry names once per directory.
fn read_dir_entries(dir: &Path, cache: Option<&DirCache>) -> Rc<[String]> {
    if let Some(cache) = cache {
        if let Some(entries) = cache.borrow().get(dir) {
            return Rc::clone(entries);
        }
    }

    let mut names = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(dir) {
        for entry in read_dir.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
    }
    names.sort_unstable();
    let entries: Rc<[String]> = Rc::from(names);

    if let Some(cache) = cache {
        cache
            .borrow_mut()
            .insert(dir.to_path_buf(), Rc::clone(&entries));
    }

    entries
}

/// Build an escaped glob pattern for `base/pattern` so glob metacharacters in
/// ancestor directory names (such as Next.js `[id]` routes) are treated as
/// literal path segments rather than character classes.
fn build_escaped_glob(base: &Path, pattern: &str) -> String {
    let base_display = base.display().to_string();
    let base_slashed = forward_slashes_cow(&base_display);
    let pat_slashed = forward_slashes_cow(pattern);
    format!("{}/{}", Pattern::escape(&base_slashed), pat_slashed)
}

/// Run a glob, using the run-wide cache when one is available so repeated
/// lookups of the same pattern don't re-read the filesystem.
fn glob_paths(pattern: &str, context: &EvalContext) -> Result<Vec<PathBuf>> {
    if let Some(cache) = context.fs_cache {
        if let Some(paths) = cache.borrow().get(pattern) {
            return Ok(paths.clone());
        }
    }

    let paths: Vec<PathBuf> = glob::glob(pattern)
        .map_err(|e| anyhow::anyhow!("Invalid glob pattern: {e}"))?
        .flatten()
        .collect();

    if let Some(cache) = context.fs_cache {
        cache
            .borrow_mut()
            .insert(pattern.to_string(), paths.clone());
    }

    Ok(paths)
}

/// Resolved result of a filesystem pattern lookup, shared between list-producing
/// (`siblings`/`children`/`find`) and count-only (`exists`) built-ins.
enum FsMatch {
    ExactFound(String),
    ExactMissing,
    AllEntries(Rc<[String]>),
    SingleGlob {
        entries: Rc<[String]>,
        pattern: Rc<Pattern>,
    },
    MultiGlob(Vec<PathBuf>),
}

/// Resolve `pattern` under `base`. Single-level patterns read `base` once via
/// `DirCache` (immune to glob metacharacters like `[id]` in `base` and avoiding
/// per-file `glob::glob` syscalls).
fn resolve_fs_match(base: &Path, pattern: &str, context: &EvalContext) -> Result<FsMatch> {
    if is_single_level_pattern(pattern) {
        let entries = read_dir_entries(base, context.dir_cache);
        if pattern == "*" {
            return Ok(FsMatch::AllEntries(entries));
        }
        if !pattern.contains(['*', '?', '[']) {
            return if entries
                .binary_search_by(|s| s.as_str().cmp(pattern))
                .is_ok()
            {
                Ok(FsMatch::ExactFound(pattern.to_string()))
            } else {
                Ok(FsMatch::ExactMissing)
            };
        }
        let compiled = compile_glob(pattern, context.glob_cache)?;
        return Ok(FsMatch::SingleGlob {
            entries,
            pattern: compiled,
        });
    }

    let glob_pattern = build_escaped_glob(base, pattern);
    Ok(FsMatch::MultiGlob(glob_paths(&glob_pattern, context)?))
}

impl FsMatch {
    fn resolve_call_expr(name: &str, args: &[Expression], context: &EvalContext) -> Result<Self> {
        let (base, pattern) = match name {
            "siblings" => {
                if args.len() != 1 {
                    return Err(anyhow::anyhow!("siblings() requires 1 argument"));
                }
                (
                    Cow::Borrowed(parent_dir(context.path)),
                    eval_str_expr(
                        &args[0],
                        context,
                        "siblings() argument must be a string pattern",
                    )?,
                )
            }
            "children" => {
                if args.len() != 1 {
                    return Err(anyhow::anyhow!("children() requires 1 argument"));
                }
                let pat = eval_str_expr(
                    &args[0],
                    context,
                    "children() argument must be a string pattern",
                )?;
                if !context.path_is_dir() {
                    return Ok(Self::ExactMissing);
                }
                (Cow::Borrowed(context.path), pat)
            }
            _ => {
                if args.len() != 2 {
                    return Err(anyhow::anyhow!("find() requires 2 arguments"));
                }
                let raw_dir = eval_str_expr(
                    &args[0],
                    context,
                    "find() first argument must be a directory path",
                )?;
                let pat = eval_str_expr(
                    &args[1],
                    context,
                    "find() second argument must be a string pattern",
                )?;
                (
                    Cow::Owned(resolve_find_dir(&raw_dir, context).into_owned()),
                    pat,
                )
            }
        };
        resolve_fs_match(&base, &pattern, context)
    }

    fn for_each_name(&self, mut visit: impl FnMut(&str) -> Result<ControlFlow<()>>) -> Result<()> {
        match self {
            Self::ExactFound(name) => {
                let _ = visit(name)?;
            }
            Self::ExactMissing => {}
            Self::AllEntries(entries) => {
                for name in entries.iter() {
                    if visit(name)?.is_break() {
                        break;
                    }
                }
            }
            Self::SingleGlob { entries, pattern } => {
                for name in entries.iter() {
                    if pattern.matches(name) && visit(name)?.is_break() {
                        break;
                    }
                }
            }
            Self::MultiGlob(paths) => {
                for name in paths
                    .iter()
                    .filter_map(|path| path.file_name())
                    .filter_map(|name| name.to_str())
                {
                    if visit(name)?.is_break() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn count_names(&self) -> usize {
        match self {
            Self::ExactFound(_) => 1,
            Self::ExactMissing => 0,
            Self::AllEntries(entries) => entries.len(),
            Self::SingleGlob { entries, pattern } => {
                entries.iter().filter(|name| pattern.matches(name)).count()
            }
            Self::MultiGlob(paths) => paths
                .iter()
                .filter(|path| path.file_name().and_then(|n| n.to_str()).is_some())
                .count(),
        }
    }

    fn contains_name(&self, needle: &str) -> bool {
        match self {
            Self::ExactFound(name) => name == needle,
            Self::ExactMissing => false,
            Self::AllEntries(entries) => {
                entries.binary_search_by(|s| s.as_str().cmp(needle)).is_ok()
            }
            Self::SingleGlob { entries, pattern } => {
                pattern.matches(needle)
                    && entries.binary_search_by(|s| s.as_str().cmp(needle)).is_ok()
            }
            Self::MultiGlob(paths) => paths
                .iter()
                .filter_map(|path| path.file_name())
                .filter_map(|name| name.to_str())
                .any(|name| name == needle),
        }
    }
}

fn eval_str_expr<'a>(
    expr: &'a Expression,
    context: &'a EvalContext<'a>,
    message: &str,
) -> Result<Cow<'a, str>> {
    if let Some(borrowed) = eval_borrowed_str(expr, context) {
        return Ok(borrowed);
    }
    match evaluate_impl(expr, context)? {
        Value::String(s) => Ok(Cow::Owned(s)),
        _ => Err(anyhow::anyhow!("{message}")),
    }
}

fn resolve_find_dir<'a>(raw_dir: &'a str, context: &EvalContext) -> Cow<'a, Path> {
    let dir_path = Path::new(raw_dir);
    match context.root_dir {
        Some(root) if dir_path.is_relative() => Cow::Owned(root.join(dir_path)),
        _ => Cow::Borrowed(dir_path),
    }
}

/// Resolve the directory containing `path`, falling back to `.` when `path` is
/// a bare filename (where `Path::parent()` returns `Some("")`, not `None`).
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Flatten an internal anyhow error into the crate's public error type, which
/// is all the two public entry points do beyond delegating.
fn into_dsl_error(result: Result<Value>) -> std::result::Result<Value, crate::Error> {
    result.map_err(|e| crate::Error::Dsl(format!("{e:#}")))
}

/// Every built-in checks its own arity first, with the same message shape.
fn expect_args(name: &str, args: &[Value], count: usize) -> Result<()> {
    if args.len() == count {
        return Ok(());
    }

    Err(anyhow::anyhow!(
        "{name}() requires {count} argument{}",
        if count == 1 { "" } else { "s" }
    ))
}

/// Read a string argument, or fail with the caller's own wording — the
/// messages name the specific argument ("`find()` first argument must be a
/// directory path"), so they can't be generated from the function name.
fn string_arg<'a>(args: &'a [Value], index: usize, message: &str) -> Result<&'a str> {
    match &args[index] {
        Value::String(s) => Ok(s),
        _ => Err(anyhow::anyhow!("{message}")),
    }
}

/// Every two-argument built-in has the same skeleton — check the arity, match
/// the argument types, apply the operation — and differs only in the middle
/// step. `apply` returns `None` when the arguments are the wrong types (the
/// caller's `type_error` is reported), or `Some(Err(..))` when the operation
/// itself fails and has something more specific to say.
fn binary_function(
    name: &str,
    args: &[Value],
    type_error: &str,
    apply: impl Fn(&Value, &Value) -> Option<Result<Value>>,
) -> Result<Value> {
    expect_args(name, args, 2)?;

    apply(&args[0], &args[1]).unwrap_or_else(|| Err(anyhow::anyhow!("{type_error}")))
}

/// Dispatches a built-in function call (`matches`, `exists`, `count`, ...)
/// by name.
///
/// # Errors
///
/// Returns [`crate::Error::Dsl`] if `name` is not a recognized function, or
/// if `args` has the wrong count or type for it.
pub fn call_function(
    name: &str,
    args: &[Value],
    context: &EvaluationContext,
) -> std::result::Result<Value, crate::Error> {
    let internal = EvalContext::from_public(context);
    into_dsl_error(call_function_impl(name, args, &internal))
}

/// Implementation behind [`call_function`]; kept separate (and
/// anyhow-based) because it's mutually recursive with `dsl::evaluator`,
/// where the surrounding `anyhow::Context` chaining is more convenient than
/// converting back and forth through [`crate::Error`] on every call.
pub(crate) fn call_function_impl(
    name: &str,
    args: &[Value],
    context: &EvalContext,
) -> Result<Value> {
    match name {
        "matches" => binary_function(
            name,
            args,
            "matches() requires string and regex/string arguments",
            |value, pattern| match (value, pattern) {
                (Value::String(s), Value::Regex(re)) => Some(Ok(Value::Boolean(re.is_match(s)))),
                // A string pattern is treated as a glob
                (Value::String(s), Value::String(pattern)) => Some(
                    compile_glob(pattern, context.glob_cache)
                        .map(|glob| Value::Boolean(glob.matches(s))),
                ),
                _ => None,
            },
        ),
        "in" => binary_function(
            name,
            args,
            "in() second argument must be a list",
            |needle, haystack| match haystack {
                Value::List(items) => Some(Ok(Value::Boolean(items.contains(needle)))),
                _ => None,
            },
        ),
        "without" => binary_function(
            name,
            args,
            "without() requires string arguments",
            |value, suffix| match (value, suffix) {
                (Value::String(s), Value::String(suffix)) => Some(Ok(Value::String(
                    s.strip_suffix(suffix).unwrap_or(s).to_string(),
                ))),
                _ => None,
            },
        ),
        "withoutPrefix" => binary_function(
            name,
            args,
            "withoutPrefix() requires string arguments",
            |value, prefix| match (value, prefix) {
                (Value::String(s), Value::String(prefix)) => Some(Ok(Value::String(
                    s.strip_prefix(prefix).unwrap_or(s).to_string(),
                ))),
                _ => None,
            },
        ),
        "replace" => {
            expect_args(name, args, 3)?;
            let haystack = string_arg(args, 0, "replace() requires three string arguments")?;
            let from = string_arg(args, 1, "replace() requires three string arguments")?;
            let to = string_arg(args, 2, "replace() requires three string arguments")?;
            Ok(Value::String(haystack.replace(from, to)))
        }
        "contains" => contains_function(args),
        "startsWith" => binary_function(
            name,
            args,
            "startsWith() requires string arguments",
            |value, affix| match (value, affix) {
                (Value::String(s), Value::String(affix)) => {
                    Some(Ok(Value::Boolean(s.starts_with(affix))))
                }
                _ => None,
            },
        ),
        "endsWith" => binary_function(
            name,
            args,
            "endsWith() requires string arguments",
            |value, affix| match (value, affix) {
                (Value::String(s), Value::String(affix)) => {
                    Some(Ok(Value::Boolean(s.ends_with(affix))))
                }
                _ => None,
            },
        ),
        "lower" | "upper" => {
            expect_args(name, args, 1)?;
            let s = string_arg(args, 0, &format!("{name}() argument must be a string"))?;
            let transformed = if name == "lower" {
                s.to_lowercase()
            } else {
                s.to_uppercase()
            };
            Ok(Value::String(transformed))
        }
        "exists" => exists_function(args, context),
        // siblings/children/find differ only in the directory they glob from
        "siblings" | "children" | "find" => {
            let (base, pattern) = match name {
                "siblings" => {
                    expect_args(name, args, 1)?;
                    (
                        Cow::Borrowed(parent_dir(context.path)),
                        string_arg(args, 0, "siblings() argument must be a string pattern")?,
                    )
                }
                "children" => {
                    expect_args(name, args, 1)?;
                    let pattern =
                        string_arg(args, 0, "children() argument must be a string pattern")?;

                    // A file has no children; only directories can match
                    if !context.path_is_dir() {
                        return Ok(Value::List(Vec::new()));
                    }
                    (Cow::Borrowed(context.path), pattern)
                }
                _ => {
                    expect_args(name, args, 2)?;
                    let raw_dir =
                        string_arg(args, 0, "find() first argument must be a directory path")?;
                    (
                        resolve_find_dir(raw_dir, context),
                        string_arg(args, 1, "find() second argument must be a string pattern")?,
                    )
                }
            };

            let fs_match = resolve_fs_match(&base, pattern, context)?;
            let mut values = Vec::new();
            fs_match.for_each_name(|item_name| {
                values.push(Value::String(item_name.to_string()));
                Ok(ControlFlow::Continue(()))
            })?;
            Ok(Value::List(values))
        }
        "any" | "all" | "map" | "filter" => string_lambda_function(name, args, context),
        "count" => count_function(args),
        _ => Err(anyhow::anyhow!("Unknown function: {name}")),
    }
}

/// Read one of `exists()`'s optional min/max bounds, falling back to
/// `default` when the argument was omitted. `position` names the argument in
/// the error ("second", "third").
fn bound_arg(args: &[Value], index: usize, position: &str, default: usize) -> Result<usize> {
    let Some(value) = args.get(index) else {
        return Ok(default);
    };

    match value {
        Value::Integer(i) => usize::try_from(*i)
            .map_err(|_| anyhow::anyhow!("exists() min/max must be non-negative")),
        _ => Err(anyhow::anyhow!(
            "exists() {position} argument must be an integer"
        )),
    }
}

fn exists_function(args: &[Value], context: &EvalContext) -> Result<Value> {
    if args.is_empty() || args.len() > 3 {
        return Err(anyhow::anyhow!("exists() requires 1-3 arguments"));
    }

    let pattern = string_arg(args, 0, "exists() first argument must be a string pattern")?;

    // At least one match required by default, with no upper limit
    let min = bound_arg(args, 1, "second", 1)?;
    let max = bound_arg(args, 2, "third", usize::MAX)?;

    // Get parent directory
    let parent = if context.path_is_dir() {
        context.path
    } else {
        parent_dir(context.path)
    };

    let count = match resolve_fs_match(parent, pattern, context)? {
        FsMatch::ExactFound(_) => 1,
        FsMatch::ExactMissing => 0,
        FsMatch::AllEntries(entries) => entries.len(),
        FsMatch::SingleGlob { entries, pattern } => {
            entries.iter().filter(|name| pattern.matches(name)).count()
        }
        FsMatch::MultiGlob(paths) => paths.len(),
    };

    // Check if count is within range
    Ok(Value::Boolean(count >= min && count <= max))
}

/// Back-compat shim: a lambda that arrives as an already-evaluated string
/// value (e.g. from a string template) is parsed and delegated.
fn string_lambda_function(name: &str, args: &[Value], context: &EvalContext) -> Result<Value> {
    if args.len() != 2 {
        return Err(anyhow::anyhow!("{name}() requires 2 arguments"));
    }

    let expr = match &args[1] {
        Value::String(s) => {
            parse_expression_impl(s).context(format!("Failed to parse expression: {s}"))?
        }
        _ => {
            return Err(anyhow::anyhow!(
                "{name}() second argument must be an expression"
            ));
        }
    };

    call_lambda_function_impl(name, &args[0], &expr, context)
}

/// `contains()` is the same string test as the others plus one extra steer:
/// reaching for it on a list is the natural mistake, and it deserves a better
/// error than the generic type message.
fn contains_function(args: &[Value]) -> Result<Value> {
    if let Some(Value::List(_)) = args.first() {
        return Err(anyhow::anyhow!(
            "contains() checks substrings; for list membership use in(item, list)"
        ));
    }

    binary_function(
        "contains",
        args,
        "contains() requires string haystack and substring arguments",
        |haystack, needle| match (haystack, needle) {
            (Value::String(haystack), Value::String(needle)) => {
                Some(Ok(Value::Boolean(haystack.contains(needle))))
            }
            _ => None,
        },
    )
}

fn count_function(args: &[Value]) -> Result<Value> {
    expect_args("count", args, 1)?;

    let count = match &args[0] {
        Value::List(items) => items.len(),
        // Character count, not byte count: names like "café.js" should
        // measure the same regardless of encoding width
        Value::String(s) => s.chars().count(),
        _ => {
            return Err(anyhow::anyhow!(
                "count() requires a list or string argument"
            ));
        }
    };

    Ok(Value::Integer(i64::try_from(count).unwrap_or(i64::MAX)))
}
