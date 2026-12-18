//! Recursive descent for the Rel grammar.
//!
//! `postfix` is a loop. `NOT` binds tighter than `AND`, which binds tighter than
//! `OR`. Comparisons do not associate. `||` is concatenation and is looser than
//! `+`. Two bare names compared with `=` are attributes. Relation equality is
//! `EQ` or `NE`, or `=` after a relation-only token. `ident<…>::` is a
//! constructor; a `<` that does not close before `::` is a comparison, so
//! `status < city` stays a comparison. `_` is the wildcard. Key names are not
//! in the grammar; the catalog synthesizes `key_0`, `key_1`, ….

#![cfg_attr(not(test), allow(dead_code))]

mod token;

use token::{Kw, Lexer, Token, TokenKind};

use crate::ast::{
    AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CaseBody, CmpOp, DropKind, FieldPat, IndexClause,
    IndexProperty, Literal, Pattern, Program, ProjectList, RelCmpOp, RelExpr, ScalarExpr,
    Statement, TupleLit, TypeDef, UnaryOp, VariantDef, Write,
};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_KEY_ATTRIBUTES, MAX_TYPE_APP_DEPTH, MAX_TYPE_PARAMS};
use crate::value::{Heading, Ident, TypeRef};

/// Nested calls past this return a parse error. A debug test thread has a
/// 2 MiB stack, and depth 64 overflows it, so three hundred parentheses stay
/// a parse error.
const MAX_PARSE_DEPTH: u32 = 48;

impl Program {
    /// Parse a script. Each statement ends with `;`.
    ///
    /// `$1` is parameter 0. `$0` is a parse error. `:name` stays a named
    /// parameter until bind. A qualified attribute is in the tree; bind rejects it.
    pub fn parse(source: &str) -> Result<Self> {
        let mut parser = Parser::new(source)?;
        let program = parser.parse_program()?;
        parser.expect_eof()?;
        Ok(program)
    }
}

/// One relation expression, with no trailing tokens.
pub(crate) fn parse_expr(source: &str) -> Result<RelExpr> {
    let mut parser = Parser::new(source)?;
    let parsed = parser.parse_rel()?;
    parser.expect_eof()?;
    Ok(parsed.expr)
}

/// One scalar expression, with no trailing tokens.
pub(crate) fn parse_scalar(source: &str) -> Result<ScalarExpr> {
    let mut parser = Parser::new(source)?;
    let expr = parser.parse_scalar()?;
    parser.expect_eof()?;
    Ok(expr)
}

/// One type, with no trailing tokens. Catalog type names parse through here.
pub(crate) fn parse_type_only(source: &str) -> Result<TypeRef> {
    let mut parser = Parser::new(source)?;
    let ty = parser.parse_type_ref()?;
    parser.expect_eof()?;
    Ok(ty)
}

/// One boolean expression, with no trailing tokens.
pub(crate) fn parse_bool(source: &str) -> Result<BoolExpr> {
    let mut parser = Parser::new(source)?;
    let expr = parser.parse_or()?;
    parser.expect_eof()?;
    Ok(expr)
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    cur: Token,
    depth: u32,
}

#[derive(Clone)]
struct Mark {
    point: (usize, u32, u32),
    cur: Token,
    depth: u32,
}

/// A relation expression plus whether it consumed a relation-only token.
struct RelParsed {
    expr: RelExpr,
    relational: bool,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> Result<Self> {
        let mut lexer = Lexer::new(source);
        let cur = lexer.next_token()?;
        Ok(Self {
            lexer,
            cur,
            depth: 0,
        })
    }

    fn parse_program(&mut self) -> Result<Program> {
        let mut statements = Vec::new();
        while !self.at_eof() {
            statements.push(self.parse_statement()?);
            self.expect_punct(TokenKind::Semi)?;
        }
        Ok(Program { statements })
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.eat_kw(Kw::Explain)? {
            return Ok(Statement::Explain(Box::new(self.parse_statement_body()?)));
        }
        self.parse_statement_body()
    }

    fn parse_statement_body(&mut self) -> Result<Statement> {
        if self.at_kw(Kw::Type) {
            return Ok(Statement::TypeDef(self.parse_type_def()?));
        }
        if self.at_kw(Kw::Relation) && !self.peek_punct(TokenKind::LBrace) {
            return Ok(Statement::RelationDef(self.parse_rel_def()?));
        }
        if self.at_kw(Kw::View) {
            return self.parse_view();
        }
        if self.at_kw(Kw::Operator) {
            return self.parse_operator();
        }
        if self.at_kw(Kw::Index) {
            return self.parse_index();
        }
        if self.at_kw(Kw::Constraint) {
            return self.parse_constraint();
        }
        if self.at_kw(Kw::Drop) {
            return self.parse_drop();
        }
        if self.at_kw(Kw::Rename) {
            return self.parse_rename_relation();
        }
        if self.at_kw(Kw::Set) {
            return self.parse_set_user();
        }
        if self.at_kw(Kw::Check) {
            return self.parse_check();
        }
        if self.at_kw(Kw::Insert)
            || self.at_kw(Kw::Delete)
            || self.at_kw(Kw::Update)
            || self.starts_assign()
        {
            return Ok(Statement::Writes(self.parse_writes()?));
        }
        Ok(Statement::Expr(self.parse_rel()?.expr))
    }

    fn parse_type_def(&mut self) -> Result<TypeDef> {
        self.expect_kw(Kw::Type)?;
        let name = self.parse_ident()?;
        if self.at_punct(TokenKind::Lt) || self.at_kw(Kw::Union) {
            return self.parse_union_type(name);
        }
        self.expect_kw(Kw::Possrep)?;
        self.expect_punct(TokenKind::LBrace)?;
        let rep = self.parse_possrep_rep()?;
        self.expect_punct(TokenKind::RBrace)?;
        let constraint = self.parse_optional_constraint()?;
        Ok(TypeDef::Possrep {
            name,
            rep,
            constraint,
        })
    }

