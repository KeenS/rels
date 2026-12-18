# rels: an embedded relational database

| Field | Value |
| --- | --- |
| Author | [placeholder] |
| Date | 2026-10-25 |
| Status | Implemented in 0.2.0 |
| Product | rels |
| Language | Rel (rels query language) |
| Implementation | Rust, edition 2024, library-first |
| Crate | package `rels` 0.2.0, edition 2024, no dependencies. Format version 1 is stable. |
| Workspace | `rels-macros` checks a script literal with `rel!`. It does not change the file format. |

0.2.0 freezes format version 1. A later on-disk change bumps that version and migrates through a logical dump. The sections below this note, including the PR plan, are the original design and stay as history. Where they disagree with this note, this note is the product.

Shipped beyond the original v1 cut:

- A general boolean `CONSTRAINT` is evaluated. A false predicate restores the statement.
- `TOP`, tuple images, `DISTINCT BY "HASH"`, and `SORT BY "BTREE"`.
- CSV import and export, and the interactive shell.
- Join keys keep `(KL ∪ KR) − J` when the functional-dependency closure of that set is the whole heading.
- Hash tables spill to disk at `hash_memory`. Sort already spilled.
- `TCLOSE` is a prefix operator. Fuel caps it. Recursive views and `WHILE` stay out.
- `OPERATOR` is read-only and inlined at bind, the way a view is. `CALL`, `EXECUTE`, and control flow stay out.
- `rels-macros::rel!` takes one string literal, checks it with `Program::parse`, and emits that same call.

The tree on 2026-10-25 was `Cargo.toml`, `.gitignore`, and a hello-world `src/main.rs` (commit `b99fd74`, rustc 1.98.1). That is not the tree this release builds.

---

## Overview

rels is an in-process, single-file database library that applications embed the way they embed SQLite: open a file, run a transaction, get a result, no server. The data model is the relational model. A relation is a **set of tuples** with a **heading** (a set of attribute name/type pairs). There are no duplicate rows, no left-to-right column identity, and no SQL `NULL`. The query language, the Rust query builder, and any later binding all construct one typed abstract syntax tree. The planner consumes that tree and never a string.

The storage engine is a clustered B+tree with a full-page write-ahead log. Transactions are serializable among processes that honor the advisory lock, and one `Database` runs one transaction at a time. A process that never calls `File::try_lock` is outside that claim; the security table is where that case is described. Durability is a commit record plus `fdatasync` on the log, not a slogan. The v1 executor is a Volcano iterator over a physical-operator enum, aimed at embedded point lookups and small joins (tens of gigabytes, not a warehouse).

