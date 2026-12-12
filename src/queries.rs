//! Hibernate query capture from `queries.log` (or `server.log`), binding of
//! the logged parameters into an executable SQL statement, and a heuristic
//! JPQL -> native SQL conversion.

use crate::i18n;
use crate::logs;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindValue {
    pub index: usize,
    pub name: Option<String>,
    pub type_hint: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub id: usize,
    /// SQL/HQL exactly as Hibernate logged it.
    pub sql: String,
    pub binds: Vec<BindValue>,
    /// 1-based line of the query in the log.
    pub line: usize,
    /// Whether `sql` looks like JPQL/HQL rather than the SQL Hibernate logs.
    pub jpql: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeQuery {
    pub sql: String,
    pub converted: bool,
    pub note: String,
}

/// Lexical state of the statement being gathered, so only *syntactic*
/// parentheses count towards the subquery depth. A `'('` inside a string
/// literal, `--` line comment or `/* block */` comment is not a subquery.
/// The state continues across physical log lines of one formatted statement.
#[derive(Default)]
struct LexState {
    quote: Option<char>,
    block_comment: bool,
}

impl LexState {
    /// Counts the parentheses of `text` outside quotes/comments, advancing
    /// the lexical state. Returns `(opens, closes)`.
    fn count_parens(&mut self, text: &str) -> (usize, usize) {
        let mut opens = 0;
        let mut closes = 0;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if let Some(quote) = self.quote {
                if ch == quote {
                    // SQL doubles the quote to escape it inside a literal.
                    if chars.peek() == Some(&quote) {
                        chars.next();
                    } else {
                        self.quote = None;
                    }
                }
                continue;
            }
            if self.block_comment {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    self.block_comment = false;
                }
                continue;
            }
            match ch {
                '\'' | '"' => self.quote = Some(ch),
                '-' if chars.peek() == Some(&'-') => break, // rest of the line is a comment
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    self.block_comment = true;
                }
                '(' => opens += 1,
                ')' => closes += 1,
                _ => {}
            }
        }
        (opens, closes)
    }
}

/// Recognises the SQL/HQL lines Hibernate writes, in the several formats used
/// by WildFly's bundled Hibernate versions.
///
/// Hibernate 6's `BasicFormatterImpl` logs one statement across several
/// physical log lines (`select`, `    u.id,`, `from`, `    users u`, ...). Each
/// line carries its own WildFly header, so collecting only lines that start
/// with a SQL keyword would split the statement and lose its binds. Here the
/// complete log event is gathered first, including continuation lines.
pub fn parse_queries(text: &str) -> Vec<Query> {
    let mut queries: Vec<Query> = Vec::new();
    let mut current: Option<Query> = None;
    let mut binds_seen = false;
    // Parenthesis depth of the statement being gathered, so a formatted
    // subquery is not mistaken for a new statement.
    let mut depth = 0usize;
    let mut lex = LexState::default();
    for (i, raw) in text.lines().enumerate() {
        let clean = clean_line(raw);
        if let Some(bind) = bind_line(&clean) {
            if let Some(query) = current.as_mut() {
                query.binds.push(bind);
                binds_seen = true;
            }
            continue;
        }
        let from_sql_logger = is_sql_log_line(raw);
        // Only a line at the top level starts a statement: a formatted
        // `select` inside parentheses (`exists (`/`in (` ...) is a subquery
        // that belongs to the statement being gathered. After the binds the
        // statement is complete, so a new one may start even if the depth
        // accounting was thrown off by an unbalanced line.
        let starts = (depth == 0 || binds_seen) && sql_start(&clean);
        // `from User u ...` alone is a valid JPQL query, but inside a
        // formatted statement `from` is just another continuation line.
        let clause = sql_clause(&clean);
        if starts || (clause && (current.is_none() || binds_seen)) {
            if let Some(query) = current.take() {
                queries.push(query);
            }
            binds_seen = false;
            depth = 0;
            lex = LexState::default();
            let (opens, closes) = lex.count_parens(&clean);
            depth = depth.saturating_add(opens).saturating_sub(closes);
            current = Some(Query {
                id: queries.len(),
                sql: clean,
                binds: Vec::new(),
                line: i + 1,
                ..Query::default()
            });
        } else if current.is_some()
            && !binds_seen
            && continuation_line(raw, &clean, from_sql_logger, clause || depth > 0)
        {
            let (opens, closes) = lex.count_parens(&clean);
            depth = depth.saturating_add(opens).saturating_sub(closes);
            let query = current.as_mut().expect("checked");
            query.sql.push(' ');
            query.sql.push_str(&clean);
        } else if current.is_some() {
            // An unrelated line ends the statement; the current line is
            // discarded rather than appended to the wrong query.
            queries.extend(current.take());
            binds_seen = false;
            depth = 0;
            lex = LexState::default();
        }
    }
    queries.extend(current);
    for query in &mut queries {
        query.jpql = is_jpql(&query.sql);
    }
    queries
}

