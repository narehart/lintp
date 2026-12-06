use anyhow::Result;
use pest::Parser;

use crate::dsl::ast::{BinaryOperator, Expression, StringTemplatePart, UnaryOperator};

/// Wraps the Pest-generated parser, whose `Rule` enum is public but carries
/// no docs of its own — its variants are generated from grammar.pest, so the
/// crate-wide `missing_docs` deny is lifted for generated code only.
#[allow(missing_docs)]
mod grammar {
    use pest_derive::Parser;

    /// Parser for the lintp DSL, generated from `dsl/grammar.pest`. The
    /// public entry point is [`super::parse_expression`].
    #[derive(Parser)]
    #[grammar = "dsl/grammar.pest"]
    pub struct DslParser;
}

use grammar::{DslParser, Rule};

/// Parses a rule, custom-matcher, or template-embedded expression string,
/// enforcing that the whole input is consumed (trailing garbage is an error).
///
/// # Errors
///
/// Returns [`crate::Error::Dsl`] if the input is not a syntactically valid
/// expression.
pub fn parse_expression(input: &str) -> std::result::Result<Expression, crate::Error> {
    parse_expression_impl(input).map_err(|e| crate::Error::Dsl(format!("{e:#}")))
}

/// Map Pest grammar rule names to readable descriptions for syntax errors.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn rename_rule(rule: &Rule) -> String {
    match rule {
        Rule::EOI => "end of expression",
        Rule::top_level | Rule::expression | Rule::or_expr | Rule::and_expr | Rule::not_expr => {
            "expression"
        }
        Rule::comparison_expr | Rule::add_expr | Rule::mul_expr | Rule::unary_expr => "value",
        Rule::or_op => "'||'",
        Rule::and_op => "'&&'",
        Rule::not_op => "'!'",
        Rule::comp_op => "comparison operator (==, !=, <, <=, >, >=)",
        Rule::add_op => "'+' / '-'",
        Rule::mul_op => "'*' / '/' / '%'",
        Rule::minus_op => "'-'",
        Rule::primary | Rule::index_expr | Rule::base_expr => "value or expression",
        Rule::variable => "variable (e.g. $NAME)",
        Rule::identifier => "identifier",
        Rule::string_literal | Rule::inner_string | Rule::inner_single_string => "string literal",
        Rule::template_expr | Rule::string_template => "string template (${...})",
        Rule::escape_seq | Rule::regex_escape => "escape sequence",
        Rule::integer_literal => "integer",
        Rule::boolean_literal => "boolean (true or false)",
        Rule::regex_literal | Rule::inner_regex => "regex literal (/pattern/)",
        Rule::list_literal => "list ([...])",
        Rule::function_call => "function call",
        Rule::reference => "matcher name",
        Rule::WHITESPACE | Rule::COMMENT => "whitespace",
    }
    .to_string()
}

/// Return a targeted hint when a Pest parse error lands on a common JS/TS
/// muscle-memory mistake (`/pattern/i`, single `=`, `&`, or `|`).
fn parse_error_hint(input: &str, location: &pest::error::InputLocation) -> &'static str {
    let pos = match *location {
        pest::error::InputLocation::Pos(p) | pest::error::InputLocation::Span((p, _)) => p,
    };
    let rest = input.get(pos..).unwrap_or("");

    if pos > 0
        && input.as_bytes().get(pos - 1) == Some(&b'/')
        && rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
    {
        return "\nhint: regex flags after '/' (like /pattern/i) are not supported; use inline flags like /(?i)pattern/";
    }
    if rest.starts_with('=') && !rest.starts_with("==") {
        return "\nhint: use '==' for equality comparison, not '='";
    }
    if rest.starts_with('&') && !rest.starts_with("&&") {
        return "\nhint: use '&&' for logical AND, not '&'";
    }
    if rest.starts_with('|') && !rest.starts_with("||") {
        return "\nhint: use '||' for logical OR, not '|'";
    }

    ""
}

