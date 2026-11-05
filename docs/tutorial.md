# Learn Rel

Rel is the query language of rels. A relation is a set of tuples. A tuple is a set of named attributes, each with a type. Two tuples are the same tuple when every attribute matches, so a relation never stores a duplicate. A query has no operator that asks for an order. There is no null.

This tutorial is one session at the shell. The rules, the grammar, and the limits are in [the reference](reference.md).

## Open a shell

Create a database, then start the shell:

```text
rels create --db learn.rels
rels shell --db learn.rels
```

`rels create` refuses to replace a file that already exists. A host creates the same file with `Database::open` and `OpenOptions { create: true, ..OpenOptions::default() }`.

`rels> ` starts a statement. `...> ` continues it across lines. A semicolon ends the statement. A semicolon inside a string or a comment is part of the text. Prompts and errors go to stderr. Relation literals go to stdout. The transcripts below show them together, the way they appear on a terminal.

A successful write prints nothing. The next `rels> ` is the shell waiting. A query prints one canonical literal, on one line. Keywords in that literal are uppercase. Built-in attribute types are spelled `Text`, `Int`, `Bool`, and `Bytes`. The literal lists tuples in one fixed order so the same relation prints the same way. That order is how the shell spells the value.

A line `rels:` is the shell reporting a failed statement and staying open. The process exits 0 when every statement succeeded. It exits 1 when any statement failed, including when you leave with `.quit`.

Each statement is its own transaction. A later failure leaves the earlier statement committed. `.begin` holds the following statements in one transaction, `.commit` commits them, and `.rollback` discards them. Leaving the shell while that transaction is open rolls it back. `rels exec` takes the whole script as one argument, and `Database::execute_script` does the same. A failure there rolls that whole call back.

`.help` lists the dot commands. `.quit` and `.exit` leave. A dot command is recognized only as a whole line at the start of a statement, with an optional trailing semicolon. In the middle of a continued statement it is source text. The shell keeps no history. The terminal edits the line you are typing.

When stdin is a pipe, there is no prompt. The shell stops at the first failed statement and does not run the rest. A final fragment with no semicolon is a parse error.

The `shell` fences on this page are one session. `tests/language_docs.rs` runs them in order on one database. A line that starts with `rels:` is a failed statement, followed by the message the shell prints. A lone `…` stands in for a relation literal this page leaves out.

## A relation

A base relation names its attributes, their types, and at least one key. The first `KEY` is the clustered key. Further `KEY` clauses are more unique keys.

```shell
rels> RELATION City { name TEXT, country TEXT } { KEY { name } };
rels> INSERT City RELATION {
...>   TUPLE { name "London", country "UK" },
...>   TUPLE { name "Paris", country "France" },
...>   TUPLE { name "Lyon", country "France" }
...> };
```

Asking for the relation prints its literal.

```shell
rels> City;
RELATION { name Text, country Text } { TUPLE { name "London", country "UK" }, TUPLE { name "Lyon", country "France" }, TUPLE { name "Paris", country "France" } }
```

`{ country }` keeps one attribute. Paris and Lyon agree on `country`, so the result has two tuples, not three. That is set semantics.

```shell
rels> City { country };
RELATION { country Text } { TUPLE { country "France" }, TUPLE { country "UK" } }
```

`WHERE` keeps the tuples that make the condition true. `AND` binds tighter than `OR`. `NOT` binds tighter than `AND`. `STARTS_WITH` tests a byte prefix of `TEXT` or `BYTES`. An empty prefix matches every value.

```shell
rels> City WHERE country = "France" AND name >= "L" AND name < "M";
RELATION { name Text, country Text } { TUPLE { name "Lyon", country "France" } }
```

```shell
rels> City WHERE name STARTS_WITH "L";
RELATION { name Text, country Text } { TUPLE { name "London", country "UK" }, TUPLE { name "Lyon", country "France" } }
```

`{ ALL BUT country }` is the other attributes. `RENAME` changes names in one step, so the two names in a swap do not collide:

```shell
rels> City RENAME { name AS country, country AS name } WHERE name = "UK";
RELATION { country Text, name Text } { TUPLE { country "London", name "UK" } }
```

