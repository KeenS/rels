//! Canonical script. Keywords are uppercase. Relation equality is `EQ`, not `=`.
//!
//! Parentheses are inserted only where the grammar would bind a child differently.
//! `--` starts a comment, so a unary minus of a negative form is parenthesized: `-(-1)`.

use super::{
    AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CaseBody, CmpOp, DropKind, FieldPat, Literal,
    OperatorBody, OperatorReturn, Pattern, Program, ProjectList, RelCmpOp, RelExpr, ScalarExpr,
    Statement, TupleLit, TypeDef, UnaryOp, VariantDef, Write,
};
use crate::value::{Heading, Ident, TypeRef};

const PREC_WITH: u8 = 0;
const PREC_UNION: u8 = 1;
const PREC_JOIN: u8 = 2;
const PREC_POSTFIX: u8 = 3;
const PREC_PRIMARY: u8 = 5;

const PREC_OR: u8 = 0;
const PREC_AND: u8 = 1;
const PREC_NOT: u8 = 2;

const PREC_IF: u8 = 0;
const PREC_CONCAT: u8 = 1;
const PREC_SUM: u8 = 2;
const PREC_PRODUCT: u8 = 3;
const PREC_UNARY: u8 = 4;
const PREC_SCALAR_PRIMARY: u8 = 5;

/// Statements separated by `;\n`.
pub fn to_script(program: &Program) -> String {
    let mut out = String::new();
    for statement in &program.statements {
        print_statement(&mut out, statement);
        out.push_str(";\n");
    }
    out
}

/// One statement, without the terminating semicolon.
pub fn statement_to_string(statement: &Statement) -> String {
    let mut out = String::new();
    print_statement(&mut out, statement);
    out
}

/// One relation expression.
pub fn expr_to_string(expr: &RelExpr) -> String {
    let mut out = String::new();
    print_rel(&mut out, expr, PREC_WITH);
    out
}

/// One scalar expression.
pub fn scalar_to_string(expr: &ScalarExpr) -> String {
    let mut out = String::new();
    print_scalar(&mut out, expr, PREC_IF);
    out
}

/// One boolean expression.
pub fn bool_to_string(expr: &BoolExpr) -> String {
    let mut out = String::new();
    print_bool(&mut out, expr, PREC_OR);
    out
}

fn print_statement(out: &mut String, statement: &Statement) {
    match statement {
        Statement::TypeDef(def) => print_type_def(out, def),
        Statement::RelationDef(def) => {
            out.push_str("RELATION ");
            push_ident(out, &def.name);
            print_attrs(out, &def.attrs);
            brace(out, |out| {
                for (i, key) in def.keys.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str("KEY");
                    brace(out, |out| push_idents(out, key));
                }
            });
        }
        Statement::ViewDef { name, query } => {
            out.push_str("VIEW ");
            push_ident(out, name);
            out.push_str(" AS ");
            print_rel(out, query, PREC_WITH);
        }
        Statement::OperatorDef {
            name,
            params,
            returns,
            body,
        } => {
            out.push_str("OPERATOR ");
            push_ident(out, name);
            out.push('(');
            for (index, (param, ty)) in params.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                push_ident(out, param);
                out.push(' ');
                print_type_ref(out, ty);
            }
            out.push_str(") RETURNS ");
            match returns {
                OperatorReturn::Scalar(ty) => print_type_ref(out, ty),
                OperatorReturn::Relation(heading) => {
                    out.push_str("RELATION");
                    print_heading(out, heading);
                }
            }
            out.push_str(";\n");
            match body {
                OperatorBody::Scalar(expr) => print_scalar(out, expr, PREC_IF),
                OperatorBody::Bool(expr) => print_bool(out, expr, PREC_OR),
                OperatorBody::Rel(expr) => print_rel(out, expr, PREC_WITH),
            }
        }
        Statement::IndexDef {
            name,
            rel,
            attrs,
            clause,
        } => {
            out.push_str("INDEX ");
            push_ident(out, name);
            out.push_str(" ON ");
            push_ident(out, rel);
            brace(out, |out| push_idents(out, attrs));
            print_index_clause(out, clause);
        }
        Statement::ConstraintDef { name, pred } => {
            out.push_str("CONSTRAINT ");
            push_ident(out, name);
            out.push(' ');
            print_bool(out, pred, PREC_OR);
        }
        Statement::Drop { kind, name } => {
            out.push_str("DROP ");
            out.push_str(match kind {
                DropKind::Relation => "RELATION",
                DropKind::View => "VIEW",
                DropKind::Index => "INDEX",
                DropKind::Constraint => "CONSTRAINT",
                DropKind::Type => "TYPE",
                DropKind::Operator => "OPERATOR",
            });
            out.push(' ');
            push_ident(out, name);
        }
        Statement::RenameRelation { from, to } => {
            out.push_str("RENAME RELATION ");
            push_ident(out, from);
            out.push_str(" TO ");
            push_ident(out, to);
        }
        Statement::SetUserVersion(version) => {
            out.push_str("SET USER_VERSION ");
            out.push_str(&version.to_string());
        }
        Statement::CheckDatabase => out.push_str("CHECK DATABASE"),
        Statement::Explain(inner) => {
            out.push_str("EXPLAIN ");
            print_statement(out, inner);
        }
        Statement::Writes(arms) => {
            for (i, arm) in arms.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                print_write(out, arm);
            }
        }
        Statement::Expr(expr) => print_rel(out, expr, PREC_WITH),
    }
}

fn print_type_def(out: &mut String, def: &TypeDef) {
    match def {
        TypeDef::Possrep {
            name,
            rep,
            constraint,
        } => {
            out.push_str("TYPE ");
            push_ident(out, name);
            out.push_str(" POSSREP");
            brace(out, |out| print_possrep_rep(out, rep));
            print_constraint(out, constraint.as_ref());
        }
        TypeDef::Union {
            name,
            params,
            variants,
            constraint,
        } => {
            out.push_str("TYPE ");
            push_ident(out, name);
            print_params(out, params);
            out.push_str(" UNION");
            brace(out, |out| {
                for (i, variant) in variants.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    print_variant_def(out, variant);
                }
            });
            print_constraint(out, constraint.as_ref());
        }
    }
}

