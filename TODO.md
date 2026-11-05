# TODO

Features that fit the model rels already committed to. Rel's larger language is a different product. Items here are not scheduled work and do not change the v1 decisions in DESIGN.md.

## Later

### `TCLOSE`

One bounded transitive-closure operator for parts explosions and trees. Fuel caps it. Recursive views and `WHILE` stay out.

### Read-only operators

Inline a scalar or relation operator at bind, the way a view is inlined, so a constraint and a view can share one expression. The host language stays Rust. Control flow, `CALL`, and `EXECUTE` stay out.

### Hash spill

Hash tables error at the memory cap. Spill is the later physical step named in DESIGN.md.

### Join key inference

Key inference does not yet keep a key that survives a join as `(KL ∪ KR) − J`. A projection after that join pays for a distinct.

### `rel!` macro

A separate crate can wrap `Program::parse`. It lowers to the same AST.

## Out of scope

These stay with Rel, or with a decision already recorded in DESIGN.md: inheritance, multiple possrep components, `RATIONAL`, `ORDER` returning an `ARRAY`, outer join, triggers, and a server or a GUI. Each one contradicts total `Ord`, two-valued logic, one process, one file, or the host owning application code.
