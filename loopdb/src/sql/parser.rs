//! Recursive-descent parser for statements, Pratt parser for expressions.
//!
//! Operator precedence follows PostgreSQL (lowest first):
//!
//! | bp | operators |
//! |----|-----------|
//! | 1  | `OR` |
//! | 2  | `AND` |
//! | 3  | `NOT` (prefix) |
//! | 4  | `IS [NOT] NULL` |
//! | 5  | `=  <>  <  <=  >  >=` |
//! | 6  | `[NOT] BETWEEN / IN / LIKE` |
//! | 7  | `\|\|` |
//! | 8  | `+  -` |
//! | 9  | `*  /  %` |
//! | 10 | unary `-` |
//! | 11 | `::type` |
//!
//! See docs/loopdb/07-sql-layer.md §2 for how the Pratt loop works.

use super::ast::*;
use super::lexer::{syntax, tokenize, Token};
use super::value::{DataType, Value};
use crate::error::Result;

/// Parse a string that may contain several `;`-separated statements.
pub fn parse_sql(sql: &str) -> Result<Vec<Statement>> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
        depth: 0,
        height: 0,
    };
    let mut out = Vec::new();
    loop {
        while p.eat_sym(";") {}
        if p.peek() == &Token::Eof {
            break;
        }
        out.push(p.statement()?);
        if !p.eat_sym(";") && p.peek() != &Token::Eof {
            return Err(p.unexpected("';' or end of input"));
        }
    }
    if out.is_empty() {
        out.push(Statement::Empty);
    }
    Ok(out)
}

/// Words that end an expression or a table reference, so they are never
/// taken as an alias (`FROM t WHERE ...` must not alias `t` as `where`).
const RESERVED: &[&str] = &[
    "select",
    "with",
    "from",
    "where",
    "group",
    "having",
    "order",
    "limit",
    "offset",
    "join",
    "inner",
    "left",
    "cross",
    "on",
    "and",
    "or",
    "not",
    "as",
    "set",
    "values",
    "returning",
    "union",
    "is",
    "in",
    "between",
    "like",
    "asc",
    "desc",
    "by",
    "null",
    "true",
    "false",
    "on",
    "default",
    "case",
    "when",
    "then",
    "else",
    "end",
];

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    /// Current nesting of `expr_bp` calls (recursion on the parser's stack).
    depth: usize,
    /// Height of the expression tree most recently returned by
    /// `prefix`/`expr_bp`. A left-deep chain like `1 + 1 + ... + 1` is built
    /// by a loop, not recursion, but the tree is still that tall, and
    /// planning, evaluating and dropping it recurse over its height.
    height: usize,
}

/// Deepest expression accepted. Deeper input would overflow the 2 MiB stack
/// of a connection thread somewhere (parser, planner, evaluator or `Drop`),
/// and a stack overflow aborts the whole server process. PostgreSQL rejects
/// the same input with SQLSTATE 54001.
pub const MAX_EXPR_DEPTH: usize = 1000;