fn print_constraint(out: &mut String, constraint: Option<&BoolExpr>) {
    if let Some(pred) = constraint {
        out.push_str(" CONSTRAINT ");
        print_bool(out, pred, PREC_OR);
    }
}

fn print_variant_def(out: &mut String, variant: &VariantDef) {
    push_ident(out, &variant.name);
    if !variant.fields.is_empty() {
        brace(out, |out| print_typed_fields(out, &variant.fields));
    }
}

fn print_write(out: &mut String, write: &Write) {
    match write {
        Write::Assign { target, expr } => {
            push_ident(out, target);
            out.push_str(" := ");
            print_rel(out, expr, PREC_WITH);
        }
        Write::Insert { target, expr } => {
            out.push_str("INSERT ");
            push_ident(out, target);
            out.push(' ');
            print_rel(out, expr, PREC_WITH);
        }
        Write::Delete { target, pred } => {
            out.push_str("DELETE ");
            push_ident(out, target);
            if let Some(pred) = pred {
                out.push_str(" WHERE ");
                print_bool(out, pred, PREC_OR);
            }
        }
        Write::Update { target, pred, sets } => {
            out.push_str("UPDATE ");
            push_ident(out, target);
            if let Some(pred) = pred {
                out.push_str(" WHERE ");
                print_bool(out, pred, PREC_OR);
            }
            out.push_str(" (");
            if !sets.is_empty() {
                out.push(' ');
                print_sets(out, sets);
                out.push(' ');
            }
            out.push(')');
        }
    }
}

fn print_rel(out: &mut String, expr: &RelExpr, min: u8) {
    if rel_prec(expr) < min {
        out.push('(');
        print_rel_body(out, expr);
        out.push(')');
    } else {
        print_rel_body(out, expr);
    }
}

fn rel_prec(expr: &RelExpr) -> u8 {
    match expr {
        RelExpr::Let { .. } => PREC_WITH,
        RelExpr::Union(_, _) | RelExpr::Minus(_, _) | RelExpr::Intersect(_, _) => PREC_UNION,
        RelExpr::Join(_, _)
        | RelExpr::Times(_, _)
        | RelExpr::Matching(_, _)
        | RelExpr::NotMatching(_, _) => PREC_JOIN,
        RelExpr::Project { .. }
        | RelExpr::Rename { .. }
        | RelExpr::Restrict { .. }
        | RelExpr::Extend { .. }
        | RelExpr::Group { .. }
        | RelExpr::Ungroup { .. }
        | RelExpr::Wrap { .. }
        | RelExpr::Unwrap { .. }
        | RelExpr::Top { .. } => PREC_POSTFIX,
        RelExpr::Summarize { .. } | RelExpr::TClose { .. } => 4,
        RelExpr::Var(_)
        | RelExpr::Apply { .. }
        | RelExpr::Dee
        | RelExpr::Dum
        | RelExpr::Current
        | RelExpr::Literal { .. } => PREC_PRIMARY,
    }
}

fn print_rel_body(out: &mut String, expr: &RelExpr) {
    match expr {
        RelExpr::Var(name) => push_ident(out, name),
        RelExpr::Apply { name, args } => print_call(out, name, args),
        RelExpr::Dee => out.push_str("TABLE_DEE"),
        RelExpr::Dum => out.push_str("TABLE_DUM"),
        RelExpr::Current => out.push_str("TUPLE"),
        RelExpr::Literal { heading, tuples } => {
            out.push_str("RELATION");
            if let Some(heading) = heading {
                print_heading(out, heading);
            }
            brace(out, |out| {
                for (i, tuple) in tuples.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    print_tuple_lit(out, tuple);
                }
            });
        }
        RelExpr::Let { name, value, body } => {
            out.push_str("WITH ");
            push_ident(out, name);
            out.push_str(" := ");
            print_rel(out, value, PREC_WITH);
            out.push_str(" : ");
            print_rel(out, body, PREC_WITH);
        }
        RelExpr::Project { input, cols } => {
            print_rel(out, input, PREC_POSTFIX);
            match cols {
                ProjectList::Only(names) => brace(out, |out| push_idents(out, names)),
                ProjectList::AllBut(names) => {
                    out.push_str(" { ALL BUT");
                    if !names.is_empty() {
                        out.push(' ');
                        push_idents(out, names);
                    }
                    out.push_str(" }");
                }
            }
        }
        RelExpr::Rename { input, map } => {
            print_rel(out, input, PREC_POSTFIX);
            out.push_str(" RENAME");
            brace(out, |out| {
                for (i, (from, to)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    push_ident(out, from);
                    out.push_str(" AS ");
                    push_ident(out, to);
                }
            });
        }
        RelExpr::Restrict { input, pred } => {
            print_rel(out, input, PREC_POSTFIX);
            out.push_str(" WHERE ");
            print_bool(out, pred, PREC_OR);
        }
        RelExpr::Join(left, right) => print_rel_op(out, left, right, "JOIN", PREC_JOIN),
        RelExpr::Times(left, right) => print_rel_op(out, left, right, "TIMES", PREC_JOIN),
        RelExpr::Union(left, right) => print_rel_op(out, left, right, "UNION", PREC_UNION),
        RelExpr::Minus(left, right) => print_rel_op(out, left, right, "MINUS", PREC_UNION),
        RelExpr::Intersect(left, right) => {
            print_rel_op(out, left, right, "INTERSECT", PREC_UNION);
        }
        RelExpr::Matching(left, right) => print_rel_op(out, left, right, "MATCHING", PREC_JOIN),
        RelExpr::NotMatching(left, right) => {
            print_rel_op(out, left, right, "NOT MATCHING", PREC_JOIN);
        }
        RelExpr::Extend { input, items } => {
            print_rel(out, input, PREC_POSTFIX);
            out.push_str(" EXTEND");
            brace(out, |out| print_sets(out, items));
        }
        RelExpr::TClose { input, from, to } => {
            out.push_str("TCLOSE ");
            print_rel(out, input, PREC_PRIMARY);
            brace(out, |out| {
                push_ident(out, from);
                out.push_str(", ");
                push_ident(out, to);
            });
        }
        RelExpr::Summarize { input, by, aggs } => {
            out.push_str("SUMMARIZE ");
            print_rel(out, input, PREC_PRIMARY);
            if !by.is_empty() {
                out.push_str(" BY");
                brace(out, |out| push_idents(out, by));
            }
            out.push_str(" :");
            brace(out, |out| {
                for (i, agg) in aggs.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    print_agg(out, agg);
                }
            });
        }
        RelExpr::Group {
            input,
            cols,
            as_name,
        } => print_pack(out, input, "GROUP", cols, as_name),
        RelExpr::Wrap {
            input,
            cols,
            as_name,
        } => print_pack(out, input, "WRAP", cols, as_name),
        RelExpr::Ungroup { input, attr } => {
            print_rel(out, input, PREC_POSTFIX);
            out.push_str(" UNGROUP ");
            push_ident(out, attr);
        }
        RelExpr::Unwrap { input, attr } => {
            print_rel(out, input, PREC_POSTFIX);
            out.push_str(" UNWRAP ");
            push_ident(out, attr);
        }
        RelExpr::Top {
            input,
            from,
            to,
            by,
            ord,
        } => {
            print_rel(out, input, PREC_POSTFIX);
            out.push_str(" TOP ");
            if matches!(from, ScalarExpr::Lit(Literal::Int(0))) {
                print_scalar(out, to, PREC_IF);
            } else {
                print_scalar(out, from, PREC_IF);
                out.push_str(" TO ");
                print_scalar(out, to, PREC_IF);
            }
            out.push_str(" BY");
            brace(out, |out| push_idents(out, by));
            if let Some(name) = ord {
                out.push_str(" AS ");
                push_ident(out, name);
            }
        }
    }
}

