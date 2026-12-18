# Rel reference

This is the query language rels 0.2.0 executes. The tutorial is [tutorial.md](tutorial.md). Format version 1 is stable. A change to the file format bumps that version, and a logical dump is the migration path.

A relation is a set of tuples. A tuple is a set of named, typed attributes. Duplicate tuples are one tuple. Attribute order is not part of heading equality. Result order is not part of the language. There is no null.

## How to read a script

A script is a sequence of statements. Each statement ends with `;`. Keywords are case-insensitive. Identifiers are case-sensitive.

`Program::parse` parses and does not execute. Execution goes through `Txn` or `Database::execute_script`. A script passed to `execute_script` is one transaction: a failing statement rolls the call back. Inside an open transaction, an earlier successful statement remains until commit or rollback. One statement is atomic on its own.

The longest script `execute_script` accepts is 1 MiB (`Limits(ScriptBytes)`).

### Lexical rules

Whitespace is ignored, including a leading U+FEFF. Comments are `--` through the end of the line, and `/* ... */`. A block comment ends at the first `*/`.

An identifier matches `[A-Za-z_][A-Za-z0-9_]*`, is at most 64 bytes, and is not the single character `_`. `_` is the pattern wildcard. A keyword used as a name is wrapped in backticks: `` `where` ``. A backtick name still has to be an identifier. An empty backtick name, or a newline inside one, is a parse error.

`sys` is reserved. `sys.Relations` is one name. The qualifier is case-insensitive and is stored as lowercase `sys`. A user name that starts with `sys.` is rejected.

Integer literals are unsigned and have to fit in `i64`. Unary minus is the negative form. `i64::MIN` is `-9223372036854775807 - 1`. A decimal literal is `digits.digits`, with at least one digit on each side of the point. `1.` is an integer and a dot. The scale is the number of fraction digits. The precision is the wider of that scale and the digit count of the unscaled integer, and it has to be 1 through 38. More than 38 digits is a parse error. Text literals use double quotes and cannot contain a raw newline. Escapes are `\\`, `\"`, `\n`, `\r`, `\t`, and `\u{hex}` with 1 to 6 hex digits, producing one Unicode scalar. Bytes literals are `X'` or `x'` plus an even number of hex digits and a closing `'`.

### Keywords

`ALL`, `AND`, `AS`, `BOOL`, `BUT`, `BY`, `BYTES`, `CASE`, `CAST`, `CHECK`, `CONSTRAINT`, `COUNT`, `DATABASE`, `DEC`, `DELETE`, `DISTINCT`, `DROP`, `ELSE`, `END`, `EQ`, `EXISTS`, `EXPLAIN`, `EXTEND`, `FALSE`, `GROUP`, `IF`, `INDEX`, `INSERT`, `INT`, `INTERSECT`, `IS`, `JOIN`, `KEY`, `MATCHING`, `MAX`, `MIN`, `MINUS`, `NE`, `NOT`, `ON`, `OPERATOR`, `OR`, `POSSREP`, `RELATION`, `RENAME`, `RETURNS`, `SET`, `SORT`, `STARTS_WITH`, `SUBSET`, `SUBSET_OF`, `SUM`, `SUMMARIZE`, `SUPERSET`, `SUPERSET_OF`, `SYS`, `TABLE_DEE`, `TABLE_DUM`, `TCLOSE`, `TEXT`, `THE`, `THEN`, `TIMES`, `TO`, `TOP`, `TRUE`, `TUPLE`, `TYPE`, `UNGROUP`, `UNION`, `UNWRAP`, `UPDATE`, `USER_VERSION`, `VIEW`, `WHEN`, `WHERE`, `WITH`, `WRAP`.

## Grammar

This is the grammar the parser implements. `EXPLAIN` parses in front of the statements listed here. Execution returns a plan only for a query or a write. The other `EXPLAIN` forms fail with `explain is not implemented`.

