# Mill Board adapter, version 1

Implementation contract for Mill Board #915 (M4). Code:
`crates/continuum-board`. It builds on the #914 coordinator and does not amend
an approved decision.

## Ownership

Mill Board owns work items, assignments, priorities, task dependencies, columns
and human gates. Converge owns runtime and evidence state (coordinator jobs,
journal artifacts). Nothing is copied into a second source of truth:

- `Card` keeps only what Converge needs to decide whether it may act: id,
  number (absent until the board numbers the card), revision, column, claim
  (any non-blank holder name, kept opaque), dependencies and project. Priority, title,
  body and the rest stay on the board and are not decoded.
- The `Board` port has no write for priority, assignment, dependencies, card
  text, evidence or execution links. Converge can claim, release, comment and
  move; that is all.
- No identifier is invented. A coordinator job names its card by the board's
  own UUID (`JobSpec.subject = mill-board/card/<uuid>`, `card_of` reads it back).
  Orch/BBP execution links (`card_execution_link`) are never written, so no
  Cloud-to-Orch id can be made up here, and dispatch stays with the existing
  shared work in #798.
- Job phases are not mapped onto columns. `report(job)` turns a settled phase
  into comment text (a failure is a `blocker` comment); which column a card
  goes to is the caller's decision under the board's rules.

## Stale and conflicting writes

Every write takes a `Seen { id, rev }`, the revision the decision was made at,
and returns the card as written, whose revision the next write names.

- `move_to` sends Mill Board's `if_rev`, which the board checks inside the same
  write: a move that loses a race is `BoardError::Stale` and nothing is written.
- `claim`, `release` and `comment` have no server fence, so the adapter reads
  the card first and refuses with `Stale` if the revision moved. A write can
  still land between that read and the call; the board's one-holder claim rule
  bounds what that write can be.
- Board refusals are typed from Mill Board's error texts: `Stale`, `ClaimedBy`,
  `NotClaimant`, `Conflict`, `NotFound`; anything else is `Refused` verbatim.
  Only `Transport` and `Unreadable` leave the outcome unknown
  (`nothing_written()` is false): read the card before retrying.
- A move that takes a listed human gate, or jumps over one by an unlisted
  move (Mill Board's `gates_crossed` ranking), is refused locally (`Gate`) with
  no `card_move` call. The workflow is re-read before every move, so a gate an
  admin added since is seen. The board enforces gates as well, but an Admin
  credential may skip them there; Converge never does.
- `McpBoard` knows its own actor. Claim, release and move refuse locally
  (`ClaimedBy`) when someone else holds the card, even where a Triage or Admin
  credential would let the board do it. Releasing an unclaimed card writes
  nothing.
- A JSON-RPC refusal (bad arguments) maps to `Refused`: the board refused
  before writing. The board's "storage error" and "only part of this change
  was saved" texts map to `Uncertain`, which, like `Transport` and
  `Unreadable`, leaves the outcome unknown.
- Comments are checked locally as the board checks them: non-blank, at most
  2 KiB, and a handoff at most 3 non-empty lines and 400 bytes.

## Eligibility

`eligible(workflow, card, deps, me)` answers from the board's own state only:
the card is in a queue or work column, unclaimed or claimed by `me`, and every
dependency card (read by the caller) is in a done column.

## Transport

`McpBoard<C: ToolCaller>` speaks to Mill Board's existing MCP tools
(`board_columns`, `card_get`, `card_claim`, `card_release`, `card_comment`,
`card_move`). `ToolCaller` is implemented for `rusty_mcp_client_native::Client`
(Rusty Mill's first-party MCP client, same pinned rev as the intel-mcp server),
over any of its transports. A registered agent's `Credentials` go on every
write; their `Debug` hides the key. Connecting reads `board_columns` once for
gate checks.

## Validation

`crates/continuum-board/tests/board.rs` runs against a fixture Mill Board: a
real MCP server (`tests/support/fixture.rs`) with the board's revision, claim,
`if_rev`, done and gate rules and its refusal texts, reached over pipes through
the real client. No live card is touched. It covers the full lifecycle (read,
eligibility, claim, start, re-claim, coordinator job to verified, report comment,
hand-off move) with board-owned fields left untouched; every write kind refused
as stale after another agent's write, with nothing written; a move that loses a
race between the adapter's read and its call, fenced by the board; another
holder's claim; a gate refused without a call; open and unknown dependencies;
and a failed job reported as a blocker. Unit tests cover decoding, error-text
mapping, eligibility and credential redaction.

Limitations: claim, release and comment are checked by read-then-write (the
board offers no `if_rev` for them). Reads use `history: "recent"`. Role
capabilities are left to the board to enforce. Only connector credentials
(`agent_id`/`agent_key`) or a fixed authenticated identity are supported; an
unauthenticated board, which wants `actor` and `role` on every write, refuses
every write ("actor is required").