/// Implementation behind [`parse_expression`]; kept separate (and
/// anyhow-based) because it's also called from `dsl::functions` while
/// evaluating a rule, where the surrounding `anyhow::Context` chaining is
/// more convenient than converting back and forth through [`crate::Error`].
pub(crate) fn parse_expression_impl(input: &str) -> Result<Expression> {
    // Parse the input using Pest - use top_level to enforce EOI
    let pairs = DslParser::parse(Rule::top_level, input).map_err(|e| {
        let hint = parse_error_hint(input, &e.location);
        let friendly = e.renamed_rules(rename_rule);
        anyhow::anyhow!("\n{friendly}{hint}")
    })?;

    // Get the first (and only) pair from the result
    let pair = pairs
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Empty parse result"))?;

    // Parse the expression from the pair
    parse_expression_pair(pair)
}

/// Parse a Pest pair into an Expression
fn parse_expression_pair(pair: pest::iterators::Pair<Rule>) -> Result<Expression> {
    match pair.as_rule() {
        Rule::top_level => {
            // The top_level rule contains or_expr ~ EOI
            // Just get the first inner rule which is or_expr
            let inner = pair
                .into_inner()
                .next()
                .ok_or_else(|| anyhow::anyhow!("Empty top-level expression"))?;
            parse_expression_pair(inner)
        }

        Rule::expression => {
            // The expression rule contains just or_expr
            let inner = pair
                .into_inner()
                .next()
                .ok_or_else(|| anyhow::anyhow!("Empty expression"))?;
            parse_expression_pair(inner)
        }

        Rule::or_expr => parse_binary_expr(pair, Rule::or_op, &BinaryOperator::Or),
        Rule::and_expr => parse_binary_expr(pair, Rule::and_op, &BinaryOperator::And),

        Rule::not_expr => {
            let mut inner = pair.into_inner();
            let first = inner.next().unwrap();

            if first.as_rule() == Rule::not_op {
                let expr = parse_expression_pair(inner.next().unwrap())?;
                Ok(Expression::UnaryOp {
                    op: UnaryOperator::Not,
                    expr: Box::new(expr),
                })
            } else {
                parse_expression_pair(first)
            }
        }

        Rule::comparison_expr => {
            let mut inner = pair.into_inner();
            let left = parse_expression_pair(inner.next().unwrap())?;

            if let Some(op_pair) = inner.next() {
                let op = match op_pair.as_str() {
                    "==" => BinaryOperator::Equal,
                    "!=" => BinaryOperator::NotEqual,
                    "<" => BinaryOperator::LessThan,
                    ">" => BinaryOperator::GreaterThan,
                    "<=" => BinaryOperator::LessThanOrEqual,
                    ">=" => BinaryOperator::GreaterThanOrEqual,
                    _ => {
                        return Err(anyhow::anyhow!(
                            "Unknown comparison operator: {}",
                            op_pair.as_str()
                        ));
                    }
                };

                let right = parse_expression_pair(inner.next().unwrap())?;

                Ok(Expression::BinaryOp {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                })
            } else {
                Ok(left)
            }
        }

        Rule::add_expr | Rule::mul_expr => {
            // Arithmetic is unimplemented; the grammar accepts it so we can
            // reject it with a real message instead of silently dropping
            // operands ("a" + "b" == "ab" used to evaluate as "a" == "ab")
            let mut inner = pair.into_inner();
            let first = inner.next().unwrap();
            if let Some(op) = inner.next() {
                return Err(anyhow::anyhow!(
                    "Arithmetic operator '{}' is not supported; compare count() results or build strings with ${{...}} templates instead",
                    op.as_str()
                ));
            }
            parse_expression_pair(first)
        }

        Rule::unary_expr => {
            let mut inner = pair.into_inner();
            let first = inner.next().unwrap();

            if first.as_rule() == Rule::minus_op {
                let expr = parse_expression_pair(inner.next().unwrap())?;
                Ok(Expression::UnaryOp {
                    op: UnaryOperator::Minus,
                    expr: Box::new(expr),
                })
            } else {
                parse_expression_pair(first)
            }
        }

        Rule::variable => {
            let name = pair.as_str()[1..].to_string(); // Remove the $ prefix
            Ok(Expression::Variable(name))
        }

        Rule::string_literal => {
            let s = pair.as_str();
            let is_double_quoted = s.starts_with('"');
            let content = &s[1..s.len() - 1]; // Remove quotes

            if !is_double_quoted || !content.contains("${") {
                return Ok(Expression::StringLiteral(unescape_string(content)));
            }

            let mut template_parts = Vec::new();
            let mut current_pos = 0;

            while current_pos < content.len() {
                if let Some(rel_start) = content[current_pos..].find("${") {
                    let abs_start = current_pos + rel_start;

                    if rel_start > 0 {
                        template_parts.push(StringTemplatePart::Literal(unescape_string(
                            &content[current_pos..abs_start],
                        )));
                    }

                    let expr_start = abs_start + 2;
                    let Some(close_pos) = find_template_close(content, expr_start) else {
                        return Err(anyhow::anyhow!(
                            "Unterminated \"${{\" in string template: {content}"
                        ));
                    };

                    let expr_content = &content[expr_start..close_pos];
                    // Parse with top_level (enforcing EOI) so trailing garbage
                    // inside `${...}` is rejected instead of silently ignored.
                    let inner_expr = parse_expression_impl(expr_content)
                        .map_err(|e| anyhow::anyhow!("Failed to parse template expression: {e}"))?;
                    template_parts.push(StringTemplatePart::Expression(Box::new(inner_expr)));

                    current_pos = close_pos + 1;
                } else {
                    let remaining = &content[current_pos..];
                    if !remaining.is_empty() {
                        template_parts
                            .push(StringTemplatePart::Literal(unescape_string(remaining)));
                    }
                    break;
                }
            }

            Ok(Expression::StringTemplate(template_parts))
        }

        Rule::integer_literal => {
            let value = pair
                .as_str()
                .parse::<i64>()
                .map_err(|e| anyhow::anyhow!("Failed to parse integer: {e}"))?;
            Ok(Expression::IntegerLiteral(value))
        }

        Rule::boolean_literal => {
            let value = match pair.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(anyhow::anyhow!(
                        "Invalid boolean literal: {}",
                        pair.as_str()
                    ));
                }
            };
            Ok(Expression::BooleanLiteral(value))
        }

        Rule::regex_literal => {
            let s = pair.as_str();

            // Make sure it's a valid regex pattern
            if s.len() < 3 || !s.starts_with('/') || !s.ends_with('/') {
                return Err(anyhow::anyhow!("Invalid regex literal: {s}"));
            }

            Ok(Expression::RegexLiteral(s[1..s.len() - 1].to_string()))
        }

        Rule::list_literal => {
            let mut items = Vec::new();

            for item_pair in pair.into_inner() {
                if item_pair.as_rule() == Rule::expression {
                    let item = parse_expression_pair(item_pair)?;
                    items.push(item);
                }
            }

            Ok(Expression::ListLiteral(items))
        }

        Rule::string_template => {
            // Extract the expression inside ${...}
            let template_str = pair.as_str();
            if template_str.len() < 4
                || !template_str.starts_with("${")
                || !template_str.ends_with('}')
            {
                return Err(anyhow::anyhow!("Invalid string template: {template_str}"));
            }

            let inner_expr_str = &template_str[2..template_str.len() - 1];
            let inner_expr = parse_expression_impl(inner_expr_str)
                .map_err(|e| anyhow::anyhow!("Failed to parse template expression: {e}"))?;

            Ok(Expression::StringTemplate(vec![
                StringTemplatePart::Expression(Box::new(inner_expr)),
            ]))
        }

        Rule::function_call => {
            let mut inner = pair.into_inner();
            let name_pair = inner.next().unwrap();

            if name_pair.as_rule() != Rule::identifier {
                return Err(anyhow::anyhow!("Expected identifier for function name"));
            }

            let name = name_pair.as_str().to_string();
            let mut args = Vec::new();

            for arg_pair in inner {
                if arg_pair.as_rule() == Rule::expression {
                    let arg = parse_expression_pair(arg_pair)?;
                    args.push(arg);
                }
            }

            Ok(Expression::FunctionCall { name, args })
        }

        Rule::reference => {
            let name = pair.as_str().to_string();
            Ok(Expression::Reference(name))
        }

        Rule::index_expr => {
            let mut inner = pair.into_inner();
            let base_pair = inner.next().unwrap();
            let mut expr = parse_expression_pair(base_pair)?;

            for chunk in inner {
                if chunk.as_rule() == Rule::expression {
                    let index = parse_expression_pair(chunk)?;
                    expr = Expression::Index {
                        expr: Box::new(expr),
                        index: Box::new(index),
                    };
                }
            }

            Ok(expr)
        }

        // Both are pure wrapper rules: unwrap to the single inner pair and
        // carry on. Kept as one arm so the two can't drift apart.
        Rule::primary | Rule::base_expr => {
            let inner = pair.into_inner().next().unwrap();
            parse_expression_pair(inner)
        }

        _ => Err(anyhow::anyhow!("Unexpected rule: {:?}", pair.as_rule())),
    }
}