```text
script         := statement*
statement      := ( type_def | rel_def | view_def | operator_def | index_def | constraint_def
                  | drop | rename | set_user | writes | check | explain
                  | rel_expr )
                  ";"

type_def       := possrep_type | union_type
possrep_type   := "TYPE" ident possrep [ "CONSTRAINT" bool_expr ]
union_type     := "TYPE" ident [ type_params ] union_def [ "CONSTRAINT" bool_expr ]
possrep        := "POSSREP" "{" rep "}"
union_def      := "UNION" "{" variant ("," variant)* "}"
type_params    := "<" ident ("," ident)* ">"
type_args      := "<" type_ref ("," type_ref)* ">"
variant        := ident [ "{" field ("," field)* "}" ]
field          := ident type_ref
rep            := "BOOL" | "INT" | "TEXT" | "BYTES" | "DEC" "(" int "," int ")"

rel_def        := "RELATION" name "{" attr ("," attr)* "}" "{" key ("," key)* "}"
attr           := ident type_ref
key            := "KEY" "{" ident ("," ident)* "}"
view_def       := "VIEW" name "AS" rel_expr
operator_def   := "OPERATOR" ident "(" [ param ("," param)* ] ")" "RETURNS" return_type ";" operator_body
return_type    := type_ref | "RELATION" "{" attr ("," attr)* "}"
param          := ident type_ref
operator_body  := bool_expr | scalar | rel_expr
index_def      := "INDEX" ident "ON" name "{" ident ("," ident)* "}" [index_clause]
index_clause   := ["DISTINCT" | "SORT"] "BY" text
constraint_def := "CONSTRAINT" ident bool_expr
drop           := "DROP" ("RELATION" | "VIEW" | "INDEX" | "CONSTRAINT" | "TYPE" | "OPERATOR") name
rename         := "RENAME" "RELATION" name "TO" name
set_user       := "SET" "USER_VERSION" int
check          := "CHECK" "DATABASE"
explain        := "EXPLAIN" statement_body

writes         := write ("," write)*
write          := name ":=" rel_expr
                | "INSERT" name rel_expr
                | "DELETE" name [ "WHERE" bool_expr ]
                | "UPDATE" name [ "WHERE" bool_expr ]
                  "(" ident ":=" scalar ("," ident ":=" scalar)* ")"

rel_expr       := with | union_expr
with           := "WITH" ident ":=" rel_expr ":" rel_expr
union_expr     := join_expr ( ("UNION" | "INTERSECT" | "MINUS") join_expr )*
join_expr      := postfix ( ("JOIN" | "TIMES" | "MATCHING" | "NOT" "MATCHING") postfix )*
postfix        := head postfix_tail*
head           := summarize | tclose | primary
summarize      := "SUMMARIZE" primary postfix_tail*
                  [ "BY" "{" attr_list "}" ] ":" "{" agg ("," agg)* "}"
tclose         := "TCLOSE" primary tclose_postfix* "{" attr_list "}"
tclose_postfix := "WHERE" bool_expr
                | "RENAME" "{" ident "AS" ident ("," ident "AS" ident)* "}"
                | "EXTEND" "{" extend_item ("," extend_item)* "}"
                | "GROUP" "{" attr_list "}" "AS" ident
                | "UNGROUP" ident
                | "WRAP" "{" attr_list "}" "AS" ident
                | "UNWRAP" ident
                | "TOP" scalar [ "TO" scalar ] "BY" "{" attr_list "}" [ "AS" ident ]
postfix_tail   := "WHERE" bool_expr
                | "{" attr_list "}"
                | "{" "ALL" "BUT" attr_list "}"
                | "RENAME" "{" ident "AS" ident ("," ident "AS" ident)* "}"
                | "EXTEND" "{" extend_item ("," extend_item)* "}"
                | "GROUP" "{" attr_list "}" "AS" ident
                | "UNGROUP" ident
                | "WRAP" "{" attr_list "}" "AS" ident
                | "UNWRAP" ident
                | "TOP" scalar [ "TO" scalar ] "BY" "{" attr_list "}" [ "AS" ident ]
primary        := name | name "(" [ scalar ("," scalar)* ] ")" | "TABLE_DEE" | "TABLE_DUM" | "TUPLE"
                | "RELATION" heading "{" [ tuple ("," tuple)* ] "}"
                | "RELATION" "{" tuple ("," tuple)* "}"
                | "(" rel_expr ")"
heading        := "{" attr ("," attr)* "}"
tuple          := "TUPLE" "{" ident scalar ("," ident scalar)* "}"
extend_item    := ident ":=" scalar
agg            := ident ":=" ( "COUNT" "(" ")" | ("SUM"|"MIN"|"MAX"|"AND"|"OR") "(" scalar ")" )
attr_list      := ident ("," ident)*

bool_expr      := or_expr
or_expr        := and_expr ( "OR" and_expr )*
and_expr       := not_expr ( "AND" not_expr )*
not_expr       := "NOT" not_expr | bool_atom
bool_atom      := "(" bool_expr ")"
                | "EXISTS" "(" rel_expr ")"
                | "TRUE" | "FALSE"
                | ident "(" [ scalar ("," scalar)* ] ")"
                | "CASE" scalar bool_arm+ "END"
                | rel_expr rel_cmp_op rel_expr
                | scalar "IS" ident [ type_args ] "::" ident
                | scalar "STARTS_WITH" scalar
                | scalar cmp_op scalar
bool_arm       := "WHEN" pat [ "IF" bool_expr ] "THEN" bool_expr
cmp_op         := "=" | "<>" | "<" | "<=" | ">" | ">="
rel_cmp_op     := "EQ" | "NE" | "SUBSET_OF" | "SUBSET" | "SUPERSET_OF" | "SUPERSET"
                | "=" | "<>"

scalar         := if_expr
if_expr        := "IF" bool_expr "THEN" scalar "ELSE" scalar "END" | concat
concat         := sum ( "||" sum )*
sum            := product ( ("+" | "-") product )*
product        := unary ( ("*" | "/") unary )*
unary          := "-" unary | scalar_primary
scalar_primary := "CASE" scalar case_arm+ "END"
                | "THE" "(" scalar ")"
                | "CAST" "(" scalar "AS" type_ref ")"
                | "(" scalar ")"
                | "$" pos_int
                | ":" ident
                | "TRUE" | "FALSE" | int | decimal | text | bytes
                | "TUPLE" "{" [ field_init ("," field_init)* ] "}"
                | relation_scalar
                | construct
                | ident [ "." ident ]
                | ident "(" [ scalar ("," scalar)* ] ")"
construct      := ident [ type_args ] "::" ident [ "{" field_init ("," field_init)* "}" ]
field_init     := ident scalar
case_arm       := "WHEN" pat [ "IF" bool_expr ] "THEN" scalar
pat            := "_"
                | ident [ type_args ] "::" ident [ "{" field_pat ("," field_pat)* "}" ]
                | ident
                | "TUPLE" "{" field_pat ("," field_pat)* "}"
field_pat      := ident [ pat ]
type_ref       := ident [ type_args ]
                | "DEC" "(" int "," int ")"
                | "RELATION" "{" attr ("," attr)* "}"
                | "TUPLE" "{" attr ("," attr)* "}"
pos_int        := a decimal integer from 1 upward
decimal        := digits "." digits
relation_scalar := a relation expression in scalar position
```

`relation_scalar` is a relation expression whose first token is `TABLE_DEE`, `TABLE_DUM`, `RELATION`, `WITH`, `SUMMARIZE`, or `TCLOSE`, a name that continues as a relation, a bare `TUPLE`, or a parenthesized relation expression. Bare `TUPLE` is the current tuple as a one-tuple relation. `TUPLE` followed by `{` is the tuple literal. A tuple literal's fields are scalars, so a field may itself be a tuple or a relation.

The `=` / `<>` choice is made from tokens, before the catalog is consulted:

1. `EQ`, `NE`, `SUBSET_OF`, `SUBSET`, `SUPERSET_OF`, and `SUPERSET` are relation comparisons. The printer spells equality `EQ` and inequality `NE`.
2. `<`, `<=`, `>`, and `>=` are scalar comparisons. A bare name in scalar position is an attribute.
3. `=` and `<>` are scalar comparisons when the left side is a scalar form: a bare name, `ident.ident`, a literal, a parameter, `IF`, `CASE`, a constructor, `CAST`, a selector, `THE`, a parenthesized scalar, or arithmetic. `status = city` compares two attributes. `(S) = (SP)` is the same rule. It is not relation equality.
4. `=` and `<>` are relation comparisons when the left side has already consumed a relation-only token (`TABLE_DEE`, `TABLE_DUM`, `RELATION`, `WITH`, `SUMMARIZE`, `TCLOSE`, `JOIN`, `TIMES`, `MATCHING`, `UNION`, `MINUS`, `INTERSECT`, `WHERE`, `{`, `RENAME`, `EXTEND`, `GROUP`, `UNGROUP`, `WRAP`, `UNWRAP`, `TOP`). `(S WHERE city = "London") = (S WHERE city = "Paris")` compares relations. The printer still emits `EQ`.