fn too_deep() -> crate::error::Error {
    crate::error::Error::sql(
        "54001",
        format!("stack depth limit exceeded: expression nested deeper than {MAX_EXPR_DEPTH}"),
    )
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.toks[self.pos]
    }

    fn peek_at(&self, n: usize) -> &Token {
        self.toks.get(self.pos + n).unwrap_or(&Token::Eof)
    }

    fn next(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if t != Token::Eof {
            self.pos += 1;
        }
        t
    }

    fn unexpected(&self, wanted: &str) -> crate::error::Error {
        let got = match self.peek() {
            Token::Ident { name, .. } => format!("\"{name}\""),
            Token::Int(i) => i.to_string(),
            Token::Str(s) => format!("'{s}'"),
            Token::Param(n) => format!("${n}"),
            Token::Sym(s) => format!("\"{s}\""),
            Token::Eof => "end of input".into(),
        };
        syntax(&format!("expected {wanted}, found {got}"))
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident { name, quoted: false } if name == kw)
    }

    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Token::Ident { name, quoted: false } if name == kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected(&kw.to_uppercase()))
        }
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Token::Sym(x) if *x == s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_sym(&mut self, s: &str) -> Result<()> {
        if self.eat_sym(s) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{s}'")))
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek().clone() {
            Token::Ident { name, quoted } if quoted || !RESERVED.contains(&name.as_str()) => {
                self.pos += 1;
                Ok(name)
            }
            _ => Err(self.unexpected("an identifier")),
        }
    }

    fn ident_list(&mut self) -> Result<Vec<String>> {
        self.expect_sym("(")?;
        let mut v = vec![self.ident()?];
        while self.eat_sym(",") {
            v.push(self.ident()?);
        }
        self.expect_sym(")")?;
        Ok(v)
    }

    // ---------------------------------------------------------------- statements

    /// `GRANT { priv [, ...] | ALL [PRIVILEGES] } ON { [TABLE] t [, ...] | DATABASE d }
    /// TO user [, ...]`, and the same with `REVOKE ... FROM`.
    fn grant(&mut self) -> Result<Statement> {
        use super::authz::{ALL_TABLE, CREATE, DELETE, INSERT, SELECT, UPDATE};
        let revoke = self.eat_kw("revoke");
        if !revoke {
            self.expect_kw("grant")?;
        }
        let mut privileges = 0u8;
        let all = self.eat_kw("all");
        if all {
            self.eat_kw("privileges");
        } else {
            loop {
                let bit = match self.peek() {
                    Token::Ident {
                        name,
                        quoted: false,
                    } => match name.as_str() {
                        "select" => SELECT,
                        "insert" => INSERT,
                        "update" => UPDATE,
                        "delete" => DELETE,
                        "create" => CREATE,
                        _ => 0,
                    },
                    _ => 0,
                };
                if bit == 0 {
                    return Err(self.unexpected("SELECT, INSERT, UPDATE, DELETE, CREATE or ALL"));
                }
                self.pos += 1;
                privileges |= bit;
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.expect_kw("on")?;
        let target = if self.eat_kw("database") {
            self.ident()?;
            if all {
                privileges = CREATE;
            }
            if privileges != CREATE {
                return Err(crate::error::Error::sql(
                    "0LP01",
                    "invalid privilege type for database: only CREATE",
                ));
            }
            GrantTarget::Database
        } else {
            self.eat_kw("table");
            let mut tables = vec![self.ident()?];
            while self.eat_sym(",") {
                tables.push(self.ident()?);
            }
            if all {
                privileges = ALL_TABLE;
            }
            if privileges & CREATE != 0 {
                return Err(crate::error::Error::sql(
                    "0LP01",
                    "invalid privilege type CREATE for table",
                ));
            }
            GrantTarget::Tables(tables)
        };
        self.expect_kw(if revoke { "from" } else { "to" })?;
        let mut users = Vec::new();
        loop {
            if self.is_kw("public") {
                return Err(crate::error::Error::sql(
                    "0A000",
                    "PUBLIC is not supported: grant to each user",
                ));
            }
            users.push(self.ident()?);
            if !self.eat_sym(",") {
                break;
            }
        }
        Ok(Statement::Grant {
            revoke,
            privileges,
            target,
            users,
        })
    }

    fn statement(&mut self) -> Result<Statement> {
        if self.is_kw("select") || self.is_kw("with") {
            return Ok(Statement::Select(Box::new(self.query()?)));
        }
        if self.eat_kw("insert") {
            return self.insert();
        }
        if self.eat_kw("update") {
            return self.update();
        }
        if self.eat_kw("delete") {
            return self.delete();
        }
        if self.eat_kw("create") {
            let unique = self.eat_kw("unique");
            if self.eat_kw("index") {
                return self.create_index(unique);
            }
            if unique {
                return Err(self.unexpected("INDEX"));
            }
            self.expect_kw("table")?;
            return self.create_table();
        }
        if self.eat_kw("drop") {
            self.expect_kw("table")?;
            let if_exists = self.eat_kw("if") && {
                self.expect_kw("exists")?;
                true
            };
            return Ok(Statement::DropTable {
                name: self.ident()?,
                if_exists,
            });
        }
        if self.is_kw("grant") || self.is_kw("revoke") {
            return self.grant();
        }
        if self.eat_kw("explain") {
            if self.is_kw("analyze") || self.is_kw("analyse") {
                // Would run the query and show the real row counts next to
                // the estimates; not built yet.
                return Err(crate::error::Error::sql(
                    "0A000",
                    "EXPLAIN ANALYZE is not supported yet",
                ));
            }
            return Ok(Statement::Explain(Box::new(self.statement()?)));
        }
        // Both spellings, as in PostgreSQL.
        if self.eat_kw("analyze") || self.eat_kw("analyse") {
            let table = if matches!(self.peek(), Token::Eof | Token::Sym(";")) {
                None
            } else {
                Some(self.ident()?)
            };
            return Ok(Statement::Analyze { table });
        }
        if self.eat_kw("begin") || (self.eat_kw("start") && self.eat_kw("transaction")) {
            self.eat_kw("transaction");
            self.eat_kw("work");
            // Accept and ignore `ISOLATION LEVEL ...` etc.: loopdb transactions
            // are always serializable (single writer + snapshot reads).
            self.skip_to_statement_end();
            return Ok(Statement::Begin);
        }
        if self.eat_kw("commit") || self.eat_kw("end") {
            self.eat_kw("transaction");
            self.eat_kw("work");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("rollback") || self.eat_kw("abort") {
            self.eat_kw("transaction");
            self.eat_kw("work");
            return Ok(Statement::Rollback);
        }
        if self.eat_kw("set") {
            self.eat_kw("session");
            self.eat_kw("local");
            // `SET SESSION CHARACTERISTICS AS TRANSACTION ...`, `SET TIME ZONE x`, ...
            let mut name = self.word()?;
            while self.eat_sym(".") {
                name = format!("{name}.{}", self.word()?);
            }
            if !(self.eat_sym("=") || self.eat_kw("to")) && name == "time" && self.eat_kw("zone") {
                name = "timezone".into();
            }
            let value = self.rest_as_text();
            return Ok(Statement::Set { name, value });
        }
        if self.eat_kw("show") {
            let mut name = self.word()?;
            if name == "transaction" && self.eat_kw("isolation") {
                self.expect_kw("level")?;
                name = "transaction_isolation".into();
            }
            return Ok(Statement::Show { name });
        }
        Err(self.unexpected("a statement"))
    }

    /// Any identifier, including reserved words (for SET/SHOW names).
    fn word(&mut self) -> Result<String> {
        match self.peek().clone() {
            Token::Ident { name, .. } => {
                self.pos += 1;
                Ok(name)
            }
            _ => Err(self.unexpected("a name")),
        }
    }

    fn skip_to_statement_end(&mut self) {
        while !matches!(self.peek(), Token::Eof | Token::Sym(";")) {
            self.pos += 1;
        }
    }

    fn rest_as_text(&mut self) -> String {
        let mut parts = Vec::new();
        while !matches!(self.peek(), Token::Eof | Token::Sym(";")) {
            parts.push(match self.next() {
                Token::Ident { name, .. } => name,
                Token::Int(i) => i.to_string(),
                Token::Str(s) => s,
                Token::Param(n) => format!("${n}"),
                Token::Sym(s) => s.to_string(),
                Token::Eof => unreachable!(),
            });
        }
        parts.join(" ")
    }

    fn data_type(&mut self) -> Result<DataType> {
        let name = self.word()?;
        let ty = match name.as_str() {
            "int" | "integer" | "bigint" | "smallint" | "int2" | "int4" | "int8" => DataType::Int,
            "text" | "varchar" | "char" | "character" => {
                if name == "character" {
                    self.eat_kw("varying");
                }
                if self.eat_sym("(") {
                    match self.next() {
                        Token::Int(_) => {}
                        _ => return Err(syntax("expected a length")),
                    }
                    self.expect_sym(")")?;
                }
                DataType::Text
            }
            "boolean" | "bool" => DataType::Bool,
            other => {
                return Err(crate::error::Error::sql(
                    "42704",
                    format!("type \"{other}\" does not exist (supported: bigint, text, boolean)"),
                ))
            }
        };
        Ok(ty)
    }

    fn create_table(&mut self) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.ident()?;
        self.expect_sym("(")?;
        let mut columns = Vec::new();
        let mut primary_key = Vec::new();
        loop {
            if self.eat_kw("primary") {
                self.expect_kw("key")?;
                if !primary_key.is_empty() {
                    return Err(crate::error::Error::sql(
                        "42P16",
                        "multiple primary keys are not allowed",
                    ));
                }
                primary_key = self.ident_list()?;
            } else {
                let cname = self.ident()?;
                let ty = self.data_type()?;
                let mut spec = ColumnSpec {
                    name: cname,
                    ty,
                    not_null: false,
                    primary_key: false,
                };
                loop {
                    if self.eat_kw("not") {
                        self.expect_kw("null")?;
                        spec.not_null = true;
                    } else if self.eat_kw("null") {
                    } else if self.eat_kw("primary") {
                        self.expect_kw("key")?;
                        spec.primary_key = true;
                        spec.not_null = true;
                    } else {
                        break;
                    }
                }
                columns.push(spec);
            }
            if !self.eat_sym(",") {
                break;
            }
        }
        self.expect_sym(")")?;
        Ok(Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
        })
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.eat_kw("if") {
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn create_index(&mut self, unique: bool) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.ident()?;
        self.expect_kw("on")?;
        let table = self.ident()?;
        let columns = self.ident_list()?;
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        })
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_kw("into")?;
        let table = self.ident()?;
        let columns = if self.peek() == &Token::Sym("(") {
            Some(self.ident_list()?)
        } else {
            None
        };
        self.expect_kw("values")?;
        let mut rows = Vec::new();
        loop {
            self.expect_sym("(")?;
            let mut row = vec![self.expr()?];
            while self.eat_sym(",") {
                row.push(self.expr()?);
            }
            self.expect_sym(")")?;
            rows.push(row);
            if !self.eat_sym(",") {
                break;
            }
        }
        let mut on_conflict_do_nothing = false;
        if self.eat_kw("on") {
            self.expect_kw("conflict")?;
            if self.peek() == &Token::Sym("(") {
                // Conflict target: accepted; loopdb checks every unique key.
                self.ident_list()?;
            }
            self.expect_kw("do")?;
            self.expect_kw("nothing")?;
            on_conflict_do_nothing = true;
        }
        let returning = self.returning()?;
        Ok(Statement::Insert {
            table,
            columns,
            rows,
            on_conflict_do_nothing,
            returning,
        })
    }

    fn update(&mut self) -> Result<Statement> {
        let table = self.ident()?;
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.ident()?;
            self.expect_sym("=")?;
            assignments.push((col, self.expr()?));
            if !self.eat_sym(",") {
                break;
            }
        }
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        let returning = self.returning()?;
        Ok(Statement::Update {
            table,
            assignments,
            filter,
            returning,
        })
    }

    fn delete(&mut self) -> Result<Statement> {
        self.expect_kw("from")?;
        let table = self.ident()?;
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        let returning = self.returning()?;
        Ok(Statement::Delete {
            table,
            filter,
            returning,
        })
    }

    fn returning(&mut self) -> Result<Vec<SelectItem>> {
        if self.eat_kw("returning") {
            self.select_items()
        } else {
            Ok(Vec::new())
        }
    }

    fn select_items(&mut self) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            if self.eat_sym("*") {
                items.push(SelectItem::Wildcard);
            } else if matches!(self.peek(), Token::Ident { .. })
                && self.peek_at(1) == &Token::Sym(".")
                && self.peek_at(2) == &Token::Sym("*")
            {
                let t = self.ident()?;
                self.pos += 2;
                items.push(SelectItem::QualifiedWildcard(t));
            } else {
                let expr = self.expr()?;
                let alias = if self.eat_kw("as") {
                    Some(self.word()?)
                } else {
                    self.optional_alias()
                };
                items.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat_sym(",") {
                return Ok(items);
            }
        }
    }

    fn optional_alias(&mut self) -> Option<String> {
        match self.peek().clone() {
            Token::Ident { name, quoted } if quoted || !RESERVED.contains(&name.as_str()) => {
                self.pos += 1;
                Some(name)
            }
            _ => None,
        }
    }

    /// `a, b)` after the opening parenthesis of a column name list.
    fn name_list(&mut self) -> Result<Vec<String>> {
        let mut names = vec![self.ident()?];
        while self.eat_sym(",") {
            names.push(self.ident()?);
        }
        self.expect_sym(")")?;
        Ok(names)
    }

    fn table_ref(&mut self) -> Result<TableRef> {
        // `(SELECT ...) [AS] alias [(a, b)]`: a derived table.
        if self.peek() == &Token::Sym("(")
            && (self.is_kw_at(1, "select") || self.is_kw_at(1, "with"))
        {
            self.pos += 1;
            let query = self.subquery()?;
            let alias = if self.eat_kw("as") {
                Some(self.ident()?)
            } else {
                self.optional_alias()
            };
            let Some(name) = alias else {
                return Err(crate::error::Error::sql(
                    "42601",
                    "subquery in FROM must have an alias",
                ));
            };
            let columns = if self.eat_sym("(") {
                self.name_list()?
            } else {
                Vec::new()
            };
            return Ok(TableRef {
                name,
                alias: None,
                query: Some(query),
                columns,
            });
        }
        let name = self.ident()?;
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else {
            self.optional_alias()
        };
        Ok(TableRef {
            name,
            alias,
            query: None,
            columns: Vec::new(),
        })
    }

    /// `[WITH ...] SELECT ...`.
    fn query(&mut self) -> Result<Select> {
        let mut with = Vec::new();
        if self.eat_kw("with") {
            if self.is_kw("recursive") {
                return Err(crate::error::Error::sql(
                    "0A000",
                    "WITH RECURSIVE is not supported",
                ));
            }
            loop {
                let name = self.ident()?;
                let columns = if self.eat_sym("(") {
                    self.name_list()?
                } else {
                    Vec::new()
                };
                self.expect_kw("as")?;
                self.expect_sym("(")?;
                if !self.is_kw("select") && !self.is_kw("with") {
                    return Err(self.unexpected("SELECT"));
                }
                let query = self.subquery()?;
                with.push(Cte {
                    name,
                    columns,
                    query,
                });
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.expect_kw("select")?;
        let mut s = self.select_body()?;
        s.with = with;
        Ok(s)
    }

    fn select_body(&mut self) -> Result<Select> {
        let items = self.select_items()?;
        let from = if self.eat_kw("from") {
            let first = self.table_ref()?;
            let mut joins = Vec::new();
            loop {
                if self.eat_sym(",") {
                    joins.push(Join {
                        kind: JoinKind::Inner,
                        table: self.table_ref()?,
                        on: None,
                    });
                } else if self.eat_kw("cross") {
                    self.expect_kw("join")?;
                    joins.push(Join {
                        kind: JoinKind::Inner,
                        table: self.table_ref()?,
                        on: None,
                    });
                } else if self.is_kw("join") || self.is_kw("inner") || self.is_kw("left") {
                    let kind = if self.eat_kw("left") {
                        self.eat_kw("outer");
                        JoinKind::Left
                    } else {
                        self.eat_kw("inner");
                        JoinKind::Inner
                    };
                    self.expect_kw("join")?;
                    let table = self.table_ref()?;
                    self.expect_kw("on")?;
                    joins.push(Join {
                        kind,
                        table,
                        on: Some(self.expr()?),
                    });
                } else {
                    break;
                }
            }
            Some(From { first, joins })
        } else {
            None
        };
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            loop {
                group_by.push(self.expr()?);
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        let having = if self.eat_kw("having") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            loop {
                let expr = self.expr()?;
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                order_by.push(OrderItem { expr, desc });
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = None;
        loop {
            if self.eat_kw("limit") {
                limit = Some(self.expr()?);
            } else if self.eat_kw("offset") {
                offset = Some(self.expr()?);
            } else {
                break;
            }
        }
        if self.is_kw("for") && self.is_kw_at(1, "update") {
            // Every loopdb write is serialized by the single writer; a
            // FOR UPDATE row lock adds nothing. Accept it for compatibility.
            self.pos += 2;
        }
        Ok(Select {
            with: Vec::new(),
            items,
            from,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    // --------------------------------------------------------------- expressions

    pub fn expr(&mut self) -> Result<Expr> {
        self.expr_bp(0)
    }

    /// `SELECT ... )` after the opening parenthesis of a subquery. A
    /// subquery nests a whole statement: it counts as several levels of
    /// expression depth, as its frames are larger (`MAX_EXPR_DEPTH`).
    /// Not inlined, and boxed: a `Select` is large, and inlined into
    /// `prefix` it would grow every expression level's stack frame.
    #[inline(never)]
    fn subquery(&mut self) -> Result<Box<Select>> {
        const SUBQUERY_LEVELS: usize = 8;
        self.depth += SUBQUERY_LEVELS;
        let r = if self.depth > MAX_EXPR_DEPTH {
            Err(too_deep())
        } else {
            self.query()
                .and_then(|s| self.expect_sym(")").map(|_| Box::new(s)))
        };
        self.depth -= SUBQUERY_LEVELS;
        // A leaf for the height of the expression around it.
        self.height = 1;
        r
    }

    /// Pratt loop: parse a prefix expression, then keep absorbing infix
    /// operators whose binding power is greater than `min_bp`.
    fn expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        self.depth += 1;
        let r = if self.depth > MAX_EXPR_DEPTH {
            Err(too_deep())
        } else {
            self.expr_bp_inner(min_bp)
        };
        self.depth -= 1;
        r
    }

    /// One more level on top of a subtree of height `h`.
    fn grow(&self, h: usize) -> Result<usize> {
        if h >= MAX_EXPR_DEPTH {
            return Err(too_deep());
        }
        Ok(h + 1)
    }

    fn expr_bp_inner(&mut self, min_bp: u8) -> Result<Expr> {
        let mut left = self.prefix()?;
        let mut h = self.height;
        loop {
            // Postfix / special infix forms.
            if self.is_kw("is") && min_bp < 4 {
                self.pos += 1;
                let negated = self.eat_kw("not");
                self.expect_kw("null")?;
                h = self.grow(h)?;
                left = Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                };
                continue;
            }
            let negated_special = self.is_kw("not")
                && (self.is_kw_at(1, "in")
                    || self.is_kw_at(1, "between")
                    || self.is_kw_at(1, "like"));
            if (negated_special || self.is_kw("in") || self.is_kw("between") || self.is_kw("like"))
                && min_bp < 6
            {
                let negated = self.eat_kw("not");
                if self.eat_kw("in") {
                    self.expect_sym("(")?;
                    if self.is_kw("select") || self.is_kw("with") {
                        let query = self.subquery()?;
                        h = self.grow(h)?;
                        left = Expr::InSubquery {
                            expr: Box::new(left),
                            query,
                            negated,
                        };
                        continue;
                    }
                    let mut list = vec![self.expr()?];
                    let mut items = self.height;
                    while self.eat_sym(",") {
                        list.push(self.expr()?);
                        items = items.max(self.height);
                    }
                    self.expect_sym(")")?;
                    h = self.grow(h.max(items))?;
                    left = Expr::InList {
                        expr: Box::new(left),
                        list,
                        negated,
                    };
                } else if self.eat_kw("between") {
                    let low = self.expr_bp(6)?;
                    let low_h = self.height;
                    self.expect_kw("and")?;
                    let high = self.expr_bp(6)?;
                    h = self.grow(h.max(low_h).max(self.height))?;
                    left = Expr::Between {
                        expr: Box::new(left),
                        low: Box::new(low),
                        high: Box::new(high),
                        negated,
                    };
                } else {
                    self.expect_kw("like")?;
                    let pattern = self.expr_bp(6)?;
                    h = self.grow(h.max(self.height))?;
                    left = Expr::Like {
                        expr: Box::new(left),
                        pattern: Box::new(pattern),
                        negated,
                    };
                }
                continue;
            }
            if self.peek() == &Token::Sym("::") && min_bp < 11 {
                self.pos += 1;
                let ty = self.data_type()?;
                h = self.grow(h)?;
                left = Expr::Cast {
                    expr: Box::new(left),
                    ty,
                };
                continue;
            }

            let Some((op, bp)) = self.infix_op() else {
                break;
            };
            if bp <= min_bp {
                break;
            }
            self.pos += 1;
            // Left-associative: the right side must bind tighter than `bp`.
            let right = self.expr_bp(bp)?;
            h = self.grow(h.max(self.height))?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.height = h;
        Ok(left)
    }

    fn infix_op(&self) -> Option<(BinOp, u8)> {
        Some(match self.peek() {
            Token::Ident {
                name,
                quoted: false,
            } if name == "or" => (BinOp::Or, 1),
            Token::Ident {
                name,
                quoted: false,
            } if name == "and" => (BinOp::And, 2),
            Token::Sym("=") => (BinOp::Eq, 5),
            Token::Sym("<>") => (BinOp::NotEq, 5),
            Token::Sym("<") => (BinOp::Lt, 5),
            Token::Sym("<=") => (BinOp::LtEq, 5),
            Token::Sym(">") => (BinOp::Gt, 5),
            Token::Sym(">=") => (BinOp::GtEq, 5),
            Token::Sym("||") => (BinOp::Concat, 7),
            Token::Sym("+") => (BinOp::Add, 8),
            Token::Sym("-") => (BinOp::Sub, 8),
            Token::Sym("*") => (BinOp::Mul, 9),
            Token::Sym("/") => (BinOp::Div, 9),
            Token::Sym("%") => (BinOp::Mod, 9),
            _ => return None,
        })
    }

    /// `CASE` after the keyword. The height is the tallest part plus one.
    #[inline(never)]
    fn case(&mut self) -> Result<Expr> {
        let mut h = 0;
        let operand = if self.is_kw("when") {
            None
        } else {
            let e = self.expr()?;
            h = self.height;
            Some(Box::new(e))
        };
        let mut whens = Vec::new();
        while self.eat_kw("when") {
            let cond = self.expr()?;
            h = h.max(self.height);
            self.expect_kw("then")?;
            let then = self.expr()?;
            h = h.max(self.height);
            whens.push((cond, then));
        }
        if whens.is_empty() {
            return Err(self.unexpected("WHEN"));
        }
        let otherwise = if self.eat_kw("else") {
            let e = self.expr()?;
            h = h.max(self.height);
            Some(Box::new(e))
        } else {
            None
        };
        self.expect_kw("end")?;
        self.height = self.grow(h)?;
        Ok(Expr::Case {
            operand,
            whens,
            otherwise,
        })
    }

    fn prefix(&mut self) -> Result<Expr> {
        // Leaves keep this; every branch that recurses sets it from its child.
        self.height = 1;
        match self.next() {
            Token::Int(i) => Ok(Expr::Literal(Value::Int(i))),
            Token::Str(s) => Ok(Expr::Literal(Value::Text(s))),
            Token::Param(n) => Ok(Expr::Param(n)),
            Token::Sym("(") => {
                if self.is_kw("select") || self.is_kw("with") {
                    return Ok(Expr::ScalarSubquery(self.subquery()?));
                }
                let e = self.expr()?;
                self.expect_sym(")")?;
                Ok(e)
            }
            Token::Ident {
                name,
                quoted: false,
            } if name == "exists"
                && self.peek() == &Token::Sym("(")
                && (self.is_kw_at(1, "select") || self.is_kw_at(1, "with")) =>
            {
                self.pos += 1;
                Ok(Expr::Exists(self.subquery()?))
            }
            Token::Sym("-") => {
                // Fold `-<int>` so that i64::MIN-adjacent literals and
                // negative keys stay literals (good for index planning).
                if let Token::Int(i) = self.peek().clone() {
                    if !matches!(self.peek_at(1), Token::Sym("::")) {
                        self.pos += 1;
                        return Ok(Expr::Literal(Value::Int(-i)));
                    }
                }
                let e = self.expr_bp(10)?;
                self.height = self.grow(self.height)?;
                Ok(Expr::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(e),
                })
            }
            Token::Sym("+") => self.expr_bp(10),
            Token::Ident {
                name,
                quoted: false,
            } if name == "not" => {
                let e = self.expr_bp(3)?;
                self.height = self.grow(self.height)?;
                Ok(Expr::Unary {
                    op: UnOp::Not,
                    expr: Box::new(e),
                })
            }
            Token::Ident {
                name,
                quoted: false,
            } if name == "null" => Ok(Expr::Literal(Value::Null)),
            Token::Ident {
                name,
                quoted: false,
            } if name == "true" => Ok(Expr::Literal(Value::Bool(true))),
            Token::Ident {
                name,
                quoted: false,
            } if name == "false" => Ok(Expr::Literal(Value::Bool(false))),
            Token::Ident {
                name,
                quoted: false,
            } if name == "case" => self.case(),
            Token::Ident {
                name,
                quoted: false,
            } if name == "cast" => {
                self.expect_sym("(")?;
                let e = self.expr()?;
                self.expect_kw("as")?;
                let ty = self.data_type()?;
                self.expect_sym(")")?;
                self.height = self.grow(self.height)?;
                Ok(Expr::Cast {
                    expr: Box::new(e),
                    ty,
                })
            }
            Token::Ident { name, quoted } => {
                if !quoted && self.peek() == &Token::Sym("(") {
                    self.pos += 1;
                    if self.eat_sym("*") {
                        self.expect_sym(")")?;
                        return Ok(Expr::Func {
                            name,
                            args: Vec::new(),
                            star: true,
                            distinct: false,
                        });
                    }
                    // `f(DISTINCT x)`; a column named distinct is `f(distinct)`.
                    let distinct = matches!(
                        self.peek(),
                        Token::Ident { name, quoted: false } if name == "distinct"
                    ) && !matches!(self.peek_at(1), Token::Sym(")" | "," | "."));
                    if distinct {
                        self.pos += 1;
                    }
                    let mut args = Vec::new();
                    let mut arg_h = 0;
                    if !self.eat_sym(")") {
                        loop {
                            args.push(self.expr()?);
                            arg_h = arg_h.max(self.height);
                            if !self.eat_sym(",") {
                                break;
                            }
                        }
                        self.expect_sym(")")?;
                    }
                    self.height = self.grow(arg_h)?;
                    return Ok(Expr::Func {
                        name,
                        args,
                        star: false,
                        distinct,
                    });
                }
                if !quoted && RESERVED.contains(&name.as_str()) {
                    self.pos -= 1;
                    return Err(self.unexpected("an expression"));
                }
                if self.eat_sym(".") {
                    let col = self.word()?;
                    return Ok(Expr::Column {
                        table: Some(name),
                        name: col,
                    });
                }
                Ok(Expr::Column { table: None, name })
            }
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.unexpected("an expression"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str) -> Statement {
        let mut v = parse_sql(sql).unwrap();
        assert_eq!(v.len(), 1);
        v.pop().unwrap()
    }

    fn where_of(sql: &str) -> Expr {
        match one(sql) {
            Statement::Select(s) => s.filter.unwrap(),
            other => panic!("{other:?}"),
        }
    }

    fn col(n: &str) -> Box<Expr> {
        Box::new(Expr::Column {
            table: None,
            name: n.into(),
        })
    }

    fn int(i: i64) -> Box<Expr> {
        Box::new(Expr::Literal(Value::Int(i)))
    }

    #[test]
    fn precedence_and_binds_tighter_than_or() {
        let e = where_of("select * from t where a = 1 or b = 2 and c = 3");
        let Expr::Binary {
            op: BinOp::Or,
            right,
            ..
        } = e
        else {
            panic!()
        };
        assert!(matches!(*right, Expr::Binary { op: BinOp::And, .. }));
    }

    #[test]
    fn arithmetic_is_left_associative() {
        // 10 - 3 - 2 = (10 - 3) - 2
        let e = where_of("select 1 from t where x = 10 - 3 - 2");
        let Expr::Binary { right, .. } = e else {
            panic!()
        };
        assert_eq!(
            *right,
            Expr::Binary {
                op: BinOp::Sub,
                left: Box::new(Expr::Binary {
                    op: BinOp::Sub,
                    left: int(10),
                    right: int(3)
                }),
                right: int(2),
            }
        );
    }

    #[test]
    fn not_between_in_like_is_null() {
        let e = where_of("select 1 from t where not a between 1 and 2 and b not in (1, 2) and c like 'x%' and d is not null");
        let s = format!("{e:?}");
        assert!(
            s.contains("Between")
                && s.contains("InList")
                && s.contains("Like")
                && s.contains("IsNull")
        );
        assert!(matches!(e, Expr::Binary { op: BinOp::And, .. }));
    }

    #[test]
    fn full_select() {
        let st = one(
            "SELECT a.id, count(*) AS n FROM accounts a LEFT JOIN entries e ON e.account_id = a.id \
             WHERE a.id > $1 GROUP BY a.id HAVING count(*) > 1 ORDER BY n DESC, a.id LIMIT 10 OFFSET 5",
        );
        let Statement::Select(s) = st else { panic!() };
        assert_eq!(s.items.len(), 2);
        let from = s.from.unwrap();
        assert_eq!(from.first.alias.as_deref(), Some("a"));
        assert_eq!(from.joins[0].kind, JoinKind::Left);
        assert_eq!(s.group_by.len(), 1);
        assert!(s.having.is_some());
        assert!(s.order_by[0].desc && !s.order_by[1].desc);
        assert!(s.limit.is_some() && s.offset.is_some());
    }

    #[test]
    fn ddl_and_dml() {
        let st = one("create table if not exists e (id bigint primary key, acct varchar(32) not null, ok bool)");
        let Statement::CreateTable {
            columns,
            if_not_exists,
            ..
        } = st
        else {
            panic!()
        };
        assert!(if_not_exists && columns[0].primary_key && columns[1].not_null);
        let st = one("insert into e (id, acct) values (1, 'x'), ($1, $2) on conflict (id) do nothing returning id");
        let Statement::Insert {
            rows,
            on_conflict_do_nothing,
            returning,
            ..
        } = st
        else {
            panic!()
        };
        assert_eq!(rows.len(), 2);
        assert!(on_conflict_do_nothing);
        assert_eq!(returning.len(), 1);
        assert_eq!(
            parse_sql("begin; update e set ok = true where id = 1; commit")
                .unwrap()
                .len(),
            3
        );
        assert_eq!(one(""), Statement::Empty);
    }

    #[test]
    fn negative_literal_and_cast() {
        let e = where_of("select 1 from t where x = -5 and y = '7'::bigint");
        let Expr::Binary { left, right, .. } = e else {
            panic!()
        };
        assert!(
            matches!(*left, Expr::Binary { right: ref r, .. } if **r == Expr::Literal(Value::Int(-5)))
        );
        assert!(
            matches!(*right, Expr::Binary { right: ref r, .. } if matches!(**r, Expr::Cast { .. }))
        );
        let _ = col("x");
    }

    #[test]
    fn errors_have_sqlstate() {
        let e = parse_sql("select from").unwrap_err();
        assert_eq!(e.sqlstate(), "42601");
        let e = parse_sql("select 1.5").unwrap_err();
        assert_eq!(e.sqlstate(), "0A000");
    }
}
