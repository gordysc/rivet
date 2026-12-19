-- Personal activity feed, per-member read positions, reaction sequence tracking, and indexes.
--
-- Activity rows store only IDs and event positions, never message text, so deleted messages,
-- retention sweeps, legal holds, and lost channel access never leave text behind.

alter table members
    add column activity_last_read bigint not null default 0;

alter table channel_members
    add column joined_seq bigint not null default 0;

alter table reactions
    add column seq bigint not null default 0;

-- Personal activity entries (direct/group mentions, followed-thread replies, grouped reactions,
-- and channel invitations). Broadcast @channel/@here/@everyone mentions are queried directly via
-- messages_channel_everyone_live so posting in large channels never fans out writes.
create table activity_items (
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null references members on delete cascade,
    channel_id   uuid not null references channels on delete cascade,
    kind         text not null check (kind in ('mention', 'thread_reply', 'reaction', 'channel_invite')),
    message_id   uuid not null references messages on delete cascade,
    thread_id    uuid references messages on delete cascade,
    actor_id     uuid not null references members on delete cascade,
    seq          bigint not null,
    created_at   timestamptz not null default now(),
    primary key (member_id, kind, message_id)
);

-- Serves activity.list (All) and unread counts by scanning only one member's newest items.
create index activity_items_member_seq
    on activity_items (member_id, seq desc, kind desc, message_id desc);

-- Serves filtered activity.list (Mentions, Threads, Reactions) without scanning other kinds.
create index activity_items_member_kind_seq
    on activity_items (member_id, kind, seq desc, message_id desc);

-- Keeps message deletion and reaction updates O(affected rows) on activity_items.
create index activity_items_message on activity_items (message_id);

-- Keeps channel cascade deletes from scanning activity_items.
create index activity_items_channel on activity_items (channel_id);

-- Individual items marked read ahead of members.activity_last_read (pruned as the cursor moves).
create table activity_reads (
    member_id  uuid not null references members on delete cascade,
    kind       text not null check (kind in ('mention', 'thread_reply', 'reaction', 'channel_invite')),
    message_id uuid not null references messages on delete cascade,
    seq        bigint not null,
    read_at    timestamptz not null default now(),
    primary key (member_id, kind, message_id)
);

-- Keeps message deletion cleanup fast on activity_reads.
create index activity_reads_message on activity_reads (message_id);

-- Serves @channel/@here/@everyone activity lookups per joined channel via index-only scans.
create index messages_channel_everyone_live on messages (channel_id, seq desc, id desc)
    include (author_id, thread_id, created_at)
    where mentions_everyone and deleted_at is null;