fn print_rel_op(out: &mut String, left: &RelExpr, right: &RelExpr, op: &str, prec: u8) {
    print_rel(out, left, prec);
    out.push(' ');
    out.push_str(op);
    out.push(' ');
    print_rel(out, right, prec + 1);
}

fn print_pack(out: &mut String, input: &RelExpr, op: &str, cols: &[Ident], as_name: &Ident) {
    print_rel(out, input, PREC_POSTFIX);
    out.push(' ');
    out.push_str(op);
    brace(out, |out| push_idents(out, cols));
    out.push_str(" AS ");
    push_ident(out, as_name);
}

fn print_agg(out: &mut String, agg: &AggItem) {
    push_ident(out, &agg.name);
    out.push_str(" := ");
    let word = match agg.func {
        AggFunc::Count => "COUNT",
        AggFunc::Sum => "SUM",
        AggFunc::Min => "MIN",
        AggFunc::Max => "MAX",
        AggFunc::And => "AND",
        AggFunc::Or => "OR",
    };
    out.push_str(word);
    out.push('(');
    if let Some(arg) = &agg.arg {
        print_scalar(out, arg, PREC_IF);
    }
    out.push(')');
}

fn print_tuple_lit(out: &mut String, tuple: &TupleLit) {
    out.push_str("TUPLE");
    brace(out, |out| print_inits(out, &tuple.fields));
}

fn print_bool(out: &mut String, expr: &BoolExpr, min: u8) {
    if bool_prec(expr) < min {
        out.push('(');
        print_bool_body(out, expr);
        out.push(')');
    } else {
        print_bool_body(out, expr);
    }
}

fn bool_prec(expr: &BoolExpr) -> u8 {
    match expr {
        BoolExpr::Or(_, _) => PREC_OR,
        BoolExpr::And(_, _) => PREC_AND,
        BoolExpr::Not(_) => PREC_NOT,
        BoolExpr::Lit(_)
        | BoolExpr::Value(_)
        | BoolExpr::Cmp(_, _, _)
        | BoolExpr::RelCmp(_, _, _)
        | BoolExpr::StartsWith(_, _)
        | BoolExpr::Exists(_)
        | BoolExpr::Is { .. }
        | BoolExpr::Case { .. } => 3,
    }
}

fn print_bool_body(out: &mut String, expr: &BoolExpr) {
    match expr {
        BoolExpr::Lit(true) => out.push_str("TRUE"),
        BoolExpr::Lit(false) => out.push_str("FALSE"),
        BoolExpr::Value(expr) => print_scalar(out, expr, PREC_IF),
        BoolExpr::Not(inner) => {
            out.push_str("NOT ");
            print_bool(out, inner, PREC_NOT);
        }
        BoolExpr::And(left, right) => {
            print_bool(out, left, PREC_AND);
            out.push_str(" AND ");
            print_bool(out, right, PREC_AND + 1);
        }
        BoolExpr::Or(left, right) => {
            print_bool(out, left, PREC_OR);
            out.push_str(" OR ");
            print_bool(out, right, PREC_OR + 1);
        }
        BoolExpr::Cmp(left, op, right) => {
            print_scalar(out, left, PREC_IF);
            out.push(' ');
            out.push_str(match op {
                CmpOp::Eq => "=",
                CmpOp::Ne => "<>",
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
            });
            out.push(' ');
            print_scalar(out, right, PREC_IF);
        }
        BoolExpr::RelCmp(left, op, right) => {
            // A WHERE body can be a call. Without parentheses the following
            // EQ/SUBSET keyword is parsed as part of that call.
            print_rel(out, left, PREC_PRIMARY);
            out.push(' ');
            out.push_str(match op {
                RelCmpOp::Eq => "EQ",
                RelCmpOp::Ne => "NE",
                RelCmpOp::SubsetEq => "SUBSET_OF",
                RelCmpOp::Subset => "SUBSET",
                RelCmpOp::SupersetEq => "SUPERSET_OF",
                RelCmpOp::Superset => "SUPERSET",
            });
            out.push(' ');
            print_rel(out, right, PREC_PRIMARY);
        }
        BoolExpr::StartsWith(left, right) => {
            print_scalar(out, left, PREC_IF);
            out.push_str(" STARTS_WITH ");
            print_scalar(out, right, PREC_IF);
        }
        BoolExpr::Exists(expr) => {
            out.push_str("EXISTS(");
            print_rel(out, expr, PREC_WITH);
            out.push(')');
        }
        BoolExpr::Is {
            scrutinee,
            ty,
            args,
            variant,
        } => {
            print_scalar(out, scrutinee, PREC_IF);
            out.push_str(" IS ");
            print_applied(out, ty, args);
            out.push_str("::");
            push_ident(out, variant);
        }
        BoolExpr::Case { scrutinee, arms } => print_case(out, scrutinee, arms),
    }
}

