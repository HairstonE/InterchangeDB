//! SQL frontend — thin wrapper over `sqlparser-rs`.
//!
//! Parses a SQL string into sqlparser's AST (`Vec<Statement>`). Higher
//! layers convert the AST into our `LogicalPlan` IR and on to executor
//! trees.
//!
//! Uses `GenericDialect` — ANSI-ish, no vendor extensions. TPC-C
//! statements fit cleanly within this dialect.

use sqlparser::ast::Statement;
use sqlparser::dialect::GenericDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

use crate::common::{Error, Result};

/// How deep the parser may recurse. sqlparser 0.55 spends more depth per
/// nested subquery than 0.50 did: at its default (50) a scalar subquery
/// nested 16 deep (the binder's bound) no longer parses. At 58 a 17-deep one
/// parses, so the binder names the bound.
/// NOTE (DB-44): measured worst-case stack at 58 is no larger than 0.50's at
/// 50 for nested subqueries, derived tables and parentheses (release 2 MiB,
/// debug 8 MiB for 200 nested derived tables, half of 0.50's).
pub const RECURSION_LIMIT: usize = 58;

/// Parse a SQL string into one or more statements.
///
/// Empty input yields an empty `Vec`. Syntax errors surface as
/// `Error::SqlParse` carrying sqlparser's diagnostic.
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    Parser::new(&GenericDialect {})
        .with_recursion_limit(RECURSION_LIMIT)
        .try_with_sql(sql)
        .and_then(|mut parser| parser.parse_statements())
        .map_err(|e| Error::SqlParse(e.to_string()))
}

/// The query of a `CREATE [OR REPLACE] VIEW ... AS <query>` statement, as
/// written (DB-22: a view is stored as this text). It starts after the first
/// `AS` outside parentheses that follows `VIEW` and ends at the last token
/// that is not a comment, whitespace or `;`.
pub fn view_body_text(sql: &str) -> Result<&str> {
    let tokens = Tokenizer::new(&GenericDialect {}, sql)
        .tokenize_with_location()
        .map_err(|e| Error::SqlParse(e.to_string()))?;
    let mut line_starts = vec![0usize];
    line_starts.extend(sql.match_indices('\n').map(|(at, _)| at + 1));
    let offset = |location: &Location| -> Result<usize> {
        let line = usize::try_from(location.line)
            .ok()
            .and_then(|l| l.checked_sub(1));
        let column = usize::try_from(location.column)
            .ok()
            .and_then(|c| c.checked_sub(1));
        let (Some(line), Some(column)) = (line, column) else {
            return Err(Error::Internal(
                "CREATE VIEW: token without a location".into(),
            ));
        };
        let start = *line_starts
            .get(line)
            .ok_or_else(|| Error::Internal("CREATE VIEW: line out of range".into()))?;
        // Columns count characters; the end of the text has no character.
        Ok(sql[start..]
            .char_indices()
            .nth(column)
            .map_or(sql.len(), |(at, _)| start + at))
    };
    let mut depth = 0usize;
    let mut seen_view = false;
    let mut body_from = None;
    for (index, token) in tokens.iter().enumerate() {
        match &token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(word) if depth == 0 && word.quote_style.is_none() => {
                if word.keyword == Keyword::VIEW {
                    seen_view = true;
                } else if seen_view && word.keyword == Keyword::AS {
                    body_from = Some(index + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let body_from =
        body_from.ok_or_else(|| Error::SqlParse("CREATE VIEW: no AS before the query".into()))?;
    let is_text =
        |token: &Token| !matches!(token, Token::Whitespace(_) | Token::SemiColon | Token::EOF);
    let body = &tokens[body_from..];
    let (Some(first), Some(last)) = (
        body.iter().find(|t| is_text(&t.token)),
        body.iter().rev().find(|t| is_text(&t.token)),
    ) else {
        return Err(Error::SqlParse("CREATE VIEW: no query after AS".into()));
    };
    let (start, end) = (offset(&first.span.start)?, offset(&last.span.end)?);
    assert!(
        start < end && end <= sql.len(),
        "a view body is a non-empty slice"
    );
    Ok(&sql[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty_string_to_empty_vec() {
        let stmts = parse("").unwrap();
        assert!(stmts.is_empty());
    }

    #[test]
    fn parses_simple_select() {
        let stmts = parse("SELECT a FROM t").unwrap();
        assert_eq!(stmts.len(), 1);
        // Just confirm the statement is a Query — the AST shape is
        // sqlparser's internal concern; later layers care about specifics.
        assert!(matches!(stmts[0], Statement::Query(_)));
    }

    #[test]
    fn parses_multiple_statements() {
        let stmts = parse("SELECT 1; SELECT 2; SELECT 3").unwrap();
        assert_eq!(stmts.len(), 3);
    }

    #[test]
    fn parses_each_dml_shape_tpcc_uses() {
        // Smoke test: every top-level statement type Phase 11 will plan.
        assert!(matches!(
            parse("CREATE TABLE t (id INT PRIMARY KEY)").unwrap()[0],
            Statement::CreateTable { .. }
        ));
        assert!(matches!(
            parse("INSERT INTO t VALUES (1)").unwrap()[0],
            Statement::Insert { .. }
        ));
        assert!(matches!(
            parse("UPDATE t SET a = 1 WHERE id = 2").unwrap()[0],
            Statement::Update { .. }
        ));
        assert!(matches!(
            parse("DELETE FROM t WHERE id = 1").unwrap()[0],
            Statement::Delete { .. }
        ));
    }

    #[test]
    fn syntax_error_surfaces_as_sql_parse() {
        match parse("SELEKT bogus FROM t") {
            Err(Error::SqlParse(_)) => {}
            other => panic!("expected SqlParse, got {:?}", other.err()),
        }
    }
}
