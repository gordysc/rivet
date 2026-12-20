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

Between cleanups, tree edges and tombstones grow only by set union.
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

Rivet implements the RGA and fractional indexing in core so both sides can use the same limits.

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
A restore can change the title. It locks the workspace through `Change` before locking the canvas.
It logs `CanvasUpdated` with the restored summary and folds its operations like a live edit.

A share removal sends `CanvasAccessChanged` to the previous audience.
Readers refresh their list because ownership or another share can still give access.
One channel event covers its members. Public channels also reach regular members who have not joined.
Only canvas deletion sends `CanvasDeleted`.
On replay, the gateway leaves out each `CanvasUpdated` for a canvas that the reader cannot open now.

A live edit locks its canvas and then the files it shows.
Channel deletion uses the same order, because it also deletes the channel's canvas.

### Compaction and retries

A snapshot groups adjacent characters from one replica into runs.
A deleted run stores its length without the deleted text.
The server folds the operation log after 100 batches and keeps the newest 50.
A client behind the replay window gets a full snapshot.

Character cleanup also changes the shape of the tree. The server walks each affected block in display order.
It links the surviving characters into a chain with the same IDs and drops deleted blocks.
The new chain has exactly one traversal order. The snapshot also retains the highest clock, including clocks from discarded nodes.

The same transaction advances `min_replay_seq` and replaces the final batch with an empty marker.
Clients cannot send empty batches. Each server sees the marker or a gap when it follows the database log.
Each affected socket checks access again and loads the new base before it receives later edits.
An acknowledgement stops retries. Only a snapshot or delivered log entry moves the replay cursor.
This prevents an early acknowledgement from skipping cleanup.

The server accepts edits in dependency order. It refuses missing anchors, unknown delete targets and edits to absent blocks.
HTTP returns a conflict. Live sockets receive a fresh snapshot.
On reload, the client replays its queue in order and keeps the original batch IDs.
An insert with a missing anchor uses the closest surviving predecessor in the old display order that predates the insert.
Without one, it starts at the root. Later inserts can still name the first insert by ID.
Deletes target only IDs that remain. If the block disappeared, the client puts pending typing in a new paragraph.
All replicas now share the same base and merge the same accepted operations, including the repaired origins.

Each accepted client batch leaves a receipt with its ID and sequence, even when it changed nothing.
Receipts remain for the canvas lifetime and grow by one small row per batch.
The server checks receipts before applying edits, so a late retry cannot recreate removed text or blocks.
After a lost acknowledgement, the client can temporarily show a pending insert that someone already deleted.
A duplicate live send gets an acknowledgement followed by a snapshot.
On HTTP, discard the acknowledged batch and fetch a fresh snapshot when `replayed` is true.

### Limits

Each batch can delete 8,000 characters across all ranges, including overlaps.
The server checks this budget before expanding any range.
The snapshot holds at most 1,000 blocks and 300,000 character IDs, including deleted blocks, unreachable nodes and pending deletes.
At most 500 blocks and 200,000 characters can be live.
Cleanup counts all text in deleted blocks against its budget.

`MAX_CLOCK_LEAD` allows one million ticks beyond the highest clock at the start of the batch.
That covers five full canvases of offline typing. The last character of a run counts toward the limit.
The upper half of the clock space stays available for local allocation and generated restores.

### File embeds

A live embed grants access only when the editor can already read the file in this workspace.
The server checks new targets before retiring old grants and stores authorized block and file IDs in `canvas_files`.
An unrelated edit cannot authorize a guessed ID. Duplicates and restores check the caller's access again.
Details, thumbnails and downloads use the same rules and check current canvas visibility.
Removing the embed or deleting the canvas retires its grant. History alone gives no file access.
The sweep locks candidate uploads and checks grants again so a simultaneous embed can protect its upload.
Deleting a source message or channel detaches files that a canvas still uses.
Retention does the same when it removes an old message.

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