fn print_scalar(out: &mut String, expr: &ScalarExpr, min: u8) {
    if scalar_prec(expr) < min {
        out.push('(');
        print_scalar_body(out, expr);
        out.push(')');
    } else {
        print_scalar_body(out, expr);
    }
}

fn scalar_prec(expr: &ScalarExpr) -> u8 {
    match expr {
        ScalarExpr::If { .. } => PREC_IF,
        ScalarExpr::Binary {
            op: BinOp::Concat, ..
        } => PREC_CONCAT,
        ScalarExpr::Binary {
            op: BinOp::Add | BinOp::Sub,
            ..
        } => PREC_SUM,
        ScalarExpr::Binary {
            op: BinOp::Mul | BinOp::Div,
            ..
        } => PREC_PRODUCT,
        ScalarExpr::Unary { .. } => PREC_UNARY,
        ScalarExpr::Attr { .. }
        | ScalarExpr::Lit(_)
        | ScalarExpr::ParamPos(_)
        | ScalarExpr::ParamNamed(_)
        | ScalarExpr::Selector { .. }
        | ScalarExpr::Apply { .. }
        | ScalarExpr::The(_)
        | ScalarExpr::Cast { .. }
        | ScalarExpr::Construct { .. }
        | ScalarExpr::Case { .. }
        | ScalarExpr::Tuple(_)
        | ScalarExpr::Rel(_) => PREC_SCALAR_PRIMARY,
    }
}

fn print_scalar_body(out: &mut String, expr: &ScalarExpr) {
    match expr {
        ScalarExpr::Attr { qualifier, name } => {
            if let Some(qualifier) = qualifier {
                push_ident(out, qualifier);
                out.push('.');
            }
            push_ident(out, name);
        }
        ScalarExpr::Lit(lit) => print_lit(out, lit),
        ScalarExpr::ParamPos(index) => {
            out.push('$');
            out.push_str(&(u64::from(*index) + 1).to_string());
        }
        ScalarExpr::ParamNamed(name) => {
            out.push(':');
            push_ident(out, name);
        }
        ScalarExpr::Selector { ty, arg } => {
            push_ident(out, ty);
            out.push('(');
            print_scalar(out, arg, PREC_IF);
            out.push(')');
        }
        ScalarExpr::Apply { name, args } => print_call(out, name, args),
        ScalarExpr::The(expr) => {
            out.push_str("THE(");
            print_scalar(out, expr, PREC_IF);
            out.push(')');
        }
        ScalarExpr::Cast { expr, ty } => {
            out.push_str("CAST(");
            print_scalar(out, expr, PREC_IF);
            out.push_str(" AS ");
            print_type_ref(out, ty);
            out.push(')');
        }
        ScalarExpr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => {
            out.push('-');
            if scalar_prec(expr) < PREC_UNARY + 1 || scalar_starts_with_minus(expr) {
                out.push('(');
                print_scalar_body(out, expr);
                out.push(')');
            } else {
                print_scalar_body(out, expr);
            }
        }
        ScalarExpr::Binary { op, left, right } => {
            let prec = scalar_prec(expr);
            print_scalar(out, left, prec);
            out.push(' ');
            out.push_str(match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Concat => "||",
            });
            out.push(' ');
            print_scalar(out, right, prec + 1);
        }
        ScalarExpr::If { cond, then_, else_ } => {
            out.push_str("IF ");
            print_bool(out, cond, PREC_OR);
            out.push_str(" THEN ");
            print_scalar(out, then_, PREC_IF);
            out.push_str(" ELSE ");
            print_scalar(out, else_, PREC_IF);
            out.push_str(" END");
        }
        ScalarExpr::Construct {
            ty,
            args,
            variant,
            fields,
        } => {
            print_applied(out, ty, args);
            out.push_str("::");
            push_ident(out, variant);
            if !fields.is_empty() {
                brace(out, |out| print_inits(out, fields));
            }
        }
        ScalarExpr::Case { scrutinee, arms } => print_case(out, scrutinee, arms),
        ScalarExpr::Tuple(fields) => {
            out.push_str("TUPLE");
            brace(out, |out| print_inits(out, fields));
        }
        ScalarExpr::Rel(expr) => print_rel(out, expr, PREC_WITH),
    }
}

fn scalar_starts_with_minus(expr: &ScalarExpr) -> bool {
    match expr {
        ScalarExpr::Unary { .. } => true,
        ScalarExpr::Lit(Literal::Int(n)) => *n < 0,
        ScalarExpr::Lit(Literal::Dec { minor, .. }) => *minor < 0,
        ScalarExpr::Binary { .. }
        | ScalarExpr::If { .. }
        | ScalarExpr::Attr { .. }
        | ScalarExpr::Lit(_)
        | ScalarExpr::ParamPos(_)
        | ScalarExpr::ParamNamed(_)
        | ScalarExpr::Selector { .. }
        | ScalarExpr::Apply { .. }
        | ScalarExpr::The(_)
        | ScalarExpr::Cast { .. }
        | ScalarExpr::Construct { .. }
        | ScalarExpr::Case { .. }
        | ScalarExpr::Tuple(_)
        | ScalarExpr::Rel(_) => false,
    }
}