Scalar values include nominal sums. A sum may take type parameters, and the catalog ships `Option<T>` as one of those sums. A sum is matched with an exhaustive `CASE`; it is a value with a tag, and a variant that means "absent" does not propagate. rels is intentionally not an SQL dialect with friendlier syntax. Where this design rejects a piece of the Date & Darwen tradition (type inheritance, multiple possreps, outer join, a Cascades optimizer), the rejection is explicit in [Key Decisions](#key-decisions) and [Alternatives Considered](#alternatives-considered).

---

## Background & Motivation

### What exists today

The crate is a binary scaffold:

```rust
fn main() {
    println!("Hello, world!");
}
```

`Cargo.toml` declares `edition = "2024"` and an empty `[dependencies]`. There is no library target, no page format, no type system, and no test. The design starts from that fact. The public artifact of v1 is a Rust library (`src/lib.rs`) with a thin binary added only after the library can execute a script. A stable C ABI is not part of v1; freezing `repr(C)` error and string lifetimes before the Rust API has been used is how embeddable libraries paint themselves into a corner.

### Why a new engine

SQLite solved embedding, durability, and a single file. It did not solve the data model. SQL tables are bags, `NULL` makes equality and join three-valued, `SELECT` conflates projection, restriction, renaming, aggregation, and ordering, and almost every query builder in the wild builds those strings and reparses them. That is the wrong core for a system whose reason to exist is a relational API.

Codd's model (1970) and Date & Darwen's *Third Manifesto* / Tutorial D already say what the replacement is: relations as sets, headings as types, a closed algebra, relational assignment, database constraints as predicates, two-valued logic, and the Information Principle (every datum is an attribute value in some tuple in some relation). Several systems have walked this road (Rel, Andl, Project:M36, Dee). None of them is a small Rust library with a SQLite-shaped deployment model and a builder that cannot concatenate query text. That is the gap.

### What "robust" means here

Robust is not a synonym for "has transactions". For rels it is the following invariants, made testable by the crash harness in [Testing](#testing-and-robustness):

1. **Atomicity.** A commit record is the only atomic point. A transaction's writes are all visible to later transactions or to none. A failed statement restores `stmt_undo` and keeps earlier statements of the open transaction. There is no second page map in front of the buffer pool.
2. **Durability boundary.** Under the default `SyncMode::Full`, `commit()` returns `Ok` only after the commit frame's `fdatasync` has returned. That survives process crash and OS crash to the extent the device honors flush. rels does not defend against disks that lie about `fdatasync`.
3. **Torn writes.** Every page carries a CRC32C over its bytes and its page id. A torn page fails the checksum and is never decoded as tuples. Recovery installs only full page images from committed WAL frames. A torn page 0 is not reconstructed from the torn bytes. When the WAL is still non-empty, open may `pwrite` one checksum-valid page 0 frame from that log and then replay.
4. **Consistency.** Declared keys, type constraints, and inclusion dependencies hold at every statement boundary of a committed database. A general boolean database constraint is stored and is not evaluated in v1; that cut is explicit, and 0.2 may freeze without it. Recovery never installs a suffix of the WAL that lacks a commit frame.
5. **Isolation.** Serializable among processes that honor the advisory lock: one `Database` runs one transaction at a time, and a second `rels` open blocks or returns `Error::Busy`. A process that never takes the lock (`cp`, a raw `open`) is outside the model. Its writes are corruption if a checksum fails and silent damage if it rebuilds CRC32C. Checksums are not a lock.
6. **Fail closed.** A checksum failure on any page other than page 0 at open is `Error::Corruption` and is not decoded as tuples. Depth overflow or a structural limit yields `Error::Corruption` or `Error::Limits`. Page 0 at open is the one exception: if its checksum fails and the WAL is non-empty, recovery may `pwrite` one checksum-valid page 0 frame whose embedded `wal_salt` equals the WAL header salt, then replay. That is a copy of a logged image, not a guess. If no such frame exists, the checksum failure is `Error::Corruption`. A swapped WAL that contains a `COMMIT` is not applied to an intact page 0. Do not `pwrite` page 0 unless a checksum-valid copy of the image being replaced is still reachable after a 512-byte tear and after a crash between `sync` and `sync_dir`. An empty or absent WAL is not that copy, so open, recovery, and close do not clear `wal_salt` on it. v1 has no repair tool that guesses bytes.

CRC32C is an accident detector, not a MAC. A hostile file that recomputes checksums is a parsing and resource problem, handled by safe Rust and hard limits, not by the checksum. See [Security & Privacy](#security--privacy-considerations).

---

## Goals & Non-Goals

### Goals (v1)

- Embeddable Rust library. Open one database file. After a clean close the live state is that single file.
- Relational algebra that is closed: every relation expression yields a relation. Sets, not bags. Two-valued logic. No `NULL`.
- Named attributes and headings. Attribute order is not part of relation equality.
- Candidate keys and inclusion dependencies, checked at statement end. Multiple assignment so two relations can change together without an intermediate illegal state. Arbitrary boolean database constraints are not a v1 goal. The bound-blob codec can still represent one, so a later release can evaluate it without a format break. Format-stable 0.2 may freeze without that evaluation. The cut is explicit.
- One surface AST produced by the parser and by the query builder. A bound logical plan and a physical plan derived from it. `prepare` never reparses a string the builder already built.
- Durable commits, crash recovery, checksums, and a crash-injection test that is part of the definition of done for the WAL.
- Streaming query results, resource fuel, and an `EXPLAIN` that is itself a relation.
- A suppliers-and-parts sized integration suite and an in-memory reference interpreter used as a differential oracle.
- Nominal sum types, including generic sums, and exhaustive pattern matching on sums and tuples. `Option<T>` is the built-in generic sum. A sum is an ordinary value. It is not `NULL`, and it does not participate in three-valued logic.
- File format described completely enough that an implementer can write the pager without inventing layout.

### Non-goals (v1)

- SQL parsing, SQL compatibility, ORMs, ODBC/JDBC, `NULL`, outer join, `ORDER BY` inside the algebra, bag semantics, or `SELECT DISTINCT` as a concept (projection already returns a set).
- Network server, replication, clustering, multi-process readers or writers, shared-memory WAL index.
- C ABI, language bindings other than Rust, stored procedures, triggers, user-defined functions in a guest language.
- Type inheritance, multiple possreps, multi-component possreps (the Manifesto's full type system). Anonymous structural unions. Mutual recursion between two sum types. Or-patterns. Generic possreps, higher-kinded parameters, and inferring the type arguments of a constructor. A built-in `Option` that join or arithmetic treats differently from any other sum.
- Cascades or Selinger-style join-associativity search, histograms, vectorized execution, JIT codegen.
- Recursive queries, transitive closure (`TCLOSE`), divide as a primitive, window functions, materialized views, updatable views.
- Encryption at rest, authentication, roles, grants, row-level security, telemetry.
- Built-in date/time types and binary floating point. Users who want an instant store an `Int` nanoseconds value under a nominal type. See Key Decisions.
- Background threads, `mmap`, `unsafe`.
- Automatic `ALTER` that adds an attribute. The relational migration path is `EXTEND` into a new relation, then rename.
- A promise of file-format stability on the 0.1 line. Stability is declared at **0.2.0**.
- Evaluating arbitrary boolean `CONSTRAINT` expressions. Keys and inclusion dependencies are enough to freeze 0.2. The grammar and the bound-blob codec still accept a general predicate. Checking it is a post-0.2 follow-up, not a v1 PR.

---

## Key Decisions

1. **The language is Rel, a Tutorial D subset, not SQL and not RelDBMS.** Natural join, restriction, projection, rename, extend, summarize, group/ungroup, wrap/unwrap, union/minus/intersect, semijoin/antijoin, relational assignment. Not compatible with Dave Voorhis's Rel, Tutorial D's full grammar, or SQL. Rationale: compatibility with SQL forces bags and `NULL`; compatibility with full Tutorial D forces type inheritance before there is a pager.

2. **No SQL `NULL` and no three-valued logic.** Missing information is modeled by decomposition (a separate relation keyed by the same candidate key), by an ordinary domain value, or by a user sum type whose variants are matched explicitly. There is no outer join. A variant that means "absent" is still a value: equality is total, and it does not propagate through `+` or through join. Rationale: `NULL` is not a value, breaks the Information Principle, and makes almost every algebraic identity conditional. Sum types are decision 28. They are not a third truth value.

3. **Sets, not bags.** Union and projection eliminate duplicates. There is no multiplicity to preserve, so key inference can delete a distinct operator when a candidate key survives. If an application needs bag semantics it stores an explicit integer attribute. Silent bags were rejected because they falsify `r UNION r = r`.

4. **One surface AST.** `parse(text)` and the builder both produce `ast::RelExpr` / `ast::Statement`. Bind produces `logical::Bound`, which still has `Insert`, `Delete`, `Update`, and `Assign`. Lower is the only pass that emits `logical::Op` (`Delta*`, `Replace`, `MultiWrite`). The planner never calls the parser. Rationale: a builder that emits strings reintroduces injection and a second semantic implementation.

5. **The builder is statically typed only at the kind level in v1.** Rust types stop a `BoolExpr` from being passed where a `RelExpr` is required, which already makes string concatenation type-incorrect. Attribute names and headings are checked by `CheckedRel` against a `CatalogSnapshot`, or at `prepare` if the caller used the unchecked builder. Headings are not encoded as const-generic type-level name lists. Rationale: stable Rust 2024 cannot name arbitrary attribute identifiers in the type system without a proc macro, and a proc-macro-only API is unacceptable for v1. A later `rels-macros` crate may call the same parser; it must not become a second AST.

6. **Nominal scalar types with exactly one possrep component.** `TYPE Sno POSSREP { TEXT } CONSTRAINT value <> "";` introduces a type that does not join as `Text` and does not compare with `Pno`. Selector `Sno("S1")`, accessor `THE(expr)`. No implicit casts. Rationale: this is the smallest fragment that prevents `Qty + status` and catches `Sno` versus `Pno` in predicates. Multiple possreps and inheritance are years of work with little payoff for an embedded v1. A sum type is not a possrep and has no `THE`. It is decision 28.

7. **No `f64`.** `Value` implements a total `Ord` used by sets, keys, and merge join. IEEE floats do not. Exact numeric is `Dec(precision, scale)` stored as `i128` minor units, precision 1..=38. `Int` is `i64`. Casts that are not exact fail. Float, if it ever exists, cannot appear in a key or a join attribute.

8. **Updates are relational assignment. Keys and inclusion dependencies are immediate at statement end.** `INSERT` / `DELETE` / `UPDATE` are sugar and are lowered before planning. A multiple assignment evaluates every right-hand side against the pre-statement snapshot, installs every left-hand side, then checks candidate keys and inclusion dependencies. Each base relation is a target at most once per statement. There is no deferred-constraint mode. A false inclusion restores the statement savepoint (`stmt_undo`). Rationale: this is what makes "delete the child and the parent together" expressible without cascades. Cascades are triggers; rejected. Arbitrary boolean `CONSTRAINT` expressions are not checked in v1; see decision 11.

9. **`INSERT` is not silent set-union, and set-union is not `INSERT`.** `INSERT R expr` is `DeltaInsert`: it errors if `expr` repeats a clustered key or if that key is already in `R`, even when the full tuple matches. Idempotent load is `R := R UNION expr`, which is `DeltaUnion`: skip a tuple when the stored tuple is equal, insert when the key is absent, and error when the key matches and the payload differs. `R := R UNION R` is therefore a no-op, which decision 3 requires. `R := R MINUS expr` is `DeltaMinus` and deletes only on full-tuple equality, not on key equality. Rationale: routing both through "insert and error if the key exists" falsifies `r UNION r = r`.

10. **Keys are candidate keys. There is no `PRIMARY KEY` and no rowid.** The first declared `KEY` is the clustered B+tree order. Secondary index entries are `(index attributes, clustered key)`, not a heap tid. A base relation must declare at least one key. The full heading is always a superkey of a set, but requiring an explicit key forces the physical organization to be intentional. Primary-key updates are delete plus insert.

11. **Inclusion dependencies, not SQL foreign keys.** `CONSTRAINT fk (SP { sno }) SUBSET_OF (S { sno });` with no `ON DELETE`, no `DEFERRABLE`, no implicit index. Both sides of every relation comparison, including `SUBSET_OF`, must have equal headings (same names and types). Differently named attributes are renamed in the constraint text first. The checker probes on those shared names, using an index only when they are a leading prefix; otherwise it scans. `CHECK DATABASE` reports that scan as a result row (`kind = "sequential inclusion"`), not as a log line. Rationale: referential actions are an application protocol; the engine's job is the predicate. Keys and inclusion dependencies are enough for format-stable 0.2. An arbitrary boolean `CONSTRAINT` is not evaluated in the v1 PR sequence and is not a gate on that release. The cut is explicit: 0.2 may freeze without general boolean constraint checking. The grammar still parses `CONSTRAINT` as `bool_expr`. The bound-blob codec stays able to represent a general predicate, so a later release can evaluate one without a format break. v1 stores that blob and does not run it. A false inclusion still restores `stmt_undo`.

12. **Single-process, exclusive advisory lock, one transaction at a time.** The lock is `File::try_lock` (non-blocking), retried every 50 ms until `busy_timeout`. `Database` is `Send + !Sync` because it contains `PhantomData<Cell<()>>`, not because of a negative impl (`impl !Sync` is experimental on rustc 1.98). Isolation is serializable among lock holders. Deadlock between transactions is impossible. There is no page LSN in format 1. A later MVCC design is a format-version bump, not a reserved field that v1 pretends to maintain. `next_txn_id` in page 0 is only a monotonic id counter. Rationale: the correctness budget belongs to crash recovery first. This question is closed for v1: exclusive single-process locking is acceptable for the first embedder. A CLI against a file a long-lived process already has open is a later design, not a flag on this lock.

13. **Clustered B+tree, not an LSM and not a heap.** Workload target is point lookups and short scans inside an embedded process whose commit rate is fsync-bound. An LSM needs compaction threads (rejected) and pays read amplification on the lookup path this engine is for.

14. **Redo-only full-page WAL. No-steal of any page inside the committed `page_count`, no-force.** A page id `< committed_page_count` is never `pwrite`n until checkpoint installs a committed WAL frame. File extension past that count may be zero-filled and is truncated on abort and on recovery. Dirty images live in the buffer pool; past `overlay_spill` bytes the pool drops those Arcs and the bytes live only in the spill file. Spill versions are append-only so a statement savepoint can restore one. There is no undo log and no ARIES CLR. A crash drops the pool's dirty images and any WAL suffix after the last valid commit frame. Rationale: undo is the bulk of ARIES. Full page images make torn-page redo a memcpy. The cost is write amplification of whole pages, which is acceptable at 4 KiB and at ~1k durable single-row commits per second.

15. **Checksums are CRC32C, little-endian, not cryptographic.** Wrong endian is a dedicated error via a marker word. Adversarial integrity is out of scope.

16. **No `mmap`, no `unsafe`, no required crates.** I/O is `pread` / `pwrite` behind a `Storage` trait so tests can crash a `SimDisk`. CRC32C and the parser are hand-rolled. Rationale: the crate today has zero dependencies; keeping it that way makes the embeddable core auditable. `mmap` plus a hostile or truncated file is a SIGBUS and aliasing problem. v1 forbids `unsafe` entirely rather than "unsafe with a comment".

17. **Volcano execution as an enum of physical operators, not vectorized batches and not trait objects.** Target queries are key lookups and small joins; a row-oriented B+tree leaf does not feed a vector kernel. An enum keeps `EXPLAIN` and exhaustiveness trivial. Revisit vectorized `SUMMARIZE` only after a profile shows the interpreter dominating on a large scan.

18. **Optimizer v1 is a fixed rule list, not Cascades.** Predicate pushdown, rename elimination, sargable index selection, and hash-join build/probe swap. Empty-relation folding applies only when the discarded input is a literal or an analyzed error-free subtree. No join associativity, no bushy reorder, no histogram. Join order is the left-deep shape the user wrote. `Sort` is inserted only to feed `MergeJoin` or `StreamAggregate`. Fuel stops cartesian products. Rationale: a Cascades optimizer is a multi-month project that v1 would get wrong; `EXPLAIN` plus written order is an honest contract.

19. **Key inference is a closed set of rules, not a judgment call.** Without it every projection is a hash distinct. Every operator not listed in those rules yields an unknown key, and the physical project sets `need_distinct`. Wrongly skipping distinct is a correctness bug. The join rule keeps a side's keys when the shared attributes contain a key of the other side. It also keeps `(KL ∪ KR) − J` when the closure of that set under the key dependencies and the join equalities is the whole heading. A smaller set is not a key.

20. **Streaming `Cursor` is the query API. Scripts collect under fuel.** Default fuel is 10_000_000 tuples per statement. Cooperative cancel polls a `CancelToken` (`Arc<AtomicBool>`, `Clone + Send + Sync`) between tuples. `Database::cancel_handle` mints it. The token is the only `Sync` handle; `Database` stays `!Sync`.

21. **Parameters, not interpolated text, are the injection boundary.** `$1` / `:name` in source and `ScalarExpr::Param` in the builder. Identifiers cannot be parameters. `execute_script` of a formatted string is still injection; the docs say so.

22. **Text order is raw UTF-8 byte order.** No Unicode collation database and no locale dependency. Case-sensitive identifiers, case-insensitive keywords.

23. **Catalog relations are real base relations with compiled-in headings.** Root page ids sit in fixed header slots so bootstrap does not need a second directory language. `sys.Meta` is the one virtual relation (header fields). Bound plans stored in the catalog refer to relation ids and attribute ordinals, so `RENAME` does not rewrite predicates by string replace.

24. **Grand aggregates (`SUMMARIZE r BY {}`) always produce one group, even if `r` is empty.** `COUNT` of that group is 0. `SUM` / `MIN` / `MAX` of an empty group are errors, not zero and not `NULL` — zero is not in every type, and a type constraint may reject it. A non-empty grouping set yields no tuple for a key that does not occur. `GROUP` of every attribute follows the same empty-key rule.

25. **Errors are not values, and folds must not swallow them.** `AND` / `OR` short-circuit left to right, and the optimizer must not reorder conjuncts. Dee/Dum folding and `x MINUS x` folding are allowed only when the discarded input is a literal or has been proved error-free. Hash-join build/probe swap does **not** promise left-to-right error order across the two inputs; it must still execute an input that can fail, not delete it. A `CASE` evaluates only the selected arm and its guard. The rewriter must not drop an arm that can still be selected and must not reorder arms. Scalar overflow, inexact `Dec` division, division by zero, selector failure, and a constructor's type-constraint failure are `Error::Arithmetic` for the arithmetic cases and `Error::Constraint` of kind `Type` for the constructor. A non-exhaustive `CASE` is `Error::Type` at bind.

26. **Format version is 1.** It was unstable through 0.1.x. Release 0.2.0 freezes it. A later layout change bumps `format_version` and migrates through a logical dump. Physical `backup` is a page copy after checkpoint, valid only for the same format version.

27. **Clean close leaves one file.** Commit appends to `foo.rels-wal`. Checkpoint copies committed images into `foo.rels`, sets `checkpoint_covers_wal` on that page 0, and truncates the WAL. Close checkpoints, unlinks the zero-length WAL, and does not write page 0. `cleanly_closed` is not a recovery input. Copying the database file while a process has it open is not a supported backup; call `backup`. This question is closed: `backup` on the live `Database`, plus logical dump and load, is enough for v1. There is no second-process hot backup. Copying the file while another rels process holds the lock stays unsupported.

28. **Algebraic types are nominal sums plus the products the language already has.** `TUPLE` is the anonymous product. `POSSREP` is a nominal product of one component and is not generic. `TYPE Name<T, …> UNION { ... }` is a nominal sum. A use such as `Option<Int>` is a separate nominal type, interned on first mention, and it does not compare or join with `Option<Text>`. Variants are constructors of one instantiation, written `Option<Int>::Some { value 1 }`. There is no constructor inference: `Option::None` does not invent `T`. `CASE` is exhaustive at bind. The catalog ships `Option<T>` as an ordinary generic sum (`None`, `Some { value T }`). It has no special evaluation rule. A sum may be a key attribute. The index orders the whole value. It does not probe inside a variant. Rationale: generics are what make one `Option` definition serve every payload, without a null that propagates and without a second meaning for join.

---

## Proposed Design

### Architecture

```mermaid
flowchart TB
  subgraph front [Front ends]
    Text[Rel source text]
    Bld[Query builder]
  end
  Text --> Parser
  Parser --> AST[ast::RelExpr / Statement]
  Bld --> AST
  AST --> Bind[bind + key inference]
  Bind --> Lower[lower sugar to assignment]
  Lower --> Rewrite[rule rewrites]
  Rewrite --> Phys[physical plan]
  Phys --> Exec[Volcano executor]
  Exec --> Cursor[Cursor]
  Exec --> Txn[Txn buffer pool]
  Txn --> Cat[catalog btrees]
  Txn --> Idx[clustered and secondary btrees]
  Idx --> Pager
  Cat --> Pager
  Pager --> WAL[WAL writer]
  Pager --> DB[(foo.rels)]
  WAL --> WalFile[(foo.rels-wal)]
```

The reference interpreter sits beside this pipeline. It evaluates a bound plan against in-memory sets and does not touch the pager. Differential tests require `eval_interpret(plan, db) == collect(exec(plan, db))` as sets.

Proposed module tree (none of these files exist):

```
Cargo.toml                 # lib + bin, edition 2024, no dependencies
src/lib.rs                 # re-exports only
src/main.rs                # CLI, last PR; until then a version stub
src/error.rs
src/limits.rs
src/value.rs               # Value, Tuple, Heading, RelationValue, TypeRef
src/ast/mod.rs
src/ast/print.rs
src/builder.rs
src/parse/mod.rs
src/parse/token.rs
src/logical/mod.rs         # bound operators
src/logical/bind.rs
src/logical/lower.rs
src/logical/rewrite.rs
src/logical/codec.rs       # catalog blob for constraints and views
src/logical/keys.rs
src/physical/mod.rs
src/physical/cost.rs
src/exec/mod.rs
src/exec/expr.rs
src/exec/ops.rs
src/exec/interpret.rs
src/catalog/mod.rs
src/catalog/bootstrap.rs
src/storage/vfs.rs         # Storage trait, FileStorage, SimDisk
src/storage/checksum.rs
src/storage/page.rs
src/storage/pager.rs
src/storage/freelist.rs
src/storage/wal.rs
src/storage/codec.rs
src/storage/btree.rs
src/txn.rs
src/observe.rs
tests/suppliers.rs         # public-API integration, late
```

`storage` is `pub(crate)`. Crash injection uses `SimDisk` from unit tests inside the crate, not from a public plugin API. Conventions for the empty codebase: rustfmt defaults; no `unsafe`; no `unwrap` on library paths (`expect` only in tests); broken on-disk structure is `Error::Corruption`, never a panic; an internal logic failure returns `Error::Internal` in release and may assert in debug.

### Process model

```mermaid
sequenceDiagram
  participant App
  participant DB as Database
  participant OS
  App->>DB: open(path)
  DB->>OS: open O_NOFOLLOW
  DB->>OS: fstat permissions
  DB->>OS: File::try_lock exclusive
  alt lock held
    OS-->>DB: EWOULDBLOCK
    DB-->>App: Error::Busy
  else acquired
    DB->>DB: read header, recover WAL if present
    DB-->>App: Database
  end
```

- One `Database` owns the file descriptor and holds `File::try_lock` (exclusive, non-blocking) until `close` or drop. The supported OS for v1 is Linux. `O_NOFOLLOW` is passed as `OpenOptionsExt::custom_flags(0x20000)` (Linux octal `0400000`). The crate does not depend on `libc` and does not use `unsafe` to name the flag. The kernel releases the advisory lock if the process dies, so there is no PID lock file to go stale. A second `Database` in the same process, or a second rels process, gets `Error::Busy` (`TryLockError::WouldBlock`). `busy_timeout` retries `try_lock` every 50 ms and then returns `Busy`. The lock is advisory: `cp` and any writer that does not call `try_lock` can still read or write the bytes. That is outside the isolation claim. Backup is `Database::backup`, or checkpoint then copy, and only while no other rels process holds the file.
- A read-only open still takes the exclusive lock. If `read_only` is set and a non-empty WAL exists, `open` returns `Error::NeedsRecovery` and does not `pwrite`, truncate, or replay. If the WAL is absent or length 0, read-only open trusts the main file and does not `pwrite`, including no salt clear. The caller opens read-write to recover a non-empty WAL. `read_only` then rejects `checkpoint`, `backup`, `sync`, `commit`, DDL, and DML. It is not a crash-recovery path.
- The WAL and spill files are accessed only while the lock is held, so they do not have their own locks.
- No thread inside v1 executes a query in parallel. The executor is synchronous and single-threaded. `Database` contains `PhantomData<Cell<()>>` so it is `Send + !Sync` on rustc 1.98 without a negative impl. A `compile_fail` doctest calls `fn assert_sync<T: Sync>()` on `Database` and must not compile. `Prepared`, `RelationValue`, and `CancelToken` are `Send + Sync`. `CancelToken` is the only handle another thread may use to signal the query thread.
- On a read-write open, if a bound non-empty WAL exists it is recovered before any user statement. Orphan `foo.rels-spill-*` and `foo.rels-tmp-*` files are deleted. They are never recovery input.
- Create uses `O_CREAT | O_EXCL` plus the same `custom_flags(0x20000)`, mode `0o600`. Open refuses a final-path symlink unless `allow_symlink`, and refuses group- or world-writable files unless `allow_insecure_permissions`.
- `Drop` for `Database` unlocks and returns. It does not checkpoint, does not unlink the WAL, and does not surface I/O errors. The next `open` recovers. `close` is the path that checkpoints, leaves that page 0 image untouched, unlinks the zero-length WAL, and leaves one file. It does not `pwrite` `wal_salt = 0`. Under `SyncMode::Full` an acknowledged commit was already `fdatasync`ed, so drop does not lose it.

Why not multi-process readers: a correct implementation needs a WAL index that survives the reader, a rule for which commit a reader may see, and recovery that does not truncate frames a live reader still uses. SQLite's `-shm` exists because the problem is real. Shipping a wrong version of it would violate the durability invariants above. v1 says no.

### File set

| Path | Role | Lifetime |
| --- | --- | --- |
| `foo.rels` | Database. Page 0 is the header. | The durable database after a clean close. |
| `foo.rels-wal` | Full-page WAL. | Created when a dirty commit starts an incarnation: the first such commit after open, and the first such commit after checkpoint. Checkpoint truncates it to length 0 and does not unlink it. A zero-length file is still linked; it is not a header and it is not "already unlinked". Unlinked only on clean `close`. |
| `foo.rels-spill-<pid>-<rand>` | Uncommitted dirty-page spill. Mode `0o600`. | Unlinked on commit, rollback, and open. Not read by recovery. |
| `foo.rels-tmp-<pid>-<rand>` | External sort runs. | Unlinked when the operator closes and on open if orphaned. |

`backup(dest)` holds the lock, checkpoints, copies `foo.rels` to `dest` with mode `0o600`, and does not copy a WAL because checkpoint just truncated that file to length 0. Restoring a backup is opening that file.

### Storage engine

#### Constants

| Parameter | Value |
| --- | --- |
| Default page size | 4096 bytes |
| Allowed page sizes | 4096, 8192, 16384, 32768, chosen at create, stored in the header |
| Page id | `u32`. Page 0 is the header. Never reused as a data page. |
| Format ceiling | `page_count` stops at `u32::MAX` pages, including page 0. About 16 TiB minus one page at 4 KiB. Not `2^32` pages. |
| Supported target | 32 GiB. Larger files are not tested and not promised in v1. |
| Endianness | Little-endian only. Header word `0x01020304`. The opposite byte order is `Error::WrongEndian`. |
| Checksum | CRC32C (Castagnoli), software table, not hardware-required. |
| Max tuple, enforced | 65 536 bytes serialized. Every value, including one RVA, counts toward this one budget. The error is `Error::TupleTooLarge`. There is no separate per-attribute cap. |
| Max tuple, format | 1 MiB (overflow chain). Raising the software cap does not need a format change. |
| Max attributes per heading | 64. |
| Max attribute or relation name | 64 bytes of UTF-8. |
| Max key attributes | 8. |
| Max encoded key | 1024 bytes. |
| Max RVA / tuple nesting | 4. |
| Max user relations, indexes, constraints | 10 000 each. |
| Min btree fill after split/merge | 40% of usable page bytes, except the root, and except a non-root page whose only cell is a single legal cell larger than 40% (see B+tree operations). |
| On-page cell cap | Key plus inline payload plus cell overhead ≤ 40% of usable space. Payload overflows to meet the cap. Usable space is `page_size - 32 - 8`. |
| Overflow threshold | Whatever inline prefix remains after the cell cap. Not a fixed `page_size / 4`, which made a max key plus a 1 KiB prefix unsplittable. |
| B+tree depth limit | 64. Deeper is `Error::Corruption`. |
| Buffer pool default | 64 MiB. |
| Overlay before spill | 64 MiB of resident dirty Arcs. Spilling drops the Arc. The spill index is capped at 8 MiB. |
| Hash memory / sort memory | 32 MiB / 16 MiB, then `Error::Limits`. |
| External sort | In v1, sort spills runs to a temp file inside the sort budget's overflow; hash tables do **not** spill, they error. Hash spill is a later PR. |
| Fuel | 10 000 000 tuples produced or read per statement, configurable. |
| Plan node cap | 10 000. |
| Rewrite fixpoint cap | 64 iterations. |
| View inline cap | 16. Recursive views error. |
| Checkpoint threshold | 1024 committed frames (~4 MiB of pages plus headers), or `close`, or `checkpoint()`. |
| WAL frame header | 32 bytes. |
| Default sync | `SyncMode::Full`: `fdatasync` the WAL on every commit. |

Fanout check: a 4 KiB leaf with a 16-byte key and a small tuple is on the order of 100 entries. Height 4 is far beyond 10^8 keys. A 1024-byte key still yields a legal tree (fanout about 3). `CHECK DATABASE` emits a row `kind = "low fanout"` when average fanout is under 8. It does not write a warning anywhere else.

#### Page trailer and header

Every page, including page 0, ends with:

```
offset page_size-8  u32  crc32c of (page_id as le u32 || page bytes excluding the crc field)
offset page_size-4  u32  page_id
```

The page id is inside the checksummed image and repeated in the trailer so a page swapped into the wrong file offset fails. The checksum field itself is treated as zero while hashing. Any in-place patch of a page image recomputes this trailer before the buffer is `pwrite`n or appended as a WAL frame. On page 0 that includes `wal_salt`, `flags`, `page_count`, and `next_txn_id`.

Page 0 layout:

```
0     8     magic = 52 45 4C 53 00 44 42 01    "RELS\0DB\x01"
8     4     format_version = 1
12    4     page_size
16    4     page_count
20    4     freelist_head          0 = none
24    4     endian_check = 0x01020304
28    4     flags
                bit 0 = cleanly_closed   not a recovery input; close does not set it
                bit 1 = checkpoint_covers_wal
32    8     schema_version
40    8     user_version
48    4     next_rel_id            never reused
52    4     next_type_id
56    4     next_index_id
60    4     next_constraint_id
64    4     root_sys_relations
68    4     root_sys_attributes
72    4     root_sys_scalar_types
76    4     root_sys_type_constraints
80    4     root_sys_keys
84    4     root_sys_key_attrs
88    4     root_sys_indexes
92    4     root_sys_index_attrs
96    4     root_sys_constraints
100   4     root_sys_views
104   4     root_sys_variants
108   4     root_sys_variant_fields
112   4     root_sys_type_params
116   4     root_sys_type_args
120   48    reserved root slots    12 × u32, must be 0 in v1
168   8     wal_salt               0 on a fresh file; may stay non-zero after checkpoint and close
176   8     next_txn_id            high-water + 1; never reset on clean close
184   ...   zeros until the trailer
```

There is no page LSN. `next_txn_id` is the only transaction counter, and it lives in this header so a clean close does not restart ids at 1.

`page_count` is the number of pages in the logical file, including page 0, and it is at most `u32::MAX`. The physical file length must equal `page_count * page_size` after recovery. A header that disagrees with the file length is `Error::Corruption`.

Growth past the committed `page_count` extends the file with zero-filled pages so the file has no hole. Those bytes are not a committed image and are not reachable from the committed header. Abort and recovery truncate the file back to `committed_page_count * page_size`. A page id that is already `< committed_page_count` (a freelist reuse) is never `pwrite`n with an uncommitted image. Its new bytes live in the pool or the spill file until a committed WAL frame, and checkpoint is the only later `pwrite` of that id. The phrase "fully written before it becomes reachable" applies only to zero-fill of the file extension, not to installing a tuple image into the committed prefix.

`cleanly_closed` is not a recovery input, and close does not set it. The salt protocol below is. Checkpoint does not unlink the WAL and does not start a new incarnation. After step 6 the WAL file is still in the directory at length 0, `wal_salt` is still the incarnation that was just copied, and `checkpoint_covers_wal = 1`. That zero-length file is not a header. The next dirty commit in the same process starts a new incarnation before it appends the transaction's frames. It builds a copy of the committed page 0 with only `wal_salt` and `checkpoint_covers_wal` patched and the trailer CRC recomputed, `fdatasync`s a `RELSWAL` header and one checksum-valid page 0 frame of that image, and only then `pwrite`s that image to the main file. Then it writes that same salt and the cleared flag into the visible page 0, recomputes that image's trailer CRC, and installs it in the pool. If page 0 was spilled, that visible image is the spill generation, and the `spill_index` entry is deleted before the transaction's frames are appended. The image installed in the pool is what the commit logs. The main-file `pwrite` is not that image, and the pre-stamp spill generation is not logged. A torn main-file `pwrite` still has the handshake frame.

Open treats two different empty states the same way, and neither is corruption. An absent WAL (clean `close` unlinked it, or a crash deleted it) and a present zero-length WAL (checkpoint truncated it, or a crash landed before the header) both trust the main file and do not `pwrite` it. A non-zero salt is left as it is. A missing file with the flag set is not "checkpoint unlinked the log"; checkpoint never unlinks. A non-zero salt with an empty or absent WAL is trusted, including after checkpoint step 6 and after close. Deleting an uncheckpointed WAL by hand is indistinguishable from that window and is not detected. A present non-empty WAL is a different matter. Salt 0, or a header salt that differs from a checksum-valid page 0, is `Error::Corruption` when the chain contains a `COMMIT`, and that WAL is not replayed. When the chain contains no `COMMIT`, the WAL is dropped and the main file is trusted, with no page-0 `pwrite`. That comparison reads page 0 only after its trailer checksum matches. A torn page 0 is not rejected first. When the WAL holds a checksum-valid page 0 frame whose `wal_salt` equals the header salt, open `pwrite`s that frame and then runs this check. An acknowledged commit is not that mismatch. Its page 0 frame was stamped with the header salt before it was logged, and replay installs that salt.

#### Generic page body

The generic header is 32 bytes. Offsets below are from the start of the page.

```
0      u8    kind     1 internal, 2 leaf, 3 overflow, 4 freelist trunk
1      u8    flags    bit 0 = is_root (tuple_count is live)
2      u16   num_slots
4      u16   cell_start     lowest byte occupied by a cell; free space is [slot_dir_end, cell_start)
6      u16   free_bytes
8      u32   right_child    internal: rightmost child. leaf: next leaf. else 0
12     u32   prev_leaf      leaf only, else 0
16     u32   reserved
20     u32   reserved2
24     u64   tuple_count    live only when flags.is_root = 1; otherwise the field is 0
32     ...   slot directory for kinds 1 and 2: num_slots × u16 offsets, growing forward
...          cells, growing backward from the trailer
```

Kind 3 (overflow): no slot directory. The payload is the bytes `[32, page_size - 8)`. `right_child` is unused. The next overflow page id is stored at offset 12 (`prev_leaf`'s slot is reused as `overflow_next` on kind 3 only). A cycle or a chain past the tuple cap is `Error::Corruption`.

Kind 4 (freelist trunk): no slot directory. At offset 32, `next_trunk: u32` (0 = end). Ids follow at offset 36, packed `u32`s. Capacity is `(page_size - 36 - 8) / 4`. `num_slots` on a trunk is the id count. `cell_start` is unused and must be 0.

Cells are unaligned. Decoding uses `from_le_bytes` on copied arrays. No pointer casts.

`tuple_count` lives only in the root page header of a relation (the page id stored in the catalog). Insert and delete adjust that field. It is the only cardinality the planner reads. `sys.Relations` does not store a second copy. The root is dirtied on every cardinality change; with one writer that is acceptable.

#### Freelist

A trunk page uses the kind-4 layout above: `next_trunk: u32` at offset 32 and then packed page ids. Capacity is `(page_size - 36 - 8) / 4`.

- Allocate: pop the last id on the head trunk. If the trunk becomes empty, free the trunk page itself and advance the head. Before the id is reused, evict any buffer-pool Arc for it (see Buffer pool). The previous occupant's bytes must not be readable.
- Free: if the head trunk has room, push. Otherwise the freed page becomes the new head trunk with an empty id list and `next_trunk` pointing at the old head.
- The freelist is a set of pages reachable from `freelist_head`. Debug tests assert: freelist, pages reachable from live btree roots, and page 0 form a partition of `[0, page_count)`. Double-free or a leak fails the test.
- Freelist pages are ordinary dirty pages in the pool or the spill file. Abort restores the pre-transaction images, so an allocation that never committed does not change the durable freelist. File growth past the committed `page_count` is truncated on abort and on recovery. A reused id inside the committed prefix is not written to the main file until checkpoint.

#### Buffer pool

The pool is the only in-memory map of page images. There is no second map consulted in front of it. A committed image cannot hide behind a stale pre-image, because a write replaces the pool Arc and a successful commit keeps that new Arc.

```
pool: HashMap<PageId, Arc<PageImage>>   // latest image visible to this transaction, if resident
spill_index: HashMap<PageId, SpillLoc>  // dirty body not resident; SpillLoc { generation, offset, len }
txn_undo: HashMap<PageId, Undo>         // restore this if the transaction aborts
stmt_undo: HashMap<PageId, Undo>        // restore this if the current statement aborts
```

`Undo` is `Image(Arc<PageImage>)`, `Spilled(SpillLoc)`, or `Absent` (the id had no visible image). The spill file is append-only for the life of the transaction. A new version of a page is appended; a savepoint's `SpillLoc` keeps naming the old generation until the transaction ends.

**Read.**

1. If `pool` contains the id, return that Arc.
2. Else if `spill_index` contains the id, read those bytes, install a new Arc in the pool, and return it. Do not read the main file for a dirty spilled page.
3. Else load the committed image from the WAL index if it has a frame for this id, otherwise from the main file, and install that Arc.

WAL and the main file are miss paths only. After commit, the pool holds the post-image, so the next read does not observe the pre-image. After a later eviction of that now-clean Arc, the miss reloads the WAL frame commit just published, or the main file after checkpoint.

**Write**, first touch of a page in this statement. If the id is not in `stmt_undo`, record the current visible version (`Image`, `Spilled`, or `Absent`). If the id is not in `txn_undo`, record that same version; only the first write of the transaction fills `txn_undo`. Then COW a new `PageImage` into `pool`. If `spill_index` names that id, drop the entry. The new Arc is the visible image. An undo `SpillLoc` is a different generation and stays in `txn_undo` or `stmt_undo`.

**Statement success.** Drop `stmt_undo`. Keep the new Arcs. `txn_undo` still names the pre-transaction version.

**Statement abort.** For each id in `stmt_undo`, put that version back: install the Arc, or point `spill_index` at the saved generation and evict the newer resident Arc, or evict the id if the undo is `Absent`. Newer spill generations become unreachable. They are not compacted until the transaction ends.

**Transaction abort.** Restore `txn_undo` the same way, clear both undo maps and `spill_index`, delete the spill file, and truncate the main file to `committed_page_count * page_size`. Pages inside the committed prefix were never `pwrite`n, so the file still holds the previous occupants.

**Commit**, and only after the durability step has succeeded. The pool keeps every Arc it holds, including the stamped page 0, and does not restore `txn_undo` or reload a `spill_index` entry over that Arc. Publish the WAL index so a later miss sees those frames. Clear both undo maps and `spill_index`, and delete the spill file. Clearing `txn_undo` is what marks the pages clean.

**Eviction.** Clock considers a page only when it is not pinned and not in `txn_undo` or `stmt_undo`. Drop that clean Arc. A dirty page is never evicted to the main file. When resident dirty bytes exceed `overlay_spill`, append the current image to the spill file, record `spill_index`, and drop the Arc. Page 0 is not exempt. Resident dirty memory is then bounded by the cap plus one in-flight COW. The incarnation stamp runs after that spill and before the transaction's frames, and it is what puts the new salt into a spilled page 0. The handshake frame of the patched committed image is already durable by then. If the spill index itself would exceed 8 MiB, return `Error::Limits(Memory)`.

**Page-id reuse.** `alloc` evicts any pool Arc for the id before installing a fresh zero image, then the ordinary write path records `Absent` as the undo if this transaction had not already dirtied it. A read cannot return the previous occupant. The fresh image is still not `pwrite`n to the main file.

Pins are held only for the btree descent stack (at most 64) plus the operator's current page. If the pool is full of pinned pages, the statement returns `Error::Limits(Memory)`.

Tests that pin this down: update a tuple that was just read, commit, and read it back (the new tuple, not the pre-image); free a page, reallocate it, abort, and still see the old tuple; delete a tuple, reuse its page, crash before commit, recover, and still see the old tuple.

#### Codec

Tuple images are not self-describing catalogs; the heading comes from the catalog or from the operator. They are still tagged so a corrupt tag fails cleanly and so nested values are not a later format break.

```
tuple     = attr_count:u16  value*
value     = tag:u8  body
tag       = 1 Bool | 2 Int | 3 Text | 4 Bytes | 5 Dec | 6 Tuple | 7 Relation | 8 Nominal | 9 Sum
Bool      = 0|1
Int       = i64 le
Dec       = i128 le minor units     scale lives in the type, not the value
Text      = u32 len, utf-8 bytes    invalid utf-8 on decode is Corruption
Bytes     = u32 len, bytes
Tuple     = tuple image
Relation  = u32 nbytes, u32 ntuples, tuple*    already sorted and unique
Nominal   = type_id:u32, value of the representation
Sum       = type_id:u32, variant_ord:u32, field_count:u16, value*
```

`field_count` must equal the catalog's field count for that variant. A mismatch is `Error::Corruption`. Fields are stored in declaration order, not in the order the constructor wrote them.

There is no null bitmap.

Memcomparable keys are a separate encoding so the B+tree compares raw bytes:

- `Bool`: `0x00` / `0x01`.
- `Int`: big-endian `i64` with the sign bit flipped.
- `Dec`: big-endian `i128` with the sign bit flipped. All values of one `Dec(p, s)` type share a scale, so integer order is numeric order.
- `Text` and `Bytes` use the same escape, which is the durable order and must match `Value: Ord` (raw byte order, not a Unicode collation). Copy each payload byte unchanged, except `0x00`, which becomes the two bytes `0x00 0xFF`. Terminate with `0x00 0x00`. A shorter string that is a prefix sorts first, and a terminator cannot occur unescaped inside the payload.

  | Value | Encoding |
  | --- | --- |
  | empty | `00 00` |
  | `"a"` | `61 00 00` |
  | `"ab"` | `61 62 00 00` |
  | `"a\0"` | `61 00 FF 00 00` |
  | `"a\0b"` | `61 00 FF 62 00 00` |

  Order of those five is the order listed. The unit test encodes them and compares both the bytes and `Value: Ord`.
- Nominal scalars: encode the representation. The type id is not part of the key bytes; two different nominal types are never stored in the same index, and the type checker rejects mixing them before execution.
- Sum values: a big-endian `u32` variant ordinal, then each field's memcomparable encoding in declaration order. The type id is not part of the key bytes, same as a nominal scalar. The ordinal is fixed width, so a unit variant is not a prefix of a payload variant and a following component is not compared against the next field. Query comparison still requires the same bound type. `Value: Ord` on the Rust enum breaks ties by `type_id`, then variant ordinal, then fields, so a heterogeneous `BTreeSet` in the interpreter has a total order. That `type_id` is not written into an index.
- Tuple values: concatenate the component encodings in **ordinal** order (the inductive order in [Derived ordinals](#derived-ordinals)), not sorted-by-name order. A tuple encoding is prefix-free only when every component is. Fixed-width components (`Bool`, `Int`, `Dec`) and the terminated `Text` / `Bytes` encodings are. A nested tuple is the same concatenation and gets no extra framing byte of its own. A relation component is not prefix-free until the framing in the next bullet is applied, and a tuple that contains one is not prefix-free until that framing is there. After it is, a following component is not compared against the next tuple of a longer relation.
- Relation values: the tuple encodings in `Value: Ord` order, with no length prefix. Each tuple is preceded by the byte `0x01`, and the relation ends with the byte `0x00`. An empty relation is a single `0x00`. The `0x01` sits outside the tuple bytes, so it does not depend on whether a tuple encoding starts with `0x00`. A shorter relation whose sorted tuples are a prefix of a longer one's compares `0x00` against the longer one's next `0x01` and sorts first, which is what `BTreeSet` does, and the component after the relation is not examined. Bare concatenation without this framing is not prefix-free: `enc({ "aa" })` would be a proper prefix of `enc({ "aa", "b" })`, and a following `Int(0)` (first byte `0x80`) would sort after a following `"b"` (first byte `0x62`).

  Heading `{ r RELATION { a Text }, n Int }`, `A = ({ "aa" }, 0)`, `B = ({ "aa", "b" }, 0)`. `"aa"` is `61 61 00 00`, `"b"` is `62 00 00`, and `Int(0)` is `80 00 00 00 00 00 00 00`.

  | Value | Encoding |
  | --- | --- |
  | `A` | `01 61 61 00 00 00` then `80 00 00 00 00 00 00 00` |
  | `B` | `01 61 61 00 00 01 62 00 00 00` then `80 00 00 00 00 00 00 00` |

  Byte 6 is `00` versus `01`, so `enc(A) < enc(B)`, matching `RelationValue`'s `BTreeSet`. The `0x80` is not compared with `0x62`. The same pair with the relation nested one tuple deeper, still followed by `n`, is the same framing. The one-tuple relations `{ "aa" }` and `{ "b" }` stay in the test too (`01 61 61 00 00 00` before `01 62 00 00 00`); a length primary key is still wrong for that pair. Relation values may appear in a clustered key if the user declared that key; the 1024-byte encoded-key limit still applies. v1 indexes do not reach *inside* an RVA; the RVA is one opaque key component if it is itself a key attribute.

Leaf cell:

```
key_len:u16  key_bytes  payload_len:u32  inline_len:u16  inline  overflow_page:u32
```

`key_bytes` is the memcomparable clustered key (or the secondary index key described below). `payload` is the full tuple image, including key attributes, so the executor does not reassemble a tuple from a key plus a stub. The key is stored twice. That redundancy is accepted in v1; prefix compression is a non-goal.

If the payload does not fit in the cell, `inline` holds the prefix and `overflow_page` starts a chain of kind-3 pages. Chain length is capped by the tuple-size limit. A cycle or a chain past the cap is `Error::Corruption`.

Secondary index leaf key: memcomparable index attributes, then memcomparable clustered key. The payload repeats the clustered key only. Lookup fetches the clustered leaf for the non-key attributes. Unique secondary indexes reject a duplicate index-attribute prefix even when the clustered key differs.

Internal cell `i` stores `(separator_i, left_child_i)`: `sep_len:u16`, separator bytes, `child:u32`. The header `right_child` is the rightmost child, so an internal page has `n` separators and `n+1` children. `separator_i` is the full memcomparable minimum key of the child to its **right** (the next cell's left child, or `right_child` for the last separator), not a shortest prefix and not the minimum of `left_child_i`. v1 does not prefix-compress. There are **no parent pointers**. Insert and split use an explicit `Vec` stack of at most 64 page ids.

Picture for separators `2` then `4`:

```
left_child_0 | sep 2 | left_child_1 | sep 4 | right_child
   keys < 2      keys in [2, 4)          keys >= 4
```

#### B+tree operations

- Search: descend `left_child` of the first separator that is **strictly greater** than the search key; if every separator is `<=` the key, descend `right_child`. A key equal to a separator belongs to the right subtree, because that separator is the minimum key stored there. A test inserts keys `1`, `2`, `3`, forces a split whose separator is `2`, and checks that `1` descends left and `2` and `3` descend right.
- Leaf scan: follow `next_leaf`. Range scans for a sargable prefix use the memcomparable range of that prefix. The bounds are bound scalar expressions, evaluated at execute time, so a parameter stays sargable.
- Split: when a cell does not fit and defragmenting the free gap would not make it fit, allocate a page and move whole cells until both sides hold at least 40% of usable bytes. The root may be underfull, and a brand-new root may hold one cell. A non-root page that contains only one cell may be under 40% when that cell itself is a single legal cell larger than 40% of usable space. The on-page cell cap makes that waiver rare: payload overflows until key plus inline bytes plus the cell header fit in 40%, and a max 1024-byte key plus the cell header fits in 40% of a 4 KiB page (usable = 4096 − 32 − 8 = 4056; 40% ≈ 1622). Do not require a split that no byte move can satisfy. Push the separator (minimum key of the new right page) upward. Splitting the root allocates a new root and updates the catalog root page id in the same dirty set.
- Delete: remove the cell; if the page falls under 40% and is not the root, and it is not the single oversized-cell waiver, move a cell from a sibling or merge and delete the separator in the parent. Merging the last child of the root shrinks height.
- Uniqueness primitive: `insert_unique` returns `Error::Constraint` of kind `Key` when the leaf key is already present. `DeltaInsert` and `Replace` use it. `DeltaUnion` and `DeltaMinus` do not. They compare the full stored tuple first, as specified under Writers. A secondary non-unique insert of `(index cols, same clustered key)` is an update of that entry, not a second copy.
- Clustered key change: delete the old full tuple, insert the new one, in the same statement's dirty set.
- Every structural mutation dirties whole pages in the pool (and maybe the spill file). The WAL sees those pages only at commit, as images, so a split is atomic with the commit. Recovery does not understand splits; it rewrites pages.

`check` walks every tree and verifies: inorder key order, separator consistency with child minimum keys, occupancy, `tuple_count`, no overlap with the freelist, overflow chains within the cap, depth within 64.

### Durability, WAL, and recovery

#### Why this shape

A rollback journal writes old pages out and then dirties the main file before commit is durable. Recovery is undo, and a crash during the data write needs the journal to be complete. A physiological ARIES log is more general and much larger to implement.

rels uses full-page redo:

- **No-steal inside the committed prefix.** A page id `< committed_page_count` is never `pwrite`n until checkpoint copies a committed WAL frame. Freelist reuse of such an id does not change the main-file bytes. The uncommitted image lives in the pool or the spill file. Crash before the commit frame leaves the old tuple in place, with its old checksum.
- **Extension is not installation.** Bytes past `committed_page_count` may be zero-filled so the file is not sparse. Abort and recovery truncate them. They are not reachable from the committed header.
- **No-force.** Commit does not write tuple pages to the main file. It appends images to the WAL and, in `SyncMode::Full`, `fdatasync`s the WAL before `commit` returns `Ok`.
- **Redo only.** The commit frame is the atomic decision. Frames after the last valid commit are discarded even if their own checksums match.

The two header fields `wal_salt` and `flags.checkpoint_covers_wal` may be `pwrite`n by the handshake below without a commit frame, and only after a checksum-valid page 0 frame of that same image has been `fdatasync`ed in the WAL. The bytes around them are a copy of the last committed page 0, not the pool's dirty page 0. An empty WAL is never the occasion for that `pwrite`. No other field of page 0, and no other page, may be `pwrite`n before checkpoint. The spill file is how a large transaction leaves RAM. It is deleted on commit, abort, and open, and recovery never reads it. Spilling drops the resident Arc; it does not leave a second copy in the pool. A commit appends one image per dirty page id. When both the pool and `spill_index` name an id, the frame is the pool image.

#### WAL frame

WAL header, exactly 64 bytes:

```
0    8    magic = 52 45 4C 53 57 41 4C 01    "RELSWAL\x01"
8    4    format = 1
12   4    page_size
16   8    salt                          equals main-file page 0 and every logged page 0 frame of this incarnation
24   4    header_crc                    CRC32C of bytes [0, 64) with this field treated as zero
28   36   zeros
```

An incarnation starts on the first dirty commit after open, and again on the first dirty commit after checkpoint has truncated the WAL to length 0. It does not start during checkpoint. At that moment the WAL is empty, so the main file's page 0 is the last committed image (the last checkpoint or the last recovery). The handshake reads that image from the main file. It does not `pwrite` the pool's page 0. It copies the committed bytes, patches offset 168 with a new non-zero `wal_salt`, clears `flags.checkpoint_covers_wal`, and recomputes the trailer CRC. On that buffer, `page_count`, `freelist_head`, `next_txn_id`, and the catalog root slots stay at their committed values. Before any main-file `pwrite`, write a `RELSWAL` header at offset 0 carrying that salt and append one checksum-valid page 0 frame of that buffer, then `fdatasync` the WAL and `sync_dir` the parent. Only then `pwrite` the buffer to the main file and `fdatasync` it. A torn handshake `pwrite` fails the page-0 checksum while that frame is still in the WAL, so step 1 installs the frame and replays nothing. A crash after the frame is durable and before the main-file `pwrite` leaves the old salt in place and a chain with no `COMMIT`; recovery drops the WAL and trusts the main file. Only if the main-file `fdatasync` returns `Ok` does the commit continue.

Before the transaction's frames are appended, stamp that same `wal_salt` and the cleared `checkpoint_covers_wal` into the visible page 0, the image this commit will log, wherever it lives. The handshake frame is the patched committed image, not this stamped image. If `spill_index` has page 0, read that generation; otherwise use the resident pool image. If page 0 is already in `txn_undo`, do not replace that entry; it still names the pre-transaction image. If it is not, record the current visible image (`Image` or `Spilled`) in `txn_undo` first. Copy those bytes, patch the two fields, and leave `page_count`, `freelist_head`, `next_txn_id`, and the catalog roots as the transaction set them. Recompute the trailer CRC. Install that Arc in the pool, and if `spill_index` had an entry, delete it. Do not spill this Arc again before its frame is appended. The append loop logs one image per dirty page id, and when both the pool and `spill_index` name an id it logs the pool image only, so the pre-stamp spill generation is not a later frame. The logged page 0 and the WAL header then carry one salt. A later commit in the same incarnation COWs that image, so it keeps the salt; it does not start a new handshake.

The 64-byte header is written before the handshake frame, not after the main-file `pwrite`. Later frames follow that frame. Appending a `PAGE` frame at offset 0 is not a legal log. While an incarnation is open and the file is longer than the header, later commits append after the current end and do not write another header. The first frame's `prev_chain_crc` input is `header_crc`. A frame whose CRC does not continue the chain ends the log.

Frame header, 32 bytes, then a page image of `page_size` if the frame carries a page:

```
0    4    magic = 0x524C4652            "RLFR"
4    4    chain_crc                     CRC32C(prev_chain_crc || bytes of this header with this field zero || page image or empty)
8    4    page_id                       0 if the frame has no page image
12   8    txn_id
20   4    flags                         PAGE = 1, COMMIT = 2, CHECKPOINT = 4
24   4    page_count                    committed page_count; meaningful when COMMIT is set
28   4    reserved = 0
```

`txn_id` is allocated from page 0 `next_txn_id`, which advances in the committed page-0 image of that same commit. Ids do not restart after a clean close.

#### Commit

```mermaid
sequenceDiagram
  participant App
  participant Txn
  participant WAL
  participant Disk
  App->>Txn: commit
  Txn->>Txn: constraints already held at statement boundaries
  alt WAL absent or length 0
    Txn->>Txn: build patched committed page 0, salt and flag only, recompute CRC
    Txn->>WAL: write RELSWAL header and one page 0 frame of that image
    Txn->>Disk: fdatasync WAL, sync_dir
    Txn->>Disk: pwrite that image to the main file, fdatasync
    Txn->>Txn: stamp visible page 0, recompute CRC, drop its spill entry
  end
  loop one dirty page id; pool image if both pool and spill
    Txn->>WAL: append PAGE frame (full image)
  end
  Txn->>WAL: append COMMIT frame (txn_id, page_count)
  alt SyncMode::Full
    WAL->>Disk: fdatasync
    Disk-->>WAL: ok
  else SyncMode::Normal or Off
    WAL->>Disk: write only
  end
  Txn->>Txn: keep new pool Arcs, publish WAL index, delete spill, clear undo
  Txn-->>App: Ok
```

`commit` consumes the `Txn`. The pre-commit undo images stay in `txn_undo` until the durability step succeeds, so a failed sync can still roll back.

**Failed sync.** The page 0 stamp happens only after the main-file salt `fdatasync` returns `Ok`. The WAL header and the handshake page 0 frame are already durable by then. If that WAL `fdatasync` fails, no main-file `pwrite` and no stamp have been applied: truncate the WAL to the end before this commit's bytes, do not `pwrite` page 0, roll the pool back through `txn_undo`, and return `Error::Io`. The restore of the pre-handshake image runs only when this commit is the one that `pwrite`d the salt and the WAL prefix that remains contains no `COMMIT`. `fdatasync` that restore while the handshake frame is still in the WAL, then truncate the WAL and `sync_dir`. A tear of that restore is the step-1 repair and replays nothing. A crash after the restore `fdatasync` and before `sync_dir` is a salt mismatch with no `COMMIT`: drop the WAL and trust the main file. A later commit in the incarnation truncates the log back to the previous `COMMIT` and does not change main-file `wal_salt`. Roll the pool back through `txn_undo`, which still names the pre-transaction page 0, so the incarnation salt does not remain in memory on that failure. If the stamp had loaded a spilled page 0, that rollback drops the stamped Arc. The `spill_index` entry it deleted named the unstamped generation and is not logged. Return `Error::Io`. Do not return `Ok`. Do not leave the transaction open for a retry; the caller starts a new one. Poison the `Database` only if the restore `pwrite`, the restore `fdatasync`, or the truncate fails. If `fdatasync` of the commit frames returns `Ok`, the commit is acknowledged and recovery will keep it: return `Ok` even if a later bookkeeping write fails, and do not roll back. A crash after a successful frame `fdatasync` and before the call returns is recovery's problem, and recovery keeps the commit. The logged page 0 carries the same salt as the header. A crash after the handshake frame is durable and before the main-file `pwrite` leaves the previous `page_count`, freelist, and catalog roots on the main file.

`Database::sync` `fdatasync`s the WAL through the last acknowledged commit. It does not checkpoint and it does not commit.

`SyncMode::Normal` (not the default) returns from `commit` after `write` without `fdatasync`. Those commits survive process death because the bytes are in the kernel page cache, and they may vanish on power loss. They still vanish as whole transactions. There is no timer thread. The 10 ms / 100-commit rule is checked only on the next `commit`, `sync`, `checkpoint`, or `close`: if 100 acknowledged commits or 10 ms of acknowledged unsynced WAL have accumulated, that call `fdatasync`s before it does its own work. An idle process is not synced until one of those calls. `SyncMode::Off` syncs only on `close` and `sync`. Tests and bulk load use `Off`. The default remains `Full`.

Checkpoint runs at the threshold, on `Database::checkpoint`, and on `close`. It never discards an acknowledged commit.

1. `fdatasync` the WAL through the last acknowledged commit. Under `Normal` this is what makes those commits durable before the WAL can be truncated.
2. For each page id, take the latest frame image at or before that commit.
3. `pwrite` those pages into the main file, including page 0. The page 0 frame already contains this incarnation's `wal_salt`, the same value as the WAL header, because the commit stamped the visible page 0 before appending the frame. On the bytes written here, set `checkpoint_covers_wal = 1`, do not change `wal_salt`, and recompute the trailer CRC. The frame in the WAL is not modified; it logged the flag clear and its own CRC.
4. `fdatasync` the main file.
5. Append a `CHECKPOINT` frame, `fdatasync` the WAL.
6. Truncate the WAL to length 0 and `sync_dir` the parent. Do not unlink. Do not clear `wal_salt` before the `fdatasync` of the main file in step 4. A zero-length file is not a WAL header and is not an unlinked file.
7. On `close` only: do not `pwrite` page 0. Leave the step-4 image, which has a valid CRC, the incarnation `wal_salt`, and `checkpoint_covers_wal = 1`. Unlink the zero-length WAL and `sync_dir`. Salt 0 is not required on close, so close is not a salt-0 write after the WAL is gone. A torn close cannot destroy page 0, because close does not write it.

Truncating the WAL before step 4 is forbidden. Replaying a checkpointed frame is a same-bytes write, so a crash between step 4 and step 6 recovers by replaying and checkpointing again. A torn step-4 `pwrite` of page 0 is the same window: the harness keeps a 512-byte prefix, the trailer CRC is at `page_size - 8`, and the checksum fails while the WAL still holds the stamped frame. That open repairs from the frame and then replays. It does not return `Error::Corruption` before reading the WAL. A crash after step 6 leaves the file linked at length 0, salt non-zero, and `checkpoint_covers_wal = 1`. Open trusts the main file. The next dirty commit in a process that is still open does not append at offset 0. It runs the incarnation handshake in the commit diagram, then appends frames after the new header. The crash test for that path is in Testing: commit past the checkpoint threshold, commit one more transaction, crash, recover, and read the post-checkpoint tuple back. Also there: crash after step 4's `fdatasync` and open again, which passes the page-0 checksum and returns the committed tuples. Close under torn-prefix mode issues no page-0 write. The step-4 checksum still passes, `wal_salt` is unchanged, and the committed tuples are readable. A commit that spilled page 0 logs the stamped image.

`Drop` of `Database` does none of these steps. `Drop` of an uncommitted `Txn` rolls the pool back and deletes the spill. Drop rollback does not `abort()` the process; an I/O error during `Txn` drop poisons the handle. An I/O error during `Database` drop is ignored.

#### Recovery

On a read-write open, after the exclusive lock. A read-only open with a non-empty WAL returns `Error::NeedsRecovery` before any of these writes.

1. Read page 0 and its trailer checksum. If the checksum matches, verify magic, version, endian, and that the file length equals `page_count * page_size` or is a zero-filled extension past it (truncated back to `page_count` before replay). If the checksum does not match, do not decode the page and do not return `Error::Corruption` yet. A read-only open with a non-empty WAL still returns `Error::NeedsRecovery` before any `pwrite`, including this repair. On a read-write open, an absent or length-0 WAL leaves the torn page 0 as `Error::Corruption`. A non-empty WAL is scanned first. A checksum-valid page 0 frame whose embedded `wal_salt` equals the WAL header salt is the repair source. If a `COMMIT` exists, use the last such frame at or before that `COMMIT`. If none exists, the handshake frame is still the repair source. `pwrite` that frame image, `fdatasync`, and resume at step 3 with the restored page. Do not apply the commit-frame `page_count` in this `pwrite`; replay does. A torn recovery step-6 write, a torn checkpoint step-4 write, and a torn handshake `pwrite` are this case. The handshake tear replays nothing: the restored image is the committed page 0 plus the new salt, and step 5 then drops the WAL. The trailer CRC lives at `page_size - 8`, past the 512-byte prefix the harness tears, so those `pwrite`s fail this checksum while the WAL still holds the good frame. If the header is not `RELSWAL`, or no such frame exists, return `Error::Corruption` and do not replay. A swapped WAL is not applied to an intact page 0, because a passing checksum never takes this branch. A torn page 0 with an empty WAL, or with no checksum-valid page 0 frame whose `wal_salt` equals the header salt, stays `Error::Corruption`.
2. If the WAL file is absent, or it is present with length 0: do not replay and do not `pwrite` page 0. Length 0 is an empty linked file (the state after checkpoint), not an unlink. A non-zero `wal_salt` is trusted and is not cleared. This is the state after checkpoint step 6, after recovery step 7, and after close. It is not corruption. Read-only open takes this same no-write path. Step 1 already truncated a zero-filled extension back to the `page_count` in that page. A hostile delete of an uncheckpointed WAL looks the same and is not detected; that limitation sits next to the advisory-lock limitation in Security.
3. This step runs only after page 0's checksum matches, including after the step-1 repair `pwrite`. If offset 0 is not the 64-byte `RELSWAL` header, return `Error::Corruption` and do not replay. A log that starts with frame magic `RLFR` is this case. If the main-file page 0 `wal_salt` is 0, or that salt differs from the WAL header: scan for a `COMMIT`. If the chain contains no `COMMIT`, truncate the WAL to length 0, `sync_dir`, trust the main file, and do not `pwrite` page 0. If the chain contains a `COMMIT`, return `Error::Corruption` and do not replay. A swapped WAL against an intact page 0 is that `COMMIT` case. Salt 0 is not a close image v1 publishes, so salt 0 plus a `COMMIT` stays `Error::Corruption`. An acknowledged commit whose page 0 was stamped with the header salt is not a mismatch. A crash after checkpoint step 3, and a second crash after replay has installed that frame, both still match.
4. Salts match and the header is valid. Scan frames while `chain_crc` continues from `header_crc`. Stop at the first failure. That offset is the torn end.
5. Find the last `COMMIT` frame at or before that end. If there is none, leave page 0 unchanged, including `wal_salt`. Truncate the WAL to length 0 and `sync_dir` before any later page-0 patch. There is no page-0 patch on this path. The salt still matches the header until that truncate is durable when the handshake `pwrite` completed, and it differs when the `pwrite` did not. A crash after the truncate returns and before `sync_dir` reopens by this same rule and returns the committed tuples. Those frames were never a committed database. Otherwise discard frames after that commit, including checksum-valid frames of an unfinished transaction.
6. When step 5 found a commit: replay page images through that commit into the main file. Last writer per page id wins, including a replayed page 0. That page 0 frame's `wal_salt` equals the WAL header salt; do not overwrite the salt from the pre-incarnation image or from the commit frame. Then overwrite the replayed page 0's `page_count` with the commit frame's `page_count`, and set `next_txn_id` to `max(replayed next_txn_id, commit.txn_id + 1)`. No other commit-frame field overrides the replayed image. Those two fields are inside the checksummed image, so recompute the trailer CRC on that main-file page in the same write. The WAL frame is not modified. The commit appended one image per page id, so this page 0 frame is the stamped image, not an older spill generation. Truncate the file to that `page_count`. A crash after this replay and before step 7, when the step-6 write itself is intact, leaves the main-file salt equal to the header and the trailer CRC matching, so the next open passes step 1 and step 3 and replays the same commit. A torn step-6 `pwrite` fails the page-0 checksum and is the step-1 repair: the WAL has not been truncated, so the next open `pwrite`s the logged page 0 frame and replays the same commit instead of returning `Error::Corruption`.
7. `fdatasync` the main file, truncate the WAL to length 0 without unlinking it, `sync_dir`. Do not clear `wal_salt` and do not `pwrite` page 0 again. The next dirty commit in this process starts a new incarnation, same as after checkpoint.
8. Delete spill and temp orphans. They are not inputs. The open observer, if `OpenOptions` carried one, receives `Recovered` or open-time `Corruption` before `open` returns.

Recovery is idempotent. A second crash during recovery replays the same committed images. After an intact step-6 write the page 0 salt still matches the header, and the trailer CRC matches the `page_count` and `next_txn_id` written there. A tear of that write is repaired from the logged page 0 frame on the next open, and the same replay runs again. There is no undo pass. Constraints are not rechecked during recovery; they were checked before the commit frame was written. `rels check` can recheck them.

```mermaid
flowchart TD
  A[open and try_lock] --> R{read_only and WAL non-empty?}
  R -->|yes| N[NeedsRecovery]
  R -->|no| C0{page 0 checksum ok?}
  C0 -->|no| Q{WAL frame: page 0 salt equals header?}
  Q -->|no| X[Corruption, do not replay]
  Q -->|yes| P[pwrite that page 0 frame]
  P --> C
  C0 -->|yes| B{WAL non-empty?}
  B -->|no| Z[trust main file, do not pwrite]
  B -->|yes| S{RELSWAL header?}
  S -->|no| X
  S -->|yes| C[scan chain CRC from header_crc]
  C --> D[truncate at first bad frame]
  D --> E{any COMMIT?}
  E -->|no| F[truncate WAL, sync_dir, do not pwrite page 0]
  E -->|yes| K{salt matches?}
  K -->|no| X
  K -->|yes| G[redo pages; page 0 salt matches; page_count wins]
  G --> H[fsync main file]
  H --> I[truncate WAL and sync_dir, leave salt]
  F --> Z
  I --> Z
```

#### Statement atomicity versus commit

The WAL is not written at statement boundaries. A statement savepoint is `stmt_undo`, not a second copy of every clean page. Multiple statements succeed in memory; one commit record covers them. If the process crashes before commit, all of them are absent after recovery. That is the transaction boundary the user asked for by not committing.

Constraint checking happens in memory before the statement is considered successful, and therefore before any commit that could publish that statement. A committed database does not contain a statement that failed its constraints.

### Concurrency and transactions

Serializable among advisory-lock holders, single writer, no lock manager, no deadlock detector, no wait-for graph. The only lock is `File::try_lock` on the database fd.

Isolation anomalies that require concurrent transactions (dirty read, non-repeatable read, phantom, write skew) do not arise among lock holders. The isolation level is not configurable. Documenting a menu of levels would imply they exist.

`Txn` is a mutable borrow of `Database` (or an owned guard created by `begin`). A second `begin` while a transaction is open returns `Error::Busy` from the same process. Nested transactions are not supported. Statement savepoints are internal and are not a user `SAVEPOINT` syntax in v1.

`Database::transaction` commits if and only if the closure returns `Ok`, including when the closure caught a statement error and then returned `Ok`. If the closure returns `Err`, or panics, the drop guard rolls the whole transaction back. That is the behavior tests pin down.

`Database::execute_script` is the only autocommit wrapper. It begins one transaction, runs every statement, commits once if all succeed, and rolls the whole script back if any statement returns an error. `Txn::execute_script` does not begin or commit. It runs each statement in the already-open transaction. On error it restores `stmt_undo` and returns the error; earlier statements of that transaction stay in the pool. The caller rolls the whole transaction back by dropping the `Txn` or by returning `Err` from `transaction`. Tests cover all three entry points on a two-statement inclusion failure: autocommit rolls both statements back; `Txn::execute_script` keeps the first statement and returns the second error; a `transaction` closure that swallows the error and returns `Ok` commits the first statement.

Within one statement that is a multiple assignment, right-hand sides do not see left-hand sides of the same statement. Later statements see earlier statements. A transaction does not see its own uncommitted writes from another `Database` because there is no other `Database`.

### Catalog

System headings are Rust constants in `catalog::bootstrap`. The same constants drive page bootstrap and the headings returned to users, so the two cannot drift without a test failing.

Stored system relations (all base relations, all with an explicit key, all protected from user assignment):

| Relation | Key | Attributes |
| --- | --- | --- |
| `sys.ScalarTypes` | `{name}` | `name Text`, `type_id Int`, `rep Text` (`bool`,`int`,`text`,`bytes`,`dec`,`union`), `arity Int`, `template Text` (empty, or the generic's name), `precision Int`, `scale Int` |
| `sys.TypeParams` | `{type_name, position}` | `param_name Text`, `position Int` |
| `sys.TypeArgs` | `{type_name, position}` | `arg_type Text`, `position Int`. Rows exist only for an instantiation. |
| `sys.TypeConstraints` | `{type_name}` | `type_name Text`, `bound Bytes`, `src Text`. No row means no constraint. |
| `sys.Variants` | `{type_name, variant_name}` | `type_name Text`, `variant_name Text`, `ordinal Int` (declaration index, also the memcomparable tag) |
| `sys.VariantFields` | `{type_name, variant_name, position}` | `field_name Text`, `field_type Text`, `field_kind Text` (`type` or `param`), `position Int` |
| `sys.Relations` | `{name}` | `name Text`, `rel_id Int`, `kind Text` (`base`,`view`,`system`), `root_page Int` |
| `sys.Attributes` | `{rel_name, name}` | `rel_name`, `name`, `type_name Text`, `ordinal Int` (storage order, declaration order) |
| `sys.Keys` | `{rel_name, key_name}` | `rel_name`, `key_name`, `clustered Bool`, `position Int` (0 = the clustered key) |
| `sys.KeyAttrs` | `{rel_name, key_name, position}` | `attr_name Text` |
| `sys.Indexes` | `{name}` | `name`, `index_id Int`, `rel_name`, `root_page Int`, `unique Bool`, `clustered Bool` |
| `sys.IndexAttrs` | `{index_name, position}` | `attr_name Text` |
| `sys.Constraints` | `{name}` | `name`, `constraint_id Int`, `bound Bytes`, `src Text` |
| `sys.Views` | `{name}` | `name`, `bound Bytes`, `src Text` |

`bound` is the versioned logical codec in [Bound blob](#bound-blob). Version byte 1. Not `bincode` and not Rust's `Debug`. Enforcement uses relation ids and attribute ordinals, never attribute-name strings. `src` is the canonical printer output for `EXPLAIN` and dump, regenerated whenever the bound form is written. Original whitespace is not preserved. A change to the codec's tags before 0.2 bumps the version byte; a blob with a different byte is `Error::UnsupportedVersion`, not a best-effort decode.

`sys.Meta` is virtual, one tuple, read-only in the algebra: `page_size`, `page_count`, `schema_version`, `user_version`, `format_version`, `sync_mode`. `SET USER_VERSION n` is a DDL statement that dirties page 0. It exists so application migrations have a monotonic integer without a side channel. `page_count` is not a stored catalog tuple updated by hand; the virtual relation reads the header.

Built-in scalar types `Bool`, `Int`, `Text`, `Bytes` are rows inserted at create. `Dec(p, s)` is interned as a row named `Dec(p,s)` the first time DDL mentions it. A monomorphic sum is one `sys.ScalarTypes` row with `rep = union` and `arity = 0`, plus one `sys.Variants` row per constructor and one `sys.VariantFields` row per field. A generic sum is a template row with `arity` from 1 to 4, `sys.TypeParams` rows, and variant rows whose `field_kind` may be `param`. An instantiation such as `Option<Int>` is a further `sys.ScalarTypes` row, `arity = 0`, `template = Option`, with `sys.TypeArgs` and with variant rows already substituted (`field_kind = type`). Built-in type ids are reserved below 100. The `Option` template is type id 10. Its instantiations allocate from `next_type_id` and are never recycled, same as relation, index, and constraint ids. Variant ordinals are the declaration index inside that template and are copied onto each instantiation. They are not recycled either: v1 has no `ALTER TYPE` that drops one variant. Recycling would let a stale bound blob in a catalog constraint silently change meaning.

`CatalogCache` is an in-memory structure rebuilt from these relations when `schema_version` changes (DDL commit). Name lookup does not scan on every attribute reference during execution; the bound plan already holds ordinals. The cache is not durable state.

User `INSERT` into `sys.*` is a binder error. DDL statements are the only writers. They run inside the same overlay and the same commit as any other statement, and they bump `schema_version`.

Drop rules:

- `DROP RELATION` drops a base relation's indexes and frees its pages in the same statement. It fails if a view or a database constraint still references the relation. No `CASCADE`. `DROP RELATION` on a name whose `sys.Relations.kind` is `view` is a type error; the spelling is `DROP VIEW`.
- `DROP VIEW` removes the `sys.Relations` row and the `sys.Views` row in the same statement. Creating a view writes both rows in the same statement. The two rows are not optional alternatives.
- `DROP TYPE` takes an identifier, not a type application. `DROP TYPE Option<Int>` does not parse. `DROP TYPE` fails if any attribute, another type's variant field, a type constraint, or a view mentions the type. It also fails for a built-in, including the `Option` template. Dropping a generic fails while any instantiation is still mentioned; unmentioned instantiation rows of that template are deleted in the same statement. Dropping a sum deletes its `sys.Variants`, `sys.VariantFields`, `sys.TypeParams`, and `sys.TypeArgs` rows in the same statement. A field that names the type being dropped is not a foreign mention. The type's own rows go together.
- `DROP CONSTRAINT` and `DROP INDEX` remove that object only. The clustered index cannot be dropped without dropping the relation; it is the storage of the relation, not an optional accessory.
- `RENAME RELATION a TO b` changes `sys.Relations.name` and attribute rows' `rel_name`. Bound blobs store `rel_id`, so they stay valid. The printer regenerates `src` on the next dump from ids plus current names.

The qualifier `sys` is reserved. User DDL cannot create, rename to, or drop a name whose qualifier is `sys`. `RELATION sys.Foo` is a binder error, not a row that `Var` resolution could confuse with the catalog.

Views are read-only. Assignment targets must be base relations. A view is inlined at bind time up to depth 16. A cycle is an error. v1 does not support view update. Key names are not written by the user. The `i`th `KEY` in declaration order is stored as `key_i` (`key_0` is the clustered key). That string is `sys.Keys.key_name`.

There is no `ADD COLUMN`. Adding an attribute is:

```
RELATION S2 { sno Sno, sname Text, status Int, city Text, region Text } { KEY { sno } };
S2 := S EXTEND { region := "" };
DROP RELATION S;
RENAME RELATION S2 TO S;
```

`EXTEND` is postfix only. That script is several statements. Constraints that mention `S` must be dropped first and recreated after, which is verbose and is the cost of refusing `NULL`-default `ALTER TABLE`. A single multiple-assignment cannot drop and rename; those are DDL statements with their own statement boundaries. `Database::execute_script` runs the whole script in one transaction: any error rolls all of it back, success commits once. That is the transactional DDL helper. It is not an open question.

### Type system and missing information

Scalar reps in v1: `Bool`, `Int` (`i64`), `Text` (UTF-8), `Bytes`, `Dec(p, s)` (`i128` minor units, `1 <= p <= 38`, `0 <= s <= p`, magnitude must be `< 10^p`).

Nominal types:

```
TYPE Sno POSSREP { TEXT } CONSTRAINT value <> "";
TYPE Qty POSSREP { INT } CONSTRAINT value >= 0;
TYPE Money POSSREP { DEC(18, 4) };
```

The constraint's free variable is `value`. For a possrep, `value` has the representation type and the check runs at the selector and at `CAST`. For a sum, `value` has the sum type and the check runs at the constructor. Either predicate is tuple-local: no relation names, no subqueries. Immutable after the type is created. Changing a constraint means a new type and an explicit cast or reconstruction. This keeps on-disk values from changing legality underneath a file.

`THE(expr)` yields the representation. `CAST(x AS T)` runs the selector when `T` is nominal, and is exact between `Int` and `Dec`: fractional `Dec` to `Int` errors; it does not round. No implicit casts anywhere, including literals: `status >= 20` typechecks only if `status` is `Int`. `status >= Qty(20)` is a type error, not a coercion.

Headings are sets of `(name, type)` pairs. `Heading` equality sorts by name and ignores ordinals. Two attributes in one heading may not share a name. Ordinals are still part of the implementation: tuple slots, bound attribute references, memcomparable tuple keys, and display all use them. They are defined inductively in [Derived ordinals](#derived-ordinals), not left as "declaration order" after a join. Relation types, tuple types, and sum types are legal attribute types:

```
RELATION SPG {
  sno Sno,
  parts RELATION { pno Pno, qty Qty }
} { KEY { sno } };
```

Persisted RVAs and TVAs are stored inline in the tuple image under the size and depth caps. They are not side tables. Consequences, accepted: a large RVA makes a large tuple, and overflow pages hold the rest of that same 64 KiB tuple budget. There is no second 32 KiB attribute cap. No index reaches inside the RVA. `GROUP` / `UNGROUP` / `WRAP` / `UNWRAP` are the algebraic interface. If a value does not fit, the statement returns `Error::TupleTooLarge` and does not truncate.

Missing information, the sanctioned patterns:

1. **Decomposition.** Optional `discount` is relation `SD { sno, discount }` with `KEY { sno }` and `(SD { sno }) SUBSET_OF (S { sno })`, not a nullable column on `S`. This remains the relational default when many queries should not mention the missing fact.
2. **A real domain value.** A user type whose representation includes a code the user defines, with total equality. The engine does not ship a special unknown.
3. **An RVA.** "The set of phone numbers" is a relation-valued attribute, possibly empty, which is a value, not a null.
4. **A sum.** A closed set of shapes is a `UNION` type, matched with `CASE`. The built-in `Option<T>` is that form for "payload or empty": `Option<Int>::None` is a value, and it does not propagate. Queries that care about the payload name the variant. See [Algebraic types and pattern matching](#algebraic-types-and-pattern-matching).

Rejected pattern: outer join. The relational replacement for "suppliers with their parts, including suppliers with no parts" is:

```
(S NOT MATCHING SP) EXTEND { parts := RELATION { pno Pno, qty Qty } { } }
UNION
(SP GROUP { pno, qty } AS parts)
```

when headings are aligned, or a query that keeps the unmatched suppliers via `NOT MATCHING` and unions an explicit extension. It is longer than `LEFT JOIN` and it does not manufacture nulls. That is the point.

`TABLE_DEE` is the relation with heading `{}` and one tuple (the empty tuple). `TABLE_DUM` is the relation with heading `{}` and no tuples. `r JOIN TABLE_DEE = r`. `r JOIN TABLE_DUM` is the empty relation with `r`'s heading. Projecting every attribute away yields `TABLE_DEE` when the input is non-empty and `TABLE_DUM` when it is empty. These identities are interpreter tests, not folklore.

### Algebraic types and pattern matching

Three type forms, and no fourth:

| Form | What it is | Spelling |
| --- | --- | --- |
| Anonymous product | A heading of named fields. Already in the language. | `TUPLE { city Text, status Int }` |
| Nominal product of one component | A possrep. `THE` projects that component. Not a sum. | `TYPE Sno POSSREP { TEXT }` |
| Nominal sum | A closed set of constructors. Zero to four type parameters. No `THE`. | `TYPE Shape UNION { ... }`, `TYPE Option<T> UNION { ... }` |

Anonymous structural unions are not a type. Two sums are equal only when they are the same nominal type. Inheritance, multiple possreps, and a multi-component possrep stay out of v1.

```
TYPE Shape UNION {
  Circle { radius Int },
  Rect { w Int, h Int },
  Point
};

TYPE Expr UNION {
  Lit { n Int },
  Add { left Expr, right Expr }
} CONSTRAINT CASE value
  WHEN Expr::Lit { n } THEN n >= 0
  WHEN Expr::Add { left _, right _ } THEN TRUE
END;
```

A `UNION` has at least one variant. Variant names are unique inside the type and are not a global namespace, so two types may both have a variant named `Point`. Field names are unique inside a variant. A field's type may be the sum being declared. It may also be any type that already exists, including a possrep, a tuple, a relation, or another sum. It may not name a sum that is declared later. Mutual recursion (`A`'s field mentions `B` and `B`'s field mentions `A`) is `Error::Type` at the second `TYPE`. There is no `ALTER TYPE`. Adding a variant means a new type and an explicit reconstruction.

**Generic sums.** A template names one to four parameters. A possrep cannot take parameters. The catalog creates `Option` at bootstrap; a user may declare further generics. A generic template has no `CONSTRAINT`. The clause parses and bind returns `Error::Type`. `T` has no operators, so a predicate on the template would not be able to inspect a payload. A monomorphic sum may still have a constraint.

```
TYPE Option<T> UNION {
  None,
  Some { value T }
};

TYPE Either<L, R> UNION {
  Left { value L },
  Right { value R }
};

TYPE Tree<T> UNION {
  Leaf { value T },
  Node { left Tree<T>, right Tree<T> }
};

TYPE Labeled<T> UNION {
  Item { value Option<T> }
};
```

`Option` above is the built-in, shown in full so the spelling is the spelling users write for their own generics. Declaring `TYPE Option` again is `Error::Type`.

Inside a template, a field type that is exactly a parameter name means that parameter, and the parameter hides a type of the same name. Any other application must already exist. The only legal application of the type being defined is to its own parameters, in order: `Tree<T>` may appear inside `Tree`, and `Tree<Int>` or `Tree<Option<T>>` may not. That rule is what keeps interning finite. `Labeled<T>` may mention `Option<T>` because `Option` is an earlier template. Mutual recursion stays `Error::Type`.

A use site names the arguments. `Option<Int>` and `Option<Text>` are different nominal types. They do not compare, and a join that shares a name between them is a type error, the same as `Sno` against `Pno`. The first mention interns a row whose canonical name has no spaces: `Option<Int>`, `Either<Int,Text>`, `Tree<Option<Int>>`, `Labeled<Int>` (which also interns `Option<Int>` if it is not already there). The instantiation gets its own `type_id` from `next_type_id`, copies the template's variants, and substitutes field types. The value codec stores that instantiation id, not the template id. A later mention of the same spelling finds the row. Instantiation depth greater than 8 is `Error::Limits(Depth)`. More than four parameters, the wrong number of arguments, or arguments on a monomorphic type is `Error::Type`. An empty `<>` does not parse.

The template is not a value type. `Option::None` is `Error::Type`. The constructor carries the instantiation:

```
Option<Int>::None
Option<Int>::Some { value 1 }
Option<Option<Int>>::Some { value Option<Int>::None }
```

There is no inference from a field. `None` has no field to infer from, and v1 does not guess.

Constructors are `Type::Variant` or `Type<Args>::Variant`, never a bare name. A bare name in scalar position stays an attribute reference, so a unit variant cannot hide an attribute.

```
Circle { radius 3 }                 -- parse error
Shape::Circle { radius 3 }          -- the value
Shape::Point                        -- unit variant; not Shape::Point { }
```

Every field of the variant is required. Names decide which field is which, so source order may differ from declaration order. The stored order is declaration order. A missing, extra, or repeated field is `Error::Type`. The type constraint, if present, runs on the constructed value. Its free variable is `value` of the sum type. The predicate is tuple-local: no relation names and no correlated subquery. Failure is `Error::Constraint` of kind `Type`, and the value is not stored. `THE` on a sum is `Error::Type`. `CAST` does not invent a conversion between a sum and its payload.

**Patterns.** `CASE` is a scalar. It matches a sum or a tuple, and nothing else. Matching a possrep is `Error::Type`; use `THE`.

```
CASE shape
  WHEN Shape::Circle { radius r } THEN r
  WHEN Shape::Rect { w, h } THEN w * h
  WHEN Shape::Point THEN 0
END
```

Pattern spelling:

- `Type::Variant` matches that unit or payload variant. On a generic scrutinee the type arguments may be omitted, and the pattern then uses the scrutinee's instantiation: `WHEN Option::Some { value v }` against an `Option<Int>` binds `v` as `Int`. Arguments that are present must equal that instantiation. This is not inference of a new type. A constructor still requires its arguments, because a constructor has no scrutinee.
- `{ radius r }` binds field `radius` to the name `r`. `{ radius }` binds it to the name `radius`. `{ radius _ }` ignores it. A field that is not listed is ignored. An unknown field, or the same field twice, is `Error::Type`.
- A nested pattern stands where a binder would: `Expr::Add { left Expr::Lit { n }, right _ }`. The nested pattern's type must be the field's type.
- `TUPLE { city c, status _ }` matches a tuple. Listed names must exist on its heading. Unlisted fields are ignored.
- `_` matches any value of the scrutinee type and binds nothing. The lexer treats `_` as the wildcard, not as an identifier. An attribute or a binder named `_` is a parse error.
- `WHEN pattern IF bool THEN scalar` is a guard. Binders of that pattern are in scope in the guard and in the arm body. They are not in scope in later arms or outside the `CASE`. A binder that collides with an attribute already in scope is `Error::Type`.

Arms are tried in order. The first arm whose pattern matches and whose guard is true, or that has no guard, supplies the result. Every arm's result has the same bound type, with no implicit cast. That common type is the type of the `CASE`. A `CASE` in boolean position (`CONSTRAINT`, `WHERE`, a guard) has `bool_expr` arms, and the result type is `Bool`. A `CASE` in scalar position has scalar arms. One `CASE` does not mix the two. The `Expr` constraint above is the boolean form: `n >= 0` is a comparison, and `TRUE` is a boolean atom.

Exhaustiveness is a bind check, not a runtime null:

- A guard-free arm covers the variant or the tuple shape it names.
- A guard does not cover. A later guard-free arm for the same variant is the fallback for the values the guard rejected.
- A second guard-free arm for a variant that an earlier guard-free arm already covers is unreachable and is `Error::Type`.
- `WHEN _` covers whatever remains. It has no guard. It is last. An arm after it is `Error::Type`.
- If any variant of the sum lacks a guard-free arm, the `CASE` must end in `WHEN _`. A tuple `CASE` must contain one guard-free `TUPLE` arm or a final `_`. Otherwise bind returns `Error::Type`.
- A bound plan that still falls off the end of the arms is `Error::Internal`. That path is a bug in the checker. Tests build one unbound tree to show the interpreter returns `Error::Internal` rather than a value.

`shape IS Shape::Circle` is a boolean. It tests the variant and binds nothing. It is how a `WHERE` clause selects a variant without opening a scope. Payload fields are read with `CASE`, not with `IS`. `discount IS Option::None` omits the arguments the same way a pattern does, and only when `discount` is already some `Option<…>`. `discount IS Option<Text>::None` is `Error::Type` when `discount` is `Option<Int>`.

**Order, keys, and indexes.** `<` on two values of the same instantiation compares the declaration index of the variant, then fields in declaration order using each field type's order. In the `Shape` example the indexes are `Circle` 0, `Rect` 1, `Point` 2, so `Shape::Circle { radius 1 } < Shape::Rect { w 1, h 1 } < Shape::Point`. On `Option<Int>`, `None` is ordinal 0 and `Some` is ordinal 1, so `Option<Int>::None < Option<Int>::Some { value 0 }`. The index is not alphabetical. `Option<Int>` and `Option<Text>` do not compare. A sum may be a key attribute. The clustered key stores the memcomparable encoding of the whole value, under the instantiation's `type_id`, which is not part of the key bytes. v1 does not turn `IS Option::None` into an index bound. That predicate is a `Filter` above the scan. Equality of a fully constructed value (`discount = Option<Int>::Some { value 10 }`) is an ordinary point lookup when `discount` is a key prefix.

**Nesting.** A sum field counts toward the same nesting cap as a tuple or a relation. Depth 5 is `Error::Limits(Depth)`. A recursive `Expr` four levels deep is legal. The fifth constructor is not stored and is not returned as a truncated value.

**What matching does not do.** It does not add attributes to a relation heading. The relational way to keep a payload is `EXTEND` of a `CASE`. It does not define join. Two sums join only when the attribute names and the nominal types are equal, as any other shared attribute does. It does not short-circuit a failing constructor in another arm: arms that are not selected are not evaluated, including their guards. A selected arm that divides by zero is still `Error::Arithmetic`. The rewriter must not drop a `CASE` arm that can still be selected, and it must not reorder arms.

### Constraints and indexes

Checked points:

| When | What |
| --- | --- |
| Selector / `CAST` | Type constraint. Failure is `Error::Constraint` kind `Type`. The value is never stored. |
| Building an index entry during statement apply | Candidate keys and unique indexes. Failure includes up to 16 offending tuples. |
| After every target of the multiple assignment is installed, before the statement is successful | Inclusion dependencies, evaluated against the post-statement pool. v1 does not skip an inclusion. A false inclusion restores `stmt_undo`, and the statement is not successful. Candidate keys were already checked while applying. A general boolean database constraint is not evaluated. |
| `CHECK DATABASE` and `rels check` | Rows for structural faults, `sequential inclusion`, and `low fanout`. Not a general boolean recheck. |

A general boolean database constraint is a boolean expression: comparisons, `AND` / `OR` / `NOT`, `EXISTS` of an uncorrelated relation expression, and relation comparisons `=`, `<>`, `SUBSET_OF`, `SUBSET`, `SUPERSET_OF`, `SUPERSET`. The grammar still accepts that expression. The version-1 bound-blob codec can still represent it, so a later release can evaluate one without a format break. v1 does not evaluate it. DDL stores the blob and the canonical source. A successful statement is not proof that an arbitrary `CONSTRAINT` holds. That cut is explicit, and format-stable 0.2 may freeze without the evaluator. The evaluator is a post-0.2 follow-up, not a v1 PR. What v1 checks at statement end, besides keys and type constraints, is an inclusion dependency of the shape below. If that inclusion is false, the statement overlay is discarded by restoring `stmt_undo`.

Both sides of `SUBSET_OF` (and of every other `RelCmp`) must already have equal headings. `(SP { sno }) SUBSET_OF (S { sno })` does. `(R { a, b }) SUBSET_OF (S { c, d })` is a type error; the constraint text renames first, `(R RENAME { a AS c, b AS d } { c, d }) SUBSET_OF (S { c, d })`. The checker pattern-matches that shape and probes on the shared names. Insert into the subset relation probes the superset for each new tuple's shared attributes. Delete from the superset probes the subset for each removed tuple's shared attributes. The probe uses an index only when those names are a leading prefix of that index, in index order. Otherwise it scans, and `CHECK DATABASE` returns a row `kind = "sequential inclusion"`, `detail` naming the constraint. That row is the only signal. The library does not warn. v1 does not auto-create the index. The probe is an implementation of the same predicate, not a second predicate that can drift from it. A later skip optimization, if it is ever added, must be exactly "the bound predicate's set of relation ids is disjoint from the ids written by the statement", and an unknown set means check. v1 does not implement the skip.

Candidate-key violations on a full `R := expr` replacement are detected while building the replacement tree, before the root page id swaps. If the build fails, the new tree's pages are freed in the overlay and the old root remains.

Offenders: at most 16 tuples, as a `RelationValue` on the error. The cap keeps a bad load from turning the error into a second database.

Indexes:

- Creating a base relation creates the clustered unique index on the first `KEY` and records it in `sys.Indexes` with `clustered = true`.
- Further `KEY` declarations create unique secondary indexes.
- `INDEX name ON rel { attrs };` creates a non-unique secondary index. It is a physical access path, not a constraint, and not extra information under the Information Principle. Dropping it changes performance only.
- Every public write path maintains every index on the relation. There is no user-visible "disable indexes". A test-only raw page API must not be public, or it would bypass this.

`CHECK DATABASE` is a statement that returns a relation `{ kind Text, detail Text }` and is empty when the database is well. It reports structural faults, sequential inclusion, and low fanout. Those rows are not warnings. It does not evaluate a general boolean database constraint. It is allowed inside a read-only open that has no leftover WAL. It does not repair anything.

### Query language

Rel is concrete enough to parse in one recursive-descent module. The grammar in this section is normative. Examples elsewhere in the document are written in this grammar; they do not cite Tutorial D syntax. Keywords are case-insensitive. Identifiers are case-sensitive and match `[A-Za-z_][A-Za-z0-9_]*`, except the single character `_`, which is the pattern wildcard and not a name. A keyword used as an identifier is written in backticks. In relation position, `sys "." ident` is the only qualified name, and `sys` is reserved. In scalar position, `ident "." ident` is a qualified attribute. Comments are `--` to end of line and non-nested `/* */`. Text literals use double quotes (`"London"`), with `\"` and `\\` as escapes. Hex bytes use `X'DEAD'`. Integer literals are unsigned `i64` digits; a negative number is unary minus, not a signed literal token. There is no `Dec` literal and no `Literal::Dec`. A decimal is `CAST(199 AS DEC(18, 4))` or a nominal selector. Semicolons terminate statements. v1 accepts no Unicode operator aliases. The relation operators are the ASCII words below, and the printer emits those words.

`NOT` binds tighter than `AND`, which binds tighter than `OR`. Comparisons and relation comparisons are non-associative. Unary minus binds tighter than `*` and `/`, which bind tighter than `+` and `-`, which bind tighter than `||`. `a || b + c` is `a || (b + c)`.

```
script        := statement*
statement     := type_def | rel_def | view_def | index_def | constraint_def
               | drop | rename | set_user | writes | check | explain
               ";"

type_def      := possrep_type | union_type
possrep_type  := "TYPE" ident possrep_def [ "CONSTRAINT" bool_expr ]
union_type    := "TYPE" ident [ type_params ] union_def
possrep_def   := "POSSREP" "{" rep "}"
union_def     := "UNION" "{" variant ("," variant)* "}" [ "CONSTRAINT" bool_expr ]
type_params   := "<" ident ("," ident)* ">"
type_args     := "<" type_ref ("," type_ref)* ">"
variant       := ident [ "{" field ("," field)* "}" ]
field         := ident type_ref
rep           := "BOOL" | "INT" | "TEXT" | "BYTES" | "DEC" "(" int "," int ")"
rel_def       := "RELATION" name "{" attr ("," attr)* "}" "{" key ("," key)* "}"
attr          := ident type_ref
key           := "KEY" "{" ident ("," ident)* "}"
type_ref      := ident [ type_args ] | "sys" "." ident | "DEC" "(" int "," int ")"
               | "RELATION" "{" attr ("," attr)* "}"
               | "TUPLE" "{" attr ("," attr)* "}"
name          := ident | "sys" "." ident
view_def      := "VIEW" name "AS" rel_expr
index_def     := "INDEX" ident "ON" name "{" ident ("," ident)* "}"
constraint_def := "CONSTRAINT" ident bool_expr
drop          := "DROP" ("RELATION" | "VIEW" | "INDEX" | "CONSTRAINT" | "TYPE") name
rename        := "RENAME" "RELATION" name "TO" name
set_user      := "SET" "USER_VERSION" int
check         := "CHECK" "DATABASE"
explain       := "EXPLAIN" (type_def | rel_def | view_def | index_def | constraint_def
               | drop | rename | set_user | writes | check)

writes        := write ("," write)*
write         := assign | insert | delete | update
assign        := name ":=" rel_expr
insert        := "INSERT" name rel_expr
delete        := "DELETE" name [ "WHERE" bool_expr ]
update        := "UPDATE" name [ "WHERE" bool_expr ]
               "(" ident ":=" scalar ("," ident ":=" scalar)* ")"

rel_expr      := with | union_expr
with          := "WITH" ident ":=" rel_expr ":" rel_expr
union_expr    := minus_expr ( ("UNION" | "INTERSECT" | "MINUS") minus_expr )*
minus_expr    := join_expr
join_expr     := postfix ( ("JOIN" | "TIMES" | "MATCHING" | "NOT" "MATCHING") postfix )*
postfix       := head postfix_tail*
head          := summarize | primary
summarize     := "SUMMARIZE" primary postfix_tail*
                 [ "BY" "{" attr_list "}" ] ":" "{" agg ("," agg)* "}"
postfix_tail  := "WHERE" bool_expr
               | "{" attr_list "}"
               | "{" "ALL" "BUT" attr_list "}"
               | "RENAME" "{" ident "AS" ident ("," ident "AS" ident)* "}"
               | "EXTEND" "{" extend_item ("," extend_item)* "}"
               | "GROUP" "{" attr_list "}" "AS" ident
               | "UNGROUP" ident
               | "WRAP" "{" attr_list "}" "AS" ident
               | "UNWRAP" ident
primary       := name | "TABLE_DEE" | "TABLE_DUM"
               | "RELATION" heading "{" [ tuple ("," tuple)* ] "}"
               | "RELATION" "{" tuple ("," tuple)* "}"
               | "(" rel_expr ")"
heading       := "{" attr ("," attr)* "}"
tuple         := "TUPLE" "{" ident scalar ("," ident scalar)* "}"
extend_item   := ident ":=" scalar
agg           := ident ":=" ( "COUNT" "(" ")" | ("SUM"|"MIN"|"MAX"|"AND"|"OR") "(" scalar ")" )
attr_list     := ident ("," ident)*

bool_expr     := or_expr
or_expr       := and_expr ( "OR" and_expr )*
and_expr      := not_expr ( "AND" not_expr )*
not_expr      := "NOT" not_expr
               | "(" bool_expr ")"
               | "EXISTS" "(" rel_expr ")"
               | "TRUE" | "FALSE"
               | is_expr
               | bool_case
               | rel_cmp
               | comparison
bool_case     := "CASE" scalar bool_arm (bool_arm)* "END"
bool_arm      := "WHEN" pat [ "IF" bool_expr ] "THEN" bool_expr
is_expr       := scalar "IS" ident [ type_args ] "::" ident
comparison    := scalar cmp_op scalar
cmp_op        := "=" | "<>" | "<" | "<=" | ">" | ">="
rel_cmp       := rel_expr rel_cmp_op rel_expr
rel_cmp_op    := "EQ" | "NE" | "SUBSET_OF" | "SUBSET" | "SUPERSET_OF" | "SUPERSET"
               | "=" | "<>"   /* rule 4 only: left operand already consumed a relation token */

scalar        := if_expr
if_expr       := "IF" bool_expr "THEN" scalar "ELSE" scalar "END" | concat
concat        := sum ( "||" sum )*
sum           := product ( ("+" | "-") product )*
product       := unary ( ("*" | "/") unary )*
unary         := "-" unary | scalar_primary
scalar_primary := attr_ref | literal | name "(" scalar ")" | "THE" "(" scalar ")"
               | "CAST" "(" scalar "AS" type_ref ")" | "(" scalar ")"
               | param
               | construct | case_expr
construct     := ident [ type_args ] "::" ident [ "{" field_init ("," field_init)* "}" ]
field_init    := ident scalar
case_expr     := "CASE" scalar case_arm (case_arm)* "END"
case_arm      := "WHEN" pat [ "IF" bool_expr ] "THEN" scalar
pat           := "_"
               | ident
               | ident [ type_args ] "::" ident [ "{" field_pat ("," field_pat)* "}" ]
               | "TUPLE" "{" field_pat ("," field_pat)* "}"
field_pat     := ident [ pat ]
attr_ref      := ident | ident "." ident
literal       := "TRUE" | "FALSE" | int | text | bytes
param         := "$" pos_int | ":" ident
pos_int       := a non-zero decimal integer
```

An omitted pattern after a field name binds that field to its own name. `{ radius r }` binds it to `r`. `{ radius _ }` ignores it. The printer emits the short form when the binder's name equals the field name.

`RELATION { TUPLE { ... }, ... }` infers the heading from the tuples and requires at least one tuple. `RELATION { pno Pno, qty Qty } { }` is the explicit-heading form and may contain zero tuples. That is the empty RVA in the outer-join replacement below. An inferred empty literal is a parse error, because the heading would be unknown.

`postfix` is not left-recursive. The parser reads a `head` and then loops on `postfix_tail`. A recursive-descent function does not call itself before consuming a token.

Boolean atoms are decided with tokens alone, before any catalog lookup. Do not implement `not_expr` as ordered choice of `rel_cmp` then `comparison`. That first alternative would bind `status = city` as relation equality. Rules 1–4 are the parser:

1. `EQ`, `NE`, `SUBSET_OF`, `SUBSET`, `SUPERSET_OF`, and `SUPERSET` are only `rel_cmp`. `EQ` and `NE` are keywords. Relation equality of two stored names is `S EQ SP`. The printer emits `EQ` and `NE` for `RelCmpOp::Eq` and `RelCmpOp::Ne`.
2. `<`, `<=`, `>`, and `>=` are only scalar `comparison`. A bare name in scalar position is an attribute reference.
3. `=` and `<>` are scalar `comparison` when the left operand is a scalar form: a bare name, `ident.ident`, a literal, a parameter, `IF`, `CASE`, a constructor (`ident "::" ident`), `CAST`, a selector, `THE`, a parenthesized scalar, or an arithmetic expression. Two bare names are attributes. `status = city` is `BoolExpr::Cmp` of two `Attr`s. `CONSTRAINT c S = SP` is that same shape and is a bind error unless `S` and `SP` are attributes in scope. It is not relation equality. `(S) = (SP)` is the same scalar rule. `shape IS Shape::Circle` is `BoolExpr::Is`, not a comparison. `IS` is a keyword. After a scalar, the token `IS` selects `is_expr` before `comparison`.
4. `=` and `<>` are `rel_cmp` only when the left operand has already consumed a relation-only token (`TABLE_DEE`, `TABLE_DUM`, `RELATION`, `WITH`, `SUMMARIZE`, `JOIN`, `TIMES`, `MATCHING`, `UNION`, `MINUS`, `INTERSECT`, `WHERE`, `{`, `RENAME`, `EXTEND`, `GROUP`, `UNGROUP`, `WRAP`, `UNWRAP`). `(S WHERE city = "London") = (S WHERE city = "Paris")` is relation equality. The printer still emits `EQ` for that node, and `parse(print(ast))` compares trees, so the spelling change is not a second AST.
5. A pattern `ident` followed by `::`, or by `<` … `>` `::`, is a variant pattern. The same `ident` not followed by `::` is a binder. One token of lookahead is enough after the type-argument list is scanned. The parser does not consult the catalog to decide.
6. `CASE` in scalar position (`EXTEND`, a constructor field, the arm of `IF`) has scalar arm bodies. `CASE` in boolean position (`WHERE`, `CONSTRAINT`, a guard, `AND` / `OR` / `NOT`) has `bool_expr` arm bodies. The nonterminal that parsed `CASE` decides. `THEN` does not guess. `TRUE` and `FALSE` are boolean atoms as well as scalar literals.
7. In scalar position, `ident` followed by `<` is a generic constructor only when a type-argument list closes with `>` and the next token is `::`. Otherwise the `ident` is an attribute and `<` is a comparison. `status < 10` and `status < city` have no closing `>` before a `::`, so they stay comparisons. `Option<Int>::None` and `Option<Option<Int>>::Some { value Option<Int>::None }` are constructors. Nested `>` brackets are counted. The scan does not use the catalog. In `type_ref` position `<` always opens type arguments. A `CONSTRAINT` clause on a generic template parses and is `Error::Type` at bind.

PR 20 fixtures are `status = city`, `S EQ SP`, and `(S WHERE city = "London") = (S WHERE city = "Paris")`.

The parser builds `ScalarExpr::Attr { qualifier, name }` for both `status` (`qualifier = None`) and `SP.sno` (`qualifier = Some(SP)`, `name = sno`). The binder returns `Error::Unsupported` for any qualified attribute, and for any relation expression under a boolean that captures a name from an outer tuple. `S WHERE EXISTS (SP WHERE SP.sno = sno)` is therefore in the AST, and the binder rejects it with the message that the relational spelling is `S MATCHING SP`. Uncorrelated `EXISTS` is a constant and constant-folds. `$1` is legal and `$0` is a parse error (`pos_int` has no zero). `:city` is parsed as `ParamNamed` and lowered to a position at bind.

`JOIN` is natural join: result heading is the union of the headings; shared names must have the same type (nominal identity, not "both are text-like"); shared names are the join attributes. Disjoint headings are legal and mean cartesian product. `TIMES` is cartesian product and is a **static error** if any name is shared, so a typo does not silently filter. `UNION`, `MINUS`, and `INTERSECT` require equal headings. `MATCHING` is semijoin and `NOT MATCHING` is antijoin: the left heading is preserved, and a left tuple survives when the join attributes match at least one right tuple, or none.

`EXTEND` adds names. The new names must not collide with the input or with each other. Right-hand sides are simultaneous: they do not see sibling extensions. Nest `EXTEND` for sequential computation. `RENAME` is simultaneous and total on the listed names. `{ a, b }` is projection. `{ ALL BUT a }` lowers to the complement at bind time. Projection of a non-key can shrink cardinality; that is set semantics, not a bug.

`SUMMARIZE sp BY { sno } : { n := COUNT(), total := SUM(qty) }` groups by the listed attributes. The result heading is the grouping attributes plus the aggregate names. Aggregates see the pre-summarize tuple. `COUNT()` takes no argument. Empty input with a non-empty `BY` yields an empty result. Empty `BY` (written `SUMMARIZE sp : { n := COUNT() }`) yields exactly one tuple; `COUNT` is 0; `SUM`, `MIN`, `MAX`, `AND`, and `OR` on that empty group error. `AND` of a non-empty group of booleans is boolean conjunction; its identity is not applied to a missing group.

`GROUP`, `UNGROUP`, `WRAP`, and `UNWRAP` have the headings below. They are not defined by reference to Tutorial D.

- `r GROUP { G } AS a` removes the attributes in `G` and appends one attribute `a` whose type is `RELATION` with `G`'s heading, in the ordinal order [Derived ordinals](#derived-ordinals) gives `G`. The grouping key is the attributes that remain. A non-empty grouping key yields one tuple per distinct key that occurs. An empty grouping key (every attribute was listed) yields one tuple even when `r` is empty; its RVA is `r`, which may be an empty relation.
- `r UNGROUP a` requires `a` to be relation-valued. It is a type error if any name in that nested heading already occurs in the outer heading. Each nested tuple is concatenated with the outer tuple, minus `a`. An empty RVA contributes no output tuple, so the outer tuple disappears.
- `r WRAP { W } AS a` removes `W` and appends `a` whose type is `TUPLE` with `W`'s heading.
- `r UNWRAP a` requires `a` to be tuple-valued and is a type error on the same name collision. The nested attributes are inserted at `a`'s ordinal.

Interpreter tests cover empty and non-empty grouping keys, `UNGROUP` of an empty RVA, and a colliding `UNWRAP`.

`WITH parts := SP WHERE qty > Qty(100) : S JOIN parts` is non-recursive let. The name is substituted in the body. If the name occurs more than once, the physical plan materializes the subplan once (`Materialize`). Recursive `WITH` is a parse error.

Assignment requires the expression heading to equal the target heading. A write statement is one or more arms — assignment, `INSERT`, `DELETE`, or `UPDATE` — separated by commas and terminated by one semicolon. That whole list is one statement (`Statement::Writes`), not several. Multiple assignment:

```
DELETE SP WHERE sno = Sno("S1"),
DELETE S  WHERE sno = Sno("S1");
```

Both right-hand sides see the old database. Neither target repeats. Constraints run after both deletes, so the inclusion dependency is not observed in a state where `S` has lost a key that `SP` still holds. That is the entire reason multiple assignment exists. Cascades are not provided as a substitute.

Sugar, lowered before rewrite:

A missing `WHERE` lowers to true. `DELETE S` is `DeltaDelete` with predicate true, which replaces `S` with the empty relation whose heading is the heading of `S`. Bare `UPDATE` applies the assignments to every tuple. Interpreter tests cover both.

```
INSERT S expr
  ≡ DeltaInsert
    error if expr contains two tuples with the same clustered key,
    or if any tuple's clustered key is already in S
    (equal full tuple or not)

S := S UNION expr
  ≡ DeltaUnion
    key absent            -> insert
    stored tuple equals t -> skip
    same key, other payload -> Error::Constraint { kind: Key }
    S := S UNION S is a no-op

S := S MINUS expr
  ≡ DeltaMinus
    delete a stored tuple only when it equals the subtracted tuple
    same key, different payload -> skip, the stored tuple stays
    S := S MINUS S is the empty relation with S's heading

DELETE S WHERE pred     ≡ DeltaDelete(pred)
DELETE S                 ≡ DeltaDelete(TRUE)
UPDATE S WHERE pred (...) ≡ DeltaUpdate(pred, sets)
UPDATE S (...)           ≡ DeltaUpdate(TRUE, sets)
```

`DeltaInsert` is not the plan for a hand-written `UNION`, and `DeltaMinus` is not "delete by key". `(expr MATCHING S)` is full-tuple semijoin when the headings are equal; it is not a key check, and the lowering does not use it. The phrase "the empty relation whose heading is the heading of S" is that value. `TABLE_DUM` is only the empty relation of the empty heading.

The logical expansion the interpreter also accepts for `UPDATE`, written with postfix `EXTEND`, is:

```
S := (S WHERE NOT (pred))
     UNION
     ( ( (S WHERE pred) EXTEND { status_new := status + 1 } )
       { ALL BUT status } RENAME { status_new AS status } )
```

The executor uses `DeltaUpdate` for that shape: non-key changes rewrite the payload; a key change is delete of the old full tuple plus insert of the new one, and the insert errors if the new key collides with a different remaining tuple. It does not call `DeltaInsert`.

Anything that is not one of those shapes is `Replace` (build a new tree, swap the root). `Replace` enforces uniqueness while it builds and does not error merely because a result tuple was already present. `S := S` is a no-op, not a key error. Root swap is the correct fallback for an arbitrary expression. Users who need bulk-load performance should batch `INSERT` inside one transaction.

### Scalar operators

No implicit casts. Nominal identity is part of the type. Overflow, division by zero, and inexact `Dec` division are `Error::Arithmetic`, not `Error::Limits`.

| Operator | Signature |
| --- | --- |
| `+` `-` `*` | `Int × Int → Int`, and `Dec × Dec → Dec` only when precision and scale are equal. Not concatenation. |
| unary `-` | `Int → Int` and `Dec → Dec`. `-i64::MIN` and the corresponding `Dec` overflow are `Error::Arithmetic`. |
| `/` | `Int × Int → Int`, truncating toward zero. `Dec × Dec → Dec` only when precision and scale match **and** the exact quotient fits the left operand's scale; otherwise `Error::Arithmetic`. |
| `\|\|` | `Concat`: `Text × Text → Text`. `+` is not this operator. The grammar production is `concat`. A concatenation that exceeds the tuple budget is `Error::TupleTooLarge`. It is not `Error::Arithmetic`. |
| comparisons | Both sides the same bound type, nominal types included. Result `Bool`. |
| `IF` | Both branches the same bound type. The condition is `Bool`. |
| `CASE` | Every arm the same bound type. The scrutinee is a sum or a tuple. Result is that arm type. A non-exhaustive `CASE` is `Error::Type` at bind. |
| `IS` | Scrutinee is a sum. `Type::Variant` names a constructor of that type. Result `Bool`. No binders. |
| `COUNT()` | `Int`, including 0 on an empty grand group. |
| `SUM` `MIN` `MAX` | Argument `Int` or `Dec`. Result is that same type. Error on an empty group. |
| `AND` `OR` | Argument `Bool`. Result `Bool`. Error on an empty group. |

### Parameters

`$1` is `params[0]`, `$2` is `params[1]`, and so on. `$0` does not parse. A named parameter `:city` is `ScalarExpr::ParamNamed` in the surface tree. Bind assigns it a position in first-appearance order, after the highest `$n`, and records the bound type. `Txn::execute` takes only `&[Value]` in that position order. Prepare fails if a parameter's type is ambiguous; the fix in the text is `CAST($1 AS Int)`. The same lowering is what `prepare` stores on `Prepared` next to the parameter type list used as part of the plan-cache key.

Worked fragment (suppliers and parts):

```
TYPE Sno POSSREP { TEXT } CONSTRAINT value <> "";
TYPE Pno POSSREP { TEXT } CONSTRAINT value <> "";
TYPE Qty POSSREP { INT } CONSTRAINT value > 0;

RELATION S {
  sno Sno, sname Text, status Int, city Text
} { KEY { sno } };

RELATION SP {
  sno Sno, pno Pno, qty Qty
} { KEY { sno, pno } };

CONSTRAINT fk_sp_s (SP { sno }) SUBSET_OF (S { sno });
INDEX sp_pno ON SP { pno };

INSERT S RELATION {
  TUPLE { sno Sno("S1"), sname "Smith", status 20, city "London" },
  TUPLE { sno Sno("S2"), sname "Jones", status 10, city "Paris" }
};

INSERT SP RELATION {
  TUPLE { sno Sno("S1"), pno Pno("P1"), qty Qty(300) },
  TUPLE { sno Sno("S2"), pno Pno("P1"), qty Qty(100) }
};

((S WHERE status >= 20) JOIN SP) { sno, city, qty }
```

The last expression's heading is `{ sno Sno, city Text, qty Qty }`. It is a set. Tuple order in the cursor is not part of the contract. The clustered index will often yield key order; tests compare sets, or sort on the client with `RelationValue::sorted`, which is **not** an algebraic operator. There is no `ORDER BY`. Presentation order is an API helper because order is not information in the model.

Parameters:

```
(S WHERE status >= $1 AND city = :city) { sno, sname }
```

The caller passes `&[Value]` in bind order. In this fragment `$1` is `params[0]` and `:city` is `params[1]`. There is no map argument. Prepare fails when a parameter type is not determined by an opposing attribute or a `CAST` ("ambiguous parameter"). Parameters are scalars only.

`EXPLAIN` of a statement returns a relation:

```
RELATION { step Int, kind Text, operator Text, detail Text, est_rows Int }
```

`step` is a preorder numbering. `kind` is `logical` or `physical`. The Rust API returns the same relation through the cursor. No private string-only explain path.

What Rel refuses, by design, that SQL users will look for: `NULL`, `LEFT JOIN`, `DISTINCT`, `LIMIT` (use fuel or a client-side take — `LIMIT` without `ORDER` is not meaningful on a set, and with `ORDER` it is not relational; both are rejected), `GROUP BY` as a clause on `SELECT`, correlated subqueries, `OFFSET`, implicit casts, and integer wraparound. Arithmetic overflow is an error. Division by zero is an error. Text comparison is byte order.

### Surface AST

The surface tree is what the printer round-trips. Names are `Ident(String)` after validation (non-empty, ≤ 64 bytes, no raw dots except the single sys qualifier). Headings stored on literals keep declaration order for display; equality of two headings sorts.

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub statements: Vec<Statement>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    TypeDef(TypeDef),
    RelationDef(RelationDef),
    ViewDef { name: Ident, query: RelExpr },
    IndexDef { name: Ident, rel: Ident, attrs: Vec<Ident> },
    ConstraintDef { name: Ident, pred: BoolExpr },
    Drop { kind: DropKind, name: Ident },
    RenameRelation { from: Ident, to: Ident },
    SetUserVersion(i64),
    CheckDatabase,
    Explain(Box<Statement>),
    /// One statement. Several arms are simultaneous (see multiple assignment).
    Writes(Vec<Write>),
    Expr(RelExpr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    Assign { target: Ident, expr: RelExpr },
    Insert { target: Ident, expr: RelExpr },
    Delete { target: Ident, pred: Option<BoolExpr> },
    Update {
        target: Ident,
        pred: Option<BoolExpr>,
        sets: Vec<(Ident, ScalarExpr)>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelExpr {
    Var(Ident),
    Dee,
    Dum,
    Literal { heading: Option<Heading>, tuples: Vec<TupleLit> },
    Let { name: Ident, value: Box<RelExpr>, body: Box<RelExpr> },
    Project { input: Box<RelExpr>, cols: ProjectList },
    Rename { input: Box<RelExpr>, map: Vec<(Ident, Ident)> },
    Restrict { input: Box<RelExpr>, pred: Box<BoolExpr> },
    Join(Box<RelExpr>, Box<RelExpr>),
    Times(Box<RelExpr>, Box<RelExpr>),
    Union(Box<RelExpr>, Box<RelExpr>),
    Minus(Box<RelExpr>, Box<RelExpr>),
    Intersect(Box<RelExpr>, Box<RelExpr>),
    Matching(Box<RelExpr>, Box<RelExpr>),
    NotMatching(Box<RelExpr>, Box<RelExpr>),
    Extend { input: Box<RelExpr>, items: Vec<(Ident, ScalarExpr)> },
    Summarize {
        input: Box<RelExpr>,
        by: Vec<Ident>,
        aggs: Vec<AggItem>,
    },
    Group { input: Box<RelExpr>, cols: Vec<Ident>, as_name: Ident },
    Ungroup { input: Box<RelExpr>, attr: Ident },
    Wrap { input: Box<RelExpr>, cols: Vec<Ident>, as_name: Ident },
    Unwrap { input: Box<RelExpr>, attr: Ident },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectList {
    Only(Vec<Ident>),
    AllBut(Vec<Ident>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoolExpr {
    Not(Box<BoolExpr>),
    And(Box<BoolExpr>, Box<BoolExpr>),
    Or(Box<BoolExpr>, Box<BoolExpr>),
    Cmp(ScalarExpr, CmpOp, ScalarExpr),
    RelCmp(Box<RelExpr>, RelCmpOp, Box<RelExpr>),
    Exists(Box<RelExpr>),
    /// `scrutinee IS Type::Variant`. No binders.
    Is { scrutinee: ScalarExpr, ty: Ident, variant: Ident },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScalarExpr {
    Attr { qualifier: Option<Ident>, name: Ident },
    Lit(Literal),
    ParamPos(u32),       // $1 -> ParamPos(0); $0 is not representable
    ParamNamed(Ident),   // lowered to ParamPos at bind
    Selector { ty: Ident, arg: Box<ScalarExpr> },
    The(Box<ScalarExpr>),
    Cast { expr: Box<ScalarExpr>, ty: TypeRef },
    Unary { op: UnaryOp, expr: Box<ScalarExpr> },
    Binary { op: BinOp, left: Box<ScalarExpr>, right: Box<ScalarExpr> },
    If {
        cond: Box<BoolExpr>,
        then_: Box<ScalarExpr>,
        else_: Box<ScalarExpr>,
    },
    Construct {
        ty: Ident,
        variant: Ident,
        fields: Vec<(Ident, ScalarExpr)>,
    },
    Case {
        scrutinee: Box<ScalarExpr>,
        arms: Vec<CaseArm>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseArm {
    pub pattern: Pattern,
    pub guard: Option<Box<BoolExpr>>,
    pub body: CaseBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaseBody {
    Scalar(Box<ScalarExpr>),
    Bool(Box<BoolExpr>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pattern {
    Wild,
    /// A name bound by this pattern. `{ radius }` is `Bind` of `radius`.
    Bind(Ident),
    Variant {
        ty: Ident,
        variant: Ident,
        fields: Vec<FieldPat>,
    },
    Tuple(Vec<FieldPat>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldPat {
    pub field: Ident,
    /// `None` is the source spelling that omits the pattern. Parse normalizes it to `Some(Bind(field))`.
    pub pat: Option<Box<Pattern>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeDef {
    Possrep {
        name: Ident,
        rep: TypeRef,
        constraint: Option<BoolExpr>,
    },
    Union {
        name: Ident,
        params: Vec<Ident>,
        variants: Vec<VariantDef>,
        constraint: Option<BoolExpr>,
    },
}

/// `Option<Int>` is `Named { name: "Option", args: [Named { name: "Int", args: vec![] }] }`.
/// A possrep or a monomorphic sum has empty `args`. `sys.Foo` is not applied.
pub enum TypeRef {
    Named { name: Ident, args: Vec<TypeRef> },
    Dec { precision: u8, scale: u8 },
    Relation(Heading),
    Tuple(Heading),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantDef {
    pub name: Ident,
    pub fields: Vec<(Ident, TypeRef)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AggFunc { Count, Sum, Min, Max, And, Or }
```

`CmpOp` is `Eq | Ne | Lt | Le | Gt | Ge`. `RelCmpOp` is `Eq | Ne | SubsetEq | Subset | SupersetEq | Superset`. `BinOp` is `Add | Sub | Mul | Div | Concat`. `Concat` is the `||` production. The builder constructor is `concat(left, right) -> ScalarExpr`, and one printer-roundtrip fixture is `sname || ", " || city`. `UnaryOp` is `Neg`. `Literal` is `Bool(bool) | Int(i64) | Text(String) | Bytes(Vec<u8>)`. There is no `Literal::Dec`. A decimal value is a `Cast` or a selector, and the value that reaches the executor is `Value::Dec { minor: i128, precision: u8, scale: u8 }`. A sum value is `Value::Sum { type_id: u32, variant_ord: u32, fields: Box<[Value]> }`. The Rust enum has no `None` arm. Rel's `Option<T>` is this sum under the instantiation's `type_id`, not `Option<Value>` in the leaf. `Value: Ord` orders it by `type_id`, then `variant_ord`, then `fields`.

The AST does not implement `Display` by deriving it. `ast::print` emits the canonical script. Tests assert `parse(&print(&ast)) == ast` on the corpus, ignoring statement-boundary trivia the printer normalizes (keyword case, `SUBSET_OF` spelling).

### Query builder

Two layers, both plain Rust, no macros required.

Unchecked, kind-safe, infallible structurally:

```rust
pub fn rel(name: &str) -> RelBuilder { /* RelExpr::Var */ }
pub fn dee() -> RelBuilder;
pub fn dum() -> RelBuilder;
pub fn relation(tuples: Vec<TupleBuilder>) -> RelBuilder;

impl RelBuilder {
    pub fn restrict(self, pred: BoolExpr) -> Self;
    pub fn join(self, rhs: RelBuilder) -> Self;
    pub fn times(self, rhs: RelBuilder) -> Self;
    pub fn matching(self, rhs: RelBuilder) -> Self;
    pub fn not_matching(self, rhs: RelBuilder) -> Self;
    pub fn union(self, rhs: RelBuilder) -> Self;
    pub fn minus(self, rhs: RelBuilder) -> Self;
    pub fn intersect(self, rhs: RelBuilder) -> Self;
    pub fn project<I: IntoIterator<Item = impl AsRef<str>>>(self, cols: I) -> Self;
    pub fn all_but<I: IntoIterator<Item = impl AsRef<str>>>(self, cols: I) -> Self;
    pub fn rename(self, from: &str, to: &str) -> Self;
    /// One EXTEND node with one item. Chain calls for sequential extend.
    pub fn extend(self, name: &str, expr: ScalarExpr) -> Self;
    /// One EXTEND node. Items are simultaneous and do not see each other.
    pub fn extend_all(self, items: &[(&str, ScalarExpr)]) -> Self;
    pub fn summarize(self, by: &[&str], aggs: Vec<AggItem>) -> Self;
    pub fn group(self, cols: &[&str], as_name: &str) -> Self;
    pub fn ungroup(self, attr: &str) -> Self;
    pub fn wrap(self, cols: &[&str], as_name: &str) -> Self;
    pub fn unwrap(self, attr: &str) -> Self;
    pub fn with(self, name: &str, body: RelBuilder) -> Self;
    pub fn finish(self) -> RelExpr;
}

pub fn assign(target: &str, expr: RelExpr) -> Statement;
pub fn insert(target: &str, expr: RelExpr) -> Statement;
pub fn delete(target: &str, pred: Option<BoolExpr>) -> Statement;
pub fn update(target: &str, pred: Option<BoolExpr>, sets: &[(&str, ScalarExpr)]) -> Statement;
pub fn writes(arms: Vec<Write>) -> Statement;
pub fn type_def(name: &str, rep: TypeRef, constraint: Option<BoolExpr>) -> Statement;
pub fn union_type(name: &str, params: &[&str], variants: &[VariantDef], constraint: Option<BoolExpr>) -> Statement;
pub fn type_app(name: &str, args: &[TypeRef]) -> TypeRef;
pub fn construct(ty: TypeRef, variant: &str, fields: &[(&str, ScalarExpr)]) -> ScalarExpr;
pub fn case_expr(scrutinee: ScalarExpr, arms: Vec<CaseArm>) -> ScalarExpr;
pub fn is_variant(scrutinee: ScalarExpr, ty: TypeRef, variant: &str) -> BoolExpr;
pub fn relation_def(name: &str, attrs: &[(&str, TypeRef)], keys: &[Vec<&str>]) -> Statement;

pub fn attr(name: &str) -> ScalarExpr;
pub fn lit_int(v: i64) -> ScalarExpr;
pub fn lit_text(v: &str) -> ScalarExpr;
pub fn param(i: u32) -> ScalarExpr;
pub fn concat(left: ScalarExpr, right: ScalarExpr) -> ScalarExpr;
impl ScalarExpr {
    pub fn ge(self, rhs: ScalarExpr) -> BoolExpr;
    pub fn eq(self, rhs: ScalarExpr) -> BoolExpr;
}
```

A caller cannot `.join` a `BoolExpr`. They also cannot format a fragment into the tree: there is no method that takes SQL text. `rel(name)` validates an identifier and returns a variable node, not a quoted string.

Checked, still not type-level names:

```rust
pub struct CheckedRel<'a> { /* expr + heading + &'a CatalogSnapshot */ }

impl CatalogSnapshot {
    pub fn rel(&self, name: &str) -> Result<CheckedRel<'_>>;
}

impl<'a> CheckedRel<'a> {
    pub fn restrict(self, pred: CheckedBool<'a>) -> Result<Self>;
    pub fn join(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn times(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn matching(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn not_matching(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn union(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn minus(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn intersect(self, rhs: CheckedRel<'a>) -> Result<Self>;
    pub fn project(self, cols: &[&str]) -> Result<Self>;
    pub fn all_but(self, cols: &[&str]) -> Result<Self>;
    pub fn rename(self, from: &str, to: &str) -> Result<Self>;
    pub fn extend(self, name: &str, expr: CheckedScalar<'a>) -> Result<Self>;
    pub fn extend_all(self, items: &[(&str, CheckedScalar<'a>)]) -> Result<Self>;
    pub fn summarize(self, by: &[&str], aggs: Vec<AggItem>) -> Result<Self>;
    pub fn group(self, cols: &[&str], as_name: &str) -> Result<Self>;
    pub fn ungroup(self, attr: &str) -> Result<Self>;
    pub fn wrap(self, cols: &[&str], as_name: &str) -> Result<Self>;
    pub fn unwrap(self, attr: &str) -> Result<Self>;
    pub fn with(self, name: &str, body: CheckedRel<'a>) -> Result<Self>;
    pub fn into_expr(self) -> RelExpr;
}
```

`project` fails if a name is absent. `join` fails if a shared name has two types. The `RelExpr` inside is identical to the unchecked builder's tree and to the parser's tree. `prepare` runs the same binder either way, so a checked tree is not a second IR; checking early is a UX choice.

The same query:

```
((S WHERE status >= 20) JOIN SP) { sno, qty }
```

```rust
let q: RelExpr = rel("S")
    .restrict(attr("status").ge(lit_int(20)))
    .join(rel("SP"))
    .project(["sno", "qty"])
    .finish();
```

Both are this tree, which a unit test asserts equal:

```rust
RelExpr::Project {
    cols: ProjectList::Only(vec![ident("sno"), ident("qty")]),
    input: Box::new(RelExpr::Join(
        Box::new(RelExpr::Restrict {
            input: Box::new(RelExpr::Var(ident("S"))),
            pred: Box::new(BoolExpr::Cmp(
                ScalarExpr::Attr { qualifier: None, name: ident("status") },
                CmpOp::Ge,
                ScalarExpr::Lit(Literal::Int(20)),
            )),
        }),
        Box::new(RelExpr::Var(ident("SP"))),
    )),
}
```

How far static typing goes, honestly:

| Check | When |
| --- | --- |
| Relation vs boolean vs scalar position | Rust types, at compile time |
| Identifier shape, duplicate `EXTEND` names, empty program | Builder constructor / `finish`, or parser |
| Name exists, types match, headings match, correlation banned, parameters resolved | `CheckedRel` if a snapshot is available, otherwise `Txn::prepare` |
| Key preserved, index available, cardinality | Planner, after bind |
| Selector constraint, overflow, fuel | Execution |

A fully heading-typed builder (`Rel<(Sno, Status), ...>`) is rejected for v1. It needs type-level strings or a macro, it interacts badly with headings computed by join, and it would fork the AST if it did not lower to `RelExpr`. It can be a third layer later only if it lowers to this tree.

`extend` and `extend_all` are different nodes. `rel("S").extend("a", lit_int(1)).extend("b", attr("a"))` is two `Extend` nodes, and `b` sees `a`. `rel("S").extend_all(&[("a", lit_int(1)), ("b", attr("a"))])` is one node, and the binder rejects `b`'s use of `a` because simultaneous items do not see each other. A test asserts both shapes, and asserts `finish()` equals `Program::parse` of the canonical printing of the same query. The statement constructors return `Statement::Writes` or the matching DDL variant. They do not format source text.

### Compiler pipeline

```mermaid
flowchart LR
  AST[surface AST] --> Bind
  Bind --> Bound[logical::Bound, sugar writes kept]
  Bound --> Lower
  Lower --> Op[logical::Op]
  Op --> Rewritten
  Rewritten --> Physical
  Physical --> Exec
```

**Bind.** Resolve `Var` to `RelId` or a `WITH` binding. Inline views. Compute headings bottom-up. Reject mismatched union headings, `TIMES` with a shared name, join attributes whose types differ, projection of an unknown name, assignment to a non-base or to `sys.*`, duplicate targets, correlated relation expressions, recursive views, and ambiguous parameters. Resolve `Type::Variant` and `Type<Args>::Variant` to an instantiation's type id and a variant ordinal. Intern a missing instantiation, including arguments that are themselves instantiations, and reject arity mismatches, arguments on a monomorphic type, a generic constructor with no arguments, and instantiation depth above 8. A pattern or `IS` that omits arguments uses the scrutinee's instantiation. Reject a non-exhaustive or unreachable `CASE`, a possrep scrutinee, a binder that collides with an attribute in scope, a `CONSTRAINT` on a generic template, and a sum field whose type is not yet declared (mutual recursion). Arm binders are visible only in that arm. Replace `ALL BUT` with an explicit list. Attach the candidate keys the operator preserves (see below). Number named parameters. The output is `logical::Bound`. Its write arms are still `Insert`, `Delete`, `Update`, and `Assign`. Sugar is still present. Lower is the next pass, and it is the only pass that emits `Delta*`, `Replace`, and `MultiWrite`.

**Bound scalar form** replaces names with ordinals so execution does not hash strings:

```rust
pub struct AttrRef { pub input: u16, pub ordinal: u16 }

pub enum BoundScalar {
    Attr(AttrRef),
    Lit(Value),
    Param(u32),
    Selector { type_id: TypeId, arg: Box<BoundScalar> },
    The(Box<BoundScalar>),
    Cast { type_id: TypeId, arg: Box<BoundScalar> },
    Unary(UnaryOp, Box<BoundScalar>),
    Binary(BinOp, Box<BoundScalar>, Box<BoundScalar>),
    If(Box<BoundBool>, Box<BoundScalar>, Box<BoundScalar>),
    Construct {
        type_id: TypeId,
        variant_ord: u32,
        fields: Vec<BoundScalar>,
    },
    Case {
        scrutinee: Box<BoundScalar>,
        arms: Vec<BoundCaseArm>,
    },
}

pub struct BoundCaseArm {
    pub pattern: BoundPattern,
    pub guard: Option<Box<BoundBool>>,
    pub body: BoundCaseBody,
}

pub enum BoundCaseBody {
    Scalar(Box<BoundScalar>),
    Bool(Box<BoundBool>),
}

pub enum BoundPattern {
    Wild,
    Bind(u16),
    Variant { variant_ord: u32, fields: Vec<BoundFieldPat> },
    Tuple(Vec<BoundFieldPat>),
}

pub struct BoundFieldPat {
    pub ordinal: u16,
    pub pat: Box<BoundPattern>,
}
```

**Key inference.** These rules are closed. Any operator, or any shape of an operator, that is not listed yields an unknown key. Unknown means the physical project sets `need_distinct`. There is no "if unsure" branch.

| Operator | Keys of the result |
| --- | --- |
| Base relation | The declared keys, renamed only by later renames |
| Restrict | The input keys |
| Rename | The input keys with attributes renamed |
| Extend | The input keys. New attributes are not part of those keys |
| Wrap | An input key only when every one of its attributes stays outside the wrap. Otherwise unknown |
| Project | An input key only when all of its attributes survive. Otherwise unknown |
| Minus, matching, not-matching | The left input's keys |
| Intersect | Every key of either input |
| Union | Unknown |
| Summarize, group | The grouping attributes. The empty grouping set is a key of the one-tuple result |
| Ungroup, unwrap | Unknown |
| Join | If the shared attributes contain a key of the right, the left's keys are keys of the result, and symmetrically. `(KL ∪ KR) − J` is a key when its closure under the key dependencies and the join equalities is the whole heading. Otherwise unknown |
| Times, literal, Dee, Dum | Unknown, except `Dee` has the empty key of its one tuple |

**Lower.** This pass runs after bind and before rewrite. Its input is `logical::Bound` and its output is `logical::Op`. `Insert` becomes `DeltaInsert`. A hand-written `Assign` of `R UNION expr` becomes `DeltaUnion`. An `Assign` of `R MINUS expr` becomes `DeltaMinus`. `Delete` becomes `DeltaDelete`. `Update` becomes `DeltaUpdate`. Any other `Assign` becomes `Replace`. A `Writes` list becomes one `MultiWrite` whose children are those plans, evaluated against one pre-statement snapshot. `DeltaInsert` is never the lowering of `UNION`. Bind does not perform this rewrite.

### Derived ordinals

Ordinals are tested separately from set equality. The worked projection `{ sno, city, qty }` is list order on purpose.

| Operator | Result ordinals |
| --- | --- |
| Base relation, explicit literal | Declaration order |
| Inferred literal | The first tuple's written field order. Later tuples must match that heading |
| `Project Only` | The list as written |
| `AllBut` | Input order, with the named attributes removed |
| Restrict, matching, not-matching, minus | The left input's ordinals |
| Rename | The same slots, with names substituted in place |
| Extend | Input ordinals, then the new names in item order |
| Join, times | Left ordinals, then right-only attributes in right order. Join attributes keep the left slot |
| Union, intersect | The left input's ordinals |
| Summarize | The `BY` list, then the aggregate items. An omitted `BY` is the empty prefix |
| Group | Grouping attributes in input order, then the new RVA |
| Wrap | Input order with the wrapped names removed, then the new tuple attribute |
| Ungroup, unwrap | The outer ordinals with the nested heading's attributes inserted at the removed attribute's position |

### Bound operators and blob

`logical::Bound` is bind's output. `logical::Op` is lower's output and the input to rewrite, the physical planner, and the interpreter once writes have been lowered. Headings and keys are fields on both, not comments. Query variants match. Only `Bound` has `Insert`, `Delete`, `Update`, `Assign`, and `Writes`. Only `Op` has `Delta*`, `Replace`, and `MultiWrite`.

```rust
pub struct Bound {
    pub heading: Heading,
    pub keys: Option<Vec<Vec<u16>>>,
    pub kind: BoundKind,
}

pub enum BoundKind {
    // Get, Literal, Dee, Dum, Project, Restrict, Rename, Join, Times,
    // Union, Minus, Intersect, Matching, NotMatching, Extend, Summarize,
    // Group, Ungroup, Wrap, Unwrap. Same payloads as the query arms of OpKind.
    Insert { rel: RelId, input: Box<Bound> },
    Delete { rel: RelId, pred: BoundBool },
    Update { rel: RelId, pred: BoundBool, sets: Vec<(u16, BoundScalar)> },
    Assign { rel: RelId, input: Box<Bound> },
    Writes { arms: Vec<Bound> },
}
```

```rust
pub struct Op {
    pub heading: Heading,             // ordinals as in the table above
    pub keys: Option<Vec<Vec<u16>>>,  // None = unknown
    pub kind: OpKind,
}

pub enum OpKind {
    Get { rel: RelId },
    Literal { tuples: Vec<Tuple> },
    Dee,
    Dum,
    Project { input: Box<Op>, keep: Vec<u16> },
    Restrict { input: Box<Op>, pred: BoundBool },
    Rename { input: Box<Op> },
    Join { left: Box<Op>, right: Box<Op>, on: Vec<(u16, u16)> },
    Times { left: Box<Op>, right: Box<Op> },
    Union(Box<Op>, Box<Op>),
    Minus(Box<Op>, Box<Op>),
    Intersect(Box<Op>, Box<Op>),
    Matching { left: Box<Op>, right: Box<Op>, on: Vec<(u16, u16)> },
    NotMatching { left: Box<Op>, right: Box<Op>, on: Vec<(u16, u16)> },
    Extend { input: Box<Op>, items: Vec<BoundScalar> },
    Summarize { input: Box<Op>, group: Vec<u16>, aggs: Vec<BoundAgg> },
    Group { input: Box<Op>, cols: Vec<u16> },
    Ungroup { input: Box<Op>, attr: u16 },
    Wrap { input: Box<Op>, cols: Vec<u16> },
    Unwrap { input: Box<Op>, attr: u16 },
    DeltaInsert { rel: RelId, input: Box<Op> },
    DeltaUnion { rel: RelId, input: Box<Op> },
    DeltaMinus { rel: RelId, input: Box<Op> },
    DeltaDelete { rel: RelId, pred: BoundBool },
    DeltaUpdate { rel: RelId, pred: BoundBool, sets: Vec<(u16, BoundScalar)> },
    Replace { rel: RelId, input: Box<Op> },
    MultiWrite { arms: Vec<Op> },
}
```

<a id="bound-blob"></a>

**Bound blob.** Version byte `1`, then a tagged encoding of `OpKind` plus the heading's `(ordinal, type_id)` list. A relation reference is a `u32` `RelId`. An attribute reference is a `u16` ordinal. Literal text is the only string. Names are not in the blob. PR 16's tests roundtrip three fixtures: a restrict comparing ordinal 0 to an `Int` literal, an inclusion `SUBSET_OF` of two projections, and a join view. A tag change bumps the byte.

**Rewrite**, fixpoint, at most 64 iterations, each pass O(n) in plan nodes, refuse plans over 10 000 nodes:

1. Constant-fold scalars and uncorrelated `EXISTS` / relation comparisons whose inputs are literals.
2. `NOT NOT`, `AND` with `TRUE`, `OR` with `FALSE`. Do not reorder conjuncts.
3. Push `Restrict` through project (if the predicate's attributes survive), rename, extend (only if it ignores the new attributes), union (copy to both sides), minus (left only), and join (a conjunct moves to the side that has all of its attributes).
4. Drop attributes no ancestor needs. If the dropped set removes the last known key, the project is a distinct-project and stays above the join that needed the key. Do not push a cardinality-changing project under a join.
5. Merge adjacent renames. Erase rename in the physical plan by rewriting ordinals (zero-cost).
6. Fold `x JOIN Dee → x`, `x JOIN Dum → empty`, `x UNION empty(same heading) → x`, and `x MINUS x → empty` only when every discarded input is a literal or an already-folded error-free subtree. `(T EXTEND { x := 1 / 0 }) JOIN TABLE_DUM` stays an `Error::Arithmetic`. It does not become empty. The same rule applies to `x MINUS x` when `x` can fail: evaluate `x` once, then subtract, or reject the fold.
7. Leave join associativity alone. The only child swap is physical: hash join builds the side with the smaller estimated cardinality. That swap does not give join inputs a left-to-right error order. It must not delete an input. If both inputs can fail, which error is reported first is unspecified. If only one can fail, that error is still reported.

**Physical planning**, rule costs, not a search lattice:

```
cost_index_lookup = height(index) + overflow
cost_scan         = cardinality
cost_inl          = outer_card * (height(inner) + 1)
cost_hash_join    = outer_card + inner_card
cost_merge_join   = outer_card + inner_card   // only if both inputs are already ordered on the key
```

Estimates for intermediate results, deliberately crude because v1 has no histograms:

- Base cardinality is the exact root count.
- Equality on a full unique key: 1 row.
- Any other restrict: `max(1, card / 10)` when the predicate is not a contradiction. A contradiction that constant-folds to false has card 0.
- Join: if the join attributes contain a key of one side, cardinality is the other side's cardinality; else `max(left, right)`.
- Distinct project with an unknown key: `card / 2`.

These estimates exist to choose between index nested loop and hash join, and to order build versus probe. They are not a claim about optimizer quality. `EXPLAIN` prints them so a bad guess is visible. There is no `ANALYZE` and no histogram in v1.

Index selection for a restrict: a predicate is sargable when it is a conjunction of `attr cmp literal` (or parameter) and the compared attributes form a leading prefix of some index in declared index order, not alphabetical order. The longest unique equality prefix wins; otherwise the longest equality prefix; otherwise a single range. `OR` and `NOT` are not sargable in v1; they become a scan plus `Filter`. Residual conjuncts stay in `Filter` above the index scan.

Order is a property of a physical operator, not a hope. `MergeJoin` and `StreamAggregate` are selected only when every input reports order on the required key. Otherwise the planner selects `HashJoin` or `HashAggregate`. `Sort` is the only operator that creates an order its child did not have, and the planner inserts it only to satisfy `MergeJoin` or `StreamAggregate`. It does not insert `Sort` for presentation. `Filter`, non-distinct `Project`, and `Extend` pass the child's order through. `HashJoin`, `HashDistinct`, `HashAggregate`, `HashUnion`, `HashMinus`, and `HashIntersect` do not.

Join method: if the inner join attributes are a prefix of an index, compute `cost_inl` and `cost_hash_join` and pick the smaller. If both inputs are ordered on the join key, `MergeJoin` is available and wins on a tie with hash join. Otherwise hash join. `NestedLoop` is the plan for `TIMES` and for a natural join whose shared-attribute set is empty. There is no 64-tuple exception. Fuel is the backstop; the planner emits the nested loop, and the executor stops with `Error::Limits(Fuel)`. `EXPLAIN` shows the estimated product.

Index `start` and `end` are `BoundScalar` expressions, not constants baked at prepare. Execute evaluates them, so `$1` in a key comparison stays an index bound.

Physical operators (the enum the executor matches on):

| Operator | Order | Role |
| --- | --- | --- |
| `IndexScan` | Index key order | Clustered or secondary leaf range. `start` / `end` are scalar expressions. |
| `IndexLookup` | One tuple | Full unique key equality. 0 or 1 tuple. |
| `Filter` | Preserves input | Residual predicate, interpreted. |
| `Project` | Preserves input if `need_distinct` is false; otherwise none | Permute ordinals. |
| `HashDistinct` | None | Hash encoded tuples, memory-capped. |
| `Extend` | Preserves input | Append computed scalars. |
| `HashJoin` | None | Build the smaller side, probe with the other. Equijoin only. |
| `MergeJoin` | Join-key order | Both inputs must already be ordered on the key. |
| `IndexNestedLoop` | Outer order | For each outer tuple, `IndexLookup` or `IndexScan` on the inner. |
| `NestedLoop` | None | `TIMES` and disjoint natural join. Fuel bounds the product. |
| `HashSemi` / `HashAnti` | Outer order | `MATCHING` / `NOT MATCHING`. |
| `IndexSemi` / `IndexAnti` | Outer order | Inner is an index probe. |
| `HashUnion` / `HashMinus` / `HashIntersect` | None | Set operators. |
| `HashAggregate` | None | `SUMMARIZE` when the input is not ordered on the group key. |
| `StreamAggregate` | Group-key order | `SUMMARIZE` when the input is ordered on the group key. |
| `Sort` | The sort keys | Inserted only for `MergeJoin` or `StreamAggregate`. In-memory up to `sort_memory`, then run files. |
| `Materialize` | None | `WITH` used twice, or a hash build side. Temp btree if over the memory cap. |
| `Group` / `Ungroup` / `Wrap` / `Unwrap` | None | Nested value construction and flattening. |
| `Literal` | None | In-memory constant relation. |
| `Empty` | The empty order | Known empty, with a heading. |
| `DeltaInsert` / `DeltaUnion` / `DeltaMinus` / `DeltaDelete` / `DeltaUpdate` / `Replace` | n/a | Writers. Not used inside a pure query cursor. |
| `MultiWrite` | n/a | Several writers against one snapshot. |
| `Explain` / `Check` | Result ordinals | Meta statements. |

`Rename` does not appear. `Filter` above `IndexScan` is the residual. A pure primary-key equality is `IndexLookup` with no `Filter`.

### Execution

```rust
pub enum PhysicalOp { /* variants above, children Box<PhysicalOp> */ }

impl PhysicalOp {
    pub fn open(&mut self, ctx: &mut ExecCtx) -> Result<()>;
    pub fn next(&mut self, ctx: &mut ExecCtx) -> Result<Option<Tuple>>;
    pub fn close(&mut self, ctx: &mut ExecCtx) -> Result<()>;
}
```

`Tuple` is `Box<[Value]>` parallel to the operator heading. The heading lives on the operator, once. `ExecCtx` holds the pool, fuel counter, a cloned `CancelToken`, memory counters, the position-ordered parameter slice, and the catalog cache. Each `next` that yields or that reads a stored tuple decrements fuel and checks the token. At zero fuel, `Error::Limits(Fuel)`. If the token is set, `Error::Aborted`. Another thread sets the token; it does not share `Database`.

Expression evaluation is a tree walk of `BoundScalar`, not bytecode. Overflow, divide by zero, and selector failure abort the statement. `AND` / `OR` evaluate the left child first and skip the right when the result is determined. No bytecode compiler in v1; add one only if a profile of a real workload shows the walker dominating the pager.

Hash tables key on the memcomparable encoding. They count bytes of keys and payloads against `hash_memory`. Exceeding it is `Error::Limits(Memory)`, not a spill, in v1. Sort may spill. Join output is streamed from the probe side; the client does not wait for a full materialization unless they call `collect` or the root operator is a hash aggregate that must finish a group.

Writers. None of these call `insert_unique` on a tuple they have decided to skip.

- **`DeltaInsert` (`INSERT` only).** For each tuple, if the clustered key is already present, `Error::Constraint` kind `Key`, whether or not the stored payload matches. If `expr` itself repeats a key, the same error. Otherwise insert the clustered leaf and every secondary entry and adjust the root `tuple_count`. One tuple is O(indexes × log n) dirty pages, and one commit frame set.
- **`DeltaUnion` (hand-written `R := R UNION expr` only).** Key absent: insert. Stored full tuple equals the new tuple: skip. Same key, different payload: `Error::Constraint` kind `Key`, because the union would violate the key. `R := R UNION R` skips every tuple.
- **`DeltaMinus`.** Probe by clustered key. Delete only when the stored full tuple equals the subtracted tuple. Same key and a different payload: skip, and the stored tuple remains. `R := R MINUS R` deletes every tuple.
- **`DeltaDelete`.** Scan or index-range the predicate (true if `WHERE` was omitted) and delete each matching full tuple. This is not `DeltaMinus`.
- **`DeltaUpdate`.** The omitted-`WHERE` predicate is true. Non-key changes rewrite the payload and fix secondary entries whose attributes changed. A key change deletes the old full tuple and inserts the new one.
- **`Replace`.** Build a fresh tree in newly allocated pages, enforcing uniqueness as cells are inserted. On success, store the new root in `sys.Relations` and freelist the old tree. On failure, freelist the new pages in the dirty set. The old tree remains reachable until success. Crash before commit: recovery shows the old tree. Pages allocated past `committed_page_count` are truncated. A reused page inside the prefix still has its old bytes on disk.

`MultiWrite` evaluates every read input against the pre-statement undo snapshot, installs every arm, then runs every inclusion dependency. A false inclusion restores `stmt_undo`. v1 does not evaluate a general boolean database constraint. Install is still in memory. Only the user's later `commit` syncs a WAL record.

Interpreter: `exec::interpret` evaluates `logical::Op` on `BTreeSet<Tuple>` using `Value: Ord`, and the same function evaluates `logical::Bound` query arms. It implements the sugar-lowered algebra, including Dee/Dum, group, and the empty grand-aggregate rule. It is the oracle for rewrites and for the executor. It is not a second user-facing engine and it is not durable. PR 4 evaluates the core surface algebra against a name map. PR 5 adds summarize, group, and wrap. PR 14 retargets query evaluation onto `logical::Bound`. PR 17 is what turns `Insert` / `Assign` / `Delete` / `Update` into `logical::Op`. There is still one oracle, not two. The pinned cases are `S := S UNION S`, `S := S MINUS S`, minus of a same-key different payload, `DELETE S`, and bare `UPDATE`.

### API surface

Greenfield. There is no previous library API. The binary today ignores the library because there is no library. The intended surface:

```rust
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct OpenOptions {
    pub create: bool,
    pub read_only: bool,
    pub page_size: u32,
    pub sync: SyncMode,
    pub busy_timeout: Duration,
    pub buffer_pages: usize,
    pub fuel: u64,
    pub hash_memory: usize,
    pub sort_memory: usize,
    pub overlay_spill: usize,
    pub checkpoint_frames: u32,
    pub allow_symlink: bool,
    pub allow_insecure_permissions: bool,
    pub observer: Option<Box<dyn Observer + Send>>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            create: false,
            read_only: false,
            page_size: 4096,
            sync: SyncMode::Full,
            busy_timeout: Duration::ZERO,
            buffer_pages: (64 << 20) / 4096,
            fuel: 10_000_000,
            hash_memory: 32 << 20,
            sort_memory: 16 << 20,
            overlay_spill: 64 << 20,
            checkpoint_frames: 1024,
            allow_symlink: false,
            allow_insecure_permissions: false,
            observer: None,
        }
    }
}

pub enum SyncMode { Full, Normal, Off }

pub struct Database { /* !Sync */ }

impl Database {
    pub fn open(path: &Path, opts: OpenOptions) -> Result<Self>;
    pub fn transaction<T>(&mut self, f: impl FnOnce(&mut Txn<'_>) -> Result<T>) -> Result<T>;
    pub fn begin(&mut self) -> Result<Txn<'_>>;
    pub fn checkpoint(&mut self) -> Result<CheckpointStats>;
    pub fn backup(&mut self, dest: &Path) -> Result<()>;
    pub fn sync(&mut self) -> Result<()>;
    pub fn stats(&self) -> Stats;
    pub fn cancel_handle(&self) -> CancelToken;
    pub fn execute_script(&mut self, src: &str) -> Result<Vec<Outcome>>;
    pub fn close(self) -> Result<()>;
}

/// The only `Sync` handle into a running query. `Database` stays `!Sync`.
#[derive(Clone)]
pub struct CancelToken { /* Arc<AtomicBool> */ }
impl CancelToken {
    pub fn cancel(&self);
}

impl<'db> Txn<'db> {
    pub fn execute_script(&mut self, src: &str) -> Result<Vec<Outcome>>;
    pub fn execute_ast(&mut self, program: &Program) -> Result<Vec<Outcome>>;
    pub fn query(&mut self, src: &str) -> Result<Cursor<'_>>;
    pub fn query_ast(&mut self, expr: &RelExpr) -> Result<Cursor<'_>>;
    pub fn prepare(&mut self, stmt: &Statement) -> Result<Prepared>;
    pub fn prepare_query(&mut self, expr: &RelExpr) -> Result<Prepared>;
    /// `params[0]` is `$1`. Named parameters were lowered to positions at prepare.
    pub fn execute(&mut self, prepared: &Prepared, params: &[Value]) -> Result<Outcome>;
    pub fn explain(&mut self, stmt: &Statement) -> Result<Cursor<'_>>;
    pub fn commit(self) -> Result<()>;
    pub fn rollback(self) -> Result<()>;
}

pub struct Prepared {
    pub schema_version: u64,
    /* private physical plan */
}

pub struct Cursor<'a> { /* borrows Txn */ }

impl<'a> Cursor<'a> {
    pub fn heading(&self) -> &Heading;
    pub fn next(&mut self) -> Result<Option<Tuple>>;
    pub fn collect(self) -> Result<RelationValue>; // respects fuel
}

pub enum Outcome {
    Ack { rows_written: u64 },
    Relation(RelationValue),
}
```

`Prepared` holds an owned physical plan, the `schema_version` observed at `prepare`, and the parameter type list in position order. `execute` returns `Error::SchemaChanged` if the live version differs. The caller prepares again. Plans contain ids and ordinals, not raw pointers into the buffer pool, so `Prepared` is `Send + Sync`. The internal cache holds at most 16 prepared plans, keyed by the canonical printer output of the statement plus that parameter type list, and drops every entry when `schema_version` changes. It is not keyed by a structural hash, and it is not a depth limit.

`query` is one relation expression. A script is `execute_script`. Query statements inside a script are collected into `RelationValue` under fuel because a `Vec<Outcome>` cannot hold multiple cursors borrowing the same transaction. Callers who need streaming use `query` / `query_ast`.

Drop of `Txn` without `commit` rolls back. `transaction` commits on `Ok` and rolls back on `Err`.

Errors:

```rust
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub offenders: Option<RelationValue>,
}

pub enum ErrorKind {
    Io { kind: std::io::ErrorKind },
    Busy,
    Poisoned,
    NeedsRecovery,
    Arithmetic,
    Corruption { page_id: Option<u32> },
    WrongEndian,
    UnsupportedVersion { found: u32 },
    Parse { line: u32, column: u32 },
    Type,
    Constraint { name: String, kind: ConstraintKind },
    SchemaChanged,
    TupleTooLarge { bytes: usize },
    Limits(LimitKind),
    Unsupported(&'static str),
    Internal(&'static str),
    Aborted,
}

pub enum ConstraintKind { Type, Key, Inclusion, Database }
pub enum LimitKind { Memory, Fuel, PlanNodes, Depth, Relations, ScriptBytes, Tuples }
```

`Error` is `Clone` (the I/O payload is only `ErrorKind`, formatted into `message`). It implements `std::error::Error`. The library does not log it. `Result<T>` is `std::result::Result<T, Error>`.

`rows_written` for assignment is the number of tuples inserted plus deleted plus updated, which for a root swap is the new cardinality plus the old cardinality (every old tuple removed, every new tuple inserted). Delta plans report the actual delta. It is a counter, not a relation.

Thread rules, repeated because they get violated in review:

- `Database` and `Txn` and `Cursor`: `Send`, not `Sync`, and not shared.
- `Prepared`, `RelationValue`, `Tuple`, `Value`, `Error`, `Program`: `Send + Sync`.
- Do not hold a `Cursor` across `commit`. Commit consumes the `Txn`.

### Limits and performance targets

Workload class: one embedded process, database from about 1 MB to a few GB typical, **32 GiB supported ceiling**, not a distributed analytical store. One writer. Short transactions and indexed lookups are the design center. A 10^8-row scan is legal and will be slow.

Engineering targets on a local NVMe, release build, warm pool, `SyncMode::Full`, not contractual SLOs:

| Operation | Target | Bound |
| --- | --- | --- |
| Primary-key lookup, hot | < 50 µs engine time | height ≤ 4, no I/O |
| Primary-key lookup, cold | < 1 ms | one random read on SSD |
| Durable single-row commit | 500–2 000 txn/s | one `fdatasync`, ~0.5–2 ms |
| Same, `SyncMode::Normal` with group sync every 10 ms | tens of thousands of small inserts/s if the tree fits | process-crash durable only |
| 1 000 inserts in **one** transaction, then one sync | on the order of 10 000 inserts/s inside the txn | one fsync for the batch |
| Hash join 1 000 × 1 000, ints, hot | < 20 ms | |
| Scan 100 000 narrow tuples, hot | < 150 ms | ~1.5 µs/tuple, Volcano plus interpreter. Not 100 ns. |
| Recovery | < 100 ms typical | default checkpoint ≤ ~4 MiB of frames |

rels will not beat `fdatasync`. Selling a higher durable commit rate without changing `SyncMode` would be a false claim. Bulk load is one transaction, many inserts, one sync.

Memory defaults, all fields of `OpenOptions` and of `Default`: 64 MiB buffer pool, 64 MiB `overlay_spill`, 32 MiB `hash_memory`, 16 MiB `sort_memory`, 1024 `checkpoint_frames`, fuel `10_000_000`. `open` rejects zero for every one of those. It rejects a memory cap above 1 GiB, `checkpoint_frames` above 1_000_000, and `fuel` outside `1..=2^40`. A host cannot turn the limit system off by passing a huge number. A query that needs more than the configured cap returns `Error::Limits(Memory)` rather than allocating until the OOM killer. `page_size` must be 4096, 8192, 16384, or 32768.

---

## API / Interface Changes

There is no library API today. `src/main.rs` prints a greeting and exits. The change is the creation of `src/lib.rs` and the modules in the tree above. The binary becomes a client of the library in the first PR (`rels::VERSION`) and a real CLI only in the last PR.

Public modules re-exported from `src/lib.rs`: `error`, `value`, `ast`, `builder`, `txn` types (`Database`, `Txn`, `Prepared`, `Cursor`, `OpenOptions`, `SyncMode`). `parse` is public only as `Txn::query` and `Program::parse` (a function on the AST module that calls the parser), so applications can parse once and cache an AST. The storage engine is not public.

`Program::parse(&str) -> Result<Program>` is the supported way to obtain a tree from text. It does not execute. Execution always goes through `Txn`, which has the catalog.

CLI, last PR, no new crates, no readline:

| Command | Behavior |
| --- | --- |
| `rels exec --db PATH SCRIPT` | Open, `execute_script`, print relation results as canonical Rel literals, exit non-zero on error. |
| `rels check --db PATH` | `CHECK DATABASE`, print the result relation, non-zero if non-empty or if open fails. |
| `rels checkpoint --db PATH` | Checkpoint and exit. |
| `rels dump --db PATH` | Logical dump, in the script shape below. |
| `rels shell --db PATH` | Read stdin until semicolon, execute, print. Not a product surface; a debugging aid. |

The dump script is normative, because constraints are immediate and a per-relation assignment after `CONSTRAINT` would reject a child loaded before its parent:

1. `TYPE` statements in dependency order. A possrep mentions no other nominal type. A sum may mention an earlier type and may mention itself. A generic is emitted once, as the template, with its parameters. Instantiations are not `TYPE` statements. Load interns them when an attribute or a value mentions them. The built-in `Option` template is not dumped. The dump emits a self-recursive sum, including `Tree<T>`, as one statement. Mutual recursion is not representable, so there is no cycle to solve. `Dec(p, s)` is not a `TYPE` statement.
2. Empty `RELATION` statements.
3. `INDEX` statements.
4. `CONSTRAINT` statements. Empty relations satisfy inclusion.
5. One `Statement::Writes`: every base relation assigned, comma-separated, so the checks see the final snapshot. Not one assignment statement per relation.
6. `VIEW` statements.

Load is `Database::execute_script` of that text on an empty database. The suppliers integration test roundtrips the inclusion constraint through this script. Assignment order is not left to whatever order the printer happens to walk a map; base relations are emitted in `rel_id` order.

---

## Data Model Changes

Greenfield. No migration from an existing rels file, because no file format has shipped. Format version byte is 1. Any other version is `Error::UnsupportedVersion`. The 0.1 line may still change the layout; a change bumps the version and refuses old files rather than migrating in place. Users rebuild from a logical dump. In-place migration is out of scope until a second stable version exists.

Logical model the file stores:

- Scalar types and their optional constraints, including sum templates, their parameters, their instantiations, their variants, and their fields.
- Base relations with at least one candidate key, attributes of scalar, tuple, relation, or sum type, physical ordinals.
- Secondary indexes.
- Database constraints as bound blobs plus canonical source.
- Views as bound blobs.
- User version integer.
- Tuple bytes in clustered leaves; secondary leaves point at clustered keys.

Not stored: rowids, null bitmaps, query strings as the execution form, cached physical plans (those are memory-only and die with `schema_version`), histograms.

Bootstrap is `bootstrap(pager) -> roots`. It allocates the system roots, writes the rows that describe those relations (including their own root page ids and headings), and commits through the same `pub(crate)` pager helper later `Database` commits use. It does not construct a `Txn` and it is not a second commit API. `Database::open` on create is the caller. A test opens a fresh database and asserts `sys.Relations` lists `sys.Relations`.

---

## Alternatives Considered

### SQL subset, or "SQL without the worst parts"

A SQLite-compatible dialect would make adoption and tooling easier, and it would let rels pretend to be a storage engine behind existing ORMs. It would also import bag semantics, `NULL`, three-valued `WHERE`, outer join, and `SELECT` as a non-closed grab bag. A mode that "doesn't use NULL if you don't write NULL" still has to specify what aggregates and outer joins do, and every identity has a footnote. The user asked for a relational engine. Shipping SQL would be a different product. **Rejected.**

A "relational core that also parses SQL" doubles the binder and the test oracle. **Rejected for v1.** A future translator that lowers a *restricted* SQL fragment into this AST could sit outside the crate. It must not become the core.

### String builder (`format!` into a parser)

Trivial to write and impossible to secure if identifiers and values share one concatenation. It also forces every Rust caller through the parser and makes "the builder and the language share an AST" a lie. **Rejected.** The unchecked builder still exists for the case where the catalog is not at hand; it builds nodes, not text.

### Full Tutorial D, including inheritance and multiple possreps

The algebra, assignment, keys, and constraints are the part that changes how applications model data. Type inheritance as in the Manifesto is a large, contested theory (specialization by constraint versus object-style subtables) and it dominates the language before any page is durable. Multiple possreps complicate selectors for almost no embedded-app win over `THE` plus `CAST`. **Take the algebra and one-component nominal types. Reject the rest.**

### Heap file plus rowid, secondary index to the rowid

SQLite and many engines do this. Inserts do not reorder a clustered key, and secondary indexes stay stable across non-key updates. The cost is a second lookup on the primary access path and a permanent temptation to expose `rowid` as a column, which violates the Information Principle the moment a user query names it. rels clusters on the declared key so the common lookup is one descent. Primary-key changes are rarer and pay delete plus insert. **Rejected as the default organization.**

### LSM

High sequential write throughput, painful point reads, compaction, write amplification, and a background thread. rels's durable commit rate is intentionally fsync-bound at roughly a thousand single-row transactions per second. An LSM does not move that number under `SyncMode::Full` unless commits are group-committed, which `SyncMode::Normal` already allows on a B+tree. **Rejected.**

### MVCC, snapshot isolation, multi-writer

Concurrent readers and writers are the feature embedders eventually ask for. SI is not serializable (write skew) unless the engine adds SSI. Either design needs a version store, garbage collection, and a much larger crash matrix. Single-writer serializable execution is correct by construction among processes that honor the advisory lock. **Rejected for v1.** The WAL already carries `txn_id` and page images, which is the least hostile place to start if this decision is reversed. It is not a promise that reversal is cheap.

### Rollback journal

Simpler to explain to some readers ("copy the old pages, patch the file, delete the journal"). It writes more on the commit path (old images and new images) and puts uncommitted bytes into the main file, so crash recovery must undo. The WAL design above keeps the main file free of uncommitted pages. **Rejected.**

### ARIES steal / no-force with undo

The right design for a buffer pool that must evict dirty uncommitted pages and for very large transactions that interleave with others. rels has one transaction and a spill file. Undo records, compensation logs, and the interaction with page splits are a second recovery system. **Rejected in favor of full-page redo.**

### Vectorized execution or codegen

Vectorized interpreters win on column scans and tight aggregates over millions of rows. rels stores rows in B+tree leaves and expects key lookups. Codegen (LLVM or cranelift) is a compiler project with cold-start cost that hurts embedded short queries. **Volcano enum for v1.** A later physical alternative for `HashAggregate` over a large `IndexScan` can be added without an AST change if measurements justify it.

### Proc-macro-only queries (`rel!{ ... }`)

Good syntax, slow builds, bad diagnostics, and a second crate boundary (proc macros cannot call the library they generate code for without a shared parse crate). The parser is an ordinary function precisely so a future macro is a thin wrapper around `Program::parse`, not a second language. **Not the v1 API.**

### Parent pointers in the B+tree

They make upward traversal easier and they create cycles a hostile file can use to loop. Insert already has the descent stack. **Omitted.**

### `mmap` buffer pool

Fewer copies on the read path, and a sharp edge on truncation, concurrent replacement, and Windows. Crash tests want to observe bytes that were synced, which a mapping obscures. **Rejected.** `pread` / `pwrite` only.

### Built-in `Optional` or outer join

`Option<T>` is in v1, and it is an ordinary generic sum: `None` and `Some { value T }`, total equality, no special join or arithmetic. `Option<Int>::None` does not equal `Option<Text>::None`. A built-in optional that join or arithmetic treated as unknown would reintroduce a special absent value. Outer join would manufacture one. Both stay rejected. Decomposition, an empty RVA, and `Option<T>` (or any other sum) are the ways to model absence. `CASE` is how a query reads the variant. Generic possreps and constructor inference stay out.

### Implicit indexes on inclusion dependencies

Faster checks, surprising write amplification, and an index the user did not name. **Rejected.** The check command reports the sequential scan.

### Storing the catalog as a private non-relational blob

Easier bootstrap, and then the system that preaches the Information Principle hides its own schema. Fixed header slots for root page ids are the bootstrap escape hatch; everything above that is a relation. **Private blob rejected** except for the header itself and the bound-plan codec, which is a serialization of a relational predicate, not a second catalog.

---

## Security & Privacy Considerations

Threat model: the host process is trusted. Callers in that process are as trusted as the application. The database file, the WAL, and the directory may be hostile or corrupt. There is no network socket. rels does not authenticate users; the operating system's user id is the access control boundary. There is no encryption. Full-disk encryption is the host's problem. Do not claim SQLCipher-like security.

| Threat | v1 response |
| --- | --- |
| Query injection via the builder | Not expressible. Values are `Literal` or `Param` nodes. Identifiers passed to `rel()` are validated as names and become `Var` nodes, never parsed as expressions. A name that is not in the catalog fails at prepare. It does not become a keyword. |
| Query injection via `format!` into `execute_script` | **Not prevented.** Same class of bug as SQL injection. Documented. Untrusted scalars must be parameters. Untrusted identifiers must be checked against an allow-list the application owns before they are placed in a `Var` node. |
| Stolen database file | Mode `0o600` on create. Open fails if the file is group- or world-writable, unless the host opts in. No encryption, so a copied file is readable by anyone who can read those bytes. |
| Symlink planting | `O_NOFOLLOW` on the final component. Parent directories are the host's responsibility. |
| Torn or bit-flipped page | Not returned as a tuple. A checksum failure on any page other than page 0 at open is `Error::Corruption`. A torn page 0 at open, while a non-empty WAL holds a checksum-valid page 0 frame whose `wal_salt` equals the header salt, is repaired by `pwrite` of that frame and then replay. That covers a torn checkpoint step-4 write, a torn recovery step-6 write, and a torn handshake `pwrite`. A torn page 0 with an empty WAL, or with no checksum-valid page 0 frame whose `wal_salt` equals the header salt, stays `Error::Corruption`. Open, recovery, and close do not clear salt on an empty WAL, so they do not manufacture that tear. |
| Hostile page with a valid CRC | CRC is not a MAC. Decoders enforce depth ≤ 64, overflow chain cap, tuple size ≤ 64 KiB, nesting ≤ 4, heading width ≤ 64, name length ≤ 64, no `unsafe`, no allocation proportional to a claimed length without a cap check first. A claimed `page_count` that disagrees with the file length is corruption, not an invitation to allocate. |
| Swapped WAL with a valid chain | The handshake `fdatasync`s a `RELSWAL` header and a checksum-valid page 0 frame before the main-file salt `pwrite`. Every logged page 0 frame of that incarnation carries the same salt. A salt mismatch against an intact page 0 that still contains a `COMMIT` is `Error::Corruption` and is not replayed. A mismatch with no `COMMIT` drops the WAL and trusts the main file. The torn-page-0 repair does not apply a swapped WAL to a page whose checksum passes. Replay of an acknowledged commit does not put a different salt back. |
| Deleted uncheckpointed WAL | Indistinguishable from a crash after unlink. Open trusts the main file. That loss is not detected. Same class of limit as the advisory lock: cooperating rels processes, not a hostile directory. |
| Second process ignores the lock | `File::try_lock` is advisory. `cp` and a raw `open` can read or write while rels holds the fd. Isolation holds among processes that take this lock. A non-cooperating writer is corruption if a checksum fails and silent damage if it rebuilds CRC32C. Backup is `Database::backup`, or checkpoint then copy while no other rels process holds the file. |
| Zip-bomb RVA | Depth and byte caps. |
| Cartesian product / huge join | Fuel. |
| Catalog bomb | Caps on relations, indexes, constraints, script bytes (1 MiB per `execute_script`), plan nodes. |
| Untrusted `Database` shared across threads | `PhantomData<Cell<()>>` makes the type `!Sync` on rustc 1.98. This is a safe-Rust exclusion, not a lock. The only `Sync` signal is `CancelToken`. |
| Spill and sort files leaking data | Created `0o600`, unlinked on completion and on the next open. They contain user tuples. |
| Telemetry or network | None. Do not add a phone-home dependency. |
| Denial of service of another tenant | Out of scope. One process, one trust domain. Fuel protects the host against a bad query, not against a hostile co-tenant with a separate process (they cannot open the file while the lock is held; they can still fill the disk). |
| Disk full mid-commit | `Error::Io`. No commit frame is synced. Recovery drops the partial tail. The previous commit remains. |

Injection, stated so the API review can quote it: **the AST API is structurally free of query injection only when untrusted data enters as `Value` / `ScalarExpr::Lit` / parameters. The moment the application builds Rel source by concatenation, it has opted back into injection.** `prepare` plus `execute(&prepared, params)` is the supported dynamic path. Identifier dynamism is a catalog membership test, then `RelExpr::Var`, not a parameter.

`check` reports structural faults, sequential inclusion, and low fanout. It does not evaluate a general boolean database constraint. Ordinary reads do not, for cost. A file that passes checksums and structural checks but violates a key or an inclusion the engine should have enforced is treated as corruption if the engine wrote it (a bug) or as a constraint failure reported by `check`. Normal `query` does not scan for this.

No `unsafe`, so the usual memory-safety review of C engines (untrusted length used as a memcpy size) is a safe-Rust review instead: every length is checked before `Vec::with_capacity` and before indexing, and capacity requests are clamped to the documented maxima. A fuzzer on the page decoder and the parser is part of the plan, not an aspiration.

---

## Observability

The library writes nothing to stderr and nothing to a log file. Errors return to the caller. The binary may print them.

```rust
pub trait Observer: Send {
    fn on_event(&mut self, event: &Event);
}

pub enum Event {
    TxnCommit { txn_id: u64, wal_bytes: u64, dirty_pages: u32, sync_micros: u64 },
    TxnRollback { txn_id: u64 },
    Checkpoint { frames: u64, bytes: u64, micros: u64 },
    Statement { fuel: u64, rows_out: u64, micros: u64 },
    Corruption { page_id: Option<u32> },
    Recovered { frames_redone: u64, frames_dropped: u64 },
}
```

The default observer is a no-op. No `tracing` crate in v1; an observer can forward to `tracing` if the host already depends on it. `Database::stats` returns buffer hits and misses, WAL bytes appended, page count, transaction count, last checkpoint time, and fuel used by the last statement. These are counters, not a metrics server.

`EXPLAIN` is the query-planning observatory. It is a relation, so tests assert on it with the same set equality as any other result.

There is no background watchdog. A commit that crosses the checkpoint threshold pays the checkpoint latency inline. Hosts that cannot accept that call `checkpoint` themselves at a quiet time and raise the threshold. That tradeoff is documented because it surprises people coming from engines with checkpointer threads. A checkpointer thread is a non-goal together with the rest of the background-thread ban: it would force `Sync` and a shutdown protocol.

Slow-statement detection is the host's problem: time the `transaction` closure. The `Statement` event includes microseconds measured with `std::time::Instant` around execution, so a host observer can threshold without a second clock.

---

## Rollout Plan

This is a library, not a service. Rollout means source compatibility and file compatibility.

- Land the PR sequence on `master`. After each PR, `cargo test` passes and the crate builds. The hello-world binary stays until the CLI PR, but it links `rels::VERSION` from PR 1 onward so the bin is a real client.
- Until the version declared as format-stable (**0.2.0**), the on-disk layout may change. A layout change bumps `format_version` and refuses old files. Do not silently migrate.
- The Rust API is unstable on 0.x under semver. Do not promise stability of `PhysicalOp` (it is not public). Do promise, once 0.2.0 is cut, that the **public** types in `lib.rs` follow semver and that format version 1 files still open.
- There is no runtime feature flag inside the file format except `SyncMode` and the numeric limits on `OpenOptions`, which the host already controls. No "experimental MVCC" flag half-implemented in v1.
- Cargo features: none in v1. No optional `serde`, no optional `tracing`.
- Rollback for an application: restore a logical dump, or restore a physical `backup` taken with the same format version. Downgrade across a format bump is "load the dump", not "open the file".
- Pre-0.2.0, application authors should treat files as disposable and keep dumps if the data matters. Say that in the crate-level docs when those docs are written (they are not a substitute for this design, and v1 crate docs should be module docs on the public API, not a second design document).
- Format-stable 0.2 may freeze without general boolean constraint evaluation. v1 enforces keys and inclusion dependencies. The bound-blob codec stays able to represent a general predicate. Evaluating one is a post-0.2 follow-up, not one of the v1 PRs, and it must not require a format bump. `backup` on the live `Database` after checkpoint, and logical dump and load, are the supported backup paths. There is no second-process hot backup.

Staged implementation is the PR plan. There is no multi-region rollout.

---

## Testing and robustness

Tests are part of the design. A PR that adds a WAL without the crash harness is not done.

1. **Unit tests, in-module, no extra crates.** Checksum including page-id swap; memcomparable vectors (empty, `"a"`, `"ab"`, `"a\0"`, `"a\0b"`) against `Value: Ord`; heading equality ignores declaration order and derived ordinals are tested separately; freelist partition; tuple codec roundtrip; hostile UTF-8 and oversize lengths return errors; builder tree equals hand-built AST; simultaneous `extend_all` does not see its sibling and chained `extend` does; `finish` equals `Program::parse` of the same query; sugar lowering golden tests including `S := S UNION S` (no-op), `S := S MINUS S` (empty relation of S's heading), minus of a same-key different payload (S unchanged), `INSERT` of an existing tuple (`Error::Constraint`), bare `DELETE` and bare `UPDATE`.

2. **Reference interpreter.** In-memory `BTreeSet` semantics. PR 4 covers the core algebra (no group, summarize, or wrap). PR 5 adds those. PR 14 retargets query evaluation onto `logical::Bound`. PR 17 lowers sugar writes onto `logical::Op`. One oracle. Cases include Dee, Dum, empty `SUMMARIZE BY {}`, `GROUP` of all attributes, and `INSERT` disjointness.

3. **Metamorphic algebra tests.** A small deterministic generator (hand-rolled RNG, fixed seeds, no proptest crate) builds expressions and relations of width ≤ 3 and cardinality ≤ 8. Assert identities: `r JOIN s` equals `s JOIN r` after heading alignment; `(r JOIN s) JOIN t` associativity; `r UNION r = r`; `r MINUS r` is the empty relation of `r`'s heading; `r JOIN Dee = r`; `r = (r MATCHING s) UNION (r NOT MATCHING s)` and the two sides are disjoint; project is idempotent; restrict conjuncts can be split. Run each identity through the interpreter. After the executor exists, run the same generator as a differential test against a `SyncMode::Off` database on `SimDisk`.

4. **Parser ↔ builder ↔ printer.** Corpus of Rel statements in the normative grammar. `parse(text)`, builder construction, and `parse(print(ast))` agree. Fuzz-shaped property: for a few thousand random byte strings, `parse` returns `Ok` or `Error::Parse` and does not panic. The same for the page decoder: random bytes either fail the checksum or decode under the structural caps without panic. A future `cargo-fuzz` target can wrap the same entry points; v1 does not require the fuzz crate in default `cargo test`.

5. **Crash harness.** `Storage` is the seam.

```rust
pub trait Storage {
    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> Result<()>;
    fn write_at(&mut self, buf: &[u8], offset: u64) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
    fn sync_dir(&mut self) -> Result<()>;
    fn create(&mut self, path: &Path) -> Result<()>;
    fn unlink(&mut self, path: &Path) -> Result<()>;
    fn len(&self) -> Result<u64>;
    fn truncate(&mut self, len: u64) -> Result<()>;
}
```

`FileStorage` uses `pread` / `pwrite` / `fdatasync`, and `sync_dir` is `fdatasync` on the parent directory. `SimDisk` keeps a durable map and a volatile map for file bytes, and a separate log of metadata operations (`create`, `unlink`, `truncate`). `write_at` touches volatile bytes. `sync` merges volatile bytes into durable bytes. `sync_dir` makes metadata operations durable. `crash()` drops volatile bytes and metadata operations that have not been `sync_dir`'d, so a crash can land between the main-file sync, the WAL truncate, and the directory sync. A second mode tears the last write to a 512-byte prefix. Tests run a script of inserts and constraint checks, crash at chosen call counts, reopen a `Database` on the durable image, and assert the result equals either the last successful commit or the previous one, as sets, and that constraints hold. They also assert a torn page is never returned as a live tuple. Recovery is run twice to test idempotence. Named cases: update a tuple just read, commit, read it back; free a page, reallocate it, abort, and still see the old tuple; delete a tuple, reuse its page, crash before commit, recover, and still see the old tuple; a salt mismatch is `Error::Corruption` only when the chain contains a `COMMIT` and is not replayed; no `COMMIT` drops the WAL and trusts the main file; a missing WAL and a zero-length WAL are both trusted, and a zero-length file is not treated as unlinked; commit past the checkpoint threshold, commit one more transaction, crash, recover, and read that post-checkpoint tuple back (the second commit wrote a new `RELSWAL` header before its frames); `SyncMode::Normal` checkpoint `fdatasync`s the WAL before truncating it, so an acknowledged commit is not dropped; read-only open of a non-empty WAL is `Error::NeedsRecovery` and does not `pwrite`; B+tree search of keys `1`, `2`, `3` after a split on separator `2`. Relation memcomparable order includes `{ "aa" }` before `{ "b" }`, and `({ "aa" }, 0) < ({ "aa", "b" }, 0)` for heading `{ r RELATION { a Text }, n Int }`, with the `0x01` / `0x00` framing so the following `Int` is not compared with the longer relation's next tuple. Parser fixtures include `status = city` as a scalar comparison and `S EQ SP` as relation equality. The header and a checksum-valid page 0 frame are `fdatasync`ed, then crash before the main-file `pwrite`. Recovery returns the previous tuples and does not return `Error::Corruption`. Incarnation commit, crash after recovery has replayed page 0 and before it truncates the WAL, recover again, and read the committed tuple. That second open still matches salts: the logged page 0 was stamped with the incarnation salt before the frame was appended, and replay did not put the pre-incarnation salt back. Checkpoint, crash after the main-file `fdatasync` and before the WAL truncate, and open again: the page-0 trailer CRC matches because step 3 recomputed it after setting `checkpoint_covers_wal`, and the committed tuples are readable. Close under torn-prefix mode issues no page-0 write. The step-4 checksum still passes, `wal_salt` is unchanged, and the committed tuples are readable. A transaction that spills past `overlay_spill`, commits, then crashes during recovery after page 0 is replayed, opens again and returns the committed tuples, because the logged page 0 is the stamped image and not the pre-stamp spill generation. SimDisk tears the page-0 `pwrite` of checkpoint step 4, and the page-0 `pwrite` of recovery step 6, to a 512-byte prefix. The trailer CRC is at `page_size - 8`, so the checksum fails and the WAL is still non-empty. Open again, repair from the checksum-valid page 0 frame whose `wal_salt` equals the header salt, replay, and read the committed tuple. A torn page 0 with an empty WAL stays `Error::Corruption`. A salt-mismatched WAL that contains a `COMMIT` stays `Error::Corruption` and is not replayed. Crash after step 5's truncate returns and before `sync_dir`: page 0 was not patched, and the next open returns the committed tuples. Torn-prefix mode during open of a zero-length WAL does not `pwrite` page 0. `wal_salt` stays as checkpoint left it, and the committed tuples are readable. The 512-byte tear of the handshake main-file `pwrite`, after the header and page 0 frame are `fdatasync`ed, repairs from that frame, replays nothing, and returns the committed tuples.

6. **Constraint atomicity.** Multiple assignment that deletes a parent and a child together commits. The same deletes in the wrong order as two statements are tested on all three entry points: `Database::execute_script` rolls the whole script back; `Txn::execute_script` restores only the failed statement and leaves the first statement in the pool; a `transaction` closure that swallows the error and returns `Ok` commits the first statement. A crash between the two statements of an explicit `begin` loses both, because neither has a commit frame.

7. **Index honesty.** After `DeltaInsert`, `DeltaUnion`, `DeltaMinus`, `DeltaDelete`, `DeltaUpdate`, and root swap, every secondary index probe equals the clustered scan, compared as sets. Key inference tests: projecting a known key does not insert `HashDistinct`; projecting a non-key does; `(KL ∪ KR) − J` is a key only when its closure is the whole heading, and `{pno}` on the suppliers join is not that key.

8. **Corruption.** Flip a bit in a synced page other than a repairable page 0, expect `Error::Corruption` on read. Swap two page buffers of equal checksummed content into each other's offsets, expect failure because the page id is inside the CRC. Truncate the file, expect failure on open. A non-empty WAL whose salt is not an intact page 0's salt, and whose chain contains a `COMMIT`, is `Error::Corruption` and is not replayed. The same mismatch with no `COMMIT` drops the WAL and trusts the main file. A torn page 0 with an empty WAL, or with no checksum-valid page 0 frame whose `wal_salt` equals the header salt, is `Error::Corruption`. A torn page 0 with a matching WAL frame is the recovery repair, not this failure.

9. **Limits.** A join whose fuel is set to 100 stops with `Error::Limits(Fuel)`. A hash build past the memory cap stops with `Error::Limits(Memory)`. A 70 KiB tuple is `Error::TupleTooLarge`. Nesting depth 5 is rejected. `open` rejects a zero cap, a memory cap above 1 GiB, `checkpoint_frames` above 1_000_000, and `fuel` outside `1..=2^40`.

10. **Suppliers-and-parts integration test** through the public API only: types, relations, inclusion, inserts, the worked join, multiple-assignment delete, `EXPLAIN` shows an index lookup for `S WHERE sno = Sno("S1")`, dump/load roundtrip of the normative script (one multiple assignment, inclusion included) on a temp file created with `std::env::temp_dir` (no tempfile crate). `CHECK DATABASE` returns a row `kind = "sequential inclusion"` when the probe has no index, and `kind = "low fanout"` when a non-root page is under 40% for a reason other than the single oversized-cell waiver.

11. **Miri**, once there is no `unsafe`, on the interpreter and `SimDisk` pager tests in CI if the project adds CI. Not a reason to add `unsafe`. A `compile_fail` doctest asserts `Database: Sync` does not hold. No `trybuild` crate and no `libc`.

12. **Cancel.** A second thread calls `CancelToken::cancel`. The query thread's next tuple returns `Error::Aborted`.

Differential failure policy: if the interpreter and the executor disagree, the interpreter is presumed right unless the test is one of the documented non-equivalences. Those are fuel errors, boolean short-circuit (the right child of `AND` / `OR` is skipped when the left determines the result), and hash-join build/probe swap (no left-to-right error order across the two inputs). The swap must still run an input that can fail. It is not allowed to delete it. `(T EXTEND { x := 1 / 0 }) JOIN TABLE_DUM` is `Error::Arithmetic` in both the interpreter and the executor. That result is normative. A disagreement outside this list fails the build.

---

## Risks

| Risk | Severity | Mitigation |
| --- | --- | --- |
| Set semantics cause a hidden distinct on every project and the engine is too slow to demo | High | Key inference in v1, with tests that a key-preserving project has `need_distinct: false`. |
| Full `:=` rewrites large relations | Medium | Pattern-match `UNION` / `MINUS` / `UPDATE` into delta plans. Root swap remains the correct fallback. |
| Join order is wrong for a 4-relation join | Medium | Document the left-deep contract. `EXPLAIN` shows it. Do not quietly add a bad associativity search. Fuel caps the damage. |
| CRC32C treated as security | Medium | Security section forbids the claim. Hostile files are a parser problem. |
| Catalog bootstrap drifts from system headings | Medium | One set of Rust constants generates both. Test that `sys.Relations` contains itself. |
| Single-writer surprise | Medium if mis-sold, low for the stated target | Key Decisions and the API type `!Sync`. No shared lock to discover the hard way. |
| RVA scope slips the schedule | Medium | Codec tags and AST variants land early so the format does not break. Execution of `GROUP` is a late PR. Flat relations work before it. Cutting RVA from a pre-stable 0.1 drop does not require a format change if the tags are already reserved; cutting them after a stable 0.2 would. Do not freeze 0.2 before that PR or an explicit deferral. |
| Resident dirty pages versus large transactions | Medium | Past `overlay_spill` the pool drops the Arc and the bytes live only in the append-only spill file until commit. The incarnation stamp reloads page 0 from that spill, patches the salt, recomputes the CRC, and logs the pool image. The spill index is capped at 8 MiB. Recovery never reads the spill file. |
| Short-circuit versus algebraic reorder bugs | Medium | Rewrites do not reorder conjuncts and do not fold away an input that can still raise. Test that a right-hand overflow does not fire when the left `AND` is false, and that `(T EXTEND { x := 1 / 0 }) JOIN TABLE_DUM` is `Error::Arithmetic`. |
| Implementers reintroduce `NULL` as `Option<Value>` in the leaf | High if it happens | `Value` has no `None` variant. Codec has no null tag. `Value::Sum` is a present tagged value, not an absence flag. Reviewers reject `Option<Value>`. Missing information is a relation, a domain value, or a sum the query matches explicitly. |
| A `CASE` arm is skipped or a variant tag is not prefix-free | Medium | Bind rejects a non-exhaustive `CASE`. The memcomparable form leads with a fixed-width variant ordinal. Interpreter tests cover `Circle < Rect < Point`, a unit variant followed by an `Int`, and a guard that does not count as coverage. |
| General boolean constraints cut from v1 | Low once explicit; medium if a caller assumes every `CONSTRAINT` is checked | Keys ship with single-target writers. Inclusion ships with multiple assignment and restores `stmt_undo` on failure. Arbitrary boolean evaluation is not a v1 PR and is not a 0.2 gate. The bound-blob version byte stays 1, so a post-0.2 evaluator is not a format break. Document the cut on `Database`. |

---

## Open Questions

All three are resolved.

1. **Exclusive single-process locking.** Resolved: acceptable for the first embedder. v1 keeps `File::try_lock`, one transaction at a time, and isolation among processes that honor the lock. Rationale: a CLI against a file a long-lived process already has open is a later design, not a flag on this lock.

2. **Arbitrary boolean `CONSTRAINT` expressions.** Resolved: keys and inclusion dependencies are enough for format-stable 0.2. Rationale: ship keys and inclusions, keep the bound-blob codec able to represent a general predicate, and do not make general boolean evaluation a v1 gate, so 0.2 may freeze without it.

3. **Backup.** Resolved: `backup` on the live `Database`, plus logical dump and load, is enough for v1. Rationale: no second-process hot backup; copying the file while another rels process holds the lock stays unsupported.

These three questions are resolved. Everything else in Key Decisions is closed for v1 unless implementation discovers a concrete invariant bug.

---

## References

- E. F. Codd, "A Relational Model of Data for Large Shared Data Banks," *Communications of the ACM* 13(6), 1970. Relations as sets of tuples; the Information Principle's root.
- C. J. Date and Hugh Darwen, *Databases, Types, and the Relational Model: The Third Manifesto*, 3rd ed. No duplicates, no `NULL`, headings as types, relational assignment, type orthogonality.
- C. J. Date, *SQL and Relational Theory*, 3rd ed. The concrete critique of SQL this design refuses to re-implement, and the suppliers-and-parts examples the integration test should echo without copying textbook prose.
- C. J. Date, *Database Design and Relational Theory*. Decomposition as the alternative to nulls.
- Hugh Darwen and C. J. Date, Tutorial D language definitions collected in the Manifesto and in Darwen's *An Introduction to Relational Database Theory*. Prior art for syntax, not a compatibility target.
- Dave Voorhis, Rel (https://reldb.org). A Tutorial D implementation. rels is not file-compatible or language-compatible with it.
- Project:M36, Andl, Dee. Other D-family implementations. Useful as prior art for `GROUP` and multiple assignment; none is the deployment model here.
- SQLite file format and WAL documentation (https://sqlite.org/fileformat.html, https://sqlite.org/wal.html). Prior art for an embedded B+tree, freelist trunks, and a frame-structured WAL. Not a semantic model. rels does not reuse the SQLite on-disk format, the SQL language, or `-shm`.
- PostgreSQL `full_page_writes` and WAL redo of torn pages. Prior art for "log a full page image so torn writes are irrelevant."
- C. Mohan et al., ARIES. Considered and not implemented; the durability section says why.
- Goetz Graefe, "Volcano — An Extensible and Parallel Query Evaluation System," *IEEE Transactions on Knowledge and Data Engineering*, 1994. The iterator model.
- Rust reference, edition 2024. The implementation language already chosen by `/home/shun/Rust/rels/Cargo.toml`.

---

## PR Plan

Thirty pull requests. The split is deliberate: DDL, the three writer plans, spill, external sort, and the compiler order Bind → Lower → Rewrite → Physical each have a PR, and no PR is the whole algebra or the whole constraint system. Each one leaves `cargo test` green and the crate buildable. A later operator that is not implemented yet returns `Error::Unsupported` rather than a wrong result. Dependencies point only at earlier PRs. The hello-world binary prints `rels::VERSION` from PR 1 and becomes the CLI in PR 30. General boolean constraint evaluation is not in this sequence. It is named after PR 30 as a post-0.2 follow-up and is not a v1 PR.

Public API grows only when the semantics behind it exist. No public insert ships before secondary indexes are maintained. No public `query` ships before the executor can run a scan. `bootstrap` is not a second transaction type.

### PR 1 — Library skeleton, errors, values

- **Files:** `Cargo.toml` (description only if touched), `src/lib.rs`, `src/error.rs`, `src/limits.rs`, `src/value.rs`, `src/main.rs`
- **Depends on:** none
- **Changes:** Library target. `Error` / `ErrorKind` including `Arithmetic`, `NeedsRecovery`, `TupleTooLarge`, and `Aborted`. `Value`, `Tuple`, `Heading`, `TypeRef`, `RelationValue` as a `BTreeSet`. `Value::Sum { type_id, variant_ord, fields }` with `Ord` by type id, then variant ordinal, then fields. No float and no `Option` null. `main.rs` prints `rels::VERSION`. Tests for heading equality and total order, including `Circle` before `Rect` before `Point`.

### PR 2 — Surface AST and canonical printer

- **Files:** `src/ast/mod.rs`, `src/ast/print.rs`, `src/lib.rs`
- **Depends on:** PR 1
- **Changes:** Statement and expression enums, including `Statement::Writes` and the three assignment forms. `ScalarExpr::Attr { qualifier, name }`. `TypeDef::Union` with `params`, `TypeRef::Named` with `args`, `ScalarExpr::Construct`, `ScalarExpr::Case`, `BoolExpr::Is`, and `Pattern`. No `Literal::Dec`. Identifier validation and the canonical ASCII printer. The printer spells constructors `Type::Variant` or `Option<Int>::Some` with no spaces in the type application, and prints `{ radius }` when the binder name equals the field. Hand-built trees only. No parser.

### PR 3 — Query builder

- **Files:** `src/builder.rs`, `src/lib.rs`
- **Depends on:** PR 2
- **Changes:** One `RelBuilder` method per `RelExpr` variant, returning nodes. `extend` is one item and chains sequentially. `extend_all` is one simultaneous node. Statement constructors (`assign`, `insert`, `delete`, `update`, `type_def`, `union_type`, and the other DDL arms) return `Statement`. Scalar constructors `construct`, `case_expr`, and `is_variant` return nodes. `CheckedRel` mirrors the same methods and returns `Result`. Tests: a simultaneous extend does not see its sibling, a chained extend does, and `finish` equals a hand-built tree of the same query (the parser equality lands in PR 20).

### PR 4 — Interpreter, core algebra

- **Files:** `src/exec/interpret.rs`, `src/exec/mod.rs`
- **Depends on:** PR 1, PR 2
- **Changes:** Evaluate surface `RelExpr` against `HashMap<Ident, RelationValue>` for join, restrict, project, rename, extend, union, minus, intersect, matching, Dee, and Dum. Also evaluate `Construct`, `Case`, and `Is` inside scalar expressions. A hand-built non-exhaustive `Case` returns `Error::Internal`. No group, summarize, or wrap. Fixed-seed metamorphic identities for this subset, including `r UNION r = r`. This is the start of the oracle, not the storage executor.

### PR 5 — Interpreter, summarize, group, wrap

- **Files:** `src/exec/interpret.rs`
- **Depends on:** PR 4
- **Changes:** `SUMMARIZE` (empty grand aggregate included), `GROUP`, `UNGROUP`, `WRAP`, `UNWRAP`, with the headings in the language section. `UNGROUP` of an empty RVA drops the outer tuple. A nested name that collides is a type error. Still no pager.

### PR 6 — Pages, checksums, storage trait

- **Files:** `src/storage/vfs.rs`, `src/storage/checksum.rs`, `src/storage/page.rs`, `src/storage/mod.rs`
- **Depends on:** PR 1
- **Changes:** `Storage` with `sync` and `sync_dir`, plus `create`, `unlink`, and `truncate`. `FileStorage` and `SimDisk`. `SimDisk` records metadata operations so a crash can land between a main-file sync, a WAL truncate, and a directory sync. Page trailer CRC32C includes the page id. Page 0 encode/decode, including `wal_salt`, `next_txn_id`, and `checkpoint_covers_wal`. Tests: bit flip, wrong page id, torn write, endian marker, unsynced bytes dropped, unsynced unlink not durable.

### PR 7 — Buffer pool and freelist

- **Files:** `src/storage/pager.rs`, `src/storage/freelist.rs`
- **Depends on:** PR 6
- **Changes:** One pool map. Clock eviction drops a clean unpinned Arc only. `alloc` evicts any existing Arc for a reused id before installing a zero image. Freelist trunk layout at offsets 32 and 36. File growth by whole pages. A test-only method may write a page so the pool is exercisable; the production commit path does not use it, and PR 8 stops calling it outside tests. A write that COWs a spilled page into the pool drops that id from `spill_index`; the undo `SpillLoc` still names the older generation. Tests: update after read keeps the new image in the pool; free, reallocate, abort, and the old image is restored from undo.

### PR 8 — WAL, salt, spill, recovery

- **Files:** `src/storage/wal.rs`, `src/storage/pager.rs`
- **Depends on:** PR 7
- **Changes:** 64-byte WAL header, frame layout, chain CRC starting at `header_crc`. The incarnation handshake copies the main file's committed page 0, patches only `wal_salt` and `checkpoint_covers_wal`, and recomputes the CRC. It `fdatasync`s a `RELSWAL` header and one checksum-valid page 0 frame of that image before it `pwrite`s the image to the main file. It does not `pwrite` the pool's dirty page 0. After that main-file `fdatasync` returns `Ok`, the same salt and the cleared flag are written into the visible page 0, whether it is resident or a spill generation. The stamp recomputes the trailer CRC, installs the Arc in the pool, and deletes the `spill_index` entry so the pre-stamp spill bytes are not logged. `page_count`, `freelist_head`, `next_txn_id`, and catalog roots stay as the transaction set them. An existing `txn_undo` entry for page 0 is not replaced. The append loop logs one image per page id and uses the pool image when both exist. A failed WAL `fdatasync` of the header and handshake frame does not `pwrite` the main file and does not stamp the pool. Restoring the pre-handshake image runs only when this commit `pwrite`d the salt and the remaining WAL prefix contains no `COMMIT`, and that restore is `fdatasync`ed while the handshake frame is still present. A later commit truncates back to the previous `COMMIT` and does not change main-file `wal_salt`. An empty WAL is not salt-cleared. Checkpoint truncates the WAL to length 0 and does not unlink it. On the page 0 bytes it copies, it sets `checkpoint_covers_wal`, does not change `wal_salt`, and recomputes the trailer CRC. The WAL frame is not modified. Close does not `pwrite` page 0; it leaves the checkpoint image and unlinks the zero-length WAL. Replay recomputes the CRC after it writes commit-frame `page_count` and `next_txn_id`. Recovery steps 2 and 5 trust an empty WAL and do not clear salt. The next dirty commit runs that handshake, then stamps the pool page, and only then appends the transaction's frames. Commit keeps the new pool Arcs, then publishes the WAL index. Abort restores `txn_undo`, including spilled generations, and truncates to `committed_page_count`. Spill is append-only, drops the Arc, and is capped (resident dirty bytes and an 8 MiB index). `SyncMode::Normal` has no timer thread; checkpoint `fdatasync`s the WAL before copying pages and before truncating. Failed frame `fdatasync` truncates the WAL to the end before that commit's frames. It restores the pre-handshake page 0 only for the commit that `pwrite`d the salt when no `COMMIT` remains, and a later commit does not change main-file `wal_salt`. It rolls the pool back through `txn_undo` so the incarnation salt does not remain in memory, and poisons only if that cleanup fails. Read-only open of a non-empty WAL returns `Error::NeedsRecovery` and does not `pwrite`. Commit-frame `page_count` wins over a replayed page 0. `next_txn_id = max(replayed, txn_id + 1)`. Tests named in the buffer-pool and testing sections, including delete, reuse, crash before commit, old tuple remains, commit-after-checkpoint recovery, the header and a checksum-valid page 0 frame are `fdatasync`ed, then crash before the main-file `pwrite`; recovery returns the previous tuples and does not return `Error::Corruption`; the double crash: incarnation commit, crash after recovery has replayed page 0 and before it truncates the WAL, recover again, and read the committed tuple; checkpoint then crash after the main-file `fdatasync`, open again, and pass the page-0 checksum; and a commit that spills past `overlay_spill`, then a crash during recovery after page 0 is replayed, still returns the committed tuples; the SimDisk torn 512-byte prefix of the checkpoint step-4 page-0 `pwrite` and of the recovery step-6 page-0 `pwrite`, then open again, repair from the matching page 0 frame, and read the committed tuple; crash after step 5's truncate and before `sync_dir`, with page 0 unpatched, and read the committed tuples; close under torn-prefix mode issues no page-0 write, the step-4 checksum still passes, `wal_salt` is unchanged, and the committed tuples are readable; open of a zero-length WAL also does not `pwrite` page 0; and the 512-byte tear of the handshake `pwrite`, which repairs from the frame and replays nothing. A salt-mismatched WAL that contains a `COMMIT` stays `Error::Corruption`. One `pub(crate)` `commit_frames` helper. No `Txn` type yet.

### PR 9 — Tuple codec and memcomparable keys

- **Files:** `src/storage/codec.rs`
- **Depends on:** PR 1
- **Changes:** Tagged tuple encoding, nested tags, depth and 64 KiB tuple cap, `Error::TupleTooLarge`. Tag 9 is a sum: `type_id`, `variant_ord`, `field_count`, then fields in declaration order. Memcomparable text and bytes with the escape table (empty, `"a"`, `"ab"`, `"a\0"`, `"a\0b"`). Tuple order is ordinal order. A sum key leads with a big-endian variant ordinal and does not store the type id. A relation encoding precedes each sorted tuple with `0x01` and ends with `0x00`, so it stays prefix-free when another component follows it. No length prefix. Order tests against `Value: Ord`, including `{ "aa" }` before `{ "b" }`, `({ "aa" }, 0) < ({ "aa", "b" }, 0)`, and a unit variant followed by an `Int` sorting before a later variant followed by that `Int`. Depth 5, including sum nesting, is `Error::Limits(Depth)`.

### PR 10 — B+tree and overflow

- **Files:** `src/storage/btree.rs`
- **Depends on:** PR 8, PR 9
- **Changes:** Cell `i` is `(separator_i, left_child_i)`. Search sends a key equal to a separator to the right. On-page cell cap is 40% of usable space; a non-root page that holds only one legal oversized cell may be underfull. Overflow kind 3 starts at offset 32. Keys `1`, `2`, `3` search test. No parent pointers. `insert_unique` exists and is not used for union or minus. Durability: split, commit, crash, recover, search. Rollback: split, crash before commit, key absent.

### PR 11 — Catalog bootstrap helper

- **Files:** `src/catalog/mod.rs`, `src/catalog/bootstrap.rs`
- **Depends on:** PR 10
- **Changes:** `bootstrap(pager) -> roots` only. Hardcoded system headings, header slots, rows that describe the system relations, committed through PR 8's `commit_frames`. Includes `sys.Variants` at page-0 offset 104, `sys.VariantFields` at offset 108, `sys.TypeParams` at offset 112, and `sys.TypeArgs` at offset 116. Inserts the `Option` template at type id 10: `None`, and `Some { value T }` with `field_kind = param`. No instantiation rows yet. No `Txn`, no second commit API, no user DDL. Test: the helper's roots match the header slots and `sys.Relations` contains the system names. `sys.Relations` has no `tuple_count` column.

### PR 12 — Database handle and transactions

- **Files:** `src/txn.rs`, `src/lib.rs`
- **Depends on:** PR 8, PR 11
- **Changes:** `open` / `create`. Linux `O_NOFOLLOW` via `custom_flags(0x20000)`. Mode `0o600`. `File::try_lock` with the 50 ms `busy_timeout` loop. `PhantomData<Cell<()>>` so `Database` is `Send + !Sync`. `Drop` unlocks and does not checkpoint or unlink the WAL. `close` checkpoints, does not `pwrite` page 0, leaves the step-4 image, and unlinks the zero-length WAL. Close under torn-prefix mode issues no page-0 write. The step-4 checksum still passes, `wal_salt` is unchanged, and the committed tuples are readable. Read-only open of an empty WAL does not clear salt. Create calls `bootstrap`. Empty commit and checkpoint. Read-only plus a non-empty WAL is `Error::NeedsRecovery`. Orphan spill and temp cleanup. No public query and no public insert.

### PR 13 — Internal point DML and index maintenance

- **Files:** `src/storage/btree.rs`, `src/catalog/mod.rs`, `src/txn.rs`
- **Depends on:** PR 12
- **Changes:** `pub(crate)` insert, delete, and get-by-clustered-key. Every secondary index is maintained. Root `tuple_count` is the only cardinality. `pub(crate)` create of one user relation allocates its trees and writes catalog rows in the same commit. Tests: secondary probe matches clustered scan after insert, delete, and non-key update; a duplicate key is `Error::Constraint`; a crash mid-batch loses only the uncommitted transaction. This is not the Rel DDL language.

### PR 14 — Bound operators and binder

- **Files:** `src/logical/mod.rs`, `src/logical/bind.rs`, `src/exec/interpret.rs`
- **Depends on:** PR 2, PR 5
- **Changes:** `logical::Bound` and `logical::Op` as specified under Bound operators. Bind returns `Bound`. Write arms are still `Insert`, `Delete`, `Update`, `Assign`, and `Writes`. This PR does not emit `Delta*`. Bind a surface tree against a hand-built `CatalogSnapshot`. Heading and type checks, correlation rejection (`Unsupported` for a qualified attribute or an outer name), parameter positions (`$1` is index 0, `:name` follows the highest `$n`, `$0` is a parse error once the parser exists; the binder rejects a zero index). Intern `Option<Int>` as its own type id with substituted variant rows. Reject a bare `Option::None`, a wrong arity, and depth above 8. `CASE` exhaustiveness, unreachable arms, constructor field checks, and arm-binder scope. A guard does not cover a variant. An omitted pattern type argument uses the scrutinee's instantiation. Retarget query evaluation onto `Bound` and route the PR 4 and PR 5 tests through it. One oracle. No pager.

### PR 15 — Key inference and derived ordinals

- **Files:** `src/logical/keys.rs`, `src/logical/bind.rs`
- **Depends on:** PR 14
- **Changes:** The closed key rules. Unlisted operators are unknown. Join only keeps a side's keys when the shared attributes contain a key of the other side. Derived ordinals from the inductive table. Tests: a key-preserving project does not need distinct; a non-key project does; join does not invent `(KL ∪ KR) − J`; projection list order is the ordinal order.

### PR 16 — Bound blob codec

- **Files:** `src/logical/codec.rs`
- **Depends on:** PR 14
- **Changes:** Version byte 1, then the named fields of `logical::Op`, using relation ids and attribute ordinals only. The same codec encodes a type-constraint predicate, including `Construct`, `Case`, and `Is`, because a sum constraint is a `CASE` over `value`. Roundtrip tests. A different version byte is `Error::UnsupportedVersion`. The version byte bumps if the enum's tags change before 0.2. The same version-1 tags can represent a general boolean predicate (comparison, `AND` / `OR` / `NOT`, uncorrelated `EXISTS`, relation comparison, `CASE`, `IS`). Do not drop that ability. v1 does not add a database-constraint evaluator; the post-0.2 follow-up reuses this byte. Type constraints do run in v1.

### PR 17 — Lowering

- **Files:** `src/logical/lower.rs`
- **Depends on:** PR 14, PR 5
- **Changes:** This PR runs before any rewrite. Input is `logical::Bound`. Output is `logical::Op`. `Insert` lowers to `DeltaInsert`. `Assign` of `R UNION expr` lowers to `DeltaUnion`. `Assign` of `R MINUS expr` lowers to `DeltaMinus`. Hand-written union and minus do not become `DeltaInsert` or key-delete. Bare `Delete` and `Update` lower with predicate true. Other assignments lower to `Replace` or `MultiWrite`. Target at most once. Right-hand sides see the pre-statement snapshot. Interpreter tests: `S := S UNION S` is a no-op; `S := S MINUS S` is the empty relation of S's heading; minus of a same-key different payload keeps S; `INSERT` of an existing tuple errors; bare `DELETE` and bare `UPDATE`.

### PR 18 — Logical rewrites

- **Files:** `src/logical/rewrite.rs`
- **Depends on:** PR 17, PR 15
- **Changes:** Fold, push restrict, drop attributes that are unused and not required for cardinality, Dee/Dum and `x MINUS x` only when the discarded input is a literal or proved error-free, rename merge, iteration cap, node cap. Do not reorder conjuncts. Do not delete an input that can still raise. Build/probe swap is not this PR's job. Regression: `(T EXTEND { x := 1 / 0 }) JOIN TABLE_DUM` is `Error::Arithmetic` before and after rewrite. Interpreter of the plan equals interpreter of the rewritten plan on the generator corpus.

### PR 19 — Physical planner

- **Files:** `src/physical/mod.rs`, `src/physical/cost.rs`
- **Depends on:** PR 18
- **Changes:** Query operators and the writer nodes `DeltaInsert`, `DeltaUnion`, `DeltaMinus`, `DeltaDelete`, `DeltaUpdate`, `Replace`, and `MultiWrite`. Order-preservation column. `MergeJoin` and `StreamAggregate` only when that column says the inputs are ordered; otherwise hash. `NestedLoop` for `TIMES` and for a natural join with no shared attributes, with no 64-tuple exception. `Sort` is inserted only to feed `MergeJoin` or `StreamAggregate`. Index `start` / `end` are bound scalars. `EXPLAIN` builds its result relation in memory. Executing a plan is still `Unsupported` until the executor PRs. Tests assert operator choice on fixture cardinalities, including a writer plan for `S := S UNION S`.

### PR 20 — Parser

- **Files:** `src/parse/token.rs`, `src/parse/mod.rs`
- **Depends on:** PR 2, PR 14
- **Changes:** Recursive descent for the normative grammar. `postfix` is a loop, not a left-recursive production. `NOT` tighter than `AND` tighter than `OR`. Comparisons non-associative. `||` is `concat`, looser than `+`. `=` and `<>` between scalars, including two bare names, are attribute comparisons. Relation equality of two stored names is `EQ` / `NE`. Both relation-literal forms, including zero tuples when the heading is explicit. Postfix `EXTEND` only. Unary minus. `attr_ref` with an optional qualifier. `$` is a positive integer. `TYPE` ... `UNION`, type parameters, constructors `Type::Variant` and `Option<Int>::Some`, `CASE` / `WHEN` / `IF` guards, and `IS`. Rule 7 distinguishes `status < city` from `Option<Int>::None`. `_` is the wildcard token, not an identifier. No Unicode operator aliases and no `Dec` literal. Key names synthesized `key_0`, `key_1`, ... . Tests: corpus parses to the builder's tree; printer roundtrip of `sname || ", " || city`, of a `CASE` with a unit variant and a payload variant, and of `Option<Option<Int>>::Some { value Option<Int>::None }`; `status = city` is `Cmp`; `status < city` is `Cmp`; `S EQ SP` is `RelCmp`; `shape IS Shape::Circle` is `Is`; random bytes do not panic; a qualified attribute parses and the binder returns `Unsupported`.

### PR 21 — DDL execution

- **Files:** `src/catalog/mod.rs`, `src/txn.rs`
- **Depends on:** PR 13, PR 16, PR 20
- **Changes:** Execute `TYPE` (possrep and `UNION`, including a generic template), `RELATION`, `VIEW`, `INDEX`, `CONSTRAINT` (stored as a bound blob, not evaluated in v1; inclusion checking is PR 28), `DROP`, `RENAME`, and `SET USER_VERSION` through `execute_ast`. A sum writes `sys.ScalarTypes`, `sys.TypeParams`, `sys.Variants`, and `sys.VariantFields` in one statement. The first use of `Option<Int>` or `Tree<T>` interns the instantiation and its substituted fields in that same statement. Self-reference of `Tree<T>` is legal. `Tree<Int>` inside `Tree` and mutual recursion are `Error::Type`. A `CONSTRAINT` on a generic template is `Error::Type`. A monomorphic type constraint is checked at each constructor. `DROP TYPE Option` fails. Each statement bumps `schema_version`. A view writes `sys.Relations` (`kind = view`) and `sys.Views` in the same statement. `DROP VIEW` removes both. `DROP RELATION` on a view is a type error. `DROP TYPE` removes a sum's variant and parameter rows in the same statement and fails if another type's field mentions it. The `sys` qualifier is reserved. Tests call `execute_ast`, not `execute_script`. The crate has no script runner yet.

### PR 22 — Executor core

- **Files:** `src/exec/mod.rs`, `src/exec/expr.rs`, `src/exec/ops.rs`, `src/txn.rs`
- **Depends on:** PR 13, PR 19, PR 5
- **Changes:** `next` for `IndexScan`, `IndexLookup`, `Filter`, `Project`, `HashDistinct`, `Literal`, `Empty`. Scalars, including the operator table, `Construct`, `Case`, and `Is`. An unselected `CASE` arm is not evaluated. `params[0]` is `$1`. Fuel and a cloned `CancelToken` (the token type is completed in PR 29; this PR polls an `AtomicBool` the test sets). Streaming `Cursor` and `query_ast`. Join, sort, and writer nodes return `Error::Unsupported`. Differential tests on scans, restricts, projects, and a `CASE` that reads a sum-valued attribute. `IS` stays a filter. It is not an index bound.

### PR 23 — Sort and external runs

- **Files:** `src/exec/ops.rs`, `src/storage/vfs.rs`
- **Depends on:** PR 22
- **Changes:** In-memory sort within `sort_memory`, then sorted runs in `foo.rels-tmp`, merged. This is the only operator that creates an order the input did not have. Tests: a run spills, a crash or abort unlinks the temp file, and the merged order matches `Value: Ord`.

### PR 24 — Joins and set operators

- **Files:** `src/exec/ops.rs`
- **Depends on:** PR 23
- **Changes:** `HashJoin`, `MergeJoin` (only on an ordered input, inserting `Sort` when the planner said so), `IndexNestedLoop`, `NestedLoop`, semi and anti, `HashUnion`, `HashMinus`, `HashIntersect`. Memory caps. Differential tests, including the worked join. Fuel stops a cartesian product. Build/probe swap does not suppress an error.

### PR 25 — Extend and summarize

- **Files:** `src/exec/ops.rs`, `src/exec/expr.rs`
- **Depends on:** PR 24
- **Changes:** `Extend`, `HashAggregate`, `StreamAggregate` on an ordered grouping key. Empty-group rules: grand aggregate is one row; `COUNT` is 0; `SUM` / `MIN` / `MAX` of an empty group are `Error::Arithmetic`. Differential tests.

### PR 26 — Group, ungroup, wrap, materialize

- **Files:** `src/exec/ops.rs`
- **Depends on:** PR 25, PR 9
- **Changes:** `Group`, `Ungroup`, `Wrap`, `Unwrap`, `Materialize` for `WITH`. Nested values roundtrip through a base relation under the 64 KiB budget. Differential tests against PR 5's headings.

### PR 27 — Single-target writers and keys

- **Files:** `src/txn.rs`, `src/exec/ops.rs`
- **Depends on:** PR 17, PR 26, PR 13
- **Changes:** Execute `DeltaInsert`, `DeltaUnion`, `DeltaMinus`, `DeltaDelete`, `DeltaUpdate`, and `Replace` for one target. Key checks use `insert_unique` only for insert and replace. Public single-target writes through `execute_ast`. Statement savepoints via `stmt_undo`. Not inclusion and not `MultiWrite`. General boolean database constraints are not evaluated in this PR or in any later v1 PR. Tests from PR 17 now also run on the executor, plus a crash before commit loses the write and secondary indexes match.

### PR 28 — Multiple assignment, inclusion, scripts

- **Files:** `src/txn.rs`, `src/exec/ops.rs`, `src/parse/mod.rs`
- **Depends on:** PR 21, PR 27, PR 20
- **Changes:** `MultiWrite`. Inclusion requires equal headings and probes on the shared names. A false inclusion restores `stmt_undo`. v1 does not evaluate a general boolean database constraint. `Database::execute_script` is the only autocommit wrapper. `Txn::execute_script` does not commit; on error it restores `stmt_undo` and leaves earlier statements. `transaction` commits iff the closure returns `Ok`. Tests: all three entry points on a two-statement inclusion failure; one multiple assignment that deletes parent and child together commits.

### PR 29 — Prepare, observer, backup, check, cancel

- **Files:** `src/txn.rs`, `src/observe.rs`, `src/lib.rs`
- **Depends on:** PR 21, PR 28
- **Changes:** `prepare` / `execute`. Cache of at most 16 plans, keyed by canonical printer output plus the parameter type list, dropped when `schema_version` changes. `OpenOptions.observer` receives `Recovered` and open-time `Corruption`. `backup` on the live `Database` after checkpoint. `CHECK DATABASE` rows for structural faults, `sequential inclusion`, and `low fanout`. It does not evaluate a general boolean database constraint. `read_only` rejects checkpoint, backup, sync, commit, DDL, and DML. `CancelToken` is `Clone + Send + Sync`; a second thread's `cancel` makes `next` return `Error::Aborted`. Stale `Prepared` returns `Error::SchemaChanged`.

### PR 30 — CLI, dump, load, rustdoc

- **Files:** `src/main.rs`, `tests/suppliers.rs`
- **Depends on:** PR 20, PR 29
- **Changes:** `exec`, `check`, `checkpoint`, `dump`, `shell`. Dump and load use the normative script: types, empty relations, indexes, constraints, one `Statement::Writes` in `rel_id` order, then views. Suppliers roundtrip includes the inclusion constraint. Rustdoc on `Database` states the injection rule, the advisory lock, `SyncMode::Full`, `Drop` versus `close`, format instability before 0.2.0, and that v1 enforces keys and inclusion dependencies but does not evaluate a general boolean `CONSTRAINT`. A `compile_fail` doctest shows `Database: Sync` does not hold. `src/main.rs` no longer prints hello and exits.

### Post-0.2 follow-up — General boolean constraint evaluation

Not one of the v1 PRs, and not a dependency of PR 29 or PR 30. Not required for the crate to build, and not a gate for format-stable 0.2. After 0.2, evaluate every stored boolean database constraint against the post-statement pool, using the version-1 bound blob from PR 16. No "provably independent" skip. A false result restores `stmt_undo`. Do not bump the blob version to do it. Do not delete the codec.