Comments are `--` to the end of the line, and `/* ... */`. A block comment ends at the first `*/`. The semicolon in the string below is text. The statement ends at the semicolon after the projection.

```shell
rels> -- semicolon inside the string
...> TABLE_DEE EXTEND { label := "a;b" } { label };
RELATION { label Text } { TUPLE { label "a;b" } }
```

A name that is a keyword is written in backticks. The name still has to be an identifier: a letter or `_`, then letters, digits, and `_`, at most 64 bytes. The character `_` alone is the pattern wildcard, so it is not a name.

```shell
rels> RELATION Item { id INT, `where` TEXT } { KEY { id } };
```

## Values

The built-in scalars are `BOOL`, `INT`, `TEXT`, `BYTES`, and `DEC(precision, scale)`. Precision is 1 to 38. Scale is 0 to the precision. A decimal literal is digits, a point, and digits, as in `1.50`. There is no implicit cast. `status >= 20` type-checks when `status` is `INT`. Comparing an `INT` with a nominal quantity is a type error.

An integer literal is a non-negative integer that fits in `i64`. A negative number is unary minus. The most negative `i64` is written as a subtraction, because `9223372036854775808` does not fit in a positive `i64` literal. Text uses double quotes. The escapes are `\\`, `\"`, `\n`, `\r`, `\t`, and `\u{...}` with one to six hex digits. Bytes are an even number of hex digits in `X'...'`.

`||` concatenates text. `+` does not. Integer `/` truncates toward zero. Overflow and division by zero are arithmetic errors.

`TABLE_DEE` is the relation with no attributes and one empty tuple. `TABLE_DUM` is the relation with no attributes and no tuples.

```shell
rels> TABLE_DEE EXTEND {
...>   n := -9223372036854775807 - 1,
...>   q := -7 / 2,
...>   label := "a" || "b",
...>   raw := X'DEAD'
...> } { n, q, label, raw };
RELATION { n Int, q Int, label Text, raw Bytes } { TUPLE { n -9223372036854775807 - 1, q -3, label "ab", raw X'DEAD' } }
```

Joining with `TABLE_DEE` changes nothing. Joining with `TABLE_DUM` yields the empty relation of the other heading.

```shell
rels> City JOIN TABLE_DUM;
RELATION { name Text, country Text } { }
```

`AND`, `OR`, and `IF` evaluate only the side they need. An unselected `CASE` arm is not evaluated. A join evaluates both inputs.

```shell
rels> TABLE_DEE EXTEND { n := IF TRUE THEN 1 ELSE 1 / 0 END };
RELATION { n Int } { TUPLE { n 1 } }
```

```shell
rels> City WHERE FALSE AND 1 / 0 = 1;
RELATION { name Text, country Text } { }
```

```shell
rels> (City EXTEND { x := 1 / 0 }) JOIN TABLE_DUM;
rels: division by zero
```

An empty input does not evaluate an `EXTEND`.

```shell
rels> RELATION Empty { name TEXT } { KEY { name } };
rels> Empty EXTEND { x := 1 / 0 };
RELATION { name Text, x Int } { }
```

A chosen precision is a `CAST`. A bare `1.50` has precision 3 and scale 2. Both sides of `+`, `-`, `*`, and `/` need the same precision and scale. Decimal division has to land on a multiple of the scale. `12345 / 100` at `DEC(10, 2)` is the value 123.45. The shell spells scale 0 through 18 as exact arithmetic. Scale 19 and above is a decimal literal. `1 / 2` at scale 0 does not land on a representable value.

```shell
rels> TABLE_DEE EXTEND {
...>   money := CAST(12345 AS DEC(10, 2)) / CAST(100 AS DEC(10, 2))
...> };
RELATION { money DEC(10,2) } { TUPLE { money CAST(CAST(12345 AS DEC(38,2)) / CAST(100 AS DEC(38,2)) AS DEC(10,2)) } }
```

```shell
rels> TABLE_DEE EXTEND { money := CAST(1 AS DEC(10, 0)) / CAST(2 AS DEC(10, 0)) };
rels: inexact decimal division
```

