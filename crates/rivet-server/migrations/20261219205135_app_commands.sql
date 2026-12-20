-- Slash commands, interactive message blocks, interactions, short-lived triggers and response
-- URLs, modals, safely fetched block images, and `/me` action messages.

-- Expand allowed bot scopes on workspace apps with `commands` and `interactions`.
alter table apps drop constraint apps_scopes_check;
alter table apps
    add constraint apps_scopes_check check (scopes <@ array[
        'channels:read',
        'messages:read',
        'messages:write',
        'reactions:write',
        'people:read',
        'files:read',
        'files:write',
        'commands',
        'interactions'
    ]::text[]);

-- Allow `/me` action messages alongside regular text messages in `messages` and `preserved_messages`.
alter table messages drop constraint messages_kind_check;
alter table messages
    add constraint messages_kind_check check (kind in ('text', 'action', 'joined', 'left', 'notice'));

alter table preserved_messages drop constraint preserved_messages_kind_check;
alter table preserved_messages
    add constraint preserved_messages_kind_check check (kind in ('text', 'action', 'joined', 'left', 'notice'));

-- Store interactive blocks on live messages, forwarded snapshots, and legal-hold snapshots.
alter table messages
    add column blocks jsonb not null default '[]'::jsonb,
    add column forwarded_blocks jsonb;

update messages
   set forwarded_blocks = '[]'::jsonb
 where forwarded_message_id is not null;

alter table messages
    add constraint messages_forwarded_blocks_complete
        check ((forwarded_message_id is null) = (forwarded_blocks is null));

alter table preserved_messages
    add column blocks jsonb not null default '[]'::jsonb,
    add column forwarded_blocks jsonb;

update preserved_messages
   set forwarded_blocks = '[]'::jsonb
 where forwarded_message_id is not null;

alter table preserved_messages
    add constraint preserved_messages_forwarded_blocks_complete
        check ((forwarded_message_id is null) = (forwarded_blocks is null));

-- Include `/me` action messages in DM unread counts and message search indexes.
create or replace function unread_mentions(of_channel uuid, of_member uuid, read bigint) returns bigint
language sql stable as $$
    select case when (select kind from channels where id = of_channel) in ('dm', 'group')
        then (select count(*) from messages
               where channel_id = of_channel and seq > read and author_id <> of_member
                 and kind in ('text', 'action') and deleted_at is null and (thread_id is null or broadcast))
        else (select count(*) from (
                 select seq from mentions where member_id = of_member and channel_id = of_channel and seq > read
                 union
                 select seq from messages
                  where channel_id = of_channel and seq > read and mentions_everyone
                    and author_id <> of_member and deleted_at is null) unread)
    end
$$;

drop index messages_search_tsv;
create index messages_search_tsv
    on messages using gin (workspace_id, search_tsv)
    where deleted_at is null and kind in ('text', 'action');

drop index messages_workspace_seq;
create index messages_workspace_seq
    on messages (workspace_id, seq desc)
    where deleted_at is null and kind in ('text', 'action');

drop index messages_workspace_author_seq;
create index messages_workspace_author_seq
    on messages (workspace_id, author_id, seq desc)
    where deleted_at is null and kind in ('text', 'action');

drop index messages_workspace_created;
create index messages_workspace_created
    on messages (workspace_id, created_at desc)
    where deleted_at is null and kind in ('text', 'action');

-- Append `blocks` at the end of `message_view` and include `forwarded.blocks` in the snapshot.
create or replace view message_view as
select m.id, m.workspace_id, m.channel_id, m.seq, m.author_id, m.kind, m.text, m.thread_id, m.broadcast,
       m.reply_count, m.last_reply_seq, m.last_reply_at, m.created_at, m.edited_at,
       m.deleted_at is not null as deleted,
       (select coalesce(json_agg(json_build_object('emoji', r.emoji, 'members', r.members) order by r.first), '[]')
          from (select emoji, json_agg(member_id order by created_at) as members, min(created_at) as first
                  from reactions where message_id = m.id group by emoji) r) as reactions,
       case when m.reply_count = 0 then '{}' else
           array(select author_id from messages where thread_id = m.id and deleted_at is null
                  group by author_id order by max(seq) desc limit 5)
       end as repliers,
       (select coalesce(json_agg(json_build_object(
                   'id', f.id,
                   'name', f.name,
                   'size', f.size,
                   'media_type', f.media_type,
                   'kind', f.kind,
                   'width', f.width,
                   'height', f.height,
                   'has_thumbnail', f.thumbnail_key is not null,
                   'uploaded_by', f.uploaded_by,
                   'created_at', f.created_at
               ) order by f.position, f.id), '[]')
          from files f where f.message_id = m.id) as files,
       (select coalesce(json_agg(json_build_object(
                   'url', lp.url,
                   'site_name', lp.site_name,
                   'title', lp.title,
                   'description', lp.description,
                   'image', case when lp.image_id is not null then '/links/images/' || lp.image_id::text else null end,
                   'image_width', img.width,
                   'image_height', img.height
               ) order by lp.position, lp.url), '[]')
          from message_link_previews lp
          left join link_preview_images img on img.id = lp.image_id
         where lp.message_id = m.id) as previews,
       case when m.forwarded_message_id is null then null else json_build_object(
           'message', m.forwarded_message_id,
           'channel', m.forwarded_channel_id,
           'author', m.forwarded_author_id,
           'created_at', m.forwarded_created_at,
           'text', m.forwarded_text,
           'blocks', coalesce(m.forwarded_blocks, '[]'::jsonb),
           'files', (select coalesce(json_agg(json_build_object(
                       'id', f.id,
                       'name', ff.name,
                       'size', f.size,
                       'media_type', f.media_type,
                       'kind', f.kind,
                       'width', f.width,
                       'height', f.height,
                       'has_thumbnail', f.thumbnail_key is not null,
                       'uploaded_by', f.uploaded_by,
                       'created_at', f.created_at
                   ) order by ff.position, ff.file_id), '[]')
              from forwarded_files ff join files f on f.id = ff.file_id
             where ff.message_id = m.id)
       ) end as forwarded,
       m.blocks
  from messages m;

