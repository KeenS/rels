//! Surface syntax tree. Hand-built or parsed. The printer in [`print`] is the canonical script.
//!
//! `Display` is not derived. Keyword case and relation-comparison spelling are normalized by the printer.

pub mod print;

use crate::value::{Heading, Ident, TypeRef};

/// A script. Statements are simultaneous only inside one [`Statement::Writes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// In source order.
    pub statements: Vec<Statement>,
}

/// One semicolon-terminated statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    /// `TYPE`.
    TypeDef(TypeDef),
    /// `RELATION`.
    RelationDef(RelationDef),
    /// `VIEW name AS expr`.
    ViewDef {
        /// View name.
        name: Ident,
        /// Defining expression.
        query: RelExpr,
    },
    /// `OPERATOR name(params) RETURNS type; body`.
    ///
    /// The semicolon after the return type is part of this statement. The
    /// body's own semicolon is the statement terminator.
    OperatorDef {
        /// Operator name.
        name: Ident,
        /// Parameter names and types, in source order.
        params: Vec<(Ident, TypeRef)>,
        /// Declared result.
        returns: OperatorReturn,
        /// Body. A `BOOL` return is a predicate. `RELATION` is a relation
        /// expression. Any other return is a scalar.
        body: OperatorBody,
    },
    /// `INDEX name ON rel { attrs }` with an optional property and representation.
    IndexDef {
        /// Index name.
        name: Ident,
        /// Target relation.
        rel: Ident,
        /// Key attributes, in index order.
        attrs: Vec<Ident>,
        /// Absent means the secondary B+tree. `BY` names a representation.
        clause: IndexClause,
    },
    /// `CONSTRAINT name pred`.
    ConstraintDef {
        /// Constraint name.
        name: Ident,
        /// The predicate as written. It is stored and checked after the statement.
        pred: BoolExpr,
    },
    /// `DROP`.
    Drop {
        /// What is being dropped.
        kind: DropKind,
        /// Object name. A type drop is the template or possrep name, not an application.
        name: Ident,
    },
    /// `RENAME RELATION`.
    RenameRelation {
        /// Current name.
        from: Ident,
        /// New name.
        to: Ident,
    },
    /// `SET USER_VERSION`.
    SetUserVersion(i64),
    /// `CHECK DATABASE`.
    CheckDatabase,
    /// `EXPLAIN` of one statement.
    Explain(Box<Statement>),
    /// One statement. Several arms are simultaneous.
    Writes(Vec<Write>),
    /// A relation expression used as a query, not as a script statement in the grammar.
    Expr(RelExpr),
}

/// Property written before `BY` on an index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexProperty {
    /// One cell per distinct value of the index attributes.
    Distinct,
    /// Key order. A non-unique B+tree the planner can walk instead of sorting.
    Sort,
}

/// Optional tail of [`Statement::IndexDef`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexClause {
    /// No `BY` clause. The index is the secondary B+tree.
    Default,
    /// `[DISTINCT | SORT] BY "method"`. `method` is the literal as written.
    Named {
        /// `None` is `BY` with no property keyword.
        property: Option<IndexProperty>,
        /// Representation name, unchanged from the source literal.
        method: String,
    },
}

/// `DROP` target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropKind {
    /// A base relation.
    Relation,
    /// A view.
    View,
    /// A secondary index.
    Index,
    /// A constraint.
    Constraint,
    /// A possrep or a sum template.
    Type,
    /// A read-only operator.
    Operator,
}

/// Declared result of [`Statement::OperatorDef`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperatorReturn {
    /// A scalar type, including `BOOL`.
    Scalar(TypeRef),
    /// `RELATION { ... }`.
    Relation(Heading),
}

/// Body of [`Statement::OperatorDef`]. The return clause chooses the variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperatorBody {
    /// Scalar expression. The return type is not `BOOL` and not a relation.
    Scalar(ScalarExpr),
    /// Predicate. The return type is `BOOL`.
    Bool(BoolExpr),
    /// Relation expression.
    Rel(RelExpr),
}