## Your own types

A possrep is a name around one built-in representation. `THE` reads that representation back. The constraint's free variable is `value`, of the representation type. It runs when you construct or cast. A failing value is not stored.

```shell
rels> TYPE Sno POSSREP { TEXT } CONSTRAINT value <> "";
rels> TYPE Qty POSSREP { INT } CONSTRAINT value > 0;
```

```shell
rels> TABLE_DEE EXTEND { raw := THE(Sno("S1")) };
RELATION { raw Text } { TUPLE { raw "S1" } }
```

```shell
rels> TABLE_DEE EXTEND { raw := THE(Sno("")) };
rels: type constraint `Sno` rejected the value
```

```shell
rels> TABLE_DEE EXTEND { q := Qty(0) };
rels: type constraint `Qty` rejected the value
```

```shell
rels> TABLE_DEE WHERE Qty(1) >= 1;
rels: comparison operands have different types
```

Keys are checked when a tuple is written. A duplicate key rejects the statement. The clustered key is `key_0`, and that is the name in the message. The first insert stays, because it was an earlier statement.

```shell
rels> RELATION Code { sno Sno } { KEY { sno } };
rels> INSERT Code RELATION { TUPLE { sno Sno("S1") } };
rels> INSERT Code RELATION { TUPLE { sno Sno("S1") } };
rels: duplicate key key_0
rels> Code;
RELATION { sno Sno } { TUPLE { sno Sno("S1") } }
```

## Join

`JOIN` is natural join. Shared names have to have the same type, and they are the join attributes. Headings with no name in common are a Cartesian product. `TIMES` is a Cartesian product that is a type error when a name is shared, so a typo does not silently become a filter.

`MATCHING` keeps left tuples that join to at least one right tuple. `NOT MATCHING` keeps the left tuples that join to none. Both keep the left heading. `UNION`, `MINUS`, and `INTERSECT` need equal headings. Heading equality ignores attribute order.

```shell
rels> RELATION S {
...>   sno Sno,
...>   sname TEXT,
...>   status INT,
...>   city TEXT
...> } { KEY { sno } };
rels> RELATION SP {
...>   sno Sno,
...>   pno TEXT,
...>   qty Qty
...> } { KEY { sno, pno } };
rels> INSERT S RELATION {
...>   TUPLE { sno Sno("S1"), sname "Smith", status 20, city "London" },
...>   TUPLE { sno Sno("S2"), sname "Jones", status 10, city "Paris" },
...>   TUPLE { sno Sno("S3"), sname "Blake", status 30, city "Paris" }
...> };
rels> INSERT SP RELATION {
...>   TUPLE { sno Sno("S1"), pno "P1", qty Qty(300) },
...>   TUPLE { sno Sno("S1"), pno "P2", qty Qty(200) },
...>   TUPLE { sno Sno("S2"), pno "P1", qty Qty(100) }
...> };
```

Suppliers with a status of at least 20, and the parts they ship:

```shell
rels> ((S WHERE status >= 20) JOIN SP) { sno, city, qty };
RELATION { sno Sno, city Text, qty Qty } { TUPLE { sno Sno("S1"), city "London", qty Qty(200) }, TUPLE { sno Sno("S1"), city "London", qty Qty(300) } }
```

Blake ships nothing.

```shell
rels> (S NOT MATCHING SP) { sname };
RELATION { sname Text } { TUPLE { sname "Blake" } }
```

```shell
rels> (S MATCHING SP) { sname };
RELATION { sname Text } { TUPLE { sname "Jones" }, TUPLE { sname "Smith" } }
```

`S.sno` is parsed as a qualified attribute and then rejected. The relational spelling of "suppliers who appear in shipments" is `S MATCHING SP`.

```shell
rels> S WHERE S.sno = Sno("S1");
rels: qualified attribute is not implemented
```

## Extend and summarize

One `EXTEND` adds attributes simultaneously. A new name does not see a sibling in the same brace list. Nest `EXTEND` when the next value depends on the previous one.

A comparison is a condition, not a scalar. `IF` is the scalar form.

