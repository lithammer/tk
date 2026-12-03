# Coding Standards

## Rust

Use idiomatic Rust. Prefer enums for domain states and `Result<T, E>` for
fallible operations. When a SQL CHECK constraint enumerates text values,
represent them with a Rust enum whose `text()` method owns the SQL spelling.

When a type depends on evidence from a future Backend Adapter, defer its
shape until that consumer exists.

## Timestamps

Use `jiff::Timestamp` for timestamps in Rust read models. Parse SQLite text
with `store::read_timestamp` when reading a row, and format it at the output
boundary. Keep stored timestamps in the existing UTC ISO format. Tests that
check stored bytes may assert raw strings.

In review, check timestamp fields added to read models for `String` or `&str`
and check that new timestamp reads use the shared parser.

## Store indexes

Name a query whose `EXPLAIN QUERY PLAN` uses the index before adding one.
Drop an unused index so future table rebuilds do not carry it forward.

## Shared APIs

When a shared API changes, including a test helper, inspect callers for
each distinct setup pattern. For optional dependencies and setup builders,
identify a caller that needs the default state. Make dependencies required
at construction when every caller needs them.

For each new mutable borrow, trace the state change and check whether it
belongs to construction or the called operation. Keep required setup in
construction and helper effects within the helper's stated purpose.

## Contracts

Check terminology in `GLOSSARY.md` and behavior against the relevant ADRs
and tests at the affected boundary.
A change's Ticket (`tk show <id>`) records its agreed design; read it before
flagging a behavior the Ticket chose.

CLI output, exit codes, SQL schema, and stable diagnostics are contracts.
Change them deliberately. When a change revises a recorded decision,
update its ADR in the same change.

### Store formats

For persisted payload changes, including JSON-only changes, check that the
new binary reads old rows and that an already-open older binary cannot see
the new format. See [ADR-0024](docs/adr/0024-auto-apply-forward-migrations-on-open.md).

Set `Migration::foreign_keys` to `ForeignKeys::Off` for table rebuilds. The
migration runner checks foreign keys before commit. Recreate affected
indexes and triggers, including triggers on other tables that reference the
rebuilt table. Test from a Store at the previous schema version. Compare
distinct values in each copied column before and after the migration, and
check that the indexes and triggers survive.

## Tests

Keep each contract's main proof at its owning boundary. A second layer needs
a distinct risk, such as argument wiring, process failure, or transaction
rollback. Carry unique assertions into the keeper before removing a test.

Make the condition under test decide the result. A blocked Ticket must
otherwise win selection; a timestamp must differ from the stored value;
a preservation test needs existing data. Before asserting that output or
rows are absent, check the expected outcome and prove the intended path ran.

## Code Documentation

Document public APIs and important private boundaries where they carry
contracts, ownership, lifetimes, invariants, or external effects.

Use the project's domain vocabulary. Keep ADR pointers and comments that
explain constraints the code cannot show. Remove comments that narrate
implementation history or restate the code.

Prefer a clear name, type, or structure over an explanatory comment.
Write comments in short, direct sentences.

## CLI Output

In read commands, use one blank line between sections that appear. Start
with content and end nonempty output with a single newline.

When a change affects CLI output, inspect a representative rendered example
alongside the diff. Check wording, wrapping, section structure, and whether
the output serves the command's documented purpose.

For conditional output, inspect examples that exercise the changed
conditions. Distinguish prose wrapping from intentionally unwrapped data
rows.

When a change writes output during an operation that holds a shared
resource lock, block the output reader. Verify that another process can
take the lock before the reader drains the output.

Use existing rendering helpers where the output contract matches.
