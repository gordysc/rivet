-- Add pins, bookmarks and saved items, with workspace-scoped foreign keys and indexes.

-- Composite unique constraints let child tables reference rows within the same workspace (and
-- channel, for pins) so a row can never point across workspaces.
alter table members add constraint members_workspace_id unique (workspace_id, id);
alter table channels add constraint channels_workspace_id unique (workspace_id, id);
alter table messages add constraint messages_workspace_id unique (workspace_id, id);
alter table messages add constraint messages_workspace_channel_id unique (workspace_id, channel_id, id);

create table pins (
    workspace_id uuid not null references workspaces on delete cascade,
    channel_id   uuid not null,
    message_id   uuid primary key,
    pinned_by    uuid not null,
    -- Position of the `PinAdded` event in the workspace's log, for deterministic newest-first order.
    seq          bigint not null,
    pinned_at    timestamptz not null default now(),
    foreign key (workspace_id, channel_id) references channels (workspace_id, id) on delete cascade,
    foreign key (workspace_id, channel_id, message_id) references messages (workspace_id, channel_id, id) on delete cascade,
    foreign key (workspace_id, pinned_by) references members (workspace_id, id) on delete cascade
);
create index pins_channel on pins (channel_id, seq desc);

create table bookmarks (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    channel_id   uuid not null,
    title        text not null,
    url          text not null,
    emoji        text,
    position     integer not null check (position >= 0),
    created_by   uuid not null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    foreign key (workspace_id, channel_id) references channels (workspace_id, id) on delete cascade,
    foreign key (workspace_id, created_by) references members (workspace_id, id) on delete cascade,
    -- Deferred so reordering shifts positions atomically within one transaction.
    constraint bookmarks_channel_position unique (channel_id, position) deferrable initially deferred
);

create table saved_items (
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null,
    message_id   uuid not null,
    state        text not null default 'in_progress' check (state in ('in_progress', 'archived', 'completed')),
    due_at       timestamptz,
    -- Position of the event that saved or last changed this item, for stable keyset paging.
    updated_seq  bigint not null,
    saved_at     timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    primary key (member_id, message_id),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, message_id) references messages (workspace_id, id) on delete cascade
);
create index saved_items_list on saved_items (workspace_id, member_id, state, updated_seq desc, message_id desc);
create index saved_items_message on saved_items (message_id);
create index saved_items_due on saved_items (due_at) where due_at is not null and state = 'in_progress';