    fn parse_union_type(&mut self, name: Ident) -> Result<TypeDef> {
        let params = if self.at_punct(TokenKind::Lt) {
            self.parse_type_params()?
        } else {
            Vec::new()
        };
        self.expect_kw(Kw::Union)?;
        self.expect_punct(TokenKind::LBrace)?;
        let mut variants = vec![self.parse_variant()?];
        let mut seen = std::collections::BTreeSet::from([variants[0].name.clone()]);
        while self.eat_punct(TokenKind::Comma)? {
            let variant = self.parse_variant()?;
            if !seen.insert(variant.name.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate variant `{}`",
                    variant.name
                )));
            }
            variants.push(variant);
        }
        self.expect_punct(TokenKind::RBrace)?;
        let constraint = self.parse_optional_constraint()?;
        Ok(TypeDef::Union {
            name,
            params,
            variants,
            constraint,
        })
    }

    fn parse_type_params(&mut self) -> Result<Vec<Ident>> {
        self.expect_punct(TokenKind::Lt)?;
        let mut params = vec![self.parse_ident()?];
        let mut seen = std::collections::BTreeSet::from([params[0].clone()]);
        while self.eat_punct(TokenKind::Comma)? {
            let param = self.parse_ident()?;
            if !seen.insert(param.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate type parameter `{param}`"
                )));
            }
            params.push(param);
        }
        self.expect_punct(TokenKind::Gt)?;
        if params.len() > MAX_TYPE_PARAMS {
            return Err(Error::type_error(format!(
                "a sum has {} type parameters; the maximum is {MAX_TYPE_PARAMS}",
                params.len()
            )));
        }
        Ok(params)
    }

    fn parse_variant(&mut self) -> Result<VariantDef> {
        let name = self.parse_ident()?;
        let fields = if self.eat_punct(TokenKind::LBrace)? {
            let mut fields = vec![self.parse_typed_field()?];
            while self.eat_punct(TokenKind::Comma)? {
                fields.push(self.parse_typed_field()?);
            }
            self.expect_punct(TokenKind::RBrace)?;
            fields
        } else {
            Vec::new()
        };
        Ok(VariantDef { name, fields })
    }

    fn parse_typed_field(&mut self) -> Result<(Ident, TypeRef)> {
        let name = self.parse_ident()?;
        let ty = self.parse_type_ref()?;
        Ok((name, ty))
    }

    fn parse_possrep_rep(&mut self) -> Result<TypeRef> {
        if self.eat_kw(Kw::Dec)? {
            return self.finish_dec();
        }
        if let Some(name) = self.cur.kind.builtin_type() {
            self.bump()?;
            return Ok(TypeRef::named(Ident::builtin(name)));
        }
        Err(self.error("expected BOOL, INT, TEXT, BYTES, or DEC"))
    }

    fn parse_optional_constraint(&mut self) -> Result<Option<BoolExpr>> {
        if self.eat_kw(Kw::Constraint)? {
            Ok(Some(self.parse_or()?))
        } else {
            Ok(None)
        }
    }

    fn parse_rel_def(&mut self) -> Result<crate::ast::RelationDef> {
        self.expect_kw(Kw::Relation)?;
        let name = self.parse_name()?;
        let attrs = self.parse_brace_fields()?;
        self.expect_punct(TokenKind::LBrace)?;
        let mut keys = vec![self.parse_one_key()?];
        while self.eat_punct(TokenKind::Comma)? {
            keys.push(self.parse_one_key()?);
        }
        self.expect_punct(TokenKind::RBrace)?;
        Ok(crate::ast::RelationDef { name, attrs, keys })
    }

    fn parse_one_key(&mut self) -> Result<Vec<Ident>> {
        self.expect_kw(Kw::Key)?;
        let attrs = self.parse_brace_names()?;
        if attrs.len() > MAX_KEY_ATTRIBUTES {
            return Err(self.error(format!(
                "a key has {} attributes; the maximum is {MAX_KEY_ATTRIBUTES}",
                attrs.len()
            )));
        }
        let mut seen = std::collections::BTreeSet::new();
        for attr in &attrs {
            if !seen.insert(attr.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate key attribute `{attr}`"
                )));
            }
        }
        Ok(attrs)
    }

    fn parse_view(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::View)?;
        let name = self.parse_name()?;
        self.expect_kw(Kw::As)?;
        let query = self.parse_rel()?.expr;
        Ok(Statement::ViewDef { name, query })
    }

    fn parse_operator(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Operator)?;
        let name = self.parse_ident()?;
        self.expect_punct(TokenKind::LParen)?;
        let mut params = Vec::new();
        if !self.at_punct(TokenKind::RParen) {
            params.push(self.parse_param()?);
            while self.eat_punct(TokenKind::Comma)? {
                params.push(self.parse_param()?);
            }
        }
        self.expect_punct(TokenKind::RParen)?;
        let mut seen = std::collections::BTreeSet::new();
        for (param, _) in &params {
            if !seen.insert(param.clone()) {
                return Err(Error::type_error(format!("duplicate parameter `{param}`")));
            }
        }
        self.expect_kw(Kw::Returns)?;
        let returns = self.parse_operator_return()?;
        self.expect_punct(TokenKind::Semi)?;
        let body = match &returns {
            crate::ast::OperatorReturn::Relation(_) => {
                crate::ast::OperatorBody::Rel(self.parse_rel()?.expr)
            }
            crate::ast::OperatorReturn::Scalar(ty) if is_bool_type(ty) => {
                crate::ast::OperatorBody::Bool(self.parse_or()?)
            }
            crate::ast::OperatorReturn::Scalar(_) => {
                crate::ast::OperatorBody::Scalar(self.parse_scalar()?)
            }
        };
        Ok(Statement::OperatorDef {
            name,
            params,
            returns,
            body,
        })
    }

    fn parse_param(&mut self) -> Result<(crate::value::Ident, crate::value::TypeRef)> {
        let name = self.parse_ident()?;
        let ty = self.parse_type_ref()?;
        Ok((name, ty))
    }

    fn parse_operator_return(&mut self) -> Result<crate::ast::OperatorReturn> {
        if self.eat_kw(Kw::Relation)? {
            let attrs = self.parse_brace_fields()?;
            let heading = crate::value::Heading::try_new(attrs).map_err(|err| self.located(err))?;
            return Ok(crate::ast::OperatorReturn::Relation(heading));
        }
        Ok(crate::ast::OperatorReturn::Scalar(self.parse_type_ref()?))
    }

    fn parse_index(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Index)?;
        let name = self.parse_ident()?;
        self.expect_kw(Kw::On)?;
        let rel = self.parse_name()?;
        let attrs = self.parse_brace_names()?;
        let clause = self.parse_index_clause()?;
        Ok(Statement::IndexDef {
            name,
            rel,
            attrs,
            clause,
        })
    }

    fn parse_index_clause(&mut self) -> Result<IndexClause> {
        let property = if self.eat_kw(Kw::Distinct)? {
            Some(IndexProperty::Distinct)
        } else if self.eat_kw(Kw::Sort)? {
            Some(IndexProperty::Sort)
        } else {
            None
        };
        if property.is_none() && !self.at_kw(Kw::By) {
            return Ok(IndexClause::Default);
        }
        self.expect_kw(Kw::By)?;
        Ok(IndexClause::Named {
            property,
            method: self.expect_text()?,
        })
    }

    fn expect_text(&mut self) -> Result<String> {
        if matches!(self.cur.kind, TokenKind::Text(_)) {
            let TokenKind::Text(text) = self.take()?.kind else {
                return Err(self.error("expected text"));
            };
            return Ok(text);
        }
        Err(self.error(format!("expected text, found {}", self.found())))
    }

    fn parse_constraint(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Constraint)?;
        let name = self.parse_ident()?;
        let pred = self.parse_or()?;
        Ok(Statement::ConstraintDef { name, pred })
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Drop)?;
        let kind = if self.eat_kw(Kw::Relation)? {
            DropKind::Relation
        } else if self.eat_kw(Kw::View)? {
            DropKind::View
        } else if self.eat_kw(Kw::Index)? {
            DropKind::Index
        } else if self.eat_kw(Kw::Constraint)? {
            DropKind::Constraint
        } else if self.eat_kw(Kw::Type)? {
            DropKind::Type
        } else if self.eat_kw(Kw::Operator)? {
            DropKind::Operator
        } else {
            return Err(self.error("expected RELATION, VIEW, INDEX, CONSTRAINT, TYPE, or OPERATOR"));
        };
        let name = self.parse_name()?;
        Ok(Statement::Drop { kind, name })
    }

    fn parse_rename_relation(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Rename)?;
        self.expect_kw(Kw::Relation)?;
        let from = self.parse_name()?;
        self.expect_kw(Kw::To)?;
        let to = self.parse_name()?;
        Ok(Statement::RenameRelation { from, to })
    }

    fn parse_set_user(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Set)?;
        self.expect_kw(Kw::UserVersion)?;
        Ok(Statement::SetUserVersion(self.expect_i64()?))
    }

    fn parse_check(&mut self) -> Result<Statement> {
        self.expect_kw(Kw::Check)?;
        self.expect_kw(Kw::Database)?;
        Ok(Statement::CheckDatabase)
    }

    fn parse_writes(&mut self) -> Result<Vec<Write>> {
        let mut arms = vec![self.parse_write()?];
        while self.eat_punct(TokenKind::Comma)? {
            arms.push(self.parse_write()?);
        }
        Ok(arms)
    }

    fn parse_write(&mut self) -> Result<Write> {
        if self.eat_kw(Kw::Insert)? {
            let target = self.parse_name()?;
            let expr = self.parse_rel()?.expr;
            return Ok(Write::Insert { target, expr });
        }
        if self.eat_kw(Kw::Delete)? {
            let target = self.parse_name()?;
            let pred = if self.eat_kw(Kw::Where)? {
                Some(self.parse_or()?)
            } else {
                None
            };
            return Ok(Write::Delete { target, pred });
        }
        if self.eat_kw(Kw::Update)? {
            let target = self.parse_name()?;
            let pred = if self.eat_kw(Kw::Where)? {
                Some(self.parse_or()?)
            } else {
                None
            };
            self.expect_punct(TokenKind::LParen)?;
            let sets = self.parse_sets()?;
            self.expect_punct(TokenKind::RParen)?;
            return Ok(Write::Update { target, pred, sets });
        }
        let target = self.parse_name()?;
        self.expect_punct(TokenKind::ColonEq)?;
        let expr = self.parse_rel()?.expr;
        Ok(Write::Assign { target, expr })
    }

    fn parse_sets(&mut self) -> Result<Vec<(Ident, ScalarExpr)>> {
        let mut sets = vec![self.parse_set()?];
        while self.eat_punct(TokenKind::Comma)? {
            sets.push(self.parse_set()?);
        }
        Ok(sets)
    }

    fn parse_set(&mut self) -> Result<(Ident, ScalarExpr)> {
        let name = self.parse_ident()?;
        self.expect_punct(TokenKind::ColonEq)?;
        Ok((name, self.parse_scalar()?))
    }

    fn parse_rel(&mut self) -> Result<RelParsed> {
        self.enter()?;
        let result = self.parse_with();
        self.depth -= 1;
        result
    }

    fn parse_with(&mut self) -> Result<RelParsed> {
        if !self.eat_kw(Kw::With)? {
            return self.parse_union();
        }
        let name = self.parse_ident()?;
        self.expect_punct(TokenKind::ColonEq)?;
        let value = self.parse_rel()?;
        self.expect_punct(TokenKind::Colon)?;
        let body = self.parse_rel()?;
        Ok(RelParsed {
            expr: RelExpr::Let {
                name,
                value: Box::new(value.expr),
                body: Box::new(body.expr),
            },
            relational: true,
        })
    }

    fn parse_union(&mut self) -> Result<RelParsed> {
        let mut left = self.parse_join()?;
        while let Some(op) = self.union_op() {
            self.bump()?;
            let right = self.parse_join()?;
            let expr = match op {
                UnionOp::Union => RelExpr::Union(Box::new(left.expr), Box::new(right.expr)),
                UnionOp::Intersect => RelExpr::Intersect(Box::new(left.expr), Box::new(right.expr)),
                UnionOp::Minus => RelExpr::Minus(Box::new(left.expr), Box::new(right.expr)),
            };
            left = RelParsed {
                expr,
                relational: true,
            };
        }
        Ok(left)
    }

    fn parse_join(&mut self) -> Result<RelParsed> {
        let head = self.parse_head()?;
        let mut left = self.parse_postfix_tail(head)?;
        loop {
            let op = if self.eat_kw(Kw::Join)? {
                JoinOp::Join
            } else if self.eat_kw(Kw::Times)? {
                JoinOp::Times
            } else if self.eat_kw(Kw::Matching)? {
                JoinOp::Matching
            } else if self.at_kw(Kw::Not) && self.peek_kw(Kw::Matching)? {
                self.bump()?;
                self.bump()?;
                JoinOp::NotMatching
            } else {
                break;
            };
            let head = self.parse_head()?;
            let right = self.parse_postfix_tail(head)?;
            let expr = match op {
                JoinOp::Join => RelExpr::Join(Box::new(left.expr), Box::new(right.expr)),
                JoinOp::Times => RelExpr::Times(Box::new(left.expr), Box::new(right.expr)),
                JoinOp::Matching => RelExpr::Matching(Box::new(left.expr), Box::new(right.expr)),
                JoinOp::NotMatching => {
                    RelExpr::NotMatching(Box::new(left.expr), Box::new(right.expr))
                }
            };
            left = RelParsed {
                expr,
                relational: true,
            };
        }
        Ok(left)
    }

    fn parse_head(&mut self) -> Result<RelParsed> {
        if self.eat_kw(Kw::Summarize)? {
            return self.parse_summarize();
        }
        if self.eat_kw(Kw::TClose)? {
            return self.parse_tclose();
        }
        self.parse_primary()
    }

    fn parse_tclose(&mut self) -> Result<RelParsed> {
        let mut input = self.parse_primary()?;
        while self.starts_tclose_postfix() {
            input.expr = self.one_postfix(input.expr)?;
            input.relational = true;
        }
        let names = self.parse_brace_names()?;
        if names.len() != 2 {
            return Err(self.error("TCLOSE needs exactly two attributes"));
        }
        Ok(RelParsed {
            expr: RelExpr::TClose {
                input: Box::new(input.expr),
                from: names[0].clone(),
                to: names[1].clone(),
            },
            relational: true,
        })
    }

    /// Postfix operators that can sit between `TCLOSE` and its attribute list.
    ///
    /// A bare `{` is that list, not a projection. Project the input in parentheses.
    fn starts_tclose_postfix(&self) -> bool {
        self.at_kw(Kw::Where)
            || self.at_kw(Kw::Rename)
            || self.at_kw(Kw::Extend)
            || self.at_kw(Kw::Group)
            || self.at_kw(Kw::Ungroup)
            || self.at_kw(Kw::Wrap)
            || self.at_kw(Kw::Unwrap)
            || self.at_kw(Kw::Top)
    }

    fn parse_summarize(&mut self) -> Result<RelParsed> {
        let primary = self.parse_primary()?;
        let input = self.parse_postfix_tail(primary)?;
        let by = if self.eat_kw(Kw::By)? {
            self.parse_brace_names()?
        } else {
            Vec::new()
        };
        self.expect_punct(TokenKind::Colon)?;
        self.expect_punct(TokenKind::LBrace)?;
        let mut aggs = vec![self.parse_agg()?];
        while self.eat_punct(TokenKind::Comma)? {
            aggs.push(self.parse_agg()?);
        }
        self.expect_punct(TokenKind::RBrace)?;
        Ok(RelParsed {
            expr: RelExpr::Summarize {
                input: Box::new(input.expr),
                by,
                aggs,
            },
            relational: true,
        })
    }

    fn parse_agg(&mut self) -> Result<AggItem> {
        let name = self.parse_ident()?;
        self.expect_punct(TokenKind::ColonEq)?;
        let func = self.parse_agg_func()?;
        self.expect_punct(TokenKind::LParen)?;
        let arg = if func == AggFunc::Count {
            None
        } else {
            Some(self.parse_scalar()?)
        };
        self.expect_punct(TokenKind::RParen)?;
        Ok(AggItem { name, func, arg })
    }

    fn parse_agg_func(&mut self) -> Result<AggFunc> {
        let func = if self.eat_kw(Kw::Count)? {
            AggFunc::Count
        } else if self.eat_kw(Kw::Sum)? {
            AggFunc::Sum
        } else if self.eat_kw(Kw::Min)? {
            AggFunc::Min
        } else if self.eat_kw(Kw::Max)? {
            AggFunc::Max
        } else if self.eat_kw(Kw::And)? {
            AggFunc::And
        } else if self.eat_kw(Kw::Or)? {
            AggFunc::Or
        } else {
            return Err(self.error("expected COUNT, SUM, MIN, MAX, AND, or OR"));
        };
        Ok(func)
    }

    fn parse_postfix_tail(&mut self, mut parsed: RelParsed) -> Result<RelParsed> {
        while self.starts_postfix() {
            parsed.expr = self.one_postfix(parsed.expr)?;
            parsed.relational = true;
        }
        Ok(parsed)
    }

    fn starts_postfix(&self) -> bool {
        self.at_kw(Kw::Where)
            || self.at_punct(TokenKind::LBrace)
            || self.at_kw(Kw::Rename)
            || self.at_kw(Kw::Extend)
            || self.at_kw(Kw::Group)
            || self.at_kw(Kw::Ungroup)
            || self.at_kw(Kw::Wrap)
            || self.at_kw(Kw::Unwrap)
            || self.at_kw(Kw::Top)
    }

    fn one_postfix(&mut self, input: RelExpr) -> Result<RelExpr> {
        if self.eat_kw(Kw::Where)? {
            let pred = self.parse_or()?;
            return Ok(RelExpr::Restrict {
                input: Box::new(input),
                pred: Box::new(pred),
            });
        }
        if self.at_punct(TokenKind::LBrace) {
            return self.parse_projection(input);
        }
        if self.eat_kw(Kw::Rename)? {
            self.expect_punct(TokenKind::LBrace)?;
            let mut map = vec![self.parse_rename_pair()?];
            while self.eat_punct(TokenKind::Comma)? {
                map.push(self.parse_rename_pair()?);
            }
            self.expect_punct(TokenKind::RBrace)?;
            return Ok(RelExpr::Rename {
                input: Box::new(input),
                map,
            });
        }
        if self.eat_kw(Kw::Extend)? {
            self.expect_punct(TokenKind::LBrace)?;
            let items = self.parse_sets()?;
            self.expect_punct(TokenKind::RBrace)?;
            return Ok(RelExpr::Extend {
                input: Box::new(input),
                items,
            });
        }
        if self.eat_kw(Kw::Group)? {
            let cols = self.parse_brace_names()?;
            self.expect_kw(Kw::As)?;
            let as_name = self.parse_ident()?;
            return Ok(RelExpr::Group {
                input: Box::new(input),
                cols,
                as_name,
            });
        }
        if self.eat_kw(Kw::Ungroup)? {
            return Ok(RelExpr::Ungroup {
                input: Box::new(input),
                attr: self.parse_ident()?,
            });
        }
        if self.eat_kw(Kw::Wrap)? {
            let cols = self.parse_brace_names()?;
            self.expect_kw(Kw::As)?;
            let as_name = self.parse_ident()?;
            return Ok(RelExpr::Wrap {
                input: Box::new(input),
                cols,
                as_name,
            });
        }
        if self.eat_kw(Kw::Unwrap)? {
            return Ok(RelExpr::Unwrap {
                input: Box::new(input),
                attr: self.parse_ident()?,
            });
        }
        if self.eat_kw(Kw::Top)? {
            let end = self.parse_scalar()?;
            let (from, to) = if self.eat_kw(Kw::To)? {
                (end, self.parse_scalar()?)
            } else {
                (ScalarExpr::Lit(Literal::Int(0)), end)
            };
            self.expect_kw(Kw::By)?;
            let by = self.parse_brace_names()?;
            let ord = if self.eat_kw(Kw::As)? {
                Some(self.parse_ident()?)
            } else {
                None
            };
            return Ok(RelExpr::Top {
                input: Box::new(input),
                from,
                to,
                by,
                ord,
            });
        }
        Err(self.error("expected a postfix operator"))
    }

    fn parse_projection(&mut self, input: RelExpr) -> Result<RelExpr> {
        self.expect_punct(TokenKind::LBrace)?;
        let cols = if self.eat_kw(Kw::All)? {
            self.expect_kw(Kw::But)?;
            let names = self.parse_names()?;
            self.expect_punct(TokenKind::RBrace)?;
            ProjectList::AllBut(names)
        } else {
            let names = self.parse_names()?;
            self.expect_punct(TokenKind::RBrace)?;
            ProjectList::Only(names)
        };
        Ok(RelExpr::Project {
            input: Box::new(input),
            cols,
        })
    }

    fn parse_rename_pair(&mut self) -> Result<(Ident, Ident)> {
        let from = self.parse_ident()?;
        self.expect_kw(Kw::As)?;
        Ok((from, self.parse_ident()?))
    }

    fn parse_primary(&mut self) -> Result<RelParsed> {
        if self.eat_kw(Kw::TableDee)? {
            return Ok(RelParsed {
                expr: RelExpr::Dee,
                relational: true,
            });
        }
        if self.eat_kw(Kw::TableDum)? {
            return Ok(RelParsed {
                expr: RelExpr::Dum,
                relational: true,
            });
        }
        if self.at_kw(Kw::Relation) {
            return Ok(RelParsed {
                expr: self.parse_relation_literal()?,
                relational: true,
            });
        }
        if self.at_current_tuple() {
            self.bump()?;
            return Ok(RelParsed {
                expr: RelExpr::Current,
                relational: true,
            });
        }
        if self.eat_punct(TokenKind::LParen)? {
            let inner = self.parse_rel()?;
            self.expect_punct(TokenKind::RParen)?;
            return Ok(inner);
        }
        if self.at_name() {
            let name = self.parse_name()?;
            if self.eat_punct(TokenKind::LParen)? {
                let args = self.parse_call_args()?;
                return Ok(RelParsed {
                    expr: RelExpr::Apply { name, args },
                    relational: true,
                });
            }
            return Ok(RelParsed {
                expr: RelExpr::Var(name),
                relational: false,
            });
        }
        Err(self.error("expected a relation expression"))
    }

    fn parse_relation_literal(&mut self) -> Result<RelExpr> {
        self.expect_kw(Kw::Relation)?;
        self.expect_punct(TokenKind::LBrace)?;
        if self.at_kw(Kw::Tuple) {
            let mut tuples = vec![self.parse_tuple()?];
            while self.eat_punct(TokenKind::Comma)? {
                tuples.push(self.parse_tuple()?);
            }
            self.expect_punct(TokenKind::RBrace)?;
            self.same_tuple_names(&tuples)?;
            return Ok(RelExpr::Literal {
                heading: None,
                tuples,
            });
        }
        let attrs = self.parse_fields_after_open()?;
        self.expect_punct(TokenKind::RBrace)?;
        let heading = Heading::try_new(attrs).map_err(|err| self.located(err))?;
        self.expect_punct(TokenKind::LBrace)?;
        let mut tuples = Vec::new();
        if !self.at_punct(TokenKind::RBrace) {
            tuples.push(self.parse_tuple()?);
            while self.eat_punct(TokenKind::Comma)? {
                tuples.push(self.parse_tuple()?);
            }
        }
        self.expect_punct(TokenKind::RBrace)?;
        for tuple in &tuples {
            let names: Vec<&Ident> = tuple.fields.iter().map(|(name, _)| name).collect();
            let heading_names: Vec<&Ident> =
                heading.attrs().iter().map(|attr| &attr.name).collect();
            if names != heading_names {
                return Err(self.error("tuple fields must match the relation heading in order"));
            }
        }
        Ok(RelExpr::Literal {
            heading: Some(heading),
            tuples,
        })
    }

    fn parse_tuple(&mut self) -> Result<TupleLit> {
        self.expect_kw(Kw::Tuple)?;
        self.expect_punct(TokenKind::LBrace)?;
        let mut fields = Vec::new();
        if !self.at_punct(TokenKind::RBrace) {
            fields.push(self.parse_field_init()?);
            while self.eat_punct(TokenKind::Comma)? {
                fields.push(self.parse_field_init()?);
            }
        }
        self.expect_punct(TokenKind::RBrace)?;
        Ok(TupleLit { fields })
    }

    fn parse_call_args(&mut self) -> Result<Vec<ScalarExpr>> {
        let mut args = Vec::new();
        if !self.at_punct(TokenKind::RParen) {
            args.push(self.parse_scalar()?);
            while self.eat_punct(TokenKind::Comma)? {
                args.push(self.parse_scalar()?);
            }
        }
        self.expect_punct(TokenKind::RParen)?;
        Ok(args)
    }

    fn at_ident_call(&self) -> bool {
        matches!(self.cur.kind, TokenKind::Ident(_)) && self.peek_punct(TokenKind::LParen)
    }

    fn parse_field_init(&mut self) -> Result<(Ident, ScalarExpr)> {
        let name = self.parse_ident()?;
        Ok((name, self.parse_scalar()?))
    }

    fn same_tuple_names(&self, tuples: &[TupleLit]) -> Result<()> {
        let Some(first) = tuples.first() else {
            return Err(self.error("an inferred relation literal needs at least one tuple"));
        };
        let names: Vec<&Ident> = first.fields.iter().map(|(name, _)| name).collect();
        for tuple in tuples.iter().skip(1) {
            let same = tuple.fields.len() == names.len()
                && tuple
                    .fields
                    .iter()
                    .map(|(name, _)| name)
                    .zip(names.iter().copied())
                    .all(|(name, expected)| name == expected);
            if !same {
                return Err(Error::type_error(
                    "tuples in one literal must use the same field names in the same order",
                ));
            }
        }
        Ok(())
    }

    fn parse_or(&mut self) -> Result<BoolExpr> {
        self.enter()?;
        let result = self.parse_or_inner();
        self.depth -= 1;
        result
    }

    fn parse_or_inner(&mut self) -> Result<BoolExpr> {
        let mut left = self.parse_and()?;
        while self.eat_kw(Kw::Or)? {
            left = BoolExpr::Or(Box::new(left), Box::new(self.parse_and()?));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<BoolExpr> {
        let mut left = self.parse_not()?;
        while self.eat_kw(Kw::And)? {
            left = BoolExpr::And(Box::new(left), Box::new(self.parse_not()?));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<BoolExpr> {
        if !self.eat_kw(Kw::Not)? {
            return self.parse_bool_atom();
        }
        self.enter()?;
        let inner = self.parse_not();
        self.depth -= 1;
        Ok(BoolExpr::Not(Box::new(inner?)))
    }

    fn parse_bool_atom(&mut self) -> Result<BoolExpr> {
        if self.at_kw(Kw::Exists) {
            return self.parse_exists();
        }
        if self.at_kw(Kw::Case) {
            return self.parse_bool_case();
        }
        if self.at_punct(TokenKind::LParen) {
            return self.parse_paren_predicate();
        }
        if (self.at_kw(Kw::True) || self.at_kw(Kw::False)) && !self.bool_lit_continues()? {
            let value = self.at_kw(Kw::True);
            self.bump()?;
            return Ok(BoolExpr::Lit(value));
        }
        if self.forced_rel() || self.at_current_tuple() || self.name_starts_relation()? {
            let rel = self.parse_rel()?;
            return self.finish_rel_predicate(rel);
        }
        if self.at_ident_call() {
            let mark = self.mark();
            if let Ok(rel) = self.parse_rel()
                && rel.relational
                && (self.cur.kind.is_rel_cmp_kw()
                    || self.at_punct(TokenKind::Eq)
                    || self.at_punct(TokenKind::Ne))
            {
                return self.finish_rel_predicate(rel);
            }
            self.restore(mark);
        }
        let scalar = self.parse_scalar()?;
        self.finish_scalar_predicate(scalar)
    }

    fn parse_exists(&mut self) -> Result<BoolExpr> {
        self.expect_kw(Kw::Exists)?;
        self.expect_punct(TokenKind::LParen)?;
        let rel = self.parse_rel()?;
        self.expect_punct(TokenKind::RParen)?;
        Ok(BoolExpr::Exists(Box::new(rel.expr)))
    }

    fn parse_bool_case(&mut self) -> Result<BoolExpr> {
        self.expect_kw(Kw::Case)?;
        let scrutinee = self.parse_scalar()?;
        let mut arms = vec![self.parse_bool_arm()?];
        while self.at_kw(Kw::When) {
            arms.push(self.parse_bool_arm()?);
        }
        self.expect_kw(Kw::End)?;
        Ok(BoolExpr::Case {
            scrutinee: Box::new(scrutinee),
            arms,
        })
    }

    fn parse_bool_arm(&mut self) -> Result<CaseArm> {
        self.expect_kw(Kw::When)?;
        let pattern = self.parse_pattern()?;
        let guard = if self.eat_kw(Kw::If)? {
            Some(Box::new(self.parse_or()?))
        } else {
            None
        };
        self.expect_kw(Kw::Then)?;
        Ok(CaseArm {
            pattern,
            guard,
            body: CaseBody::Bool(Box::new(self.parse_or()?)),
        })
    }

    /// `(…)` in boolean position. The inside is a predicate, a relation, or a scalar.
    fn parse_paren_predicate(&mut self) -> Result<BoolExpr> {
        self.expect_punct(TokenKind::LParen)?;
        let origin = self.mark();
        if let Ok(pred) = self.parse_or()
            && self.at_punct(TokenKind::RParen)
        {
            self.bump()?;
            return Ok(pred);
        }
        self.restore(origin.clone());
        if let Ok(rel) = self.parse_rel()
            && rel.relational
            && self.at_punct(TokenKind::RParen)
        {
            self.bump()?;
            return self.finish_rel_predicate(rel);
        }
        self.restore(origin);
        let scalar = self.parse_scalar()?;
        self.expect_punct(TokenKind::RParen)?;
        self.finish_scalar_predicate(scalar)
    }

    fn finish_rel_predicate(&mut self, left: RelParsed) -> Result<BoolExpr> {
        let op = if let Some(op) = self.rel_cmp_op() {
            self.bump()?;
            op
        } else if left.relational && self.at_punct(TokenKind::Eq) {
            self.bump()?;
            RelCmpOp::Eq
        } else if left.relational && self.at_punct(TokenKind::Ne) {
            self.bump()?;
            RelCmpOp::Ne
        } else {
            return Err(self.error("expected a relation comparison"));
        };
        let right = self.parse_rel()?;
        if self.cur.kind.is_rel_cmp_kw() || self.cur.kind.is_cmp() {
            return Err(self.error("comparisons are not associative"));
        }
        Ok(BoolExpr::RelCmp(
            Box::new(left.expr),
            op,
            Box::new(right.expr),
        ))
    }

    fn finish_scalar_predicate(&mut self, left: ScalarExpr) -> Result<BoolExpr> {
        if matches!(left, ScalarExpr::Selector { .. } | ScalarExpr::Apply { .. })
            && !self.cur.kind.is_cmp()
            && !self.at_kw(Kw::Is)
            && !self.at_kw(Kw::StartsWith)
        {
            return Ok(BoolExpr::Value(left));
        }
        if self.eat_kw(Kw::Is)? {
            let pred = self.parse_is_tail(left)?;
            if self.cur.kind.is_cmp() || self.at_kw(Kw::Is) || self.at_kw(Kw::StartsWith) {
                return Err(self.error("comparisons are not associative"));
            }
            return Ok(pred);
        }
        if self.eat_kw(Kw::StartsWith)? {
            let right = self.parse_scalar()?;
            if self.cur.kind.is_cmp() || self.at_kw(Kw::Is) || self.at_kw(Kw::StartsWith) {
                return Err(self.error("comparisons are not associative"));
            }
            return Ok(BoolExpr::StartsWith(left, right));
        }
        let op = self.expect_cmp()?;
        let right = self.parse_scalar()?;
        if self.cur.kind.is_cmp() || self.at_kw(Kw::Is) || self.at_kw(Kw::StartsWith) {
            return Err(self.error("comparisons are not associative"));
        }
        Ok(BoolExpr::Cmp(left, op, right))
    }

    fn parse_is_tail(&mut self, scrutinee: ScalarExpr) -> Result<BoolExpr> {
        let (ty, args) = self.parse_applied_name()?;
        self.expect_punct(TokenKind::ColonColon)?;
        let variant = self.parse_ident()?;
        Ok(BoolExpr::Is {
            scrutinee,
            ty,
            args,
            variant,
        })
    }

    fn parse_scalar(&mut self) -> Result<ScalarExpr> {
        self.enter()?;
        let result = self.parse_if();
        self.depth -= 1;
        result
    }

    fn parse_if(&mut self) -> Result<ScalarExpr> {
        if !self.eat_kw(Kw::If)? {
            return self.parse_concat();
        }
        let cond = self.parse_or()?;
        self.expect_kw(Kw::Then)?;
        let then_ = self.parse_scalar()?;
        self.expect_kw(Kw::Else)?;
        let else_ = self.parse_scalar()?;
        self.expect_kw(Kw::End)?;
        Ok(ScalarExpr::If {
            cond: Box::new(cond),
            then_: Box::new(then_),
            else_: Box::new(else_),
        })
    }

    fn parse_concat(&mut self) -> Result<ScalarExpr> {
        let mut left = self.parse_sum()?;
        while self.eat_punct(TokenKind::Concat)? {
            left = ScalarExpr::Binary {
                op: BinOp::Concat,
                left: Box::new(left),
                right: Box::new(self.parse_sum()?),
            };
        }
        Ok(left)
    }

    fn parse_sum(&mut self) -> Result<ScalarExpr> {
        let mut left = self.parse_product()?;
        loop {
            let op = if self.eat_punct(TokenKind::Plus)? {
                BinOp::Add
            } else if self.eat_punct(TokenKind::Minus)? {
                BinOp::Sub
            } else {
                break;
            };
            left = ScalarExpr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(self.parse_product()?),
            };
        }
        Ok(left)
    }

    fn parse_product(&mut self) -> Result<ScalarExpr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.eat_punct(TokenKind::Star)? {
                BinOp::Mul
            } else if self.eat_punct(TokenKind::Slash)? {
                BinOp::Div
            } else {
                break;
            };
            left = ScalarExpr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(self.parse_unary()?),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<ScalarExpr> {
        if !self.eat_punct(TokenKind::Minus)? {
            return self.parse_scalar_primary();
        }
        self.enter()?;
        let expr = self.parse_unary();
        self.depth -= 1;
        Ok(ScalarExpr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(expr?),
        })
    }

    fn parse_scalar_primary(&mut self) -> Result<ScalarExpr> {
        if self.at_kw(Kw::Tuple) && self.peek_punct(TokenKind::LBrace) {
            let tuple = self.parse_tuple()?;
            return Ok(ScalarExpr::Tuple(tuple.fields));
        }
        if self.at_current_tuple() || self.forced_rel() || self.name_starts_relation()? {
            let rel = self.parse_rel()?;
            return Ok(ScalarExpr::Rel(Box::new(rel.expr)));
        }
        if self.at_punct(TokenKind::LParen) {
            let mark = self.mark();
            if let Ok(rel) = self.parse_rel()
                && rel.relational
            {
                return Ok(ScalarExpr::Rel(Box::new(rel.expr)));
            }
            self.restore(mark);
        }
        if self.at_kw(Kw::Case) {
            return self.parse_scalar_case();
        }
        if self.eat_kw(Kw::The)? {
            self.expect_punct(TokenKind::LParen)?;
            let expr = self.parse_scalar()?;
            self.expect_punct(TokenKind::RParen)?;
            return Ok(ScalarExpr::The(Box::new(expr)));
        }
        if self.eat_kw(Kw::Cast)? {
            self.expect_punct(TokenKind::LParen)?;
            let expr = self.parse_scalar()?;
            self.expect_kw(Kw::As)?;
            let ty = self.parse_type_ref()?;
            self.expect_punct(TokenKind::RParen)?;
            return Ok(ScalarExpr::Cast {
                expr: Box::new(expr),
                ty,
            });
        }
        if self.eat_punct(TokenKind::LParen)? {
            let expr = self.parse_scalar()?;
            self.expect_punct(TokenKind::RParen)?;
            return Ok(expr);
        }
        if self.eat_punct(TokenKind::Dollar)? {
            return self.parse_positional_param();
        }
        if self.eat_punct(TokenKind::Colon)? {
            return Ok(ScalarExpr::ParamNamed(self.parse_ident()?));
        }
        if self.at_kw(Kw::True) || self.at_kw(Kw::False) {
            let value = self.at_kw(Kw::True);
            self.bump()?;
            return Ok(ScalarExpr::Lit(Literal::Bool(value)));
        }
        if let TokenKind::Dec {
            minor,
            precision,
            scale,
        } = &self.cur.kind
        {
            let lit = Literal::Dec {
                minor: *minor,
                precision: *precision,
                scale: *scale,
            };
            self.bump()?;
            return Ok(ScalarExpr::Lit(lit));
        }
        if let TokenKind::Int(value) = self.cur.kind {
            let literal =
                i64::try_from(value).map_err(|_| self.error("integer does not fit in i64"))?;
            self.bump()?;
            return Ok(ScalarExpr::Lit(Literal::Int(literal)));
        }
        if matches!(self.cur.kind, TokenKind::Text(_)) {
            let TokenKind::Text(text) = self.take()?.kind else {
                return Err(self.error("expected text"));
            };
            return Ok(ScalarExpr::Lit(Literal::Text(text)));
        }
        if matches!(self.cur.kind, TokenKind::Bytes(_)) {
            let TokenKind::Bytes(bytes) = self.take()?.kind else {
                return Err(self.error("expected bytes"));
            };
            return Ok(ScalarExpr::Lit(Literal::Bytes(bytes)));
        }
        if self.at_kw(Kw::Sys) && self.peek_punct(TokenKind::Dot) {
            let qualifier = self.ident("sys")?;
            self.bump()?;
            self.expect_punct(TokenKind::Dot)?;
            return self.finish_qualified(qualifier);
        }
        if matches!(self.cur.kind, TokenKind::Ident(_)) {
            return self.parse_named_scalar();
        }
        Err(self.error("expected a scalar expression"))
    }

    fn parse_named_scalar(&mut self) -> Result<ScalarExpr> {
        if self.looks_like_generic_constructor() {
            let name = self.parse_ident()?;
            let args = self.parse_type_args()?;
            self.expect_punct(TokenKind::ColonColon)?;
            return self.parse_construct_rest(name, args);
        }
        let name = self.parse_ident()?;
        if self.eat_punct(TokenKind::ColonColon)? {
            return self.parse_construct_rest(name, Vec::new());
        }
        if self.eat_punct(TokenKind::LParen)? {
            let args = self.parse_call_args()?;
            if args.len() == 1 {
                let Some(arg) = args.into_iter().next() else {
                    return Err(self.error("expected a scalar expression"));
                };
                return Ok(ScalarExpr::Selector {
                    ty: name,
                    arg: Box::new(arg),
                });
            }
            return Ok(ScalarExpr::Apply { name, args });
        }
        if self.eat_punct(TokenKind::Dot)? {
            return self.finish_qualified(name);
        }
        Ok(ScalarExpr::Attr {
            qualifier: None,
            name,
        })
    }

    fn finish_qualified(&mut self, qualifier: Ident) -> Result<ScalarExpr> {
        Ok(ScalarExpr::Attr {
            qualifier: Some(qualifier),
            name: self.parse_ident()?,
        })
    }

    fn parse_construct_rest(&mut self, ty: Ident, args: Vec<TypeRef>) -> Result<ScalarExpr> {
        let variant = self.parse_ident()?;
        let fields = if self.eat_punct(TokenKind::LBrace)? {
            let mut fields = vec![self.parse_field_init()?];
            while self.eat_punct(TokenKind::Comma)? {
                fields.push(self.parse_field_init()?);
            }
            self.expect_punct(TokenKind::RBrace)?;
            fields
        } else {
            Vec::new()
        };
        Ok(ScalarExpr::Construct {
            ty,
            args,
            variant,
            fields,
        })
    }

    fn parse_scalar_case(&mut self) -> Result<ScalarExpr> {
        self.expect_kw(Kw::Case)?;
        let scrutinee = self.parse_scalar()?;
        let mut arms = vec![self.parse_scalar_arm()?];
        while self.at_kw(Kw::When) {
            arms.push(self.parse_scalar_arm()?);
        }
        self.expect_kw(Kw::End)?;
        Ok(ScalarExpr::Case {
            scrutinee: Box::new(scrutinee),
            arms,
        })
    }

    fn parse_scalar_arm(&mut self) -> Result<CaseArm> {
        self.expect_kw(Kw::When)?;
        let pattern = self.parse_pattern()?;
        let guard = if self.eat_kw(Kw::If)? {
            Some(Box::new(self.parse_or()?))
        } else {
            None
        };
        self.expect_kw(Kw::Then)?;
        Ok(CaseArm {
            pattern,
            guard,
            body: CaseBody::Scalar(Box::new(self.parse_scalar()?)),
        })
    }

    fn parse_positional_param(&mut self) -> Result<ScalarExpr> {
        let TokenKind::Int(value) = self.cur.kind else {
            return Err(self.error("expected a positive parameter number"));
        };
        if value == 0 {
            return Err(self.error("$0 is not a parameter"));
        }
        let index = u32::try_from(value - 1)
            .map_err(|_| self.error("parameter index does not fit in u32"))?;
        self.bump()?;
        Ok(ScalarExpr::ParamPos(index))
    }

    fn parse_pattern(&mut self) -> Result<Pattern> {
        self.enter()?;
        let result = self.parse_pattern_inner();
        self.depth -= 1;
        result
    }

    fn parse_pattern_inner(&mut self) -> Result<Pattern> {
        if self.eat_punct(TokenKind::Wild)? {
            return Ok(Pattern::Wild);
        }
        if self.eat_kw(Kw::Tuple)? {
            self.expect_punct(TokenKind::LBrace)?;
            let mut fields = vec![self.parse_field_pat()?];
            while self.eat_punct(TokenKind::Comma)? {
                fields.push(self.parse_field_pat()?);
            }
            self.expect_punct(TokenKind::RBrace)?;
            return Ok(Pattern::Tuple(fields));
        }
        if self.looks_like_generic_constructor() {
            let ty = self.parse_ident()?;
            let args = self.parse_type_args()?;
            self.expect_punct(TokenKind::ColonColon)?;
            return self.parse_variant_pat(ty, args);
        }
        if matches!(self.cur.kind, TokenKind::Ident(_)) && self.peek_punct(TokenKind::ColonColon) {
            let ty = self.parse_ident()?;
            self.expect_punct(TokenKind::ColonColon)?;
            return self.parse_variant_pat(ty, Vec::new());
        }
        Ok(Pattern::Bind(self.parse_ident()?))
    }

    fn parse_variant_pat(&mut self, ty: Ident, args: Vec<TypeRef>) -> Result<Pattern> {
        let variant = self.parse_ident()?;
        let fields = if self.eat_punct(TokenKind::LBrace)? {
            let mut fields = vec![self.parse_field_pat()?];
            while self.eat_punct(TokenKind::Comma)? {
                fields.push(self.parse_field_pat()?);
            }
            self.expect_punct(TokenKind::RBrace)?;
            fields
        } else {
            Vec::new()
        };
        Ok(Pattern::Variant {
            ty,
            args,
            variant,
            fields,
        })
    }

    fn parse_field_pat(&mut self) -> Result<FieldPat> {
        let field = self.parse_ident()?;
        if self.at_punct(TokenKind::Comma) || self.at_punct(TokenKind::RBrace) {
            return Ok(FieldPat {
                pat: Some(Box::new(Pattern::Bind(field.clone()))),
                field,
            });
        }
        Ok(FieldPat {
            field,
            pat: Some(Box::new(self.parse_pattern()?)),
        })
    }

    fn parse_type_ref(&mut self) -> Result<TypeRef> {
        self.enter()?;
        let result = self.parse_type_inner();
        self.depth -= 1;
        result
    }

    fn parse_type_inner(&mut self) -> Result<TypeRef> {
        if self.eat_kw(Kw::Dec)? {
            return self.finish_dec();
        }
        if self.eat_kw(Kw::Relation)? {
            let attrs = self.parse_brace_fields()?;
            return self.finish_type(TypeRef::Relation(
                Heading::try_new(attrs).map_err(|err| self.located(err))?,
            ));
        }
        if self.eat_kw(Kw::Tuple)? {
            let attrs = self.parse_brace_fields()?;
            return self.finish_type(TypeRef::Tuple(
                Heading::try_new(attrs).map_err(|err| self.located(err))?,
            ));
        }
        if self.at_kw(Kw::Sys) {
            return Ok(TypeRef::named(self.parse_name()?));
        }
        let (name, args) = self.parse_applied_name()?;
        self.finish_type(TypeRef::app(name, args))
    }

    fn parse_applied_name(&mut self) -> Result<(Ident, Vec<TypeRef>)> {
        let name = if let Some(builtin) = self.cur.kind.builtin_type() {
            self.bump()?;
            Ident::builtin(builtin)
        } else {
            self.parse_ident()?
        };
        let args = if self.at_punct(TokenKind::Lt) {
            self.parse_type_args()?
        } else {
            Vec::new()
        };
        Ok((name, args))
    }

    fn parse_type_args(&mut self) -> Result<Vec<TypeRef>> {
        self.expect_punct(TokenKind::Lt)?;
        let mut args = vec![self.parse_type_ref()?];
        while self.eat_punct(TokenKind::Comma)? {
            args.push(self.parse_type_ref()?);
        }
        self.expect_punct(TokenKind::Gt)?;
        if args.len() > MAX_TYPE_PARAMS {
            return Err(Error::type_error(format!(
                "type application has {} arguments; the maximum is {MAX_TYPE_PARAMS}",
                args.len()
            )));
        }
        Ok(args)
    }

    fn finish_dec(&mut self) -> Result<TypeRef> {
        self.expect_punct(TokenKind::LParen)?;
        let precision = self.expect_u8("precision")?;
        self.expect_punct(TokenKind::Comma)?;
        let scale = self.expect_u8("scale")?;
        self.expect_punct(TokenKind::RParen)?;
        TypeRef::dec(precision, scale).map_err(|err| self.located(err))
    }

    fn finish_type(&self, ty: TypeRef) -> Result<TypeRef> {
        let depth = app_depth(&ty);
        if depth > MAX_TYPE_APP_DEPTH {
            return Err(Error::new(
                ErrorKind::Limits(LimitKind::Depth),
                format!(
                    "type application is nested {depth} deep; the maximum is {MAX_TYPE_APP_DEPTH}"
                ),
            ));
        }
        Ok(ty)
    }

    fn parse_brace_fields(&mut self) -> Result<Vec<(Ident, TypeRef)>> {
        self.expect_punct(TokenKind::LBrace)?;
        let fields = self.parse_fields_after_open()?;
        self.expect_punct(TokenKind::RBrace)?;
        Ok(fields)
    }

    fn parse_fields_after_open(&mut self) -> Result<Vec<(Ident, TypeRef)>> {
        let mut fields = vec![self.parse_typed_field()?];
        while self.eat_punct(TokenKind::Comma)? {
            fields.push(self.parse_typed_field()?);
        }
        Ok(fields)
    }

    fn parse_brace_names(&mut self) -> Result<Vec<Ident>> {
        self.expect_punct(TokenKind::LBrace)?;
        let names = self.parse_names()?;
        self.expect_punct(TokenKind::RBrace)?;
        Ok(names)
    }

    fn parse_names(&mut self) -> Result<Vec<Ident>> {
        let mut names = vec![self.parse_ident()?];
        while self.eat_punct(TokenKind::Comma)? {
            names.push(self.parse_ident()?);
        }
        Ok(names)
    }

    fn parse_name(&mut self) -> Result<Ident> {
        if self.eat_kw(Kw::Sys)? {
            self.expect_punct(TokenKind::Dot)?;
            let rest = self.parse_ident()?;
            return self.ident(format!("sys.{rest}"));
        }
        self.parse_ident()
    }

    fn parse_ident(&mut self) -> Result<Ident> {
        let name = match &self.cur.kind {
            TokenKind::Ident(name) => name.clone(),
            TokenKind::Kw(kw) => {
                return Err(self.error(format!(
                    "expected an identifier, found keyword {}",
                    kw_name(*kw)
                )));
            }
            _ => return Err(self.error("expected an identifier")),
        };
        let ident = self.ident(name)?;
        self.bump()?;
        Ok(ident)
    }

    fn at_current_tuple(&self) -> bool {
        self.at_kw(Kw::Tuple) && !self.peek_punct(TokenKind::LBrace)
    }

    fn forced_rel(&self) -> bool {
        self.at_kw(Kw::TableDee)
            || self.at_kw(Kw::TableDum)
            || self.at_kw(Kw::Relation)
            || self.at_kw(Kw::With)
            || self.at_kw(Kw::Summarize)
            || self.at_kw(Kw::TClose)
    }

    fn name_starts_relation(&self) -> Result<bool> {
        if !matches!(self.cur.kind, TokenKind::Ident(_)) {
            return Ok(false);
        }
        if self.looks_like_generic_constructor()
            || self.peek_punct(TokenKind::LParen)
            || self.peek_punct(TokenKind::Dot)
            || self.peek_punct(TokenKind::ColonColon)
        {
            return Ok(false);
        }
        if self.peek_kw(Kw::Not)? {
            let mut look = self.lexer.clone();
            look.next_token()?;
            return Ok(matches!(
                look.next_token()?.kind,
                TokenKind::Kw(Kw::Matching)
            ));
        }
        let next = self.lexer.clone().next_token()?;
        Ok(matches!(
            next.kind,
            TokenKind::LBrace
                | TokenKind::Kw(
                    Kw::Where
                        | Kw::Rename
                        | Kw::Extend
                        | Kw::Group
                        | Kw::Ungroup
                        | Kw::Wrap
                        | Kw::Unwrap
                        | Kw::Top
                        | Kw::Join
                        | Kw::Times
                        | Kw::Matching
                        | Kw::Union
                        | Kw::Intersect
                        | Kw::Minus
                        | Kw::Eq
                        | Kw::Ne
                        | Kw::Subset
                        | Kw::SubsetOf
                        | Kw::Superset
                        | Kw::SupersetOf
                )
        ))
    }

    fn bool_lit_continues(&self) -> Result<bool> {
        let next = self.lexer.clone().next_token()?;
        Ok(next.kind.is_cmp()
            || matches!(
                next.kind,
                TokenKind::Kw(Kw::Is)
                    | TokenKind::Concat
                    | TokenKind::Plus
                    | TokenKind::Minus
                    | TokenKind::Star
                    | TokenKind::Slash
            ))
    }

    fn looks_like_generic_constructor(&self) -> bool {
        if !matches!(self.cur.kind, TokenKind::Ident(_)) {
            return false;
        }
        let mut look = self.lexer.clone();
        let Ok(first) = look.next_token() else {
            return false;
        };
        if first.kind != TokenKind::Lt {
            return false;
        }
        let mut depth = 1u32;
        loop {
            let Ok(tok) = look.next_token() else {
                return false;
            };
            match tok.kind {
                TokenKind::Eof => return false,
                TokenKind::Lt => {
                    depth += 1;
                    if depth > 32 {
                        return false;
                    }
                }
                TokenKind::Gt => {
                    depth -= 1;
                    if depth == 0 {
                        let Ok(after) = look.next_token() else {
                            return false;
                        };
                        return after.kind == TokenKind::ColonColon;
                    }
                }
                _ => {}
            }
        }
    }

    fn rel_cmp_op(&self) -> Option<RelCmpOp> {
        Some(match self.cur.kind {
            TokenKind::Kw(Kw::Eq) => RelCmpOp::Eq,
            TokenKind::Kw(Kw::Ne) => RelCmpOp::Ne,
            TokenKind::Kw(Kw::Subset) => RelCmpOp::Subset,
            TokenKind::Kw(Kw::SubsetOf) => RelCmpOp::SubsetEq,
            TokenKind::Kw(Kw::Superset) => RelCmpOp::Superset,
            TokenKind::Kw(Kw::SupersetOf) => RelCmpOp::SupersetEq,
            _ => return None,
        })
    }

    fn union_op(&self) -> Option<UnionOp> {
        Some(match self.cur.kind {
            TokenKind::Kw(Kw::Union) => UnionOp::Union,
            TokenKind::Kw(Kw::Intersect) => UnionOp::Intersect,
            TokenKind::Kw(Kw::Minus) => UnionOp::Minus,
            _ => return None,
        })
    }

    fn expect_cmp(&mut self) -> Result<CmpOp> {
        let op = match self.cur.kind {
            TokenKind::Eq => CmpOp::Eq,
            TokenKind::Ne => CmpOp::Ne,
            TokenKind::Lt => CmpOp::Lt,
            TokenKind::Le => CmpOp::Le,
            TokenKind::Gt => CmpOp::Gt,
            TokenKind::Ge => CmpOp::Ge,
            _ => return Err(self.error("expected a comparison")),
        };
        self.bump()?;
        Ok(op)
    }

    fn expect_i64(&mut self) -> Result<i64> {
        let TokenKind::Int(value) = self.cur.kind else {
            return Err(self.error("expected an integer"));
        };
        let value = i64::try_from(value).map_err(|_| self.error("integer does not fit in i64"))?;
        self.bump()?;
        Ok(value)
    }

    fn expect_u8(&mut self, what: &str) -> Result<u8> {
        let TokenKind::Int(value) = self.cur.kind else {
            return Err(self.error(format!("expected {what}")));
        };
        let value =
            u8::try_from(value).map_err(|_| self.error(format!("{what} does not fit in u8")))?;
        self.bump()?;
        Ok(value)
    }

    fn starts_assign(&self) -> bool {
        let mut look = self.lexer.clone();
        if self.at_kw(Kw::Sys) {
            return matches!(look.next_token(), Ok(tok) if tok.kind == TokenKind::Dot)
                && matches!(look.next_token(), Ok(tok) if matches!(tok.kind, TokenKind::Ident(_)))
                && matches!(look.next_token(), Ok(tok) if tok.kind == TokenKind::ColonEq);
        }
        matches!(self.cur.kind, TokenKind::Ident(_))
            && matches!(look.next_token(), Ok(tok) if tok.kind == TokenKind::ColonEq)
    }

    fn at_name(&self) -> bool {
        self.at_kw(Kw::Sys) || matches!(self.cur.kind, TokenKind::Ident(_))
    }

    fn at_eof(&self) -> bool {
        matches!(self.cur.kind, TokenKind::Eof)
    }

    fn at_kw(&self, kw: Kw) -> bool {
        matches!(self.cur.kind, TokenKind::Kw(found) if found == kw)
    }

    fn at_punct(&self, kind: TokenKind) -> bool {
        self.cur.kind == kind
    }

    fn eat_kw(&mut self, kw: Kw) -> Result<bool> {
        if self.at_kw(kw) {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn eat_punct(&mut self, kind: TokenKind) -> Result<bool> {
        if self.cur.kind == kind {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_kw(&mut self, kw: Kw) -> Result<()> {
        if self.eat_kw(kw)? {
            Ok(())
        } else {
            Err(self.error(format!("expected {}, found {}", kw_name(kw), self.found())))
        }
    }

    fn expect_punct(&mut self, kind: TokenKind) -> Result<()> {
        if self.cur.kind == kind {
            self.bump()?;
            Ok(())
        } else {
            Err(self.error(format!(
                "expected {}, found {}",
                punct_name(&kind),
                self.found()
            )))
        }
    }

    fn expect_eof(&self) -> Result<()> {
        if self.at_eof() {
            Ok(())
        } else {
            Err(self.error(format!("expected end of input, found {}", self.found())))
        }
    }

    fn peek_punct(&self, kind: TokenKind) -> bool {
        self.lexer
            .clone()
            .next_token()
            .is_ok_and(|tok| tok.kind == kind)
    }

    fn peek_kw(&self, kw: Kw) -> Result<bool> {
        Ok(matches!(
            self.lexer.clone().next_token()?.kind,
            TokenKind::Kw(found) if found == kw
        ))
    }

    fn bump(&mut self) -> Result<()> {
        self.cur = self.lexer.next_token()?;
        Ok(())
    }

    fn take(&mut self) -> Result<Token> {
        let next = self.lexer.next_token()?;
        Ok(std::mem::replace(&mut self.cur, next))
    }

    fn enter(&mut self) -> Result<()> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(self.error("expression is nested too deeply"));
        }
        self.depth += 1;
        Ok(())
    }

    fn mark(&self) -> Mark {
        Mark {
            point: self.lexer.checkpoint(),
            cur: self.cur.clone(),
            depth: self.depth,
        }
    }

    fn restore(&mut self, mark: Mark) {
        self.lexer.restore_at(mark.point);
        self.cur = mark.cur;
        self.depth = mark.depth;
    }

    fn ident(&self, name: impl Into<String>) -> Result<Ident> {
        Ident::new(name).map_err(|err| self.located(err))
    }

    fn located(&self, err: Error) -> Error {
        Error::new(
            ErrorKind::Parse {
                line: self.cur.line,
                column: self.cur.column,
            },
            err.message,
        )
    }

    fn error(&self, message: impl Into<String>) -> Error {
        Error::new(
            ErrorKind::Parse {
                line: self.cur.line,
                column: self.cur.column,
            },
            message,
        )
    }

    fn found(&self) -> String {
        match &self.cur.kind {
            TokenKind::Ident(name) => format!("identifier `{name}`"),
            TokenKind::Kw(kw) => format!("keyword {}", kw_name(*kw)),
            TokenKind::Int(value) => format!("integer {value}"),
            TokenKind::Dec { .. } => "decimal".to_owned(),
            TokenKind::Text(_) => "text".to_owned(),
            TokenKind::Bytes(_) => "bytes".to_owned(),
            TokenKind::Wild => "`_`".to_owned(),
            TokenKind::Eof => "end of input".to_owned(),
            other => punct_name(other),
        }
    }
}

fn app_depth(ty: &TypeRef) -> u32 {
    match ty {
        TypeRef::Named { args, .. } => 1 + args.iter().map(app_depth).max().unwrap_or(0),
        TypeRef::Dec { .. } => 1,
        TypeRef::Relation(heading) | TypeRef::Tuple(heading) => {
            1 + heading
                .attrs()
                .iter()
                .map(|attr| app_depth(&attr.ty))
                .max()
                .unwrap_or(0)
        }
    }
}

enum UnionOp {
    Union,
    Intersect,
    Minus,
}

enum JoinOp {
    Join,
    Times,
    Matching,
    NotMatching,
}

fn is_bool_type(ty: &crate::value::TypeRef) -> bool {
    matches!(ty, crate::value::TypeRef::Named { name, args } if args.is_empty() && name.as_str() == "Bool")
}

fn kw_name(kw: Kw) -> &'static str {
    match kw {
        Kw::All => "ALL",
        Kw::And => "AND",
        Kw::As => "AS",
        Kw::Bool => "BOOL",
        Kw::But => "BUT",
        Kw::By => "BY",
        Kw::Bytes => "BYTES",
        Kw::Case => "CASE",
        Kw::Cast => "CAST",
        Kw::Check => "CHECK",
        Kw::Constraint => "CONSTRAINT",
        Kw::Count => "COUNT",
        Kw::Database => "DATABASE",
        Kw::Dec => "DEC",
        Kw::Delete => "DELETE",
        Kw::Distinct => "DISTINCT",
        Kw::Drop => "DROP",
        Kw::Else => "ELSE",
        Kw::End => "END",
        Kw::Eq => "EQ",
        Kw::Exists => "EXISTS",
        Kw::Explain => "EXPLAIN",
        Kw::Extend => "EXTEND",
        Kw::False => "FALSE",
        Kw::Group => "GROUP",
        Kw::If => "IF",
        Kw::Index => "INDEX",
        Kw::Insert => "INSERT",
        Kw::Int => "INT",
        Kw::Intersect => "INTERSECT",
        Kw::Is => "IS",
        Kw::Join => "JOIN",
        Kw::Key => "KEY",
        Kw::Matching => "MATCHING",
        Kw::Max => "MAX",
        Kw::Min => "MIN",
        Kw::Minus => "MINUS",
        Kw::Ne => "NE",
        Kw::Not => "NOT",
        Kw::On => "ON",
        Kw::Operator => "OPERATOR",
        Kw::Or => "OR",
        Kw::Possrep => "POSSREP",
        Kw::Relation => "RELATION",
        Kw::Rename => "RENAME",
        Kw::Returns => "RETURNS",
        Kw::Set => "SET",
        Kw::Sort => "SORT",
        Kw::StartsWith => "STARTS_WITH",
        Kw::Subset => "SUBSET",
        Kw::SubsetOf => "SUBSET_OF",
        Kw::Sum => "SUM",
        Kw::Summarize => "SUMMARIZE",
        Kw::Superset => "SUPERSET",
        Kw::SupersetOf => "SUPERSET_OF",
        Kw::Sys => "SYS",
        Kw::TableDee => "TABLE_DEE",
        Kw::TableDum => "TABLE_DUM",
        Kw::TClose => "TCLOSE",
        Kw::Text => "TEXT",
        Kw::The => "THE",
        Kw::Then => "THEN",
        Kw::Times => "TIMES",
        Kw::To => "TO",
        Kw::Top => "TOP",
        Kw::True => "TRUE",
        Kw::Tuple => "TUPLE",
        Kw::Type => "TYPE",
        Kw::Ungroup => "UNGROUP",
        Kw::Union => "UNION",
        Kw::Unwrap => "UNWRAP",
        Kw::Update => "UPDATE",
        Kw::UserVersion => "USER_VERSION",
        Kw::View => "VIEW",
        Kw::When => "WHEN",
        Kw::Where => "WHERE",
        Kw::With => "WITH",
        Kw::Wrap => "WRAP",
    }
}

fn punct_name(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Dot => "`.`".to_owned(),
        TokenKind::Comma => "`,`".to_owned(),
        TokenKind::Colon => "`:`".to_owned(),
        TokenKind::ColonColon => "`::`".to_owned(),
        TokenKind::ColonEq => "`:=`".to_owned(),
        TokenKind::Semi => "`;`".to_owned(),
        TokenKind::LParen => "`(`".to_owned(),
        TokenKind::RParen => "`)`".to_owned(),
        TokenKind::LBrace => "`{`".to_owned(),
        TokenKind::RBrace => "`}`".to_owned(),
        TokenKind::Lt => "`<`".to_owned(),
        TokenKind::Gt => "`>`".to_owned(),
        TokenKind::Le => "`<=`".to_owned(),
        TokenKind::Ge => "`>=`".to_owned(),
        TokenKind::Ne => "`<>`".to_owned(),
        TokenKind::Eq => "`=`".to_owned(),
        TokenKind::Plus => "`+`".to_owned(),
        TokenKind::Minus => "`-`".to_owned(),
        TokenKind::Star => "`*`".to_owned(),
        TokenKind::Slash => "`/`".to_owned(),
        TokenKind::Concat => "`||`".to_owned(),
        TokenKind::Dollar => "`$`".to_owned(),
        TokenKind::Wild => "`_`".to_owned(),
        TokenKind::Eof => "end of input".to_owned(),
        TokenKind::Ident(name) => format!("identifier `{name}`"),
        TokenKind::Kw(kw) => kw_name(*kw).to_owned(),
        TokenKind::Int(value) => value.to_string(),
        TokenKind::Dec { .. } => "decimal".to_owned(),
        TokenKind::Text(_) => "text".to_owned(),
        TokenKind::Bytes(_) => "bytes".to_owned(),
    }
}

impl TokenKind {
    fn builtin_type(&self) -> Option<&'static str> {
        match self {
            Self::Kw(kw) => kw.builtin_type(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_bool, parse_expr, parse_scalar};
    use crate::ast::print::{bool_to_string, expr_to_string, scalar_to_string, to_script};
    use crate::ast::{
        BinOp, BoolExpr, CmpOp, Pattern, Program, ProjectList, RelCmpOp, RelExpr, ScalarExpr,
        Statement,
    };
    use crate::builder::{attr, lit_int, rel};
    use crate::error::ErrorKind;
    use crate::logical::{CatalogSnapshot, RelId, RelKind, StoredRel, bind_query};
    use crate::value::{Heading, Ident, TypeRef};

    fn id(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    #[test]
    fn corpus_matches_the_builder_and_the_printer() {
        let built = rel("S")
            .restrict(attr("status").expect("status").ge(lit_int(20)))
            .join(rel("SP"))
            .project(["sno", "qty"])
            .finish()
            .expect("finish");
        let parsed = parse_expr("(S WHERE status >= 20 JOIN SP) { sno, qty }").expect("parse");
        assert_eq!(parsed, built);

        let script = "\
TYPE Sno POSSREP { TEXT } CONSTRAINT value <> \"\";
RELATION S { sno Sno, city Text } { KEY { sno } };
DELETE SP WHERE sno = Sno(\"S1\"), DELETE S WHERE sno = Sno(\"S1\");
RELATION { city Text } { TUPLE { city \"London\" } };
";
        let program = Program::parse(script).expect("script");
        assert_eq!(to_script(&program), script);

        let with =
            parse_expr("WITH parts := SP WHERE qty > Qty(100) : S JOIN parts").expect("with");
        assert_eq!(
            expr_to_string(&with),
            "WITH parts := SP WHERE qty > Qty(100) : S JOIN parts"
        );
        assert!(matches!(with, RelExpr::Let { .. }));
    }

    #[test]
    fn concat_case_and_constructors_roundtrip() {
        let concat = parse_scalar(r#"sname || ", " || city"#).expect("concat");
        assert_eq!(scalar_to_string(&concat), r#"sname || ", " || city"#);
        match concat {
            ScalarExpr::Binary {
                op: BinOp::Concat,
                right,
                ..
            } => {
                assert!(matches!(
                    right.as_ref(),
                    ScalarExpr::Attr { qualifier: None, name } if name.as_str() == "city"
                ));
            }
            other => panic!("concat, got {other:?}"),
        }
        let sum = parse_scalar("a || b + c").expect("sum");
        assert!(matches!(
            sum,
            ScalarExpr::Binary {
                op: BinOp::Concat,
                right,
                ..
            } if matches!(right.as_ref(), ScalarExpr::Binary { op: BinOp::Add, .. })
        ));

        let case = "CASE shape WHEN Shape::Circle { radius } THEN radius WHEN Shape::Rect { w, h } THEN w * h WHEN Shape::Point THEN 0 END";
        let parsed = parse_scalar(case).expect("case");
        assert_eq!(scalar_to_string(&parsed), case);
        match parsed {
            ScalarExpr::Case { arms, .. } => {
                assert!(matches!(
                    &arms[0].pattern,
                    Pattern::Variant { variant, fields, .. }
                        if variant.as_str() == "Circle" && !fields.is_empty()
                ));
                assert!(matches!(
                    &arms[2].pattern,
                    Pattern::Variant { variant, fields, .. }
                        if variant.as_str() == "Point" && fields.is_empty()
                ));
            }
            other => panic!("case, got {other:?}"),
        }

        let nested = "Option<Option<Int>>::Some { value Option<Int>::None }";
        let parsed = parse_scalar(nested).expect("nested");
        assert_eq!(scalar_to_string(&parsed), nested);
        assert!(matches!(
            parsed,
            ScalarExpr::Construct { variant, args, .. }
                if variant.as_str() == "Some" && args.len() == 1
        ));
    }

    #[test]
    fn names_compare_as_attributes_and_relations_use_eq() {
        match parse_bool("status = city").expect("eq") {
            BoolExpr::Cmp(left, CmpOp::Eq, right) => {
                assert!(matches!(
                    left,
                    ScalarExpr::Attr {
                        qualifier: None,
                        ..
                    }
                ));
                assert!(matches!(
                    right,
                    ScalarExpr::Attr {
                        qualifier: None,
                        ..
                    }
                ));
            }
            other => panic!("cmp, got {other:?}"),
        }
        assert!(matches!(
            parse_bool("status < city").expect("lt"),
            BoolExpr::Cmp(_, CmpOp::Lt, _)
        ));
        assert!(matches!(
            parse_bool("(S) = (SP)").expect("paren"),
            BoolExpr::Cmp(_, CmpOp::Eq, _)
        ));
        match parse_bool("S EQ SP").expect("rel") {
            BoolExpr::RelCmp(left, RelCmpOp::Eq, right) => {
                assert!(matches!(left.as_ref(), RelExpr::Var(name) if name.as_str() == "S"));
                assert!(matches!(right.as_ref(), RelExpr::Var(name) if name.as_str() == "SP"));
            }
            other => panic!("rel, got {other:?}"),
        }
        let spelled = parse_bool("(S WHERE city = \"London\") = (S WHERE city = \"Paris\")")
            .expect("spelled");
        let printed = bool_to_string(&spelled);
        assert!(printed.contains(" EQ "));
        assert_eq!(parse_bool(&printed).expect("reparse"), spelled);
        assert!(matches!(
            parse_bool("shape IS Shape::Circle").expect("is"),
            BoolExpr::Is { variant, args, .. }
                if variant.as_str() == "Circle" && args.is_empty()
        ));
        assert!(parse_bool("a < b < c").is_err());
    }

    #[test]
    fn a_qualified_attribute_parses_and_bind_rejects_it() {
        let expr = parse_expr("S WHERE SP.sno = 1").expect("parse");
        match &expr {
            RelExpr::Restrict { pred, .. } => match pred.as_ref() {
                BoolExpr::Cmp(
                    ScalarExpr::Attr {
                        qualifier: Some(qualifier),
                        name,
                    },
                    _,
                    _,
                ) => {
                    assert_eq!(qualifier.as_str(), "SP");
                    assert_eq!(name.as_str(), "sno");
                }
                other => panic!("predicate, got {other:?}"),
            },
            other => panic!("restrict, got {other:?}"),
        }
        let mut snap = CatalogSnapshot::new();
        snap.rels.insert(
            id("S"),
            StoredRel {
                id: RelId(15),
                heading: Heading::try_new(vec![(id("sno"), TypeRef::named(Ident::builtin("Int")))])
                    .expect("heading"),
                kind: RelKind::Base,
                view: None,
                keys: Vec::new(),
            },
        );
        let err = bind_query(&mut snap, &expr).expect_err("qualified");
        assert_eq!(err.kind, ErrorKind::Unsupported("qualified attribute"));
    }

    #[test]
    fn literals_parameters_ddl_and_random_input() {
        assert!(matches!(
            parse_scalar("$1").expect("$1"),
            ScalarExpr::ParamPos(0)
        ));
        assert!(matches!(
            parse_scalar(":city").expect("named"),
            ScalarExpr::ParamNamed(name) if name.as_str() == "city"
        ));
        assert!(parse_scalar("$0").is_err());
        assert!(matches!(
            parse_expr("RELATION { city Text } { }").expect("empty"),
            RelExpr::Literal { heading: Some(_), tuples } if tuples.is_empty()
        ));
        assert!(parse_expr("RELATION { }").is_err());
        assert!(matches!(
            parse_expr("RELATION { TUPLE { city \"London\" } }").expect("inferred"),
            RelExpr::Literal { heading: None, tuples } if tuples.len() == 1
        ));
        assert_eq!(
            scalar_to_string(&parse_scalar("X'DEAD'").expect("bytes")),
            "X'DEAD'"
        );
        assert_eq!(
            scalar_to_string(&parse_scalar(r#""a\"b\\c\n""#).expect("text")),
            r#""a\"b\\c\n""#
        );
        assert_eq!(
            scalar_to_string(&parse_scalar("-(-1)").expect("neg")),
            "-(-1)"
        );
        assert!(matches!(
            parse_expr("S { ALL BUT city }").expect("all but"),
            RelExpr::Project {
                cols: ProjectList::AllBut(_),
                ..
            }
        ));

        let program = Program::parse(
            "TYPE Tree<T> UNION { Leaf { value T }, Node { left Tree<T>, right Tree<T> } };
CONSTRAINT fk (SP { sno }) SUBSET_OF (S { sno });
INDEX sp_pno ON SP { pno };
EXPLAIN CHECK DATABASE;
SET USER_VERSION 3;
VIEW v AS S WHERE status >= $1 AND city = :city;
",
        )
        .expect("ddl");
        assert_eq!(
            to_script(&program),
            to_script(&Program::parse(&to_script(&program)).expect("again"))
        );
        assert!(matches!(
            &program.statements[1],
            Statement::ConstraintDef {
                pred: BoolExpr::RelCmp(_, RelCmpOp::SubsetEq, _),
                ..
            }
        ));
        assert!(Program::parse("SET USER_VERSION -1;").is_err());

        let mut deep = String::new();
        for _ in 0..300 {
            deep.push('(');
        }
        deep.push('S');
        for _ in 0..300 {
            deep.push(')');
        }
        assert!(parse_expr(&deep).is_err());
        assert!(parse_bool(&deep).is_err());
        assert!(parse_scalar(&deep).is_err());
        assert!(Program::parse(&format!("{deep};")).is_err());

        let mut state = 0x1234_5678u32;
        for n in 0..2_048 {
            let mut bytes = vec![0u8; (n % 64) + 1];
            for byte in &mut bytes {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *byte = (state >> 16) as u8;
            }
            let text = String::from_utf8_lossy(&bytes);
            let _ = Program::parse(&text);
            let _ = parse_expr(&text);
            let _ = parse_bool(&text);
            let _ = parse_scalar(&text);
        }
        for text in [
            "", "\0", "\"", "/*", "--", "`", "X'ZZ'", "/* /* */", "status <",
        ] {
            let _ = Program::parse(text);
            let _ = parse_expr(text);
        }
    }
}