`ident` followed by `<...>::` is a generic constructor. `ident` followed by `<` without a closing `>` before `::` is an attribute and a comparison, so `status < 10` stays a comparison. In a type position, `<` always opens type arguments.

Precedence, tightest first:

| Position | Operators |
| --- | --- |
| Scalar | unary `-`, then `*` `/`, then `+` `-`, then `\|\|`, then `IF` |
| Boolean | `NOT`, then `AND`, then `OR` |
| Relation | postfix (`WHERE`, project, `RENAME`, `EXTEND`, `GROUP`, `UNGROUP`, `WRAP`, `UNWRAP`, `TOP`), then `JOIN` `TIMES` `MATCHING` `NOT MATCHING`, then `UNION` `INTERSECT` `MINUS`, and `WITH` around that |

`a || b + c` is `a || (b + c)`. Comparisons and `STARTS_WITH` do not associate: chain them with `AND`. Postfix binds to one primary, so `S WHERE a = 1 UNION S WHERE b = 2` is `(S WHERE a = 1) UNION (S WHERE b = 2)`.

## Types

Built-in scalar types are `BOOL`, `INT` (`i64`), `TEXT` (UTF-8), `BYTES`, and `DEC(p, s)`. `p` is 1..=38 and `s` is 0..=`p`. The magnitude has to be strictly less than `10^p`.

Headings are sets of `(name, type)` pairs. Two attributes in one heading cannot share a name. A heading has at most 64 attributes. A name has at most 64 bytes. Equality of headings ignores order.

`RELATION { ... }` and `TUPLE { ... }` are anonymous types and are legal attribute types. Nested tuple, relation, and sum values go up to 4 levels. Depth 5 is `Limits(Depth)`. An inline tuple is at most 1 MiB. There is no second per-attribute cap. No index reaches inside a nested value. A nested relation whose inline encoding would pass 1 MiB is stored in its own tree; the parent tuple keeps that tree's root. A decoder without the pager rejects that reference. A non-relation value past 1 MiB is `TupleTooLarge`.

There is no implicit cast. `CAST(expr AS T)` is exact between `INT` and `DEC`: a fractional `DEC` does not become an `INT`. `CAST` to a possrep runs that possrep's selector. `CAST` does not convert a sum to its payload.

### Possreps

```text
TYPE Sno POSSREP { TEXT } CONSTRAINT value <> "";
TYPE Qty POSSREP { INT } CONSTRAINT value > 0;
TYPE Money POSSREP { DEC(18, 4) };
```

A possrep has one component. `Sno(expr)` builds a value. `THE(expr)` reads the component. The constraint's free variable is `value`, of the representation type. It runs at the selector and at `CAST`. It is tuple-local: no relation names and no subqueries. Failure is `Constraint` of kind `Type`, and the value is not stored. The constraint is fixed when the type is created.

A possrep cannot take type parameters. `THE` on a sum is a type error.

### Sums

```text
TYPE Shape UNION {
  Circle { radius INT },
  Rect { w INT, h INT },
  Point
};
```

A union has at least one variant. Variant names are unique inside the type and are not global, so two types may both have a variant named `Point`. Field names are unique inside a variant. A field may mention the sum being declared. It may mention a type that already exists. It may not mention a sum declared later. Mutual recursion is a type error at the second `TYPE`.

Constructors are `Type::Variant` or `Type<Args>::Variant`, never a bare name. A bare name in scalar position is an attribute. A unit variant is `Shape::Point`, not `Shape::Point { }`. Every field is required. Names decide which field is which. Source order may differ from declaration order. The stored order is declaration order. A missing, extra, or repeated field is a type error.

```text
TYPE Option<T> UNION {
  None,
  Some { value T }
};
```

`Option` is built in, with `None` at declaration index 0 and `Some { value T }` at index 1. Declaring `TYPE Option` again is a type error. A template has 1 to 4 parameters. A generic template cannot carry a `CONSTRAINT` (the clause can parse; bind rejects it). A monomorphic sum can.

`Option<INT>` and `Option<TEXT>` are different types. The first use interns the instantiation. The canonical spelling has no spaces: `Option<Int>`, `Either<Int,Text>`. Instantiation depth greater than 8 is `Limits(Depth)`. The template is not a value type: `Option::None` is a type error. There is no inference from a field. A constructor always writes its type arguments.

Inside a template, a field type that is exactly a parameter means that parameter. The only legal application of the type being defined is to its own parameters, in order. `Tree<T>` may appear inside `Tree`. `Tree<INT>` may not.

`<` on one instantiation compares the variant's declaration index, then fields in declaration order. `Option<INT>::None` is less than `Option<INT>::Some { value 0 }`. Different instantiations do not compare. `IS` is not an index bound. Equality of a fully constructed value is an ordinary key lookup when the attribute is a key prefix.

`BOOL` is false below true. `TEXT` and `BYTES` compare as unsigned bytes. Nominal values of one possrep compare as their representation.

### Patterns and CASE

`CASE` matches a sum or a tuple. Matching a possrep is a type error; use `THE`.

```text
CASE shape
  WHEN Shape::Circle { radius r } THEN r * r
  WHEN Shape::Rect { w, h } THEN w * h
  WHEN Shape::Point THEN 0
END
```

- `Type::Variant` matches that variant. On a generic scrutinee the type arguments may be omitted, and the pattern uses the scrutinee's instantiation. Arguments that are present have to equal that instantiation.
- `{ radius r }` binds `radius` to `r`. `{ radius }` binds it to `radius`. `{ radius _ }` ignores it. A field that is not listed is ignored. An unknown field, or the same field twice, is a type error.
- A nested pattern stands where a binder would. Its type has to be the field's type.
- `TUPLE { city c, status _ }` matches a tuple. Listed names have to exist. Unlisted fields are ignored.
- `_` matches the scrutinee and binds nothing. It has no guard, it is last, and an arm after it is a type error.
- `WHEN pattern IF bool THEN result` is a guard. Binders are in scope in the guard and in the arm body. They are not in scope in later arms. A binder that collides with an attribute already in scope is a type error.

Arms are tried in order. The first arm whose pattern matches and whose guard is true, or that has no guard, supplies the result. Every arm has the same type. A `CASE` in boolean position has boolean arms. A `CASE` in scalar position has scalar arms. One `CASE` does not mix them.