fn print_case(out: &mut String, scrutinee: &ScalarExpr, arms: &[CaseArm]) {
    out.push_str("CASE ");
    print_scalar(out, scrutinee, PREC_IF);
    for arm in arms {
        out.push_str(" WHEN ");
        print_pat(out, &arm.pattern);
        if let Some(guard) = &arm.guard {
            out.push_str(" IF ");
            print_bool(out, guard, PREC_OR);
        }
        out.push_str(" THEN ");
        match &arm.body {
            CaseBody::Scalar(expr) => print_scalar(out, expr, PREC_IF),
            CaseBody::Bool(expr) => print_bool(out, expr, PREC_OR),
        }
    }
    out.push_str(" END");
}

fn print_pat(out: &mut String, pat: &Pattern) {
    match pat {
        Pattern::Wild => out.push('_'),
        Pattern::Bind(name) => push_ident(out, name),
        Pattern::Variant {
            ty,
            args,
            variant,
            fields,
        } => {
            print_applied(out, ty, args);
            out.push_str("::");
            push_ident(out, variant);
            if !fields.is_empty() {
                brace(out, |out| print_field_pats(out, fields));
            }
        }
        Pattern::Tuple(fields) => {
            out.push_str("TUPLE");
            brace(out, |out| print_field_pats(out, fields));
        }
    }
}

fn print_field_pats(out: &mut String, fields: &[FieldPat]) {
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_ident(out, &field.field);
        if let Some(pat) = &field.pat
            && !is_short_bind(pat, &field.field)
        {
            out.push(' ');
            print_pat(out, pat);
        }
    }
}

fn is_short_bind(pat: &Pattern, field: &Ident) -> bool {
    matches!(pat, Pattern::Bind(name) if name == field)
}

fn print_lit(out: &mut String, lit: &Literal) {
    match lit {
        Literal::Bool(true) => out.push_str("TRUE"),
        Literal::Bool(false) => out.push_str("FALSE"),
        Literal::Int(n) => out.push_str(&n.to_string()),
        Literal::Text(text) => push_text(out, text),
        Literal::Bytes(bytes) => {
            out.push_str("X'");
            for byte in bytes {
                push_hex(out, *byte);
            }
            out.push('\'');
        }
        Literal::Dec { minor, scale, .. } => print_dec(out, *minor, *scale),
    }
}

fn print_dec(out: &mut String, minor: i128, scale: u8) {
    if minor < 0 {
        out.push('-');
    }
    let digits = minor.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let width = digits.len().max(scale.saturating_add(1));
    let padded = format!("{digits:0>width$}");
    let split = padded.len() - scale;
    out.push_str(&padded[..split]);
    if scale > 0 {
        out.push('.');
        out.push_str(&padded[split..]);
    }
}

fn print_index_clause(out: &mut String, clause: &crate::ast::IndexClause) {
    let crate::ast::IndexClause::Named { property, method } = clause else {
        return;
    };
    if let Some(property) = property {
        out.push(' ');
        out.push_str(match property {
            crate::ast::IndexProperty::Distinct => "DISTINCT",
            crate::ast::IndexProperty::Sort => "SORT",
        });
    }
    out.push_str(" BY ");
    push_text(out, &method.to_ascii_uppercase());
}

fn push_text(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str("\\u{");
                out.push_str(&format!("{:X}", c as u32));
                out.push('}');
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_hex(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(HEX[(byte >> 4) as usize] as char);
    out.push(HEX[(byte & 0x0f) as usize] as char);
}

fn print_type_ref(out: &mut String, ty: &TypeRef) {
    match ty {
        TypeRef::Named { name, args } => print_applied(out, name, args),
        TypeRef::Dec { precision, scale } => {
            out.push_str("DEC(");
            out.push_str(&precision.to_string());
            out.push(',');
            out.push_str(&scale.to_string());
            out.push(')');
        }
        TypeRef::Relation(heading) => {
            out.push_str("RELATION");
            print_heading(out, heading);
        }
        TypeRef::Tuple(heading) => {
            out.push_str("TUPLE");
            print_heading(out, heading);
        }
    }
}

fn print_possrep_rep(out: &mut String, ty: &TypeRef) {
    match ty {
        TypeRef::Named { name, args } if args.is_empty() => match name.as_str() {
            "Bool" => out.push_str("BOOL"),
            "Int" => out.push_str("INT"),
            "Text" => out.push_str("TEXT"),
            "Bytes" => out.push_str("BYTES"),
            _ => print_type_ref(out, ty),
        },
        _ => print_type_ref(out, ty),
    }
}

fn print_applied(out: &mut String, name: &Ident, args: &[TypeRef]) {
    // `Int` and `Text` are built-in type names. The possrep keywords are `INT` and `TEXT`.
    push_type_name(out, name);
    if args.is_empty() {
        return;
    }
    out.push('<');
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        print_type_ref(out, arg);
    }
    out.push('>');
}

fn print_params(out: &mut String, params: &[Ident]) {
    if params.is_empty() {
        return;
    }
    out.push('<');
    for (i, param) in params.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_ident(out, param);
    }
    out.push('>');
}

fn print_heading(out: &mut String, heading: &Heading) {
    brace(out, |out| {
        for (i, attr) in heading.attrs().iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            push_ident(out, &attr.name);
            out.push(' ');
            print_type_ref(out, &attr.ty);
        }
    });
}

fn print_attrs(out: &mut String, attrs: &[(Ident, TypeRef)]) {
    brace(out, |out| print_typed_fields(out, attrs));
}

