-- Work-tracking lists, typed fields, choice options, saved views, items, subitems, values,
-- comments, standalone shares, and list-scoped gateway events.

-- Allow `Audience::List(ListId)` in the workspace event log so live list changes are stored once
-- and delivered only to connections that currently have read access to that list.
alter table events drop constraint events_audience_check;
alter table events add constraint events_audience_check
    check (audience in ('workspace', 'regulars', 'channel', 'outsiders', 'member', 'list'));

-- Workspace-scoped unique constraint on `files` so list item values can enforce same-workspace file
-- references at the database level.
alter table files add constraint files_workspace_id unique (workspace_id, id);

create table lists (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    -- Null when the list stands alone; set when it belongs to one channel.
    channel_id   uuid,
    owner_id     uuid not null,
    name         text not null,
    emoji        text,
    description  text not null default '',
    archived_at  timestamptz,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    unique (workspace_id, id),
    foreign key (workspace_id, channel_id) references channels (workspace_id, id) on delete cascade,
    foreign key (workspace_id, owner_id) references members (workspace_id, id) on delete cascade
);
create index lists_workspace_created on lists (workspace_id, created_at desc, id desc);
create index lists_channel on lists (workspace_id, channel_id, id) where channel_id is not null;
create index lists_owner on lists (workspace_id, owner_id);

create table list_member_shares (
    workspace_id uuid not null references workspaces on delete cascade,
    list_id      uuid not null,
    member_id    uuid not null,
    access       text not null check (access in ('view', 'edit')),
    shared_by    uuid not null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    primary key (list_id, member_id),
    foreign key (workspace_id, list_id) references lists (workspace_id, id) on delete cascade,
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, shared_by) references members (workspace_id, id) on delete cascade
);
create index list_member_shares_workspace on list_member_shares (workspace_id, list_id);
create index list_member_shares_member on list_member_shares (workspace_id, member_id, list_id);
create index list_member_shares_shared_by on list_member_shares (workspace_id, shared_by);

create table list_channel_shares (
    workspace_id uuid not null references workspaces on delete cascade,
    list_id      uuid not null,
    channel_id   uuid not null,
    access       text not null check (access in ('view', 'edit')),
    shared_by    uuid not null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    primary key (list_id, channel_id),
    foreign key (workspace_id, list_id) references lists (workspace_id, id) on delete cascade,
    foreign key (workspace_id, channel_id) references channels (workspace_id, id) on delete cascade,
    foreign key (workspace_id, shared_by) references members (workspace_id, id) on delete cascade
);
create index list_channel_shares_workspace on list_channel_shares (workspace_id, list_id);
create index list_channel_shares_channel on list_channel_shares (workspace_id, channel_id, list_id);
create index list_channel_shares_shared_by on list_channel_shares (workspace_id, shared_by);

create table list_fields (
    id             uuid primary key,
    workspace_id   uuid not null references workspaces on delete cascade,
    list_id        uuid not null,
    name           text not null,
    kind           text not null check (kind in (
                       'text', 'long_text', 'number', 'checkbox', 'date',
                       'person', 'single_choice', 'multi_choice', 'link', 'file'
                   )),
    allow_multiple boolean not null default false,
    position       integer not null check (position >= 0),
    created_at     timestamptz not null default now(),
    updated_at     timestamptz not null default now(),
    check (kind = 'person' or not allow_multiple),
    unique (workspace_id, list_id, id),
    -- Deferred so reordering fields updates every position in one statement.
    constraint list_fields_list_position unique (list_id, position) deferrable initially deferred,
    foreign key (workspace_id, list_id) references lists (workspace_id, id) on delete cascade
);
create index list_fields_workspace_list on list_fields (workspace_id, list_id, position);

create table list_field_options (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    list_id      uuid not null,
    field_id     uuid not null,
    name         text not null,
    color        text not null check (color in (
                     'gray', 'red', 'orange', 'yellow', 'green',
                     'teal', 'blue', 'indigo', 'purple', 'pink'
                 )),
    position     integer not null check (position >= 0),
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    unique (workspace_id, list_id, field_id, id),
    -- Deferred so reordering options updates every position in one statement.
    constraint list_field_options_field_position unique (field_id, position) deferrable initially deferred,
    foreign key (workspace_id, list_id, field_id) references list_fields (workspace_id, list_id, id) on delete cascade
);
create index list_field_options_workspace_list on list_field_options (workspace_id, list_id, field_id, position);

create table list_views (
    id             uuid primary key,
    workspace_id   uuid not null references workspaces on delete cascade,
    list_id        uuid not null,
    name           text not null,
    kind           text not null check (kind in ('table', 'board')),
    group_by_field uuid,
    filters        jsonb not null default '[]'::jsonb,
    sort           jsonb,
    visible_fields uuid[] not null default '{}',
    position       integer not null check (position >= 0),
    created_by     uuid not null,
    created_at     timestamptz not null default now(),
    updated_at     timestamptz not null default now(),
    check ((kind = 'board') = (group_by_field is not null)),
    constraint list_views_list_position unique (list_id, position) deferrable initially deferred,
    foreign key (workspace_id, list_id) references lists (workspace_id, id) on delete cascade,
    -- Deferred so cascading list deletion passes cleanly when both `list_fields` and `list_views` are removed.
    foreign key (workspace_id, list_id, group_by_field)
        references list_fields (workspace_id, list_id, id) on delete no action deferrable initially deferred,
    foreign key (workspace_id, created_by) references members (workspace_id, id) on delete cascade
);
create index list_views_workspace_list on list_views (workspace_id, list_id, position);
create index list_views_group_by on list_views (workspace_id, list_id, group_by_field) where group_by_field is not null;
create index list_views_created_by on list_views (workspace_id, created_by);