A guard-free arm covers the variant or tuple shape it names. A guard does not cover. A second guard-free arm for a variant already covered is a type error. A sum `CASE` that leaves a variant uncovered ends in `WHEN _`. A tuple `CASE` has one guard-free `TUPLE` arm or a final `_`.

`shape IS Shape::Circle` is a boolean. It binds nothing. Payload fields are read with `CASE`. `discount IS Option::None` omits the arguments when `discount` is already some `Option<...>`.

The selected arm is evaluated. Unselected arms, including their guards, are not. A selected arm that divides by zero is still an arithmetic error.

`CASE` does not add attributes to a heading. Keep a payload with `EXTEND { name := CASE ... END }`.

## Scalar operators

No implicit casts. Overflow, division by zero, and inexact `DEC` division are `Arithmetic`.

| Operator | Rule |
| --- | --- |
| `+` `-` `*` | `INT × INT → INT`, or `DEC × DEC → DEC` when precision and scale are equal |
| unary `-` | `INT` or `DEC`. Negating `i64::MIN`, and the corresponding `DEC`, is `Arithmetic` |
| `/` | `INT` truncates toward zero. `DEC` requires equal precision and scale, and an exact quotient at the left scale |
| `\|\|` | `TEXT × TEXT → TEXT`. A result that does not fit in the tuple budget is `TupleTooLarge` |
| comparisons | Both sides the same type. Result `BOOL` |
| `STARTS_WITH` | Both sides `TEXT`, or both `BYTES`. True when the left bytes begin with the right bytes. An empty prefix is true when the left side cannot fail |
| `IF` | The condition is `BOOL`. Both branches have the same type. Only the chosen branch is evaluated |
| `AND` `OR` | Only the side that can change the result is evaluated |
| `COUNT()` | `INT`, including 0 on an empty grand group |
| `SUM` `MIN` `MAX` | Argument `INT` or `DEC`. The result has that type. An empty group is `Arithmetic` |
| `AND` `OR` as aggregates | Argument `BOOL`. An empty group is `Arithmetic` |
| `THE` | The possrep's representation |
| `CAST` | See Types |
| selector `Name(expr)` | Runs the possrep constraint |

An empty relation's `EXTEND` does not evaluate the expressions. A non-empty input does. Both inputs of a join are evaluated.

## Relation operators

`TABLE_DEE` has heading `{}` and one tuple. `TABLE_DUM` has heading `{}` and no tuples. `r JOIN TABLE_DEE` is `r`. `r JOIN TABLE_DUM` is the empty relation of `r`'s heading. Projecting every attribute away yields `TABLE_DEE` when the input is non-empty and `TABLE_DUM` when it is empty.

A relation literal `RELATION { TUPLE { ... }, ... }` infers the heading from the first tuple and needs at least one tuple. Later tuples match that heading. `RELATION { a INT, b TEXT } { }` is the explicit-heading form and may be empty. The value is a set. A tuple literal is `TUPLE { name expr, … }`, and `TUPLE { }` is the empty tuple. A field expression may be a nested tuple or a nested relation. `WRAP` and `GROUP` still build those values from flat attributes.

| Operator | Heading | Rows |
| --- | --- | --- |
| `{ a, b }` | The listed attributes, in list order | Duplicates collapse |
| `{ ALL BUT a }` | The input, with those attributes removed | Duplicates collapse |
| `WHERE` | The input | Tuples for which the condition is true |
| `RENAME { a AS b }` | The same attributes, names substituted | The same tuples. The rename is simultaneous |
| `EXTEND { n := expr }` | The input, then the new names | One output tuple per input tuple. New names do not see each other |
| `JOIN` | Left attributes, then right-only attributes | Natural join on the shared names. Shared types have to match |
| `TIMES` | Left, then right | Cartesian product. A shared name is a type error |
| `MATCHING` | The left input | Left tuples that join at least once. `MATCHING TUPLE` joins to the current tuple |
| `NOT MATCHING` | The left input | Left tuples that join never |
| `UNION` | The left input | Set union. Headings equal |
| `MINUS` | The left input | Set difference. Headings equal |
| `INTERSECT` | The left input | Set intersection. Headings equal |
| `SUMMARIZE r BY { g } : { n := COUNT() }` | The `BY` names, then the aggregates | One tuple per distinct group that occurs. Empty input yields empty |
| `SUMMARIZE r : { n := COUNT() }` | The aggregates | Exactly one tuple |
| `TCLOSE r { from, to }` | The input | Pairs in `r`, plus every pair a path of those pairs reaches |
| `GROUP { cols } AS a` | The other attributes, in input order, then `a` | One tuple per remaining key. `a` is `RELATION` of the grouped heading. Grouping every attribute yields one tuple even when the input is empty |
| `UNGROUP a` | The outer attributes, with `a`'s heading inserted where `a` was | One tuple per inner tuple. An empty inner relation drops the outer tuple. A name in both headings is a type error |
| `WRAP { cols } AS a` | The input with those attributes removed, then `a` of type `TUPLE` | One output tuple per input tuple |
| `UNWRAP a` | The nested attributes inserted where `a` was | A name collision is a type error |
| `TOP n [TO m] BY { attrs } [AS ord]` | The input, plus `ord INT` when `AS` is present | Positions `n + 1` through `m`. `TOP n` means `TOP 0 TO n` |
| `WITH name := expr : body` | The body | Non-recursive. A repeated use is computed once. The value is computed even when the body does not read it |

`TCLOSE r { from, to }` keeps `r`'s heading. The input has exactly two attributes, those names differ, and the two types are the same. The brace is the edge direction: `from` leads to `to`. A projection of the input is parenthesized, because a bare `{` after the operator is that list. `WHERE`, `RENAME`, `EXTEND`, `GROUP`, `UNGROUP`, `WRAP`, `UNWRAP`, and `TOP` may sit between the input and the list. The result holds every pair in the input, including a pair of length 1, and every pair a path reaches. A reflexive pair appears when the input contains it or a cycle reaches it. A pair already in the result is not expanded again, so a cycle stops. An empty input stays empty. The result key is unknown.

```rel
RELATION Parts { parent TEXT, child TEXT } { KEY { parent, child } };
INSERT Parts RELATION {
  TUPLE { parent "A", child "B" },
  TUPLE { parent "B", child "C" }
};
```