```shell
rels> S EXTEND {
...>   high := IF status >= 20 THEN TRUE ELSE FALSE END,
...>   label := high
...> };
rels: unknown attribute `high`
```

```shell
rels> S EXTEND { high := IF status >= 20 THEN TRUE ELSE FALSE END } { sname, high };
RELATION { sname Text, high Bool } { TUPLE { sname "Blake", high TRUE }, TUPLE { sname "Jones", high FALSE }, TUPLE { sname "Smith", high TRUE } }
```

`SUMMARIZE` groups by the `BY` list. An omitted `BY` is one group for the whole input. `COUNT()` takes no argument and is 0 on an empty grand group. `SUM`, `MIN`, `MAX`, `AND`, and `OR` of an empty group are arithmetic errors. Aggregates see the tuples before the summarize, not the sibling aggregates.

```shell
rels> SUMMARIZE SP BY { sno } : { n := COUNT(), total := SUM(THE(qty)) };
RELATION { sno Sno, n Int, total Int } { TUPLE { sno Sno("S1"), n 2, total 500 }, TUPLE { sno Sno("S2"), n 1, total 100 } }
```

```shell
rels> SUMMARIZE Empty : { n := COUNT() };
RELATION { n Int } { TUPLE { n 0 } }
```

```shell
rels> SUMMARIZE Empty : { s := SUM(1) };
rels: SUM of an empty group
```

## Change tuples

`INSERT` adds tuples. A key that is already present, or repeated inside the insert, rejects the statement. `DELETE` without `WHERE` removes every tuple. `UPDATE` assigns the listed attributes. A missing `WHERE` updates every tuple. Changing a key deletes the old tuple and inserts the new one.

`:=` replaces the relation. The heading has to match. `S := S UNION expr` inserts tuples whose full key is new, skips a tuple that is already stored equal, and rejects a same key with a different payload. `S := S MINUS expr` deletes a stored tuple only when the whole tuple is equal. `S := S` changes nothing.

```shell
rels> RELATION Note { id INT, body TEXT } { KEY { id } };
rels> INSERT Note RELATION {
...>   TUPLE { id 1, body "a" },
...>   TUPLE { id 2, body "b" }
...> };
rels> UPDATE Note WHERE id = 2 ( body := "z" );
rels> DELETE Note WHERE id = 1;
rels> Note;
RELATION { id Int, body Text } { TUPLE { id 2, body "z" } }
```

The next insert commits. The one after it uses the same key, so that statement fails and the row from the first insert is still there.

```shell
rels> INSERT Note RELATION { TUPLE { id 3, body "c" } };
rels> INSERT Note RELATION { TUPLE { id 3, body "d" } };
rels: duplicate key key_0
rels> Note;
RELATION { id Int, body Text } { TUPLE { id 2, body "z" }, TUPLE { id 3, body "c" } }
```

The same two inserts in one `rels exec` argument, or one `Database::execute_script` call, are one transaction. The second failure rolls the first insert back too. The shell ran them separately, so `id` 3 remains until a later statement removes it.

```shell
rels> Note := Note UNION Note;
rels> Note;
RELATION { id Int, body Text } { TUPLE { id 2, body "z" }, TUPLE { id 3, body "c" } }
rels> Note := Note MINUS RELATION { id INT, body TEXT } {
...>   TUPLE { id 2, body "z" },
...>   TUPLE { id 3, body "c" }
...> };
rels> Note;
RELATION { id Int, body Text } { }
```

The union wrote nothing: both tuples were already stored equal. The minus removed each stored tuple that matched the whole tuple.

## An index is an access path

`INDEX name ON relation { attributes }` is a non-unique secondary index. It is not a constraint. Creating it copies the tuples that are already stored, so a later equality sees those tuples. `SORT BY "BTREE"` keeps that tree in the listed order so `TOP`, a merge join, and a stream aggregate can walk it. Dropping an index changes which plan is chosen.