create table list_items (
    id            uuid primary key,
    workspace_id  uuid not null references workspaces on delete cascade,
    list_id       uuid not null,
    parent_id     uuid,
    title         text not null,
    -- ASCII fractional-index key (`COLLATE "C"`) so moving one row never renumbers its siblings.
    position      text collate "C" not null,
    completed_at  timestamptz,
    completed_by  uuid,
    subitem_count integer not null default 0 check (subitem_count >= 0),
    comment_count integer not null default 0 check (comment_count >= 0),
    created_by    uuid not null,
    created_at    timestamptz not null default now(),
    updated_at    timestamptz not null default now(),
    check (parent_id is distinct from id),
    check (completed_by is null or completed_at is not null),
    unique (workspace_id, list_id, id),
    foreign key (workspace_id, list_id) references lists (workspace_id, id) on delete cascade,
    foreign key (workspace_id, list_id, parent_id) references list_items (workspace_id, list_id, id) on delete cascade,
    foreign key (workspace_id, created_by) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, completed_by) references members (workspace_id, id) on delete set null
);
create unique index list_items_top_position on list_items (list_id, position collate "C") where parent_id is null;
create unique index list_items_sub_position on list_items (parent_id, position collate "C") where parent_id is not null;
create index list_items_workspace_list_top on list_items (workspace_id, list_id, position collate "C", id) where parent_id is null;
create index list_items_parent on list_items (workspace_id, list_id, parent_id, position collate "C", id) where parent_id is not null;
create index list_items_title on list_items (workspace_id, list_id, lower(title), id);
create index list_items_created on list_items (workspace_id, list_id, created_at, id);
create index list_items_updated on list_items (workspace_id, list_id, updated_at, id);
create index list_items_created_by on list_items (workspace_id, created_by);
create index list_items_completed_by on list_items (workspace_id, completed_by) where completed_by is not null;

create table list_item_values (
    workspace_id uuid not null references workspaces on delete cascade,
    list_id      uuid not null,
    item_id      uuid not null,
    field_id     uuid not null,
    text_value   text,
    number_value double precision,
    bool_value   boolean,
    date_value   date,
    member_ids   uuid[],
    option_id    uuid,
    option_ids   uuid[],
    url_value    text,
    link_label   text,
    file_id      uuid,
    updated_at   timestamptz not null default now(),
    primary key (item_id, field_id),
    foreign key (workspace_id, list_id, item_id) references list_items (workspace_id, list_id, id) on delete cascade,
    foreign key (workspace_id, list_id, field_id) references list_fields (workspace_id, list_id, id) on delete cascade,
    foreign key (workspace_id, list_id, field_id, option_id)
        references list_field_options (workspace_id, list_id, field_id, id) on delete cascade,
    foreign key (workspace_id, file_id) references files (workspace_id, id) on delete cascade
);
create index list_item_values_workspace_list on list_item_values (workspace_id, list_id, item_id);
create index list_item_values_field on list_item_values (workspace_id, list_id, field_id, item_id);
create index list_item_values_option on list_item_values (workspace_id, list_id, field_id, option_id) where option_id is not null;
create index list_item_values_option_ids on list_item_values using gin (option_ids) where option_ids is not null;
create index list_item_values_member_ids on list_item_values using gin (member_ids) where member_ids is not null;
create index list_item_values_workspace_file on list_item_values (workspace_id, file_id) where file_id is not null;
create index list_item_values_file on list_item_values (file_id) where file_id is not null;

-- Dedicated item comment rows instead of reusing `messages`: standalone lists have no channel,
-- and `messages` rows are tightly bound to channel timelines, unread counters, search, pins and
-- bot scopes. Separate rows keep item discussions self-contained with zero special cases in
-- message queries.
create table list_item_comments (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    list_id      uuid not null,
    item_id      uuid not null,
    author_id    uuid not null,
    -- Workspace event sequence of when the comment was posted, for stable keyset paging.
    seq          bigint not null,
    text         text not null,
    created_at   timestamptz not null default now(),
    edited_at    timestamptz,
    foreign key (workspace_id, list_id) references lists (workspace_id, id) on delete cascade,
    foreign key (workspace_id, list_id, item_id) references list_items (workspace_id, list_id, id) on delete cascade,
    foreign key (workspace_id, author_id) references members (workspace_id, id) on delete cascade
);
create index list_item_comments_item on list_item_comments (workspace_id, list_id, item_id, seq asc, id asc);
create index list_item_comments_author on list_item_comments (workspace_id, author_id);

-- Detach files still used by list cells before the channel deletion cascades.
-- A list can also keep a file whose last forward or message block disappears here.
create or replace function preserve_forwarded_files_on_channel_delete() returns trigger language plpgsql as $$
begin
    delete from files f
     where f.channel_id = old.id
       and not exists (select from forwarded_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from message_block_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from list_item_values where file_id = f.id);
    update files
       set message_id = null, channel_id = null, position = null
     where channel_id = old.id;
    delete from files f
     where f.message_id is null
       and (exists (select from forwarded_files where file_id = f.id and channel_id = old.id)
            or exists (select from message_block_files where file_id = f.id and channel_id = old.id))
       and not exists (select from forwarded_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from message_block_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from list_item_values where file_id = f.id)
       and not exists (select from scheduled_message_files where file_id = f.id)
       and not exists (select from workspaces where icon_file_id = f.id);
    return old;
end;
$$;