```rel-query
TCLOSE Parts { parent, child };
```

```rel-value
RELATION { parent TEXT, child TEXT } {
  TUPLE { parent "A", child "B" },
  TUPLE { parent "A", child "C" },
  TUPLE { parent "B", child "C" }
};
```

```rel-fail
RELATION Mixed { parent TEXT, n INT } { KEY { parent } };
TCLOSE Mixed { parent, n };
```

`TOP` keeps a positional slice and the result is still a set. `TOP n BY { attrs }` keeps at most `n` tuples. `TOP n TO m` skips `n` and stops before `m`. A bound past the end keeps the tuples that exist, and an empty input stays empty. `n` and `m` are `INT` scalars. They cannot see the input, and they have to satisfy `0 <= n <= m`. `BY` has to contain some key, or every attribute. An empty key is contained in any `BY` list. `AS ord` stores the 1-based position in the full order of the input, so the first tuple of `TOP 10 TO 20` has position 11. Without `AS`, the heading does not change. An index whose order starts with `BY` is walked up to `m` and does not read the tail. Otherwise the engine keeps the `m` smallest tuples.

Join attributes keep the left attribute's slot. Disjoint `JOIN` is a Cartesian product. `TIMES` exists so a shared name from a typo is an error instead.

`SUM`, `MIN`, `MAX`, `AND`, and `OR` on the single group of an empty input are arithmetic errors. `COUNT()` of that group is 0. Aggregates see the pre-summarize tuple.

A qualified attribute such as `SP.sno` is parsed and rejected (`qualified attribute is not implemented`). A name that exists only on an outer tuple is rejected with `correlation is not implemented`. Bare `TUPLE` is legal in an `EXTEND` value, a `WHERE` condition, and an aggregate argument, and it is a type error when no tuple is in scope. `SP MATCHING TUPLE` keeps the shipments that share names with the current supplier. A supplier with no shipments gets the empty relation and stays in the result. One `EXTEND` item that does not read `TUPLE` is computed once. Uncorrelated `EXISTS (r)` is true when `r` is non-empty. `EXISTS (SP MATCHING TUPLE)` is true when that image has a tuple.

Recursive `WITH` does not parse. A recursive view is a type error. View inlining deeper than 16 is `Limits(PlanNodes)`. Operator inlining uses that same limit on its own stack.

`OPERATOR` stores a read-only function and inlines each call when a query, a view, or a constraint is bound. `RETURNS BOOL` parses a predicate. `RETURNS RELATION { ... }` parses a relation expression. Any other return type parses a scalar. The semicolon after the return type is part of the statement, and the statement still ends with `;`. A parameter name hides an attribute of the same name. A call with no comparison is a predicate when the operator returns `BOOL`. One argument in scalar position uses the selector spelling; zero or several arguments are a call. A name that is also a possrep, a sum, or `Bool`, `Int`, `Text`, `Bytes`, or `Option` cannot be an operator. A call in relation position is an error when that name is also a relation. `DROP OPERATOR` is refused while a view or a constraint still mentions the name.

```rel
RELATION SP { sno TEXT, city TEXT } { KEY { sno } };
OPERATOR positive(n INT) RETURNS BOOL;
  n > 0
;
OPERATOR supplied(wanted TEXT) RETURNS RELATION { sno TEXT, city TEXT };
  SP WHERE city = wanted
;
```

```rel-query
TABLE_DEE EXTEND { ok := positive(1) };
```

```rel-value
RELATION { ok BOOL } { TUPLE { ok TRUE } };
```

## Statements

| Statement | Effect |
| --- | --- |
| `TYPE` | Defines a possrep or a sum. Bumps the schema version |
| `RELATION` | Creates a base relation and its keys. The first `KEY` is the clustered index. Each further `KEY` is a unique secondary index. Key names in the catalog are `key_0`, `key_1`, … |
| `VIEW name AS expr` | Stores the expression and inlines it on use |
| `OPERATOR name(...) RETURNS type;` body | Stores a read-only operator and inlines each call |
| `INDEX name ON rel { attrs }` | Creates a non-unique secondary index and fills it from the tuples already stored. `DISTINCT BY "HASH"` stores a count per group |
| `CONSTRAINT name pred` | Stores the predicate. See Constraints |
| `DROP RELATION` / `VIEW` / `INDEX` / `CONSTRAINT` / `TYPE` / `OPERATOR` | Removes that object |
| `RENAME RELATION a TO b` | Renames a base relation |
| `SET USER_VERSION n` | Stores a non-negative integer on the file. It is not part of a dump |
| `CHECK DATABASE` | Returns `{ kind TEXT, detail TEXT }` |
| `EXPLAIN` query or write | Returns the plan. Fuel is not charged |
| A relation expression | Returns that relation |
| Writes | See below |

A query result is a relation. DDL and writes report an acknowledgement. The CLI prints relations and prints nothing for an acknowledgement.

`DROP RELATION` rejects a view, a system relation, and a relation that a view or a constraint still mentions. Indexes of that relation are dropped with it. `DROP VIEW` rejects a base relation. `DROP INDEX` rejects a clustered index. `DROP TYPE` rejects `Bool`, `Int`, `Text`, `Bytes`, and `Option`, and a type that an attribute or another type still uses. Dropping a generic template drops its instantiations. `RENAME RELATION` rejects a view and a name that already exists. It does not rewrite the text of a view or a constraint.

A view is stored as the expression you wrote and is bound again when it is used. After `RENAME`, a view that still says the old name fails until you create it again. An inclusion constraint keeps working across a rename, because the checked form uses relation ids. `dump` reprints the constraint's original text, so reload that dump only after the text names the current relations.

Creating a base relation, an index, a constraint, or a type fails if the name exists. Catalog objects of one kind are capped at 10 000.

### Writes

A write statement is one or more arms separated by commas. Every arm reads the database from before the statement. A target appears once. Keys are checked as each arm is applied. Inclusion is checked after every arm is installed. A failure restores the statement.

```text
INSERT S expr
```

Inserts each tuple. A repeated clustered key inside `expr`, or a key already stored, is `Constraint` of kind `Key`. The old tuples stay.

```text
S := S UNION expr
```

A new key is inserted. A stored tuple equal to the new one is skipped. The same key with a different payload is `Constraint` of kind `Key`. `S := S UNION S` writes nothing.

```text
S := S MINUS expr
```