```shell
rels> INDEX sp_pno ON SP { pno };
rels> SP WHERE pno = "P1" { sno, qty };
RELATION { sno Sno, qty Qty } { TUPLE { sno Sno("S1"), qty Qty(300) }, TUPLE { sno Sno("S2"), qty Qty(100) } }
```

`EXPLAIN` of a query or a write returns the plan as a relation `{ step INT, kind TEXT, operator TEXT, detail TEXT, est_rows INT }`. A full unique-key equality is an index lookup. The plan text changes when the planner changes, so the line below stands in for that literal. `EXPLAIN` of a definition, of `CHECK`, or of another `EXPLAIN` is rejected.

```shell
rels> EXPLAIN S WHERE sno = Sno("S1");
…
```

`DISTINCT BY "HASH"` stores each value of the listed attributes once, with a count of the tuples that share it. A projection of those attributes reads that index. So does an intersection of two such projections. The index is an access path. Dropping it removes the counts.

```shell
rels> RELATION Place { name TEXT, country TEXT } { KEY { name } };
rels> INSERT Place RELATION {
...>   TUPLE { name "London", country "UK" },
...>   TUPLE { name "Paris", country "France" },
...>   TUPLE { name "Lyon", country "France" }
...> };
rels> INDEX place_country ON Place { country } DISTINCT BY "HASH";
rels> Place { country };
RELATION { country Text } { TUPLE { country "France" }, TUPLE { country "UK" } }
rels> EXPLAIN Place { country };
…
rels> RELATION Stay { name TEXT, country TEXT } { KEY { name } };
rels> INSERT Stay RELATION {
...>   TUPLE { name "Anne", country "France" },
...>   TUPLE { name "Bo", country "Spain" }
...> };
rels> Place { country } INTERSECT Stay { country };
RELATION { country Text } { TUPLE { country "France" } }
```

`TOP n BY { attrs }` keeps the first `n` tuples of the order those attributes determine. `TOP n TO m` skips `n` and stops before `m`. The result is still a set. `AS ord` records the 1-based position in that full order.

```shell
rels> Place TOP 2 BY { name };
RELATION { name Text, country Text } { TUPLE { name "London", country "UK" }, TUPLE { name "Lyon", country "France" } }
rels> Place TOP 1 TO 3 BY { name } AS ord;
RELATION { name Text, country Text, ord Int } { TUPLE { name "Lyon", country "France", ord 2 }, TUPLE { name "Paris", country "France", ord 3 } }
```

## Several writes at once

A write statement can list several arms, separated by commas, and one semicolon. Every arm reads the database from before the statement. No target is repeated. Constraints run after every arm is installed.

That is how a shipment and its supplier disappear together. The inclusion below says every `SP.sno` is some `S.sno`.

```shell
rels> CONSTRAINT shipper (SP { sno }) SUBSET_OF (S { sno });
```

Deleting the supplier alone leaves a shipment behind, so the statement is restored.

```shell
rels> DELETE S WHERE sno = Sno("S2");
rels: inclusion `shipper` is false
rels> S { sno };
RELATION { sno Sno } { TUPLE { sno Sno("S1") }, TUPLE { sno Sno("S2") }, TUPLE { sno Sno("S3") } }
```

```shell
rels> DELETE SP WHERE sno = Sno("S2"),
...> DELETE S WHERE sno = Sno("S2");
rels> SP { sno };
RELATION { sno Sno } { TUPLE { sno Sno("S1") } }
rels> S { sno };
RELATION { sno Sno } { TUPLE { sno Sno("S1") }, TUPLE { sno Sno("S3") } }
```

Both remaining shipments are S1. The projection drops `pno` and `qty`, so the two tuples become one.

A `CONSTRAINT` of any other shape is checked too. A false predicate restores the statement. The reference says which inclusion shapes use an index probe.

## Missing information

There is no null and no outer join. Absence is one of these values:

A separate relation. A discount that some suppliers have is a relation `Discount { sno, amount }` with a key `{ sno }`, plus `(Discount { sno }) SUBSET_OF (S { sno })`. Queries that do not mention discounts do not mention that relation.

A sum. `Option` is built in. `Option<INT>::None` is a value. It does not spread into the surrounding expression. `Option<INT>` and `Option<TEXT>` are different types. The template `Option` is not itself a value, and you cannot declare `TYPE Option` again.

