# TODO

Features that fit the model rels already committed to. Rel's larger language is a different product. Items here are not scheduled work and do not change the v1 decisions in DESIGN.md.

## Later

### `rel!` macro

A separate crate can wrap `Program::parse`. It lowers to the same AST.

## Out of scope

These stay with Rel, or with a decision already recorded in DESIGN.md: inheritance, multiple possrep components, `RATIONAL`, `ORDER` returning an `ARRAY`, outer join, triggers, and a server or a GUI. Each one contradicts total `Ord`, two-valued logic, one process, one file, or the host owning application code.