Deletes a stored tuple when the whole tuple is equal. The same key with a different payload leaves the stored tuple. `S := S MINUS S` leaves the empty relation of `S`'s heading.

```text
DELETE S WHERE pred
DELETE S
UPDATE S WHERE pred ( a := expr, b := expr )
UPDATE S ( a := expr )
```

A missing `WHERE` is true. `DELETE S` leaves the empty relation of `S`'s heading. An update of a non-key attribute rewrites the payload. An update of a key deletes the old tuple and inserts the new one, and the insert fails if the new key belongs to a different remaining tuple.

Any other `name := expr` builds a new tree and swaps it in when the keys hold. `S := S` changes nothing. The expression heading equals the target heading. Users who are loading many tuples should batch `INSERT` in one transaction.

`rows_written` on the acknowledgement counts tuples inserted, deleted, and updated. A key change of one tuple counts as two. `S := S UNION S` of tuples that are already stored counts as zero.

## Constraints and indexes

| When | What is checked |
| --- | --- |
| Selector and `CAST` | The possrep or sum constraint. Kind `Type` |
| While applying a write | Candidate keys and unique indexes. The error carries at most 16 offending tuples |
| After every arm of the statement is installed, and when the constraint is created | Inclusion and every other stored predicate, against the post-statement database. A false predicate restores the statement. Kind `Inclusion` or `Database` |
| `CHECK DATABASE` | Structural faults, `sequential inclusion`, `low fanout`, and a false general predicate (`kind = "constraint"`) |

An inclusion that is checked has this shape, after views are inlined. Each side is a base relation, a projection of one, or a rename of one:

```text
(SP { sno }) SUBSET_OF (S { sno })
(S { sno }) SUPERSET_OF (SP { sno })
(R RENAME { a AS c } { c }) SUBSET_OF (S { c })
```

`SUBSET`, `SUPERSET`, `EQ`, `NE`, a `WHERE`, a join, or any other operator is evaluated with the inclusions. Kind `Database` is that predicate. Creating a constraint scans the rows already stored. A false result restores the statement, so a constraint added over data that already violates it is not stored.

The inclusion probe uses an index when the shared names are a leading prefix of that index, in index order. Otherwise it scans, and `CHECK DATABASE` returns a row `kind = "sequential inclusion"` whose `detail` is the constraint name. The library does not create the index for you. At most 16 offenders are reported.

```rel
RELATION Parent { id INT } { KEY { id } };
RELATION Child { id INT, n INT } { KEY { id, n } };
INSERT Parent RELATION { TUPLE { id 1 } };
CONSTRAINT child_parent (Child { id }) SUBSET_OF (Parent { id });
INSERT Child RELATION { TUPLE { id 1, n 1 } };
```

```rel-fail
INSERT Child RELATION { TUPLE { id 2, n 1 } };
```

```rel
RELATION Left { id INT } { KEY { id } };
RELATION Right { id INT } { KEY { id } };
CONSTRAINT same_rows Left EQ Right;
```

```rel-fail
INSERT Left RELATION { TUPLE { id 1 } };
```

```rel-fail
DROP CONSTRAINT same_rows;
INSERT Left RELATION { TUPLE { id 1 } };
CONSTRAINT same_rows Left EQ Right;
```

`Left EQ Right` holds for two empty relations. The insert makes it false and restores that statement. Adding the same predicate after the row is already stored fails the same way, and the constraint is not kept.

An index is a physical access path. Dropping it changes the plan. Creating it fills the index from the tuples already stored before the statement returns. Equality on a leading prefix can use an ordinary index. A selector of a literal or of a parameter, such as `sno = Sno("S1")` or `sno = Sno($1)`, is a bound and can be a lookup. `name STARTS_WITH "Lon"` is a range when `name` is the next attribute of an index and the prefix is a `TEXT` or `BYTES` literal. A parameter prefix stays a per-tuple test. A prefix whose bytes are all `0xFF` has no exclusive end, so the scan starts at the prefix and the test remains. `IS` stays a filter over a scan.

The clustered index is unique on the first `KEY`. Its name is `{relation}_key_0`. Further keys are unique secondary indexes named `key_1` and so on. A user `INDEX` with no clause is non-unique. Its key in the tree is the listed attributes followed by the clustered key.

```text
INDEX name ON rel { attrs } [DISTINCT | SORT] BY "method"
```

`DISTINCT` and `SORT` are keywords. The method is a text literal. `HASH` and `BTREE` are not keywords. `"hash"` and `"HASH"` are the same method. The printer writes the method in uppercase.

`DISTINCT BY "HASH"` stores one group for each distinct value of the listed attributes, and how many stored tuples share it. The attributes are known, none is repeated, and the list does not contain every attribute of a declared key. A projection onto exactly those attributes reads the groups. `SUMMARIZE` reads them when `BY` lists exactly those attributes and every aggregate is `COUNT()`. `UNION`, `INTERSECT`, `MINUS`, `MATCHING`, and `NOT MATCHING` can probe the groups when one side is that projection. `WHERE` keeps using the clustered index or an ordinary secondary index. `DROP INDEX` frees the groups.

`SORT BY "BTREE"` is a non-unique B+tree on the listed attributes followed by the clustered key. `sort` in `sys.Indexes` is true. `TOP`, a merge join, and a stream aggregate walk that tree when its order starts with the key they need, and a full relation read stays on the clustered tree. `DISTINCT BY "BTREE"` and `SORT BY "HASH"` are type errors. `BY "HASH"`, `BY "BTREE"`, and any other method, including `"B+TREE"`, return `index representation` and create nothing. A property with no `BY`, or `BY` without a text literal, is a parse error. A bare `HASH` token is a parse error.

A distinct index whose stored counts disagree with the base tuples is a `CHECK DATABASE` row with `kind = "structural"`.

A key has at most 8 attributes. The encoded key is at most 1024 bytes.

## Parameters

`$1` is the first value, `$2` the second. `$0` does not parse. `:city` is assigned the next slot after the highest `$n`, in first-appearance order. The host passes `&[Value]` in that order. There is no name map at execution.

Prepare fails when a parameter's type is not determined by the other side of a comparison or by `CAST($1 AS INT)`. The messages are:

| Situation | Message contains |
| --- | --- |
| The type is not determined | `parameter $N is ambiguous` |
| Two uses want different types | `parameter $N has conflicting types` |
| The supplied value has another type | `parameter $N has the wrong type` |
| The slice length differs | `parameter count does not match` |

