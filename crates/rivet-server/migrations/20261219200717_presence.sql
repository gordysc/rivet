-- Who has an open gateway connection, and whether they chose to appear away.

alter table members
    add column away boolean not null default false;

-- Open gateway connections across every server. Unlogged because a crashed database loses the
-- connections too, and skipping the WAL keeps heartbeats cheap.
create unlogged table connections (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null references members on delete cascade,
    active       boolean not null default true,
    node         uuid not null,
    seen_at      timestamptz not null default now()
);

-- Active members of a workspace, for `Ready.active` and checking whether a member has another live
-- active connection.
create index connections_active on connections (workspace_id, member_id, seen_at) where active;
-- Refreshing all of one server's connections in one update.
create index connections_node on connections (node);
-- Sweeping dead connections without scanning live ones.
create index connections_seen on connections (seen_at);

-- The last announced presence of each member, so concurrent connects and disconnects across
-- servers agree on transitions and a short disconnect grace period survives server crashes.
create unlogged table member_presence (
    member_id    uuid primary key references members on delete cascade,
    workspace_id uuid not null references workspaces on delete cascade,
    active       boolean not null,
    -- When a disconnect grace period ends, so another server can finish it if this one crashes.
    away_at      timestamptz
);

-- Finding members in a grace period, for `Ready.active` and for the sweeper.
create index member_presence_grace on member_presence (workspace_id, away_at, member_id)
    where active and away_at is not null;
create index member_presence_away_at on member_presence (away_at)
    where active and away_at is not null;

-- Monotonic order for presence signals, surviving unlogged table resets after a database crash.
create sequence presence_version;