/// Whether this physical log line belongs to Hibernate's SQL logger. The
/// header is stripped by `clean_line`, so check the raw line as well.
fn is_sql_log_line(raw: &str) -> bool {
    let line = raw.trim_start();
    line.contains("org.hibernate.SQL") || line.starts_with("Hibernate:")
}

fn starts_keyword(lower: &str, keyword: &str) -> bool {
    lower
        .strip_prefix(keyword)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// A keyword that can begin a whole statement (bare `select` is how formatted
/// SQL starts, so the trailing space is optional here).
fn sql_start(clean: &str) -> bool {
    let lower = clean.trim().to_ascii_lowercase();
    [
        "select", "insert", "update", "delete", "with", "merge", "call", "create", "alter", "drop",
        "truncate",
    ]
    .iter()
    .any(|k| starts_keyword(&lower, k))
}

/// Mid-statement clauses. `from` also starts a standalone JPQL query, handled
/// by `parse_queries` when no statement is open.
fn sql_clause(clean: &str) -> bool {
    let lower = clean.trim().to_ascii_lowercase();
    [
        "from",
        "where",
        "join",
        "inner",
        "left",
        "right",
        "outer",
        "cross",
        "full",
        "on",
        "and",
        "or",
        "order",
        "group",
        "having",
        "set",
        "values",
        "limit",
        "offset",
        "union",
        "all",
        "distinct",
        "case",
        "when",
        "then",
        "else",
        "end",
        "asc",
        "desc",
        "using",
        "returning",
    ]
    .iter()
    .any(|k| starts_keyword(&lower, k))
}

fn continuation_line(raw: &str, clean: &str, from_sql_logger: bool, clause: bool) -> bool {
    if clean.is_empty() || clean.len() > 16_000 {
        return false;
    }
    // Another subsystem's log line must not be appended to the SQL.
    if logs::parse_line(0, raw).is_some() && !from_sql_logger {
        return false;
    }
    if from_sql_logger || clause {
        return true;
    }
    // Hibernate 5 prints continuation lines without a header, indented under
    // the `Hibernate: ` prefix. Accept only clearly SQL-ish fragments so
    // ordinary application output cannot be swallowed.
    looks_like_sql_fragment(clean)
}

fn looks_like_sql_fragment(clean: &str) -> bool {
    let allowed = |c: char| {
        c.is_ascii_alphanumeric()
            || c.is_ascii_whitespace()
            || matches!(
                c,
                '_' | '.'
                    | ','
                    | '('
                    | ')'
                    | '?'
                    | ':'
                    | '='
                    | '<'
                    | '>'
                    | '!'
                    | '+'
                    | '-'
                    | '*'
                    | '/'
                    | '\''
                    | '"'
                    | '%'
                    | '$'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | '@'
                    | '#'
                    | '|'
                    | '&'
            )
    };
    if !clean.chars().all(allowed) {
        return false;
    }
    if clean
        .chars()
        .any(|c| matches!(c, '?' | ',' | '.' | '=' | '(' | ')' | '*' | '<' | '>' | ':'))
    {
        return true;
    }
    let mut words = clean.split_whitespace();
    let first = words.next().unwrap_or("");
    words.next().is_some() || first.ends_with(';') || first.parse::<f64>().is_ok()
}

/// Strips a WildFly log header, a `Hibernate:` prefix or a `HHH000xxx:` code.
pub fn clean_line(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(line) = logs::parse_line(0, trimmed) {
        return line.message.trim().to_owned();
    }
    let without_prefix = trimmed
        .split_once("Hibernate: ")
        .map(|(_, sql)| sql)
        .unwrap_or(trimmed)
        .trim()
        .to_owned();
    if let Some((head, tail)) = without_prefix.split_once(':') {
        if head.len() <= 12
            && head.starts_with("HHH")
            && head[3..].chars().all(|c| c.is_ascii_digit())
        {
            return tail.trim().to_owned();
        }
    }
    without_prefix
}

/// `binding parameter [1] as [VARCHAR] - [example]` (Hibernate 5) and
/// `binding parameter (1: VARCHAR) <- [example]` (Hibernate 6), plus named
/// parameters such as `binding parameter (:name: VARCHAR) <- [example]`.
pub fn bind_line(clean: &str) -> Option<BindValue> {
    let lower = clean.to_ascii_lowercase();
    if !lower.contains("binding parameter") && !lower.contains("bind value") {
        return None;
    }
    let (index, name, type_hint) = bind_header(clean);
    let value = parse_value(clean);
    Some(BindValue {
        index,
        name,
        type_hint,
        value,
    })
}

fn bracketed(text: &str, from: usize) -> Option<(String, usize)> {
    let start = text.get(from..)?.find('[')? + from + 1;
    let end = text.get(start..)?.find(']')? + start;
    Some((text[start..end].to_owned(), end + 1))
}

/// Reads the parameter index/name and its type from a bind line.
///
/// - Hibernate 5: `binding parameter [1] as [VARCHAR] - [example]`
/// - Hibernate 6 positional: `binding parameter (1: VARCHAR) <- [example]`
/// - Hibernate 6 named: `binding parameter (:name: VARCHAR) <- [example]`
fn bind_header(clean: &str) -> (usize, Option<String>, String) {
    // Hibernate 6 first: the `(...)` form also carries named parameters,
    // which the old `[...]` probe could not see at all.
    if let Some(pos) = clean.find('(') {
        if let Some(end) = clean[pos + 1..].find(')') {
            let inside = &clean[pos + 1..pos + 1 + end];
            let parts: Vec<&str> = inside.split(':').map(str::trim).collect();
            let first = parts.first().copied().unwrap_or("");
            if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) {
                let hint = parts.get(1).copied().unwrap_or("").to_owned();
                return (first.parse().unwrap_or(0), None, hint);
            }
            // `(:name: TYPE)` splits into ["", "name", "TYPE"].
            let name = if first.is_empty() {
                parts.get(1).copied().unwrap_or("")
            } else {
                first.trim_start_matches(':')
            };
            if !name.is_empty() {
                let hint = if first.is_empty() {
                    parts.get(2).copied().unwrap_or("")
                } else {
                    parts.get(1).copied().unwrap_or("")
                };
                return (0, Some(name.to_owned()), hint.to_owned());
            }
        }
    }
    // Hibernate 5: `[N] as [TYPE]`.
    if let Some(pos) = clean.find('[') {
        let digits: String = clean[pos + 1..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            let hint = clean
                .find(" as [")
                .and_then(|p| bracketed(clean, p + 4).map(|(v, _)| v))
                .unwrap_or_default();
            return (digits.parse().unwrap_or(0), None, hint);
        }
    }
    (0, None, String::new())
}

