# rels

rels is an embedded relational database. A relation is a set of named tuples. A query has no operator that asks for an order. There is no null.

The crate is `rels` 0.1.0. The file format is unstable before 0.2.0. [`Database::dump`](src/txn.rs) writes a logical script, and that script is the migration path.

The language is taught in [the tutorial](docs/tutorial.md) and specified in [the reference](docs/reference.md). A TODO list is [examples/todo.md](examples/todo.md). `tests/language_docs.rs` runs the fenced examples.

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

`rels create` makes an empty file and refuses a path that already exists. `--create` does the same on the other commands. `SCRIPT` is the source text, not a path. Relation results print as canonical literals. `--format csv` prints each result as CSV instead. An acknowledgement prints nothing. `check` prints the result and exits 1 when it is non-empty. `import` inserts CSV rows into an existing base relation. `FILE` of `-` reads stdin. A failure inserts nothing. `backup` checkpoints and copies the main file. `sync` syncs the log. `close` checkpoints and removes a zero-length log. Every command calls `Database::close` when it finishes, which does that too.

`open` flags are `--read-only`, `--page-size N`, `--sync full|normal|off`, `--busy-timeout MS`, `--buffer-pages N`, `--fuel N`, `--sort-memory BYTES`, `--hash-memory BYTES`, `--overlay-spill BYTES`, `--checkpoint-frames N`, `--allow-symlink`, and `--allow-insecure-permissions`. They are the fields of `OpenOptions`. Usage errors exit 2. Database errors print `rels: ...` and exit 1. The binary does not take `--version`.

`--param SCALAR` is one Rel scalar, evaluated in the catalog, and not pasted into the script. `$1` is the first `--param`. A named parameter takes the next value, in the order the names first appear.

`rels shell` prompts when stdin is a terminal. `rels> ` starts a statement and `...> ` continues it. A semicolon inside a string or a comment does not end the statement. Each finished statement is its own transaction until `.begin`. `.commit` and `.rollback` end that transaction. Leaving with it still open rolls it back. At a terminal, an error is printed and the shell stays open. The process exits 1 if any statement failed. A pipe has no prompt and stops at the first error.

`.help`, `.quit`, `.exit`, `.begin`, `.commit`, `.rollback`, `.param`, `.params clear`, `.format rel`, `.format csv`, and `.import REL PATH` are recognized as a whole line at the start of a statement. `.param` appends one scalar and `.params clear` drops them. `.format` chooses how later results print. `.import` reads a CSV file and, inside `.begin`, joins that transaction. The shell keeps no history. The terminal edits the line you are typing.

## Build

Rust 2024. The crate has no dependencies.

```text
cargo test
```
