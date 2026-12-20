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
    required_scope text not null check (required_scope in ('commands', 'interactions')),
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
    submission_id    uuid,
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
    recipient_id uuid references members on delete cascade,
    storage_key  text not null unique,
    media_type   text not null check (media_type in ('image/jpeg', 'image/png')),
    size         bigint not null check (size >= 0),
    width        integer not null check (width > 0),
    height       integer not null check (height > 0),
    expires_at   timestamptz,
    created_at   timestamptz not null default now()
);
create index app_block_images_expires on app_block_images (expires_at) where expires_at is not null;
create index app_block_images_workspace on app_block_images (workspace_id);

-- Each forward shares the proxy bytes but has independent read access and lifetime.
create table message_block_images (
    message_id uuid not null references messages on delete cascade,
    image_id   uuid not null references app_block_images on delete cascade,
    forwarded  boolean not null default false,
    primary key (message_id, image_id, forwarded)
);
create index message_block_images_image on message_block_images (image_id);

-- This also handles channel deletion, which cascades through messages.
create function release_block_image() returns trigger language plpgsql as $$
begin
    delete from app_block_images
     where id = old.image_id
       and not exists (select from message_block_images where image_id = old.image_id);
    return null;
end;
$$;

create trigger message_block_images_release
    after delete on message_block_images
    for each row execute function release_block_image();

-- A legal hold can outlive the last live message link.
create function queue_app_block_image_deletions() returns trigger language plpgsql as $$
begin
    if not exists (select from preserved_files where storage_key = old.storage_key) then
        insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    end if;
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
    forwarded    boolean not null default false,
    primary key (message_id, file_id, forwarded),
    foreign key (workspace_id, channel_id, message_id)
        references messages (workspace_id, channel_id, id) on delete cascade
);
create index message_block_files_file on message_block_files (file_id);
create index message_block_files_channel on message_block_files (channel_id);

-- Capture the image links before any edit, deletion or retention pass can remove them.
-- Proxy IDs double as file IDs in the owner-only hold download route.
alter table preserved_files drop constraint preserved_files_reason_check;
alter table preserved_files add constraint preserved_files_reason_check
    check (reason in ('edited', 'deleted', 'expired', 'channel_deleted'));

create function preserve_block_files() returns trigger language plpgsql as $$
begin
    insert into preserved_files (
        id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
        name, size, media_type, kind, width, height, storage_key, thumbnail_key,
        thumbnail_media_type, thumbnail_size, file_created_at, reason, captured_at
    )
    select uuidv7(), new.workspace_id, f.id, new.message_id, new.channel_id, new.author_id, f.uploaded_by,
           f.name, f.size, f.media_type, f.kind, f.width, f.height, f.storage_key, f.thumbnail_key,
           f.thumbnail_media_type, f.thumbnail_size, f.created_at, new.reason, new.captured_at
      from message_block_files l join files f on f.id = l.file_id
     where l.message_id = new.message_id and f.workspace_id = new.workspace_id
    union all
    select uuidv7(), new.workspace_id, i.id, new.message_id, new.channel_id, new.author_id, new.author_id,
           case when i.media_type = 'image/png' then 'image.png' else 'image.jpg' end,
           i.size, i.media_type, 'image', i.width, i.height, i.storage_key, null,
           null, null, i.created_at, new.reason, new.captured_at
      from message_block_images l join app_block_images i on i.id = l.image_id
     where l.message_id = new.message_id and i.workspace_id = new.workspace_id;
    return null;
end;
$$;

create trigger preserved_messages_block_files
    after insert on preserved_messages
    for each row execute function preserve_block_files();

-- A forward can still use a proxy when the last hold ends.
create or replace function queue_preserved_file_deletions() returns trigger language plpgsql as $$
begin
    insert into storage_deletions (storage_key)
    select k from unnest(array[old.storage_key, old.thumbnail_key]) as k
     where k is not null
       and not exists (select from files where storage_key = k or thumbnail_key = k)
       and not exists (select from preserved_files where storage_key = k or thumbnail_key = k)
       and not exists (select from app_block_images where storage_key = k)
    on conflict do nothing;
    return null;
end;
$$;

-- Keep files shared through either type of link in any remaining channel.
create or replace function preserve_forwarded_files_on_channel_delete() returns trigger language plpgsql as $$
begin
    delete from files f
     where f.channel_id = old.id
       and not exists (select from forwarded_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from message_block_files where file_id = f.id and channel_id <> old.id);
    update files
       set message_id = null, channel_id = null, position = null
     where channel_id = old.id;
    delete from files f
     where f.message_id is null
       and (exists (select from forwarded_files where file_id = f.id and channel_id = old.id)
            or exists (select from message_block_files where file_id = f.id and channel_id = old.id))
       and not exists (select from forwarded_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from message_block_files where file_id = f.id and channel_id <> old.id)
       and not exists (select from scheduled_message_files where file_id = f.id)
       and not exists (select from workspaces where icon_file_id = f.id);
    return old;
end;
$$;
