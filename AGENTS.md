# Agent Notes

- Read [README.md](./README.md) for the project overview.
- Read [GLOSSARY.md](./GLOSSARY.md) — domain language and model — before changing
  domain language.
- Read [ARCHITECTURE.md](./ARCHITECTURE.md) — module map, boundaries, and
  Repository Store invariants — before changing module boundaries or those
  invariants.
- Read [docs/adr/](./docs/adr/) — recorded design decisions — before revisiting
  them.

Record hard-to-reverse decisions and their rationale in ADRs. Keep
implementation plans in Tickets, current contracts in their owning docs and
code, and completed slice plans in Git history.

## Pre-v1 Development

tk is pre-v1. Choose the best design, even when it breaks existing CLI
behavior, APIs, or recorded decisions. Update callers and affected docs
in the same change; remove superseded code. The exception is live data:
changes that make an existing Repository Store incompatible must provide
a migration path.

## Running `tk`

Before running `tk` in this repo, pick the binary:

- `scripts/tk-main <args>` reads or changes Tickets in the live Repository
  Store. Use it when the `tk` on `PATH` refuses the Store or is not a `main`
  build.
- `scripts/dev-tk <args>` runs this worktree's build against a scratch Store
  under `target/dev-tk`.

Only a `main` build may open the live Store: a branch build that adds a
migration upgrades it on first open, and every older binary then refuses it
(ADR-0024).

If `scripts/tk-main` reports a newer Store schema after fetching
`origin/main`, record each pending Ticket edit in the handoff with its
Ticket ID and exact change. Replay the edits with `scripts/tk-main` when
a compatible build lands on `origin/main`.

## Evidence About External Tools

tk shells out to external CLIs, and they are open source — `gh` is `cli/cli`
over the `cli/go-gh` API layer.

**Their source is the primary source for how they behave.** A probe observes one
instance; the primary source settles what is possible. Read it at the tag
matching the installed version, and say which of the two a spike, fixture, or
classifier claim rests on. A claim that some behaviour is impossible or
unobservable rests on the primary source.

Run probes that write to GitHub in the private sandbox
`lithammer/tk-gh-playground`; `lithammer/tk` holds real work.
