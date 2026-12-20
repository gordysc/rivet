# Canvas Architecture

A canvas is a document that several people edit together.
A channel owns at most one main canvas, and a member can also own a standalone canvas.
This document describes the merge design, the alternatives, the locking model, and the multi-server layout.

## Merge Design

Rivet uses a pure-Rust, operation-based CRDT in `rivet-core::canvas_crdt`.
Both `rivet-server` and `rivet-client` share the exact same engine with no external CRDT dependency.
Every client mutation produces one or more idempotent operations inside a `CanvasOp` enum.

Each operation uses a Lamport `Stamp` that pairs a 64-bit logical clock with a replica UUID.
That pair defines a strict total order across all replicas without wall-clock agreement.

### Block Text (RGA)

Each block stores its text as a Replicated Growable Array (RGA).
Each inserted character gets a globally unique `CharId` and points to its left neighbor (`origin`).
Characters that share an `origin` sort in descending `CharId` order.

A pre-order depth-first walk from the root produces the visible string.
Because a newer character has a larger clock than older text, contiguous typing from two concurrent authors does not interleave.
Deleting a character adds its `CharId` to a tombstone set and clears its stored character value.

Tree edges and tombstones grow only by set union.
Therefore, applying the same operations in any order produces the exact same text on every replica.
Replaying a duplicate operation changes nothing.

### Block Order and Attributes

Each block has a stable `CanvasBlockId` and a variable-length base-62 `PositionKey`.
Moving a block computes a new key strictly between its new left and right neighbors.
A six-character suffix derived from the operation `Stamp` prevents collisions when two replicas insert in the same gap.

Live blocks sort by `(position, id)`.
Each block also keeps an independent last-writer-wins register for `alive`, `position`, `kind`, `checked`, `language`, and `embed`.
Because keys are strings instead of linked pointers, two concurrent moves can never create a cycle or duplicate a block.
Concurrent moves of different blocks both apply cleanly, and concurrent moves of the same block pick the higher `Stamp`.

## Alternatives Considered

### External CRDT Crates (Yrs or Automerge)

Yrs and Automerge are proven CRDT engines with compact binary encodings.
We did not adopt them for three reasons.
First, both add large dependency trees and complex update encoders to `rivet-core`.
Second, Rivet needs strict server-side validation of block counts, text limits, URL embeds, and tombstone bounds before persistence.
Third, Rivet needs direct inspection of live blocks to build Postgres full-text search vectors and per-reader embed placeholders.

A focused 500-line RGA plus fractional-index engine meets every requirement with zero new dependencies and full control over bounds.

### Block Base Revisions with Server-Side Text Merge

Another option stores plain text per block with an integer revision and runs a three-way text merge on the server.
We rejected that approach because three-way diffs do not form a commutative monoid.
Offline clients that queue several edits across block moves and text splits can diverge or lose characters under repeated rebases.
An operation-based CRDT guarantees strong eventual consistency across offline queues, retries, and arbitrary delivery orders.

## Locking, Log Exception, and Compaction

Workspace metadata writes go through `Change` in `change.rs`, which locks the workspace row and appends to `events`.
Live canvas edits are an explicit exception to `Change`.
High-frequency keystrokes must not stall workspace messages or flood the workspace event log.

Instead, `canvases.apply` and `/canvases/{id}/live` lock only the single row in `canvases` with `for no key update`.
They append the batch to `canvas_ops` with a per-canvas `CanvasSeq` and update the materialized `state_json` and `plain_text` columns.
Metadata changes (`create`, `rename`, `duplicate`, `share`, `delete`) still use `Change` so clients receive `CanvasUpdated` and `CanvasDeleted` events.

### Compaction and Bounds

Each snapshot run-length encodes contiguous characters from one replica into a single `RgaRun`.
Deleted runs store only `deleted_len`, never the deleted text bytes.
When `canvas_ops` grows past `COMPACT_AFTER_OPS`, the server deletes older rows and keeps `KEEP_TAIL_OPS` recent entries for incremental catch-up.

Clients behind `min_replay_seq` receive a full `Reload` snapshot.
If tombstones exceed `MAX_DEAD_CHARS` or `MAX_DEAD_BLOCKS`, compaction rebuilds the live tree without tombstones and advances `min_replay_seq`.
Every batch, block count, text length, comment count, share count, and WebSocket frame has a named constant limit.

## Live Sync, Cursors, and Several Servers

Clients open `GET /canvases/{id}/live` for live collaboration.
Each server maintains one in-memory `CanvasFeed` per open canvas while at least one viewer stays connected.
When a server commits to `canvas_ops`, it publishes `Notice::CanvasGrew` over `Bus` (Redis pub/sub across servers).
Every server reads the new rows from Postgres and fans them out to local sockets.

Cursors and active viewer lists stay only in process memory and on `Bus`.
They never write to Postgres.
Each socket rate-limits outbound cursors with `CURSOR_GAP`, caps tracked viewers at `MAX_VIEWERS_PER_CANVAS`, and expires stale entries after `VIEWER_TTL`.
When shares, channel membership, or workspace roles change, `Bus` wakes affected sockets so revoked readers disconnect at once.

## Search Integration

Canvas full-text search fits directly into `search.rs` as `search.canvases`.
The `canvases` table stores a generated `search_tsv` column backed by the existing `rivet_search` configuration and GIN index.
Title lexemes receive weight `A` and live block plain text receives weight `B`.
Queries reuse `Query::parse`, `begin_search`, `build_excerpt`, keyset cursors, and SQL visibility filters.