/// A base relation. Key names are not in the grammar; the catalog synthesizes `key_0`, `key_1`, ….
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationDef {
    /// Relation name.
    pub name: Ident,
    /// Attributes in declaration order.
    pub attrs: Vec<(Ident, TypeRef)>,
    /// Each key is an attribute list. At least one in a parsed statement.
    pub keys: Vec<Vec<Ident>>,
}

/// One arm of [`Statement::Writes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    /// `name := expr`.
    Assign {
        /// Target relation.
        target: Ident,
        /// New contents.
        expr: RelExpr,
    },
    /// `INSERT name expr`.
    Insert {
        /// Target relation.
        target: Ident,
        /// Tuples to insert.
        expr: RelExpr,
    },
    /// `DELETE name [WHERE pred]`. A missing predicate is every tuple.
    Delete {
        /// Target relation.
        target: Ident,
        /// `None` is the source spelling with no `WHERE`.
        pred: Option<BoolExpr>,
    },
    /// `UPDATE name [WHERE pred] ( sets )`.
    Update {
        /// Target relation.
        target: Ident,
        /// `None` updates every tuple.
        pred: Option<BoolExpr>,
        /// Assignments. Names decide the attribute; source order is kept.
        sets: Vec<(Ident, ScalarExpr)>,
    },
}

/// A relation expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelExpr {
    /// A stored name or a `WITH` binding.
    Var(Ident),
    /// `name(args)` in relation position.
    Apply {
        /// Operator name.
        name: Ident,
        /// Arguments in source order.
        args: Vec<ScalarExpr>,
    },
    /// The relation with one empty tuple.
    Dee,
    /// The empty relation of the empty heading.
    Dum,
    /// `TUPLE` in relation position: the current tuple as a one-tuple relation.
    ///
    /// Legal in `EXTEND`, `WHERE`, and an aggregate argument. `TUPLE` followed
    /// by `{` is a tuple literal, not this form.
    Current,
    /// `RELATION`. `heading: None` infers the heading and needs at least one tuple.
    Literal {
        /// Explicit heading, or inference.
        heading: Option<Heading>,
        /// Tuple literals in source order. The value is a set.
        tuples: Vec<TupleLit>,
    },
    /// `WITH name := value : body`.
    Let {
        /// Binding name.
        name: Ident,
        /// Bound expression.
        value: Box<RelExpr>,
        /// Body.
        body: Box<RelExpr>,
    },
    /// `{ cols }` or `{ ALL BUT cols }`.
    Project {
        /// Input.
        input: Box<RelExpr>,
        /// Kept or dropped names.
        cols: ProjectList,
    },
    /// `RENAME { a AS b }`.
    Rename {
        /// Input.
        input: Box<RelExpr>,
        /// Pairs `(from, to)`, simultaneous.
        map: Vec<(Ident, Ident)>,
    },
    /// `WHERE`.
    Restrict {
        /// Input.
        input: Box<RelExpr>,
        /// Predicate.
        pred: Box<BoolExpr>,
    },
    /// Natural join.
    Join(Box<RelExpr>, Box<RelExpr>),
    /// Cartesian product. A shared name is a static error.
    Times(Box<RelExpr>, Box<RelExpr>),
    /// Set union.
    Union(Box<RelExpr>, Box<RelExpr>),
    /// Set difference.
    Minus(Box<RelExpr>, Box<RelExpr>),
    /// Set intersection.
    Intersect(Box<RelExpr>, Box<RelExpr>),
    /// Semijoin.
    Matching(Box<RelExpr>, Box<RelExpr>),
    /// Antijoin.
    NotMatching(Box<RelExpr>, Box<RelExpr>),
    /// One simultaneous `EXTEND`. Items do not see each other.
    Extend {
        /// Input.
        input: Box<RelExpr>,
        /// New attributes.
        items: Vec<(Ident, ScalarExpr)>,
    },
    /// `SUMMARIZE`. An empty `by` is the grand aggregate.
    Summarize {
        /// Input. Postfix on this input is inside the summarize.
        input: Box<RelExpr>,
        /// Grouping attributes.
        by: Vec<Ident>,
        /// Aggregate items.
        aggs: Vec<AggItem>,
    },
    /// `TCLOSE r { from, to }`. Transitive closure of a two-attribute relation.
    TClose {
        /// Input. Its heading is the result heading.
        input: Box<RelExpr>,
        /// Source attribute of an edge.
        from: Ident,
        /// Target attribute of an edge.
        to: Ident,
    },
    /// `GROUP { cols } AS name`.
    Group {
        /// Input.
        input: Box<RelExpr>,
        /// Attributes moved into the RVA.
        cols: Vec<Ident>,
        /// New attribute.
        as_name: Ident,
    },
    /// `UNGROUP name`.
    Ungroup {
        /// Input.
        input: Box<RelExpr>,
        /// Relation-valued attribute.
        attr: Ident,
    },
    /// `WRAP { cols } AS name`.
    Wrap {
        /// Input.
        input: Box<RelExpr>,
        /// Attributes moved into the tuple.
        cols: Vec<Ident>,
        /// New attribute.
        as_name: Ident,
    },
    /// `UNWRAP name`.
    Unwrap {
        /// Input.
        input: Box<RelExpr>,
        /// Tuple-valued attribute.
        attr: Ident,
    },
    /// `TOP n [TO m] BY { attrs } [AS ord]`.
    ///
    /// Keeps positions `n + 1` through `m` of the unique order named by `by`.
    /// `from` is `n`. Omitting `TO` stores `n` as the integer `0`. `ord` is the
    /// 1-based position in that full order.
    Top {
        /// Input.
        input: Box<RelExpr>,
        /// Tuples before this 0-based position are skipped.
        from: ScalarExpr,
        /// The first position that is not kept.
        to: ScalarExpr,
        /// Attributes that determine the order. The list is not empty.
        by: Vec<Ident>,
        /// New `INT` attribute holding the 1-based position.
        ord: Option<Ident>,
    },
}