-- Slash commands registered by workspace apps. Unique per workspace.
create table app_commands (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    app_id       uuid not null references apps on delete cascade,
    name         text not null check (name <> ''),
    description  text not null check (description <> ''),
    usage_hint   text not null default '',
    url          text not null check (url <> ''),
    created_by   uuid not null references members on delete cascade,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    unique (workspace_id, name)
);
create index app_commands_app on app_commands (app_id, name);
create index app_commands_workspace on app_commands (workspace_id, name);

-- Per-app HTTPS callback URL for interactive block actions, modal submissions, and modal closes.
create table app_interactions (
    app_id       uuid primary key references apps on delete cascade,
    workspace_id uuid not null references workspaces on delete cascade,
    url          text not null check (url <> ''),
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now()
);
create index app_interactions_workspace on app_interactions (workspace_id);

-- Short-lived, single-use trigger IDs issued for slash commands and interactive message actions.
create table app_triggers (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    app_id       uuid not null references apps on delete cascade,
    member_id    uuid not null references members on delete cascade,
    channel_id   uuid references channels on delete set null,
    token_hash   bytea not null unique,
    expires_at   timestamptz not null,
    used_at      timestamptz,
    created_at   timestamptz not null default now()
);
create index app_triggers_expires on app_triggers (expires_at);
create index app_triggers_app on app_triggers (app_id);

-- Short-lived, limited-use response URLs (`POST /apps/respond/{id}/{secret}`) for delayed answers.
create table app_response_tokens (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    app_id       uuid not null references apps on delete cascade,
    channel_id   uuid not null references channels on delete cascade,
    thread_id    uuid references messages on delete set null,
    message_id   uuid references messages on delete set null,
    member_id    uuid not null references members on delete cascade,
    secret_hash  bytea not null,
    uses_count   integer not null default 0 check (uses_count >= 0),
    max_uses     integer not null check (max_uses >= 1),
    expires_at   timestamptz not null,
    created_at   timestamptz not null default now(),
    check (uses_count <= max_uses)
);
create index app_response_tokens_expires on app_response_tokens (expires_at);
create index app_response_tokens_app on app_response_tokens (app_id);

-- Active interactive modal dialogs shown to one member.
create table app_modals (
    id               uuid primary key,
    workspace_id     uuid not null references workspaces on delete cascade,
    app_id           uuid not null references apps on delete cascade,
    member_id        uuid not null references members on delete cascade,
    callback_id      text not null check (callback_id <> ''),
    title            text not null check (title <> ''),
    submit_label     text,
    close_label      text,
    private_metadata text not null default '',
    notify_on_close  boolean not null default false,
    blocks           jsonb not null,
    revision         bigint not null default 1 check (revision >= 1),
    expires_at       timestamptz not null,
    closed_at        timestamptz,
    created_at       timestamptz not null default now(),
    updated_at       timestamptz not null default now()
);
create index app_modals_member on app_modals (workspace_id, member_id, id desc) where closed_at is null;
create index app_modals_expires on app_modals (expires_at);

-- Re-encoded raster copies of remote block images stored in object storage. Never SVG or HTML.
create table app_block_images (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    message_id   uuid references messages on delete cascade,
    recipient_id uuid references members on delete cascade,
    storage_key  text not null unique,
    media_type   text not null check (media_type in ('image/jpeg', 'image/png')),
    size         bigint not null check (size >= 0),
    width        integer not null check (width > 0),
    height       integer not null check (height > 0),
    expires_at   timestamptz,
    created_at   timestamptz not null default now()
);
create index app_block_images_message on app_block_images (message_id) where message_id is not null;
create index app_block_images_expires on app_block_images (expires_at) where expires_at is not null;
create index app_block_images_workspace on app_block_images (workspace_id);

-- Every deleted block image row queues its storage key for cleanup, including message and workspace cascades.
create function queue_app_block_image_deletions() returns trigger language plpgsql as $$
begin
    insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    return null;
end;
$$;

create trigger app_block_images_queue_deletions
    after delete on app_block_images
    for each row execute function queue_app_block_image_deletions();

-- Links workspace image files referenced by `file_id` inside a persistent message's blocks so
-- readers of that channel can download them and the unshared-file sweep keeps them alive.
create table message_block_files (
    workspace_id uuid not null references workspaces on delete cascade,
    message_id   uuid not null,
    channel_id   uuid not null,
    file_id      uuid not null references files on delete cascade,
    primary key (message_id, file_id),
    foreign key (workspace_id, channel_id, message_id)
        references messages (workspace_id, channel_id, id) on delete cascade
);
create index message_block_files_file on message_block_files (file_id);
create index message_block_files_channel on message_block_files (channel_id);
