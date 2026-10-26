# rels

rels is an embedded relational database. A relation is a set of named tuples. A query has no operator that asks for an order. There is no null.

The crate is `rels` 0.1.0. The file format is unstable before 0.2.0. [`Database::dump`](src/txn.rs) writes a logical script, and that script is the migration path.

The language is taught in [the tutorial](docs/tutorial.md) and specified in [the reference](docs/reference.md). `tests/language_docs.rs` runs the fenced examples.

## Library

`OpenOptions::default()` does not create a file. Set `create` to make one. The file must not already exist. The default sync mode is `SyncMode::Full`. One process holds the file lock, and one transaction runs at a time.

```rust
use rels::{Database, OpenOptions, Outcome};

fn main() -> rels::Result<()> {
    let mut db = Database::open(
        "learn.rels",
        OpenOptions {
            create: true,
            ..OpenOptions::default()
        },
    )?;
    let outcomes = db.execute_script(
        r#"
        RELATION City { name TEXT, country TEXT } { KEY { name } };
        INSERT City RELATION {
          TUPLE { name "London", country "UK" },
          TUPLE { name "Paris", country "France" }
        };
        City WHERE country = "France";
        "#,
    )?;
    for outcome in outcomes {
        if let Outcome::Relation(relation) = outcome {
            println!("{}", db.format_relation(&relation)?);
        }
    }
    Ok(())
}
```

That prints:

```text
RELATION { name Text, country Text } { TUPLE { name "Paris", country "France" } }
```

`Database::execute_script` runs the whole argument as one transaction. A later failure rolls the call back. Inside `Database::transaction` or an open `Txn`, an earlier successful statement stays until commit or rollback.

`rels::builder` builds the same trees as the parser. `Program::parse` parses and does not execute.

`dump` writes a logical script. `backup` checkpoints, then copies the main file.

## Command line

The binary opens an existing file. It does not create one.

```text
rels exec --db PATH SCRIPT
rels check --db PATH
rels checkpoint --db PATH
rels dump --db PATH
rels shell --db PATH
```

`SCRIPT` is the source text, not a path. Relation results print as canonical literals. An acknowledgement prints nothing. `check` prints the result and exits 1 when it is non-empty. Usage errors exit 2. Database errors print `rels: ...` and exit 1.

`rels shell` prompts when stdin is a terminal. `rels> ` starts a statement and `...> ` continues it. A semicolon inside a string or a comment does not end the statement. Each finished statement is its own transaction. At a terminal, an error is printed and the shell stays open. The process exits 1 if any statement failed. A pipe has no prompt and stops at the first error.

`.help`, `.quit`, and `.exit` are recognized as a whole line at the start of a statement. The shell keeps no history. The terminal edits the line you are typing.

## Build

Rust 2024. The crate has no dependencies.

```text
cargo test
```