fn print_typed_fields(out: &mut String, fields: &[(Ident, TypeRef)]) {
    for (i, (name, ty)) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_ident(out, name);
        out.push(' ');
        print_type_ref(out, ty);
    }
}

fn print_sets(out: &mut String, sets: &[(Ident, ScalarExpr)]) {
    for (i, (name, expr)) in sets.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_ident(out, name);
        out.push_str(" := ");
        print_scalar(out, expr, PREC_IF);
    }
}

/// Constructor and tuple-literal fields are `name expr`, not `name := expr`.
fn print_inits(out: &mut String, fields: &[(Ident, ScalarExpr)]) {
    for (i, (name, expr)) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_ident(out, name);
        out.push(' ');
        print_scalar(out, expr, PREC_IF);
    }
}

fn print_call(out: &mut String, name: &Ident, args: &[ScalarExpr]) {
    push_ident(out, name);
    out.push('(');
    for (index, arg) in args.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        print_scalar(out, arg, PREC_IF);
    }
    out.push(')');
}

fn push_idents(out: &mut String, names: &[Ident]) {
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_ident(out, name);
    }
}

fn push_type_name(out: &mut String, ident: &Ident) {
    if matches!(ident.as_str(), "Bool" | "Int" | "Text" | "Bytes") {
        out.push_str(ident.as_str());
        return;
    }
    push_ident(out, ident);
}

fn push_ident(out: &mut String, ident: &Ident) {
    let name = ident.as_str();
    if is_keyword(name) {
        out.push('`');
        out.push_str(name);
        out.push('`');
    } else {
        out.push_str(name);
    }
}

pub(crate) fn is_keyword(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "ALL"
            | "AND"
            | "AS"
            | "BOOL"
            | "BUT"
            | "BY"
            | "BYTES"
            | "CASE"
            | "CAST"
            | "CHECK"
            | "CONSTRAINT"
            | "COUNT"
            | "DATABASE"
            | "DEC"
            | "DELETE"
            | "DISTINCT"
            | "DROP"
            | "ELSE"
            | "END"
            | "EQ"
            | "EXISTS"
            | "EXPLAIN"
            | "EXTEND"
            | "FALSE"
            | "GROUP"
            | "IF"
            | "INDEX"
            | "INSERT"
            | "INT"
            | "INTERSECT"
            | "IS"
            | "JOIN"
            | "KEY"
            | "MATCHING"
            | "MAX"
            | "MIN"
            | "MINUS"
            | "NE"
            | "NOT"
            | "ON"
            | "OPERATOR"
            | "OR"
            | "POSSREP"
            | "RELATION"
            | "RENAME"
            | "RETURNS"
            | "SET"
            | "SORT"
            | "STARTS_WITH"
            | "SUBSET"
            | "SUBSET_OF"
            | "SUM"
            | "SUMMARIZE"
            | "SUPERSET"
            | "SUPERSET_OF"
            | "SYS"
            | "TABLE_DEE"
            | "TABLE_DUM"
            | "TCLOSE"
            | "TEXT"
            | "THE"
            | "THEN"
            | "TIMES"
            | "TO"
            | "TOP"
            | "TRUE"
            | "TUPLE"
            | "TYPE"
            | "UNGROUP"
            | "UNION"
            | "UNWRAP"
            | "UPDATE"
            | "USER_VERSION"
            | "VIEW"
            | "WHEN"
            | "WHERE"
            | "WITH"
            | "WRAP"
    )
}