```shell
rels> RELATION Pref { sno Sno, discount Option<INT> } { KEY { sno } };
rels> INSERT Pref RELATION {
...>   TUPLE { sno Sno("S1"), discount Option<INT>::Some { value 10 } },
...>   TUPLE { sno Sno("S3"), discount Option<INT>::None }
...> };
rels> Pref;
RELATION { sno Sno, discount Option<Int> } { TUPLE { sno Sno("S1"), discount Option<Int>::Some { value 10 } }, TUPLE { sno Sno("S3"), discount Option<Int>::None } }
```

`IS` tests the variant and binds nothing.

```shell
rels> Pref WHERE discount IS Option::None { sno };
RELATION { sno Sno } { TUPLE { sno Sno("S3") } }
```

`CASE` reads the fields. On a value that is already `Option<INT>`, the pattern can omit `<INT>`. The constructor cannot, because a constructor has no value to copy the arguments from.

```shell
rels> (Pref WHERE sno = Sno("S1")) EXTEND {
...>   amount := CASE discount
...>     WHEN Option::Some { value v } THEN v
...>     WHEN Option::None THEN 0
...>   END
...> } { amount };
RELATION { amount Int } { TUPLE { amount 10 } }
```

A closed set of shapes is your own `UNION`. Arms are tried in order. A guard (`IF`) does not count as covering a variant. The `CASE` has to cover every variant, either by a guard-free arm or by a final `WHEN _`. `_` has no guard and is last. Every arm has the same result type.

```shell
rels> TYPE Shape UNION {
...>   Circle { radius INT },
...>   Point
...> } CONSTRAINT CASE value
...>   WHEN Shape::Circle { radius r } THEN r > 0
...>   WHEN Shape::Point THEN TRUE
...> END;
```

```shell
rels> TABLE_DEE EXTEND { shape := Shape::Circle { radius 0 } };
rels: type constraint `Shape` rejected the value
```

```shell
rels> RELATION Drawing { id INT, shape Shape } { KEY { id } };
rels> INSERT Drawing RELATION {
...>   TUPLE { id 1, shape Shape::Circle { radius 3 } },
...>   TUPLE { id 2, shape Shape::Point }
...> };
```

The circle row is the only row in the first query, so the `Point` arm's division is not evaluated. The query over both rows selects that arm for the point, and the statement fails.

```shell
rels> (Drawing WHERE id = 1) EXTEND {
...>   n := CASE shape
...>     WHEN Shape::Circle { radius r } THEN r * r
...>     WHEN Shape::Point THEN 1 / 0
...>   END
...> } { id, n };
RELATION { id Int, n Int } { TUPLE { id 1, n 9 } }
```

```shell
rels> Drawing EXTEND {
...>   n := CASE shape
...>     WHEN Shape::Circle { radius r } THEN r
...>     WHEN Shape::Point THEN 1 / 0
...>   END
...> };
rels: division by zero
```

A nested tuple is `TUPLE { … }` and a nested relation is `RELATION { … } { … }`, including an empty one. `GROUP` builds a relation-valued attribute from flat attributes, and `WRAP` builds a tuple-valued one. `GROUP` only emits keys that occur, so a supplier who ships nothing is not in `SP GROUP { pno, qty } AS parts`. That supplier is the `NOT MATCHING` result above. An empty inner relation, when you do have one, disappears on `UNGROUP`: the outer tuple contributes nothing.

`TUPLE` where a relation is expected is the tuple currently in scope. `SP MATCHING TUPLE` is that supplier's shipments. Blake's image is empty, and the supplier stays.

```shell
rels> S EXTEND { shipments := (SP MATCHING TUPLE) { pno, qty } };
RELATION { sno Sno, sname Text, status Int, city Text, shipments RELATION { pno Text, qty Qty } } { TUPLE { sno Sno("S1"), sname "Smith", status 20, city "London", shipments RELATION { pno Text, qty Qty } { TUPLE { pno "P1", qty Qty(300) }, TUPLE { pno "P2", qty Qty(200) } } }, TUPLE { sno Sno("S3"), sname "Blake", status 30, city "Paris", shipments RELATION { pno Text, qty Qty } { } } }
```