A tuple or relation parameter is a type error. Parameters are scalars.

A prepared plan stores relation ids, ordinals, the schema version, and the parameter types. `Txn::execute` rejects the plan when the schema version has changed.

## EXPLAIN and CHECK

`EXPLAIN` of a query or a write returns:

```text
RELATION { step INT, kind TEXT, operator TEXT, detail TEXT, est_rows INT }
```

`step` is a preorder number. `kind` is `logical` or `physical`. The operator name for a unique-key point is `IndexLookup`. A non-unique equality range is `IndexScan`. A projection that reads a distinct index is `DistinctScan`. Grouped `COUNT()` on that index is `DistinctCount`. A probe of it is `DistinctProbe`, and a union that scans it is `DistinctUnion`. A positional slice is `Top`. `EXPLAIN` does not run the query.

`CHECK DATABASE` returns `{ kind TEXT, detail TEXT }` and is empty when the check finds nothing. Kinds include structural faults, `sequential inclusion`, and `low fanout`. A distinct index whose counts disagree with its relation is a structural fault. A low-fanout detail looks like `{index} page {id}: ...`. A root page is exempt, and a page with a single cell is exempt. `CHECK` does not repair the file. It is allowed on a read-only open that has no leftover log. `EXPLAIN CHECK DATABASE` is rejected.

## Catalog

These relations are readable. They are not base relations, so a write is rejected with `is not a base relation`. `DROP` of a `sys.` name is rejected.

| Relation | Attributes | Key |
| --- | --- | --- |
| `sys.Relations` | `name TEXT`, `rel_id INT`, `kind TEXT`, `root_page INT` | `name` |
| `sys.Attributes` | `rel_name TEXT`, `name TEXT`, `type_name TEXT`, `ordinal INT` | `rel_name`, `name` |
| `sys.ScalarTypes` | `name TEXT`, `type_id INT`, `rep TEXT`, `arity INT`, `template TEXT`, `precision INT`, `scale INT` | `name` |
| `sys.TypeConstraints` | `type_name TEXT`, `bound BYTES`, `src TEXT` | `type_name` |
| `sys.Keys` | `rel_name TEXT`, `key_name TEXT`, `clustered BOOL`, `position INT` | `rel_name`, `key_name` |
| `sys.KeyAttrs` | `rel_name TEXT`, `key_name TEXT`, `position INT`, `attr_name TEXT` | `rel_name`, `key_name`, `position` |
| `sys.Indexes` | `name TEXT`, `index_id INT`, `rel_name TEXT`, `root_page INT`, `unique BOOL`, `clustered BOOL`, `` `sort` BOOL `` | `name` |
| `sys.IndexAttrs` | `index_name TEXT`, `position INT`, `attr_name TEXT` | `index_name`, `position` |
| `sys.Constraints` | `name TEXT`, `constraint_id INT`, `bound BYTES`, `src TEXT` | `name` |
| `sys.Views` | `name TEXT`, `bound BYTES`, `src TEXT` | `name` |
| `sys.Operators` | `name TEXT`, `bound BYTES`, `src TEXT` | `name` |
| `sys.Variants` | `type_name TEXT`, `variant_name TEXT`, `ordinal INT` | `type_name`, `variant_name` |
| `sys.VariantFields` | `type_name TEXT`, `variant_name TEXT`, `position INT`, `field_name TEXT`, `field_type TEXT`, `field_kind TEXT` | `type_name`, `variant_name`, `position` |
| `sys.TypeParams` | `type_name TEXT`, `position INT`, `param_name TEXT` | `type_name`, `position` |
| `sys.TypeArgs` | `type_name TEXT`, `position INT`, `arg_type TEXT` | `type_name`, `position` |

Built-in type ids below 100 are reserved. `Option` is type id 10.

## Errors

`Error` has a kind, a message, and at most 16 offending tuples. Display is the message. The message text is not a stable API. Match on the kind.

| Kind | When |
| --- | --- |
| `Parse` | The text is not a script. The kind carries a line and a column |
| `Type` | A heading, a constructor, a `CASE`, an unknown name, or a parameter does not type-check |
| `Constraint { kind: Type }` | A selector, cast, or sum constructor rejected `value` |
| `Constraint { kind: Key }` | A candidate key or unique index rejected a tuple |
| `Constraint { kind: Inclusion }` | An inclusion is false after the statement |
| `Arithmetic` | Overflow, division by zero, an empty `SUM` / `MIN` / `MAX` / `AND` / `OR`, or inexact `DEC` division |
| `TupleTooLarge { bytes }` | The tuple still does not fit in 1 MiB after a nested relation is stored in its own tree. A non-relation value past 1 MiB is this error |
| `Limits(Fuel)` | The statement read or produced more tuples than the fuel budget. The default is 10 000 000 |
| `Limits(Memory)` | Hash, sort, spill, or the buffer pool hit its cap |
| `Limits(Depth)` | A value is nested deeper than 4, or a type application deeper than 8 |
| `Limits(PlanNodes)` | The plan or a view chain is too large. The plan cap is 10 000 nodes |
| `Limits(Relations)` | More than 10 000 user relations, indexes, or constraints |
| `Limits(ScriptBytes)` | `execute_script` source is larger than 1 MiB |
| `Limits(Tuples)` | A heading or a tuple has more than 64 attributes |
| `Unsupported("explain")` | `EXPLAIN` of something other than a query or a write |
| `Unsupported("qualified attribute")` | `SP.sno` |
| `Unsupported("correlation")` | A name that is not on the current tuple and is on an outer tuple |
| `Unsupported("read-only")` | A read-only open was asked to write, commit, checkpoint, back up, or sync |
| `SchemaChanged` | A prepared plan was executed after the schema changed |
| `Aborted` | A cancel token was observed between tuples |
| `Busy` | The file lock was not acquired |
| `NeedsRecovery` | A read-only open found a non-empty log |
| `Corruption` | The file is not a readable database image |

Fuel is charged once per produced tuple of a stored scan, a literal, a join, a set operator, an aggregate, or a group or ungroup. Extend, wrap, unwrap, sort, `TOP`, and a `WITH` read do not charge it again. An image tuple is charged when it is placed in the result, after duplicates collapse. An empty image is not charged. `EXISTS` of an image is charged once when a tuple is found, and a miss is not charged. A `TOP` reads the tuples it ranks. An ordered index stops after the end bound, so the tail is not charged.

## Running it