/// Projection list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectList {
    /// `{ a, b }`.
    Only(Vec<Ident>),
    /// `{ ALL BUT a }`. Bind replaces this with [`ProjectList::Only`].
    AllBut(Vec<Ident>),
}

/// One tuple in a relation literal. Fields are scalar expressions, not runtime values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TupleLit {
    /// `(name, expr)` in source order.
    pub fields: Vec<(Ident, ScalarExpr)>,
}

/// One aggregate of `SUMMARIZE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AggItem {
    /// Result attribute.
    pub name: Ident,
    /// Aggregate function.
    pub func: AggFunc,
    /// `None` for `COUNT()`.
    pub arg: Option<ScalarExpr>,
}

/// Aggregate functions. `COUNT` takes no argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    /// `COUNT()`.
    Count,
    /// `SUM`.
    Sum,
    /// `MIN`.
    Min,
    /// `MAX`.
    Max,
    /// Boolean conjunction.
    And,
    /// Boolean disjunction.
    Or,
}

/// A boolean expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoolExpr {
    /// `TRUE` or `FALSE` in boolean position. The same words are also [`Literal`]s.
    Lit(bool),
    /// A scalar call used as a predicate, with no comparison after it.
    Value(ScalarExpr),
    /// `NOT`.
    Not(Box<BoolExpr>),
    /// `AND`.
    And(Box<BoolExpr>, Box<BoolExpr>),
    /// `OR`.
    Or(Box<BoolExpr>, Box<BoolExpr>),
    /// Scalar comparison. Two bare names are attributes, not relation equality.
    Cmp(ScalarExpr, CmpOp, ScalarExpr),
    /// Relation comparison. The printer spells equality `EQ` and inequality `NE`.
    RelCmp(Box<RelExpr>, RelCmpOp, Box<RelExpr>),
    /// `value STARTS_WITH prefix`. Both operands are `TEXT`, or both are `BYTES`.
    ///
    /// Order is unsigned bytes. A constant prefix on a leading index attribute
    /// is a range.
    StartsWith(ScalarExpr, ScalarExpr),
    /// `EXISTS`.
    Exists(Box<RelExpr>),
    /// `scrutinee IS Type::Variant` or `Type<Args>::Variant`. No binders.
    ///
    /// Empty `args` is the source spelling with no type-argument list. On a generic
    /// scrutinee, bind uses that scrutinee's instantiation.
    Is {
        /// Value being tested.
        scrutinee: ScalarExpr,
        /// Type or template name.
        ty: Ident,
        /// Present only when the source wrote `<…>`.
        args: Vec<TypeRef>,
        /// Variant name.
        variant: Ident,
    },
    /// `CASE` in boolean position. Arm bodies are booleans.
    Case {
        /// Sum or tuple.
        scrutinee: Box<ScalarExpr>,
        /// Tried in order.
        arms: Vec<CaseArm>,
    },
}