fn parse_value(clean: &str) -> String {
    let Some(open) = clean.rfind('[') else {
        return String::new();
    };
    let Some(close_rel) = clean[open + 1..].find(']') else {
        return String::new();
    };
    clean[open + 1..open + 1 + close_rel].trim().to_owned()
}

/// Replaces `?`, `?N` and `:name` placeholders with the logged values. Values
/// of textual/date types are quoted as SQL literals; numbers stay unquoted.
pub fn bind_query(query: &Query) -> String {
    let chars: Vec<char> = query.sql.chars().collect();
    let mut out = String::with_capacity(query.sql.len() + 32);
    let mut sequential = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '?' => {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                let index = if j > i + 1 {
                    let digits: String = chars[i + 1..j].iter().collect();
                    digits.parse::<usize>().unwrap_or(0).saturating_sub(1)
                } else {
                    sequential
                };
                out.push_str(&literal(query.binds.get(index)));
                sequential += 1;
                i = j;
            }
            ':' => {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                if j > i + 1 {
                    let name: String = chars[i + 1..j].iter().collect();
                    let bind = query
                        .binds
                        .iter()
                        .find(|b| b.name.as_deref() == Some(name.as_str()));
                    if let Some(bind) = bind {
                        out.push_str(&literal(Some(bind)));
                    } else {
                        out.push(':');
                        out.push_str(&name);
                    }
                    i = j;
                } else {
                    out.push(':');
                    i += 1;
                }
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

fn literal(bind: Option<&BindValue>) -> String {
    let Some(bind) = bind else {
        return "?".into();
    };
    let value = bind.value.trim();
    if value.is_empty()
        || value == "null"
        || value == "<null>"
        || value.eq_ignore_ascii_case("null")
    {
        return "NULL".into();
    }
    let hint = bind.type_hint.to_ascii_uppercase();
    let textual = [
        "CHAR", "TEXT", "STRING", "DATE", "TIME", "CLOB", "UUID", "ENUM", "BINARY", "BLOB", "JSON",
    ]
    .iter()
    .any(|t| hint.contains(t));
    if textual {
        return format!("'{}'", value.replace('\'', "''"));
    }
    if hint.contains("BOOLEAN") || hint == "BIT" {
        return if value.eq_ignore_ascii_case("true") || value == "1" {
            "1".into()
        } else {
            "0".into()
        };
    }
    if [
        "INT", "LONG", "SHORT", "FLOAT", "DOUBLE", "DECIMAL", "NUMERIC", "BYTE", "NUMBER",
    ]
    .iter()
    .any(|t| hint.contains(t))
    {
        return value.into();
    }
    // Without a type hint, infer from the value.
    if value.parse::<f64>().is_ok() {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

/// Whether `sql` looks like JPQL/HQL. Hibernate itself logs SQL, so this is
/// mostly for queries pasted into `queries.log` by an application logger.
pub fn is_jpql(sql: &str) -> bool {
    let lower = sql.trim().to_ascii_lowercase();
    if lower.contains(" join fetch ") || lower.starts_with("select new ") {
        return true;
    }
    let from = lower.find(" from ").map(|p| p + 6).unwrap_or_else(|| {
        if lower.starts_with("from ") {
            5
        } else {
            return 0;
        }
    });
    if from == 0 {
        return false;
    }
    let entity: String = sql[from..]
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != ',' && *c != ')')
        .collect();
    let first = entity.chars().next().unwrap_or(' ');
    first.is_ascii_uppercase() && !entity.contains('_') && !entity.contains('.')
}

/// Heuristic JPQL -> SQL. Entity names become snake_case plural table names and
/// `alias.property` becomes `alias.snake_case_property`. A faithful conversion
/// needs JPA metadata (`@Table`/`@Column`), so the result is a starting point
/// the developer reviews — never a promise that the mapping is exact.
pub fn to_native(sql: &str) -> NativeQuery {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if !is_jpql(trimmed) {
        return NativeQuery {
            sql: trimmed.to_owned(),
            converted: false,
            note: i18n::t("Hibernate already logs native SQL; no conversion needed."),
        };
    }
    let rewritten = rewrite_constructor(trimmed);
    let mut words: Vec<String> = rewritten
        .split_whitespace()
        .map(|w| w.to_owned())
        .filter(|w| !w.eq_ignore_ascii_case("fetch") && !w.eq_ignore_ascii_case("as"))
        .collect();
    let mut alias = String::new();
    if let Some(i) = words.iter().position(|w| w.eq_ignore_ascii_case("from")) {
        if let Some(entity) = words.get(i + 1).cloned() {
            let entity = entity
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
                .to_owned();
            if !entity.is_empty() {
                words[i + 1] = table_name(&entity);
            }
        }
        let next = words.get(i + 2).cloned().unwrap_or_default();
        if !next.is_empty() && !is_keyword(&next) {
            alias = next
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .to_owned();
        } else {
            alias = "t0".into();
            words.insert(i + 2, alias.clone());
        }
        for j in 0..words.len() {
            if words[j].eq_ignore_ascii_case("join") {
                if let Some(entity) = words.get(j + 1).cloned() {
                    if !entity.contains('.')
                        && entity
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_uppercase())
                    {
                        words[j + 1] = table_name(&entity);
                    }
                }
            }
        }
    }
    let mut out = convert_paths(&words.join(" "));
    if !alias.is_empty() {
        out = out.replacen(
            &format!("select {alias} "),
            &format!("select {alias}.* "),
            1,
        );
    }
    NativeQuery {
        sql: out,
        converted: true,
        note: i18n::t("Heuristic conversion: check table/column names (@Table/@Column) and JOINs."),
    }
}

fn is_keyword(word: &str) -> bool {
    let w = word
        .trim_matches(|c: char| !c.is_ascii_alphabetic())
        .to_ascii_lowercase();
    matches!(
        w.as_str(),
        "where"
            | "join"
            | "left"
            | "inner"
            | "outer"
            | "on"
            | "order"
            | "group"
            | "having"
            | "union"
            | "set"
            | "and"
            | "or"
            | "asc"
            | "desc"
            | "limit"
            | "offset"
            | "fetch"
            | "select"
            | "from"
            | "cross"
            | "full"
    ) || w.is_empty()
}

fn rewrite_constructor(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let Some(pos) = lower.find("select new ") else {
        return text.to_owned();
    };
    let after = pos + "select new ".len();
    let Some(open_rel) = text[after..].find('(') else {
        return text.to_owned();
    };
    let open = after + open_rel;
    let Some(close_rel) = text[open + 1..].find(')') else {
        return text.to_owned();
    };
    let close = open + 1 + close_rel;
    let args = text[open + 1..close]
        .split(',')
        .map(|arg| convert_paths(arg.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}select {}{}", &text[..pos], args, &text[close + 1..])
}

/// `alias.firstName` -> `alias.first_name`, leaving other text untouched.
pub fn convert_paths(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_alphanumeric() || chars[i] == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let first: String = chars[start..i].iter().collect();
            if i < chars.len()
                && chars[i] == '.'
                && i + 1 < chars.len()
                && chars[i + 1].is_ascii_alphanumeric()
            {
                let j = i + 1;
                let mut k = j;
                while k < chars.len() && (chars[k].is_ascii_alphanumeric() || chars[k] == '_') {
                    k += 1;
                }
                let property: String = chars[j..k].iter().collect();
                out.push_str(&first);
                out.push('.');
                out.push_str(&snake_case(&property));
                i = k;
            } else {
                out.push_str(&first);
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

pub fn snake_case(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

pub fn table_name(entity: &str) -> String {
    let bare = entity.rsplit('.').next().unwrap_or(entity);
    let snake = snake_case(bare);
    if snake.ends_with('s') {
        snake
    } else {
        format!("{snake}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIBERNATE_5: &str = "\
Hibernate: select user0_.id, user0_.name from users user0_ where user0_.name=? and user0_.age>?
binding parameter [1] as [VARCHAR] - [example]
binding parameter [2] as [INTEGER] - [30]
Hibernate: insert into users (name, age) values (?, ?)
binding parameter [1] as [VARCHAR] - [O'Brien]
binding parameter [2] as [INTEGER] - [null]
";

    const HIBERNATE_6: &str = "\
2026-11-25 10:15:31,001 DEBUG [org.hibernate.SQL] (default task-1) select u1_0.id,u1_0.name from users u1_0 where u1_0.name=?
2026-11-25 10:15:31,002 TRACE [org.hibernate.orm.jdbc.bind] (default task-1) binding parameter (1: VARCHAR) <- [example]
";

    #[test]
    fn hibernate_6_named_binds_are_parsed() {
        let bind = bind_line("binding parameter (:name: VARCHAR) <- [example]").unwrap();
        assert_eq!(bind.name.as_deref(), Some("name"));
        assert_eq!(bind.type_hint, "VARCHAR");
        assert_eq!(bind.value, "example");
        let positional = bind_line("binding parameter (2: BOOLEAN) <- [true]").unwrap();
        assert_eq!(positional.index, 2);
        assert_eq!(positional.type_hint, "BOOLEAN");
        assert_eq!(positional.name, None);
    }

    #[test]
    fn captures_queries_and_binds_both_hibernate_formats() {
        let five = parse_queries(HIBERNATE_5);
        assert_eq!(five.len(), 2);
        assert_eq!(five[0].binds.len(), 2);
        assert_eq!(five[0].binds[0].index, 1);
        assert_eq!(five[0].binds[0].type_hint, "VARCHAR");
        assert_eq!(five[0].binds[0].value, "example");
        let six = parse_queries(HIBERNATE_6);
        assert_eq!(six.len(), 1);
        assert_eq!(six[0].binds[0].value, "example");
        assert_eq!(six[0].binds[0].type_hint, "VARCHAR");
    }

    const FORMATTED_HIBERNATE_6: &str = "\
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1) select
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1)     u.id,
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1)     u.name
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1) from
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1)     users u
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1) where
2026-11-26 14:00:00,001 DEBUG [org.hibernate.SQL] (default task-1)     u.id=?
2026-11-26 14:00:00,002 TRACE [org.hibernate.orm.jdbc.bind] (default task-1) binding parameter (1:BIGINT) <- [7]
";

    #[test]
    fn formatted_sql_is_collected_before_binding() {
        let parsed = parse_queries(FORMATTED_HIBERNATE_6);
        // One statement, not seven, with all continuation lines attached.
        assert_eq!(parsed.len(), 1, "{parsed:#?}");
        assert_eq!(
            parsed[0].sql,
            "select u.id, u.name from users u where u.id=?"
        );
        assert_eq!(parsed[0].binds.len(), 1);
        assert_eq!(parsed[0].binds[0].index, 1);
        assert_eq!(parsed[0].binds[0].value, "7");
        assert_eq!(
            bind_query(&parsed[0]),
            "select u.id, u.name from users u where u.id=7"
        );
    }

    #[test]
    fn formatted_and_single_line_statements_coexist() {
        let text = format!("{FORMATTED_HIBERNATE_6}{HIBERNATE_6}");
        let parsed = parse_queries(&text);
        assert_eq!(parsed.len(), 2, "{parsed:#?}");
        assert!(parsed[0].sql.contains("u.id=?"));
        assert!(parsed[1].sql.starts_with("select u1_0.id"));
        assert_eq!(parsed[1].binds.len(), 1);
    }

    #[test]
    fn formatted_exists_subquery_stays_in_its_statement() {
        let text = "\
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) select
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1)     u.id,
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) from
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1)     users u
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) where exists (
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) select
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1)     1
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) from orders o
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) where o.user_id=u.id
2026-11-26 14:00:01,001 DEBUG [org.hibernate.SQL] (default task-1) )
2026-11-26 14:00:01,002 DEBUG [org.hibernate.SQL] (default task-1) select
2026-11-26 14:00:01,002 DEBUG [org.hibernate.SQL] (default task-1)     2
";
        let parsed = parse_queries(text);
        // The nested SELECT belongs to the first statement; the next
        // top-level SELECT starts the second one.
        assert_eq!(parsed.len(), 2, "{parsed:#?}");
        assert_eq!(
            parsed[0].sql,
            "select u.id, from users u where exists ( select 1 from orders o where o.user_id=u.id )"
        );
        assert_eq!(parsed[1].sql, "select 2");
    }

    #[test]
    fn formatted_in_subquery_is_one_statement() {
        let text = "\
Hibernate: select
    u.id
from users u
where u.id in (
select
    o.user_id
from orders o
)
binding parameter [1] as [BIGINT] - [7]
";
        let parsed = parse_queries(text);
        assert_eq!(parsed.len(), 1, "{parsed:#?}");
        assert_eq!(
            parsed[0].sql,
            "select u.id from users u where u.id in ( select o.user_id from orders o )"
        );
        assert_eq!(parsed[0].binds.len(), 1);
    }

    #[test]
    fn quoted_parenthesis_does_not_open_a_subquery() {
        // Two independent SQL log events; the first has a '(' inside a string
        // literal, which must not be counted as an open subquery.
        let text = "\
2026-11-25 10:00:00,000 DEBUG [org.hibernate.SQL] (t) select '(' as label
2026-11-25 10:00:01,000 DEBUG [org.hibernate.SQL] (t) select 2
";
        let parsed = parse_queries(text);
        assert_eq!(parsed.len(), 2, "{parsed:#?}");
        assert_eq!(parsed[0].sql, "select '(' as label");
        assert_eq!(parsed[1].sql, "select 2");
        assert_eq!(bind_query(&parsed[0]), "select '(' as label");
    }

    #[test]
    fn comments_and_escaped_quotes_do_not_count_parens() {
        let cases = [
            "select '(' as label -- ) unmatched in a line comment",
            "select 'it''s (' as label",
            "select \"quoted (\" as label",
            "select 1 /* ( still a comment */ as n",
        ];
        for case in cases {
            let text = format!(
                "2026-11-25 10:00:00,000 DEBUG [org.hibernate.SQL] (t) {case}\n2026-11-25 10:00:01,000 DEBUG [org.hibernate.SQL] (t) select 2\n"
            );
            let parsed = parse_queries(&text);
            assert_eq!(parsed.len(), 2, "{case}: {parsed:#?}");
            assert_eq!(parsed[0].sql, case, "{parsed:#?}");
            assert_eq!(parsed[1].sql, "select 2");
        }
    }

    #[test]
    fn block_comment_across_formatted_lines_keeps_parens_ignored() {
        let text = "\
Hibernate: select
    u.id /* (
    a comment that continues
    ) */
from users u
select 2
";
        let parsed = parse_queries(text);
        assert_eq!(parsed.len(), 2, "{parsed:#?}");
        assert_eq!(
            parsed[0].sql,
            "select u.id /* ( a comment that continues ) */ from users u"
        );
        assert_eq!(parsed[1].sql, "select 2");
    }

    #[test]
    fn hibernate_5_indented_continuations_are_kept() {
        let text = "\
Hibernate: select
    u.id,
    u.name
from
    users u
where
    u.id=?
binding parameter [1] as [BIGINT] - [7]
";
        let parsed = parse_queries(text);
        assert_eq!(parsed.len(), 1, "{parsed:#?}");
        assert_eq!(
            parsed[0].sql,
            "select u.id, u.name from users u where u.id=?"
        );
        assert_eq!(bind_query(&parsed[0]).ends_with("u.id=7"), true);
    }

    #[test]
    fn binding_produces_executable_sql() {
        let five = parse_queries(HIBERNATE_5);
        assert_eq!(
            bind_query(&five[0]),
            "select user0_.id, user0_.name from users user0_ where user0_.name='example' and user0_.age>30"
        );
        assert_eq!(
            bind_query(&five[1]),
            "insert into users (name, age) values ('O''Brien', NULL)"
        );
    }

    #[test]
    fn named_parameters_are_bound() {
        let query = Query {
            sql: "select u.name from User u where u.name=:name and u.age>:age".into(),
            binds: vec![
                BindValue {
                    name: Some("name".into()),
                    type_hint: "VARCHAR".into(),
                    value: "example".into(),
                    ..BindValue::default()
                },
                BindValue {
                    name: Some("age".into()),
                    type_hint: "INTEGER".into(),
                    value: "18".into(),
                    ..BindValue::default()
                },
            ],
            ..Query::default()
        };
        assert_eq!(
            bind_query(&query),
            "select u.name from User u where u.name='example' and u.age>18"
        );
    }

    #[test]
    fn jpql_is_detected_and_converted_heuristically() {
        let _host = openidea_plugin::mock::MockHost::install();
        let jpql = "select u from User u where u.firstName=:name and u.active=?1";
        assert!(is_jpql(jpql));
        let native = to_native(jpql);
        assert!(native.converted);
        assert!(native.sql.contains("from users u"), "{}", native.sql);
        assert!(native.sql.contains("u.first_name"), "{}", native.sql);
        assert!(native.sql.contains("select u.*"), "{}", native.sql);
        assert!(!is_jpql("select u1_0.id from users u1_0 where u1_0.name=?"));
    }

    #[test]
    fn native_sql_is_left_alone() {
        let _host = openidea_plugin::mock::MockHost::install();
        let sql = "select id, name from users where name=?";
        let native = to_native(sql);
        assert!(!native.converted);
        assert_eq!(native.sql, sql);
    }

    #[test]
    fn table_and_column_names() {
        assert_eq!(table_name("OrderItem"), "order_items");
        assert_eq!(table_name("com.acme.Users"), "users");
        assert_eq!(snake_case("firstName"), "first_name");
        assert_eq!(
            convert_paths("u.firstName=? and o.totalPrice>10"),
            "u.first_name=? and o.total_price>10"
        );
    }
}