/// `{ body }` with a space inside, or `{ }` when `body` writes nothing.
fn brace(out: &mut String, body: impl FnOnce(&mut String)) {
    out.push_str(" { ");
    let inner = out.len();
    body(out);
    if out.len() == inner {
        out.pop();
    }
    out.push_str(" }");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Heading;

    fn ident(name: &str) -> Ident {
        Ident::new(name).expect("ident")
    }

    fn attr(name: &str) -> ScalarExpr {
        ScalarExpr::Attr {
            qualifier: None,
            name: ident(name),
        }
    }

    fn var(name: &str) -> RelExpr {
        RelExpr::Var(ident(name))
    }

    fn int(n: i64) -> ScalarExpr {
        ScalarExpr::Lit(Literal::Int(n))
    }

    fn text(s: &str) -> ScalarExpr {
        ScalarExpr::Lit(Literal::Text(s.into()))
    }

    fn named(name: &str) -> TypeRef {
        TypeRef::named(ident(name))
    }

    #[test]
    fn projection_of_join_parenthesizes_the_join() {
        let expr = RelExpr::Project {
            cols: ProjectList::Only(vec![ident("sno"), ident("city"), ident("qty")]),
            input: Box::new(RelExpr::Join(
                Box::new(RelExpr::Restrict {
                    input: Box::new(var("S")),
                    pred: Box::new(BoolExpr::Cmp(attr("status"), CmpOp::Ge, int(20))),
                }),
                Box::new(var("SP")),
            )),
        };
        assert_eq!(
            expr_to_string(&expr),
            "(S WHERE status >= 20 JOIN SP) { sno, city, qty }"
        );
    }

    #[test]
    fn concat_is_looser_than_plus() {
        let expr = ScalarExpr::Binary {
            op: BinOp::Concat,
            left: Box::new(ScalarExpr::Binary {
                op: BinOp::Concat,
                left: Box::new(attr("sname")),
                right: Box::new(text(", ")),
            }),
            right: Box::new(attr("city")),
        };
        assert_eq!(scalar_to_string(&expr), r#"sname || ", " || city"#);

        let sum_outside = ScalarExpr::Binary {
            op: BinOp::Add,
            left: Box::new(ScalarExpr::Binary {
                op: BinOp::Concat,
                left: Box::new(attr("a")),
                right: Box::new(attr("b")),
            }),
            right: Box::new(attr("c")),
        };
        assert_eq!(scalar_to_string(&sum_outside), "(a || b) + c");

        let sum_inside = ScalarExpr::Binary {
            op: BinOp::Concat,
            left: Box::new(attr("a")),
            right: Box::new(ScalarExpr::Binary {
                op: BinOp::Add,
                left: Box::new(attr("b")),
                right: Box::new(attr("c")),
            }),
        };
        assert_eq!(scalar_to_string(&sum_inside), "a || b + c");
    }

    #[test]
    fn constructors_and_short_patterns() {
        let some = ScalarExpr::Construct {
            ty: ident("Option"),
            args: vec![named("Int")],
            variant: ident("Some"),
            fields: vec![(ident("value"), int(1))],
        };
        assert_eq!(scalar_to_string(&some), "Option<Int>::Some { value 1 }");

        let nested = ScalarExpr::Construct {
            ty: ident("Option"),
            args: vec![TypeRef::app(ident("Option"), vec![named("Int")])],
            variant: ident("Some"),
            fields: vec![(
                ident("value"),
                ScalarExpr::Construct {
                    ty: ident("Option"),
                    args: vec![named("Int")],
                    variant: ident("None"),
                    fields: vec![],
                },
            )],
        };
        assert_eq!(
            scalar_to_string(&nested),
            "Option<Option<Int>>::Some { value Option<Int>::None }"
        );

        let case = ScalarExpr::Case {
            scrutinee: Box::new(attr("shape")),
            arms: vec![
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: ident("Shape"),
                        args: vec![],
                        variant: ident("Circle"),
                        fields: vec![FieldPat {
                            field: ident("radius"),
                            pat: Some(Box::new(Pattern::Bind(ident("radius")))),
                        }],
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(attr("radius"))),
                },
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: ident("Shape"),
                        args: vec![],
                        variant: ident("Rect"),
                        fields: vec![
                            FieldPat {
                                field: ident("w"),
                                pat: None,
                            },
                            FieldPat {
                                field: ident("h"),
                                pat: Some(Box::new(Pattern::Bind(ident("h")))),
                            },
                        ],
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(ScalarExpr::Binary {
                        op: BinOp::Mul,
                        left: Box::new(attr("w")),
                        right: Box::new(attr("h")),
                    })),
                },
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: ident("Shape"),
                        args: vec![],
                        variant: ident("Point"),
                        fields: vec![],
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(int(0))),
                },
            ],
        };
        assert_eq!(
            scalar_to_string(&case),
            "CASE shape WHEN Shape::Circle { radius } THEN radius WHEN Shape::Rect { w, h } THEN w * h WHEN Shape::Point THEN 0 END"
        );
    }

    #[test]
    fn relation_eq_is_not_scalar_eq() {
        let rel = BoolExpr::RelCmp(Box::new(var("S")), RelCmpOp::Eq, Box::new(var("SP")));
        assert_eq!(bool_to_string(&rel), "S EQ SP");
        let scalar = BoolExpr::Cmp(attr("status"), CmpOp::Eq, attr("city"));
        assert_eq!(bool_to_string(&scalar), "status = city");
        let quoted = BoolExpr::Cmp(attr("where"), CmpOp::Eq, int(1));
        assert_eq!(bool_to_string(&quoted), "`where` = 1");
    }

    #[test]
    fn generic_sums_print_without_spaces() {
        let tree = Statement::TypeDef(TypeDef::Union {
            name: ident("Tree"),
            params: vec![ident("T")],
            variants: vec![
                VariantDef {
                    name: ident("Leaf"),
                    fields: vec![(ident("value"), named("T"))],
                },
                VariantDef {
                    name: ident("Node"),
                    fields: vec![
                        (ident("left"), TypeRef::app(ident("Tree"), vec![named("T")])),
                        (
                            ident("right"),
                            TypeRef::app(ident("Tree"), vec![named("T")]),
                        ),
                    ],
                },
            ],
            constraint: None,
        });
        assert_eq!(
            statement_to_string(&tree),
            "TYPE Tree<T> UNION { Leaf { value T }, Node { left Tree<T>, right Tree<T> } }"
        );

        let either = Statement::TypeDef(TypeDef::Union {
            name: ident("Either"),
            params: vec![ident("L"), ident("R")],
            variants: vec![
                VariantDef {
                    name: ident("Left"),
                    fields: vec![(ident("value"), named("L"))],
                },
                VariantDef {
                    name: ident("Right"),
                    fields: vec![(ident("value"), named("R"))],
                },
            ],
            constraint: None,
        });
        assert_eq!(
            statement_to_string(&either),
            "TYPE Either<L,R> UNION { Left { value L }, Right { value R } }"
        );
    }

    #[test]
    fn boolean_case_is_a_constraint() {
        let expr = Statement::TypeDef(TypeDef::Union {
            name: ident("Expr"),
            params: vec![],
            variants: vec![
                VariantDef {
                    name: ident("Lit"),
                    fields: vec![(ident("n"), named("Int"))],
                },
                VariantDef {
                    name: ident("Add"),
                    fields: vec![
                        (ident("left"), named("Expr")),
                        (ident("right"), named("Expr")),
                    ],
                },
            ],
            constraint: Some(BoolExpr::Case {
                scrutinee: Box::new(attr("value")),
                arms: vec![
                    CaseArm {
                        pattern: Pattern::Variant {
                            ty: ident("Expr"),
                            args: vec![],
                            variant: ident("Lit"),
                            fields: vec![FieldPat {
                                field: ident("n"),
                                pat: Some(Box::new(Pattern::Bind(ident("n")))),
                            }],
                        },
                        guard: None,
                        body: CaseBody::Bool(Box::new(BoolExpr::Cmp(attr("n"), CmpOp::Ge, int(0)))),
                    },
                    CaseArm {
                        pattern: Pattern::Variant {
                            ty: ident("Expr"),
                            args: vec![],
                            variant: ident("Add"),
                            fields: vec![
                                FieldPat {
                                    field: ident("left"),
                                    pat: Some(Box::new(Pattern::Wild)),
                                },
                                FieldPat {
                                    field: ident("right"),
                                    pat: Some(Box::new(Pattern::Wild)),
                                },
                            ],
                        },
                        guard: None,
                        body: CaseBody::Bool(Box::new(BoolExpr::Lit(true))),
                    },
                ],
            }),
        });
        assert_eq!(
            statement_to_string(&expr),
            "TYPE Expr UNION { Lit { n Int }, Add { left Expr, right Expr } } CONSTRAINT CASE value WHEN Expr::Lit { n } THEN n >= 0 WHEN Expr::Add { left _, right _ } THEN TRUE END"
        );
    }

    #[test]
    fn with_matches_the_worked_example() {
        let expr = RelExpr::Let {
            name: ident("parts"),
            value: Box::new(RelExpr::Restrict {
                input: Box::new(var("SP")),
                pred: Box::new(BoolExpr::Cmp(
                    attr("qty"),
                    CmpOp::Gt,
                    ScalarExpr::Selector {
                        ty: ident("Qty"),
                        arg: Box::new(int(100)),
                    },
                )),
            }),
            body: Box::new(RelExpr::Join(Box::new(var("S")), Box::new(var("parts")))),
        };
        assert_eq!(
            expr_to_string(&expr),
            "WITH parts := SP WHERE qty > Qty(100) : S JOIN parts"
        );
    }

    #[test]
    fn script_covers_ddl_writes_and_literals() {
        let heading = Heading::try_new(vec![(ident("city"), named("Text"))]).expect("heading");
        let program = Program {
            statements: vec![
                Statement::TypeDef(TypeDef::Possrep {
                    name: ident("Sno"),
                    rep: named("Text"),
                    constraint: Some(BoolExpr::Cmp(attr("value"), CmpOp::Ne, text(""))),
                }),
                Statement::RelationDef(super::super::RelationDef {
                    name: ident("S"),
                    attrs: vec![(ident("sno"), named("Sno")), (ident("city"), named("Text"))],
                    keys: vec![vec![ident("sno")]],
                }),
                Statement::Writes(vec![
                    Write::Delete {
                        target: ident("SP"),
                        pred: Some(BoolExpr::Cmp(
                            attr("sno"),
                            CmpOp::Eq,
                            ScalarExpr::Selector {
                                ty: ident("Sno"),
                                arg: Box::new(text("S1")),
                            },
                        )),
                    },
                    Write::Delete {
                        target: ident("S"),
                        pred: Some(BoolExpr::Cmp(
                            attr("sno"),
                            CmpOp::Eq,
                            ScalarExpr::Selector {
                                ty: ident("Sno"),
                                arg: Box::new(text("S1")),
                            },
                        )),
                    },
                ]),
                Statement::Expr(RelExpr::Literal {
                    heading: Some(heading),
                    tuples: vec![TupleLit {
                        fields: vec![(ident("city"), text("London"))],
                    }],
                }),
            ],
        };
        assert_eq!(
            to_script(&program),
            "\
TYPE Sno POSSREP { TEXT } CONSTRAINT value <> \"\";
RELATION S { sno Sno, city Text } { KEY { sno } };
DELETE SP WHERE sno = Sno(\"S1\"), DELETE S WHERE sno = Sno(\"S1\");
RELATION { city Text } { TUPLE { city \"London\" } };
"
        );
    }

    #[test]
    fn precedence_parentheses_and_escapes() {
        let minus = ScalarExpr::Binary {
            op: BinOp::Sub,
            left: Box::new(attr("a")),
            right: Box::new(ScalarExpr::Binary {
                op: BinOp::Sub,
                left: Box::new(attr("b")),
                right: Box::new(attr("c")),
            }),
        };
        assert_eq!(scalar_to_string(&minus), "a - (b - c)");

        let neg = ScalarExpr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(ScalarExpr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(int(1)),
            }),
        };
        assert_eq!(scalar_to_string(&neg), "-(-1)");

        let bytes = ScalarExpr::Lit(Literal::Bytes(vec![0xde, 0xad]));
        assert_eq!(scalar_to_string(&bytes), "X'DEAD'");
        assert_eq!(scalar_to_string(&text("a\"b\\c\n")), r#""a\"b\\c\n""#);

        let params = BoolExpr::And(
            Box::new(BoolExpr::Cmp(
                attr("status"),
                CmpOp::Ge,
                ScalarExpr::ParamPos(0),
            )),
            Box::new(BoolExpr::Cmp(
                attr("city"),
                CmpOp::Eq,
                ScalarExpr::ParamNamed(ident("city")),
            )),
        );
        assert_eq!(bool_to_string(&params), "status >= $1 AND city = :city");

        let cast = ScalarExpr::Cast {
            expr: Box::new(attr("qty")),
            ty: TypeRef::dec(18, 4).expect("dec"),
        };
        assert_eq!(scalar_to_string(&cast), "CAST(qty AS DEC(18,4))");
    }

    #[test]
    fn postfix_chain_and_summarize() {
        let expr = RelExpr::Group {
            input: Box::new(RelExpr::Extend {
                input: Box::new(RelExpr::Rename {
                    input: Box::new(var("S")),
                    map: vec![(ident("city"), ident("town"))],
                }),
                items: vec![(ident("a"), int(1))],
            }),
            cols: vec![ident("a")],
            as_name: ident("g"),
        };
        assert_eq!(
            expr_to_string(&expr),
            "S RENAME { city AS town } EXTEND { a := 1 } GROUP { a } AS g"
        );

        let sum = RelExpr::Summarize {
            input: Box::new(var("SP")),
            by: vec![ident("sno")],
            aggs: vec![
                AggItem {
                    name: ident("n"),
                    func: AggFunc::Count,
                    arg: None,
                },
                AggItem {
                    name: ident("total"),
                    func: AggFunc::Sum,
                    arg: Some(attr("qty")),
                },
            ],
        };
        assert_eq!(
            expr_to_string(&sum),
            "SUMMARIZE SP BY { sno } : { n := COUNT(), total := SUM(qty) }"
        );
    }
}
