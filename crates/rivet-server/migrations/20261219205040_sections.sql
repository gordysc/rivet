-- Custom sidebar sections, their manual channel order, and synced built-in group settings.

create table sidebar_sections (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null,
    name         text not null,
    emoji        text,
    position     integer not null check (position >= 0),
    collapsed    boolean not null default false,
    sort         text not null default 'alphabetical' check (sort in ('alphabetical', 'recent', 'manual')),
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade,
    -- Composite key ensures channel assignments can only point to a section in the same workspace
    -- owned by the same member.
    unique (workspace_id, member_id, id),
    -- Deferred so reordering shifts positions atomically within one transaction.
    constraint sidebar_sections_member_position unique (member_id, position) deferrable initially deferred
);
create index sidebar_sections_member on sidebar_sections (workspace_id, member_id, position);

create table sidebar_section_channels (
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null,
    channel_id   uuid not null,
    section_id   uuid not null,
    position     integer not null check (position >= 0),
    primary key (member_id, channel_id),
    foreign key (workspace_id, member_id, section_id) references sidebar_sections (workspace_id, member_id, id) on delete cascade,
    foreign key (workspace_id, channel_id) references channels (workspace_id, id) on delete cascade,
    -- Cascades when a member leaves, is removed, or a channel is deleted so lost channels can never
    -- remain attached to a section.
    foreign key (channel_id, member_id) references channel_members (channel_id, member_id) on delete cascade
);
create index sidebar_section_channels_section on sidebar_section_channels (section_id, position, channel_id);

create table sidebar_builtin_sections (
    workspace_id uuid not null references workspaces on delete cascade,
    member_id    uuid not null,
    group_key    text not null check (group_key in ('starred', 'channels', 'direct_messages')),
    collapsed    boolean not null default false,
    sort         text not null check (sort in ('alphabetical', 'recent')),
    updated_at   timestamptz not null default now(),
    primary key (member_id, group_key),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade
);