The CLI creates and opens a database file. It does not take `--version`. A host cancels a query with `CancelToken` and watches `OpenOptions.observer`. The binary does neither.

```text
rels create --db PATH [open]
rels exec --db PATH [open] [--param SCALAR]... [--format rel|csv] SCRIPT
rels check --db PATH [open] [--format rel|csv]
rels checkpoint --db PATH [open]
rels dump --db PATH [open]
rels backup --db PATH DEST [open]
rels sync --db PATH [open]
rels close --db PATH [open]
rels import --db PATH RELATION FILE [open]
rels shell --db PATH [open] [--param SCALAR]... [--format rel|csv]
```

`open` is zero or more of `--create`, `--read-only`, `--page-size N`, `--sync full|normal|off`, `--busy-timeout MS`, `--buffer-pages N`, `--fuel N`, `--sort-memory BYTES`, `--hash-memory BYTES`, `--overlay-spill BYTES`, `--checkpoint-frames N`, `--allow-symlink`, and `--allow-insecure-permissions`.

`rels create` creates an empty file and refuses one that already exists. `--create` does the same on the other commands. `--page-size` is 4096, 8192, 16384, or 32768, and an existing file must already use that size. `--sync` is `full` (the default), `normal`, or `off`. The other numbers are the fields of `OpenOptions`. A value that is not a number is a usage error. A number the library rejects is a database error.

`SCRIPT` is the source text. Relation results print as canonical literals. `--format csv` prints each result relation as CSV, and `--format rel` is the default. An acknowledgement prints nothing. `check` prints the result relation and exits 1 when it is non-empty, with no extra error line. `dump` prints a script and adds no extra newline when the script is empty. `backup` checkpoints, then copies the main file to `DEST` with mode `0o600`. `sync` calls `Database::sync`. `close` calls `Database::close`. Every command that opens a database calls `Database::close` before it exits. Close checkpoints and removes a zero-length log. Usage errors exit 2. Database errors print `rels: ...` and exit 1.

`rels import` inserts CSV rows into an existing base relation. `FILE` may be `-`, which reads stdin. The first record is the attribute names, in any order, and each name once. Later records are tuples. Columns may be reordered. The insert is one transaction, so a failure inserts nothing. In the shell, `.import` joins the open transaction when `.begin` is in effect, and otherwise it is its own transaction.

CSV columns of an export follow declaration order. Rows follow the same tuple order as the canonical literal. `Bool` is `TRUE` or `FALSE`, and import also accepts any letter case. `Int` is a decimal integer, with an optional leading minus. `Text` is the characters of the value. `Bytes` is an even number of hex digits, or an `X'...'` literal. `Dec` is digits, with a point when the scale is not zero. Extra fraction zeros are accepted. A tuple, a relation, a possrep, or a sum is one Rel scalar in the cell, with no parameter. A field that contains a comma, a quote, or a line break is quoted, and a quote inside it is written twice. A UTF-8 BOM is ignored on input. There is no null. An empty `Text` or `Bytes` cell is the empty value. An empty cell of any other type is an error. `TABLE_DEE` and `TABLE_DUM` have no CSV form. `Database::format_csv`, `Database::import_csv`, and the same methods on `Txn` are this path.

`--param SCALAR` evaluates one Rel scalar in the open catalog and appends it. The text is not pasted into the script. `$1` is the first value. A named parameter takes the next value, in the order the names first appear. Quotes stay part of a text literal: `--param '"London"'`. A query or a write that mentions a parameter is prepared with that list. A statement that does not mention one runs with an empty list, so a script can mix DDL with a parameterized statement. `Txn::prepare` rejects `EXPLAIN`, so a parameter there is not substituted.

### Shell

`rels shell --db PATH` reads Rel from stdin and executes each statement when its semicolon is seen. A semicolon inside a string or a comment is part of the statement. Prompts and errors go to stderr. Relation results go to stdout.

When stdin is a terminal, the prompt is `rels> ` at the start of a statement and `...> ` while the statement continues. A failed statement is reported and the shell stays open. The exit status is 1 if any statement failed, including when you leave with `.quit`. End of input on an empty prompt exits. A fragment with no semicolon is executed as written, and the parser rejects it.

When stdin is a pipe, there is no prompt. The shell stops at the first failed statement and exits 1. Later statements in the pipe are not run.

Each statement is its own `execute_script` transaction until `.begin`. An earlier statement stays committed when a later one fails. This is different from passing several statements to one `execute_script` call, which rolls the whole call back. `.begin` holds later statements in one transaction. `.commit` commits it and `.rollback` rolls it back. A failed statement inside that transaction restores only that statement. End of input, `.quit`, or a pipe that stops on an error rolls the open transaction back and prints `rels: rolled back the open transaction`.

Dot commands are recognized only as a whole line at the start of a statement. A trailing semicolon is optional.

| Command | Effect |
| --- | --- |
| `.help` | Print the short help on stderr |
| `.begin` | Start a transaction |
| `.commit` | Commit the open transaction |
| `.rollback` | Roll back the open transaction |
| `.param SCALAR` | Evaluate one scalar and append it |
| `.params clear` | Drop the parameter list |
| `.format rel` | Print later relation results as Rel literals |
| `.format csv` | Print later relation results as CSV |
| `.import REL PATH` | Insert that CSV file into the base relation |
| `.quit` | Leave the shell |
| `.exit` | Leave the shell |

`--param` before the prompt appends to the same list. The shell does not keep a history and does not edit lines itself. The terminal's canonical line editing applies to the line being typed. `.help` in the middle of a continued statement is source text, not a command.

`dump` emits types in dependency order, then empty base relations, then non-clustered indexes whose names are not the synthesized `{relation}_key_N`, then constraints, then one assignment of every base relation, then views. An empty database dumps the empty string. `SET USER_VERSION` is omitted. A decimal of scale 0 through 18 is spelled as integer arithmetic inside `CAST`. Scale 19 and above is a decimal literal, wrapped in `CAST(... AS DEC(p, s))` when the declared precision is wider than the literal's precision. A nested tuple or relation is a literal.

The same open options are `OpenOptions` in Rust. `Database::execute_script` and `Txn::execute_script` run a script. Inside an open `Txn`, `Txn::format_relation` and `Txn::format_csv` print a value with that transaction's catalog. The default sync mode is `Full`.

The Rust query builder in `rels::builder` builds the same trees as the parser. `RelationValue::sorted` orders tuples for a host. It is not an operator in a script.