/// Scalar comparison operators. `=` of two names is this, not [`RelCmpOp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    /// `=`.
    Eq,
    /// `<>`.
    Ne,
    /// `<`.
    Lt,
    /// `<=`.
    Le,
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
}

/// Relation comparison operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelCmpOp {
    /// `EQ`.
    Eq,
    /// `NE`.
    Ne,
    /// `SUBSET_OF`.
    SubsetEq,
    /// `SUBSET`.
    Subset,
    /// `SUPERSET_OF`.
    SupersetEq,
    /// `SUPERSET`.
    Superset,
}

/// A scalar expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScalarExpr {
    /// `status` or `SP.sno`.
    Attr {
        /// Relation qualifier of a qualified attribute.
        qualifier: Option<Ident>,
        /// Attribute name.
        name: Ident,
    },
    /// A literal. [`Literal::Dec`] is `digits.digits`. Scale 0 is an integer.
    Lit(Literal),
    /// `$1` is [`ScalarExpr::ParamPos`]`(0)`. `$0` is not representable.
    ParamPos(u32),
    /// `:name`, lowered to [`ScalarExpr::ParamPos`] at bind.
    ParamNamed(Ident),
    /// Possrep selector `Sno(expr)`, or a one-argument operator call.
    ///
    /// Bind reports a type error when the name is both a selector and an operator.
    Selector {
        /// Possrep or operator name.
        ty: Ident,
        /// The single representation argument.
        arg: Box<ScalarExpr>,
    },
    /// `name()` or `name(a, b, ...)`. One argument stays a [`ScalarExpr::Selector`].
    Apply {
        /// Operator name.
        name: Ident,
        /// Arguments in source order. Empty is a call with no parameters.
        args: Vec<ScalarExpr>,
    },
    /// `THE(expr)`.
    The(Box<ScalarExpr>),
    /// `CAST(expr AS type)`.
    Cast {
        /// Input.
        expr: Box<ScalarExpr>,
        /// Target type.
        ty: TypeRef,
    },
    /// Unary minus.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand.
        expr: Box<ScalarExpr>,
    },
    /// `+`, `-`, `*`, `/`, or `||`.
    Binary {
        /// Operator.
        op: BinOp,
        /// Left operand.
        left: Box<ScalarExpr>,
        /// Right operand.
        right: Box<ScalarExpr>,
    },
    /// `IF cond THEN then ELSE else END`.
    If {
        /// Condition.
        cond: Box<BoolExpr>,
        /// Then branch.
        then_: Box<ScalarExpr>,
        /// Else branch.
        else_: Box<ScalarExpr>,
    },
    /// `Type::Variant` or `Type<Args>::Variant`. Empty `args` means no type-argument list.
    Construct {
        /// Type or template name.
        ty: Ident,
        /// Type arguments. Empty for a monomorphic type.
        args: Vec<TypeRef>,
        /// Variant name.
        variant: Ident,
        /// Fields in source order. A unit variant has none.
        fields: Vec<(Ident, ScalarExpr)>,
    },
    /// `CASE` in scalar position.
    Case {
        /// Sum or tuple.
        scrutinee: Box<ScalarExpr>,
        /// Tried in order.
        arms: Vec<CaseArm>,
    },
    /// `TUPLE { name expr, … }`. An empty list is the empty tuple.
    Tuple(Vec<(Ident, ScalarExpr)>),
    /// A relation used as a scalar. The attribute type is a relation.
    Rel(Box<RelExpr>),
}

