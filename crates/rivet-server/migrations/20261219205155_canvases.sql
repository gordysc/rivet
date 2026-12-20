-- Collaborative canvases: documents, per-canvas operation logs, sharing, history versions, and block comments.
--
-- Live document edits lock only their own row in `canvases` (`for no key update`) and append to
-- `canvas_ops`, avoiding the workspace-wide lock and event log (`events`). Metadata changes
-- (creation, rename, sharing, deletion) still go through `Change` so clients can track lists.

create table canvases (
    id               uuid primary key,
    workspace_id     uuid not null references workspaces on delete cascade,
    -- Set for a channel's main canvas (including DMs and group messages); null for standalone canvases.
    channel_id       uuid references channels on delete cascade,
    owner_id         uuid not null references members on delete cascade,
    title            text not null default '',
    -- Monotonic per-canvas operation sequence number.
    seq              bigint not null default 0,
    -- Highest `seq` folded into `state_json` (kept up to date on each edit and compaction).
    compacted_seq    bigint not null default 0,
    -- Lowest `seq` still replayable from `canvas_ops`; clients older than this reload `state_json`.
    min_replay_seq   bigint not null default 0,
    -- Run-length-encoded CRDT snapshot (`CanvasSnapshot`).
    state_json       jsonb not null,
    -- Plain searchable text extracted from all live blocks, maintained on write.
    plain_text       text not null default '',
    -- Full-text index weighting title matches (A) above block body text (B).
    search_tsv       tsvector generated always as (
        setweight(to_tsvector('public.rivet_search', title), 'A') ||
        setweight(to_tsvector('public.rivet_search', plain_text), 'B')
    ) stored,
    -- Sequence and time of the most recent saved history version.
    last_version_seq bigint not null default 0,
    last_version_at  timestamptz,
    created_at       timestamptz not null default now(),
    updated_at       timestamptz not null default now(),
    updated_by       uuid not null references members on delete cascade,
    deleted_at       timestamptz
);

-- One active main canvas per channel (including DMs and group messages).
create unique index canvases_channel_active
    on canvases (channel_id)
    where channel_id is not null and deleted_at is null;

-- Keyset-paginated listing of visible canvases by most recent update.
create index canvases_workspace_updated
    on canvases (workspace_id, updated_at desc, id desc)
    where deleted_at is null;

-- Full-text search over canvas title and text within a workspace.
create index canvases_search_tsv
    on canvases using gin (workspace_id, search_tsv)
    where deleted_at is null;

-- Direct member shares on standalone canvases.
create table canvas_member_shares (
    canvas_id  uuid not null references canvases on delete cascade,
    member_id  uuid not null references members on delete cascade,
    access     text not null check (access in ('view', 'edit')),
    shared_by  uuid not null references members on delete cascade,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    primary key (canvas_id, member_id)
);
create index canvas_member_shares_member on canvas_member_shares (member_id, canvas_id);

-- Channel shares on standalone canvases.
create table canvas_channel_shares (
    canvas_id  uuid not null references canvases on delete cascade,
    channel_id uuid not null references channels on delete cascade,
    access     text not null check (access in ('view', 'edit')),
    shared_by  uuid not null references members on delete cascade,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    primary key (canvas_id, channel_id)
);
create index canvas_channel_shares_channel on canvas_channel_shares (channel_id, canvas_id);

-- Per-canvas append-only operation log, compacted periodically into `canvases.state_json`.
create table canvas_ops (
    canvas_id  uuid not null references canvases on delete cascade,
    seq        bigint not null,
    op_id      uuid not null,
    author_id  uuid not null references members on delete cascade,
    ops_json   jsonb not null,
    created_at timestamptz not null default now(),
    primary key (canvas_id, seq),
    unique (canvas_id, op_id)
);

-- Saved historical snapshots of a canvas with author and timestamp.
create table canvas_versions (
    id          uuid primary key,
    canvas_id   uuid not null references canvases on delete cascade,
    seq         bigint not null,
    title       text not null,
    blocks_json jsonb not null,
    author_id   uuid not null references members on delete cascade,
    label       text not null default '',
    created_at  timestamptz not null default now()
);
create index canvas_versions_canvas on canvas_versions (canvas_id, id desc);

-- Comments and single-level replies anchored to stable block IDs.
create table canvas_comments (
    id          uuid primary key,
    canvas_id   uuid not null references canvases on delete cascade,
    block_id    uuid not null,
    parent_id   uuid references canvas_comments on delete cascade,
    author_id   uuid not null references members on delete cascade,
    text        text not null,
    resolved_at timestamptz,
    resolved_by uuid references members on delete set null,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now(),
    deleted_at  timestamptz
);
create index canvas_comments_canvas
    on canvas_comments (canvas_id, created_at, id)
    where deleted_at is null;
create index canvas_comments_parent
    on canvas_comments (parent_id, created_at, id)
    where parent_id is not null and deleted_at is null;