/// Unescape standard escape sequences in a string literal or template segment.
fn unescape_string(content: &str) -> String {
    let mut processed = String::with_capacity(content.len());
    let mut chars = content.chars();

    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => processed.push('\n'),
                    'r' => processed.push('\r'),
                    't' => processed.push('\t'),
                    '\\' => processed.push('\\'),
                    '\'' => processed.push('\''),
                    '"' => processed.push('"'),
                    _ => processed.push(next),
                }
            }
        } else {
            processed.push(c);
        }
    }

    processed
}

/// Find the byte offset of the `}` closing a `${...}` template hole, respecting
/// nested braces and quoted strings inside the embedded expression.
fn find_template_close(content: &str, start_after_open: usize) -> Option<usize> {
    let mut brace_count = 1usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for (offset, c) in content[start_after_open..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '{' => brace_count += 1,
            '}' => {
                brace_count -= 1;
                if brace_count == 0 {
                    return Some(start_after_open + offset);
                }
            }
            _ => {}
        }
    }

    None
}

/// Parse a binary expression (AND/OR)
fn parse_binary_expr(
    pair: pest::iterators::Pair<Rule>,
    op_rule: Rule,
    op_kind: &BinaryOperator,
) -> Result<Expression> {
    let mut inner = pair.into_inner();
    let mut left = parse_expression_pair(inner.next().unwrap())?;

    // Process all operators of the same kind
    while let Some(op_pair) = inner.next() {
        if op_pair.as_rule() == op_rule {
            let right = parse_expression_pair(inner.next().unwrap())?;

            left = Expression::BinaryOp {
                op: op_kind.clone(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
    }

    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_expressions() -> Result<()> {
        // Test variable
        let expr = parse_expression("$NAME")?;
        assert!(matches!(expr, Expression::Variable(name) if name == "NAME"));

        // Test string literal
        let expr = parse_expression("\"hello world\"")?;
        assert!(matches!(expr, Expression::StringLiteral(s) if s == "hello world"));

        // Test boolean literal
        let expr = parse_expression("true")?;
        assert!(matches!(expr, Expression::BooleanLiteral(true)));

        // Test regex literal
        let expr = parse_expression("/^test-[0-9]+$/")?;
        assert!(matches!(expr, Expression::RegexLiteral(pattern) if pattern == "^test-[0-9]+$"));

        Ok(())
    }

    #[test]
    fn test_logical_operators() -> Result<()> {
        // Test AND
        let expr = parse_expression("$NAME == \"test\" && $EXT == \"js\"")?;

        if let Expression::BinaryOp { op, .. } = expr {
            assert_eq!(op, BinaryOperator::And);
        } else {
            panic!("Expected BinaryOp");
        }

        // Test OR
        let expr = parse_expression("matches($NAME, /test/) || in($NAME, [\"foo\", \"bar\"])")?;

        if let Expression::BinaryOp { op, .. } = expr {
            assert_eq!(op, BinaryOperator::Or);
        } else {
            panic!("Expected BinaryOp");
        }

        // Test NOT
        let expr = parse_expression("!matches($NAME, /test/)")?;

        if let Expression::UnaryOp { op, .. } = expr {
            assert_eq!(op, UnaryOperator::Not);
        } else {
            panic!("Expected UnaryOp");
        }

        Ok(())
    }

    #[test]
    fn test_function_calls() -> Result<()> {
        // Test simple function
        let expr = parse_expression("matches($NAME, /test/)")?;

        if let Expression::FunctionCall { name, args } = expr {
            assert_eq!(name, "matches");
            assert_eq!(args.len(), 2);
        } else {
            panic!("Expected FunctionCall");
        }

        // Test nested function calls
        let expr =
            parse_expression("any(map(siblings(\"*.js\"), without($item, \".js\")), $NAME)")?;

        if let Expression::FunctionCall { name, .. } = expr {
            assert_eq!(name, "any");
        } else {
            panic!("Expected FunctionCall");
        }

        Ok(())
    }

    #[test]
    fn test_complex_expressions() -> Result<()> {
        // Test complex expression
        let expr = parse_expression(
            "matches($NAME, /^test-[0-9]+$/) || (in($EXT, [\"js\", \"ts\"]) && !exists(\"*.tmp\"))",
        )?;

        if let Expression::BinaryOp { op, .. } = expr {
            assert_eq!(op, BinaryOperator::Or);
        } else {
            panic!("Expected BinaryOp");
        }

        // Test string template
        let expr = parse_expression("matches($NAME, ${siblings(\"*.js\")[0]})")?;

        if let Expression::FunctionCall { name, args } = expr {
            assert_eq!(name, "matches");
            assert_eq!(args.len(), 2);

            if let Expression::StringTemplate(_) = &args[1] {
                // Expected
            } else {
                panic!("Expected StringTemplate");
            }
        } else {
            panic!("Expected FunctionCall");
        }

        Ok(())
    }

    #[test]
    fn test_string_template_with_multibyte_utf8() -> Result<()> {
        // A valid template containing accented (2-byte) and CJK (3-byte)
        // characters must scan correctly: byte offsets used while hunting
        // for the closing brace must stay on char boundaries.
        let expr = parse_expression("\"café-${$NAME}-日本語\"")?;

        if let Expression::StringTemplate(parts) = &expr {
            assert_eq!(parts.len(), 3);
            assert!(matches!(
                &parts[0],
                StringTemplatePart::Literal(s) if s == "café-"
            ));
            assert!(matches!(&parts[1], StringTemplatePart::Expression(_)));
            assert!(matches!(
                &parts[2],
                StringTemplatePart::Literal(s) if s == "-日本語"
            ));
        } else {
            panic!("Expected StringTemplate, got {expr:?}");
        }

        Ok(())
    }

    #[test]
    fn test_unterminated_template_with_multibyte_utf8_is_err_not_panic() {
        // Regression test for a panic: an unbalanced "${" combined with
        // multi-byte UTF-8 content used to crash on `Option::unwrap()`
        // inside the char-vs-byte-indexed scanner. It must now return a
        // proper parse error instead.
        let input = format!("\"${{{}\"", "é".repeat(20));
        let result = parse_expression(&input);
        assert!(
            result.is_err(),
            "expected unterminated ${{ with multi-byte content to error, got {result:?}"
        );
    }

    #[test]
    fn test_string_template_rejects_trailing_garbage() {
        assert!(parse_expression("\"${$BASENAME trailing}\"").is_err());
        assert!(parse_expression("${$BASENAME trailing}").is_err());
    }

    #[test]
    fn test_string_template_handles_quoted_braces_and_escapes() -> Result<()> {
        let expr = parse_expression("\"line1\\n${contains($NAME, '}')}\\t\\\\\"")?;
        if let Expression::StringTemplate(parts) = expr {
            assert_eq!(parts.len(), 3);
            assert!(matches!(&parts[0], StringTemplatePart::Literal(s) if s == "line1\n"));
            assert!(matches!(&parts[1], StringTemplatePart::Expression(_)));
            assert!(matches!(&parts[2], StringTemplatePart::Literal(s) if s == "\t\\"));
        } else {
            panic!("Expected StringTemplate");
        }
        Ok(())
    }
}
