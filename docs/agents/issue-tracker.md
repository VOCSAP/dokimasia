# Issue tracker: shared team roadmap

Issues and specs for this repo live as cards on the shared team roadmap, reached through the `roadmap_*` MCP tools available in agent sessions. GitHub Issues are not used for internal work.

## Conventions

- One card per issue. `kind` is one of `feature`, `bug`, `debt`, `idea`, `chore`.
- The card `description` holds the issue; the `context` field holds the briefing a future agent needs (scope, files, acceptance criteria, decisions).
- Triage state is the card's `triage` field (see `triage-labels.md`).
- Lifecycle is the card's `status`: `idea` -> `planned` -> `in_progress` (locks the card) -> `done`.
- Dispatch order is the roadmap queue (`roadmap_list` with `order: "queue"`), not the priority grouping.

## When a skill says "publish to the issue tracker"

Create a card with `roadmap_add`, filling `context`.

## When a skill says "fetch the relevant ticket"

Read it with `roadmap_get` and the card id (a unique id prefix is enough).

## When a skill says "comment on the ticket"

Append with `roadmap_append_context`. Never use `roadmap_update` for a note: it replaces the whole `context` field.

## Public repository

Card ids, card contents and roadmap tool output are internal. Do not quote them in commits, code, comments or product docs.
