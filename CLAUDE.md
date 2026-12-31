# CLAUDE.md

TradewindDB is an SQL database engine written from scratch in Rust.

## Keep SPEC.md up to date

[SPEC.md](SPEC.md) is the record of what TradewindDB should do.

**Every prompt must record any changes to the spec in SPEC.md.**

- Read SPEC.md before starting work.
- If a prompt adds, changes or removes a requirement or a design decision, update SPEC.md while handling that prompt, in the same commit as any code that goes with it.
- Edit the section the change belongs to, so that the spec always describes the current intent, and add a line to its change log.
- Record only what has been decided. Put anything undecided under "Open questions", and remove it from there once it is settled.
- If a prompt doesn't change the spec, leave SPEC.md alone.