`GROUP` packs the listed attributes into one relation-valued attribute. `UNGROUP` unpacks it. `WRAP` and `UNWRAP` do the same with a tuple.

`UNGROUP` puts the inner attributes where the relation-valued attribute was. `City` was declared with `name`, then `country`. After grouping `name`, the ordinals are `country`, then `name`. Heading equality compares names and types, so this is the same relation as `City`. The literal follows those ordinals.

```shell
rels> (City GROUP { name } AS names) UNGROUP names;
RELATION { country Text, name Text } { TUPLE { country "France", name "Lyon" }, TUPLE { country "France", name "Paris" }, TUPLE { country "UK", name "London" } }
```

```shell
rels> (City WRAP { country } AS place) UNWRAP place;
RELATION { name Text, country Text } { TUPLE { name "London", country "UK" }, TUPLE { name "Lyon", country "France" }, TUPLE { name "Paris", country "France" } }
```

## Names for expressions

`WITH` binds a relation for the body. It is not recursive. If the body uses the name more than once, the plan computes it once.

```shell
rels> WITH french := City WHERE country = "France" :
...>   french { name };
RELATION { name Text } { TUPLE { name "Lyon" }, TUPLE { name "Paris" } }
```

A view stores an expression and inlines it on use. The stored text is what you wrote. Renaming a relation the view mentions does not rewrite that text.

```shell
rels> VIEW london AS S WHERE city = "London";
rels> london { sname };
RELATION { sname Text } { TUPLE { sname "Smith" } }
```

## Parameters, check, and the catalog

`$1` is the first parameter. `$0` does not parse. A named parameter `:city` takes the next slot after the highest `$n`, in the order the names first appear. Parameters are scalars. Prepare rejects a parameter whose type is not fixed by the surrounding attribute or by `CAST($1 AS INT)`.

`rels exec` and `rels shell` take those scalars as `--param`. The value is Rel syntax, evaluated in the open catalog, and it is not pasted into the statement. Text keeps its quotes. `$1` is the first `--param`, and `:city` is the next. Inside the shell, `.param` appends one value and `.params clear` drops them.

```text
rels exec --db learn.rels --param 20 --param '"London"' \
  '(S WHERE status >= $1 AND city = :city) { sno, sname };'
```

`CHECK DATABASE` returns `{ kind TEXT, detail TEXT }`. An empty result means the check found nothing. It reports structural faults, an inclusion that has to scan, a thin index, and a false general predicate. A distinct index whose counts disagree with its relation is a structural fault. It does not repair anything. `shipper` starts from `S.sno`, which is the clustered key, so the inclusion has a leading index.

```shell
rels> CHECK DATABASE;
RELATION { kind Text, detail Text } { }
```

`sys.Relations`, `sys.Attributes`, and the other `sys.*` relations are readable. They are not base relations, so `INSERT` and `DROP` do not accept them. Names that start with `sys.` are reserved.

## Spellings from SQL

| You might reach for | The Rel spelling |
| --- | --- |
| `NULL` | A missing relation, an `Option`, or a sum |
| `LEFT JOIN` | `NOT MATCHING` for the unmatched tuples. `GROUP` nests the matches. An empty nested relation is `RELATION { … } { }` |
| `SELECT DISTINCT` | Projection, which is already a set |
| `WHERE a IN (SELECT ...)` | `MATCHING` |
| `GROUP BY` | `SUMMARIZE ... BY { ... }` |
| `ORDER BY` | Not an operator. A result is a set. A host may sort with `RelationValue::sorted` |
| `LIMIT n` | `TOP n BY { attrs }` |
| `OFFSET k LIMIT n` | `TOP k TO (k + n) BY { attrs }` |
| Implicit cast | `CAST`, or a selector |
| `a = b` for two tables | `(a) EQ (b)`. Bare `a = b` compares attributes |

The next page is the reference. It is the grammar, every operator, and the cases this tour only named.
