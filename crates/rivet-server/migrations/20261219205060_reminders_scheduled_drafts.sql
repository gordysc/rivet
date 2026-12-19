-- Add reminders, saved-item due firing, scheduled messages, and synced drafts.

-- Track when a saved item's current due time fired so each due time notifies once.
alter table saved_items add column due_fired_at timestamptz;
create index saved_items_due_unfired
    on saved_items (due_at, workspace_id, member_id, message_id)
    where due_at is not null and due_fired_at is null and state = 'in_progress';

-- Personal reminders, optionally linked to a message the member could read when creating them.
create table reminders (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null,
    text         text not null,
    channel_id   uuid,
    message_id   uuid,
    due_at       timestamptz not null,
    fired_at     timestamptz,
    completed_at timestamptz,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    check ((channel_id is null) = (message_id is null)),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, channel_id, message_id)
        references messages (workspace_id, channel_id, id) on delete set null (channel_id, message_id)
);
create index reminders_member on reminders (workspace_id, member_id, due_at, id);
create index reminders_due on reminders (due_at, workspace_id, id) where fired_at is null and completed_at is null;
create index reminders_channel on reminders (workspace_id, channel_id) where channel_id is not null;

-- Messages scheduled to post later by their author.
-- `channel_id` and `thread_id` intentionally have no cascade FK to `channels`/`messages` so
-- deleting a channel keeps the author's scheduled messages as `failed` with their text and reason.
create table scheduled_messages (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces on delete cascade,
    author_id       uuid not null,
    channel_id      uuid not null,
    thread_id       uuid,
    broadcast       boolean not null default false,
    text            text not null,
    send_at         timestamptz not null,
    status          text not null default 'pending' check (status in ('pending', 'sent', 'failed')),
    failure_reason  text,
    sent_message_id uuid,
    sent_at         timestamptz,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now(),
    foreign key (workspace_id, author_id) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, sent_message_id)
        references messages (workspace_id, id) on delete set null (sent_message_id)
);
create index scheduled_messages_author on scheduled_messages (workspace_id, author_id, send_at, id);
create index scheduled_messages_due on scheduled_messages (send_at, workspace_id, id) where status = 'pending';
create index scheduled_messages_channel_pending on scheduled_messages (workspace_id, channel_id, send_at, id) where status = 'pending';

-- Uploaded files held by a pending scheduled message until it posts, fails or is cancelled.
create table scheduled_message_files (
    scheduled_message_id uuid not null references scheduled_messages on delete cascade,
    file_id              uuid not null unique references files on delete cascade,
    position             smallint not null check (position >= 0),
    primary key (scheduled_message_id, file_id)
);

-- Per-member drafts synced across devices, keyed by channel and optional thread.
-- Cleared drafts stay as tombstones (text is null) with their server version so an older device
-- cannot resurrect a cleared draft.
create table drafts (
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null,
    channel_id   uuid not null,
    thread_id    uuid,
    -- Nil UUID for channel-level drafts so the primary key stays non-null.
    thread_key   uuid not null generated always as (coalesce(thread_id, '00000000-0000-0000-0000-000000000000'::uuid)) stored,
    text         text,
    -- Workspace event_seq assigned by the server on the latest set or clear.
    version      bigint not null,
    updated_at   timestamptz not null default now(),
    primary key (member_id, channel_id, thread_key),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, channel_id) references channels (workspace_id, id) on delete cascade,
    foreign key (workspace_id, channel_id, thread_id)
        references messages (workspace_id, channel_id, id) on delete cascade
);
create index drafts_member on drafts (workspace_id, member_id, updated_at desc) where text is not null;