/// One `CASE` arm. The body kind matches the `CASE` position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseArm {
    /// Pattern.
    pub pattern: Pattern,
    /// `IF` guard. Binders of `pattern` are in scope here and in the body.
    pub guard: Option<Box<BoolExpr>>,
    /// Arm result.
    pub body: CaseBody,
}

/// Arm result. One `CASE` does not mix the two; the tree can still hold either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaseBody {
    /// Scalar `CASE`.
    Scalar(Box<ScalarExpr>),
    /// Boolean `CASE`.
    Bool(Box<BoolExpr>),
}

/// A pattern. `_` is [`Pattern::Wild`], not an identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// `_`.
    Wild,
    /// A name bound by this pattern.
    Bind(Ident),
    /// `Type::Variant` or `Type<Args>::Variant`.
    ///
    /// Empty `args` omits the argument list. Bind then uses the scrutinee's instantiation.
    Variant {
        /// Type or template name.
        ty: Ident,
        /// Type arguments, if written.
        args: Vec<TypeRef>,
        /// Variant name.
        variant: Ident,
        /// Listed fields. An unlisted field is ignored.
        fields: Vec<FieldPat>,
    },
    /// `TUPLE { … }`.
    Tuple(Vec<FieldPat>),
}

/// One field of a variant or tuple pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldPat {
    /// Field name.
    pub field: Ident,
    /// `None` omits the pattern. Parse normalizes that to `Some(Bind(field))`.
    /// The printer emits `{ field }` for `None` and for a binder of the same name.
    pub pat: Option<Box<Pattern>>,
}

/// `TYPE` declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeDef {
    /// Nominal product of one component.
    Possrep {
        /// Type name.
        name: Ident,
        /// Representation. Parsed forms are `BOOL`, `INT`, `TEXT`, `BYTES`, or `DEC`.
        rep: TypeRef,
        /// Tuple-local predicate over `value`.
        constraint: Option<BoolExpr>,
    },
    /// Nominal sum. `params` is empty for a monomorphic sum.
    Union {
        /// Type name.
        name: Ident,
        /// Type parameters, in order. A possrep has none; this arm has zero to four.
        params: Vec<Ident>,
        /// At least one in a parsed statement.
        variants: Vec<VariantDef>,
        /// Monomorphic sums only. A template constraint is a bind error.
        constraint: Option<BoolExpr>,
    },
}

/// One constructor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantDef {
    /// Variant name.
    pub name: Ident,
    /// Fields in declaration order. Empty is a unit variant.
    pub fields: Vec<(Ident, TypeRef)>,
}

/// Scalar literal. [`Literal::Dec`] is `digits.digits`, with a digit on each side of the point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Literal {
    /// `TRUE` or `FALSE`.
    Bool(bool),
    /// Integer. A negative token in source is unary minus, not this variant.
    Int(i64),
    /// Double-quoted text.
    Text(String),
    /// `X'…'` bytes.
    Bytes(Vec<u8>),
    /// `digits.digits`. The scale is the number of digits after the point.
    Dec {
        /// Unscaled integer, `value * 10^scale`.
        minor: i128,
        /// Smallest precision that holds `minor` at `scale`.
        precision: u8,
        /// Digits after the point.
        scale: u8,
    },
}

/// Infix scalar operators. [`BinOp::Concat`] is `||`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `||`.
    Concat,
}

/// Prefix scalar operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    /// Unary minus.
    Neg,
}
