-- Message retention settings, legal holds with preserved content vaults, event message tagging,
-- and indexes for retention, hold cleanup and event log trimming workers.

-- Workspace-wide default message retention in days. Null means keep messages forever.
alter table workspaces
    add column message_retention_days integer
        check (message_retention_days is null or (message_retention_days >= 1 and message_retention_days <= 36500));

create index workspaces_retention on workspaces (id) where message_retention_days is not null;

-- Per-channel retention override replacing the workspace default.
-- Null inherits the workspace default; 0 keeps forever; positive values remove messages after N days.
alter table channels
    add column retention_days integer
        check (retention_days is null or retention_days = 0 or (retention_days >= 1 and retention_days <= 36500));

create index channels_retention on channels (workspace_id, id) where retention_days is not null;

-- Expose `retention_days` through `channel_view` so every member who can see a channel sees its rule.
create or replace view channel_view as
select id, workspace_id, kind, name, topic, purpose, created_by, created_at, archived_at is not null as archived,
       auto_join, member_count, last_seq, dm_key,
       case when dm_key is null then '{}' else string_to_array(dm_key, ',')::uuid[] end as dm_members,
       retention_days
  from channels;

-- Supports per-channel retention scans ordered oldest first.
create index messages_channel_created on messages (channel_id, created_at, id);

-- Tag message-bearing events with their message ID so deletion and retention scrub old text in O(log n).
alter table events add column message_id uuid;

update events
   set message_id = case payload->>'type'
       when 'message_posted' then (payload->'message'->>'id')::uuid
       when 'message_updated' then (payload->'message'->>'id')::uuid
       when 'pin_added' then (payload->'pin'->'message'->>'id')::uuid
       when 'link_previews_updated' then (payload->>'message')::uuid
       else null
   end
 where payload->>'type' in ('message_posted', 'message_updated', 'pin_added', 'link_previews_updated');

create index events_message on events (workspace_id, message_id) where message_id is not null;
create index events_workspace_age on events (workspace_id, created_at, seq);

-- Active and released legal holds managed only by workspace owners.
create table legal_holds (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    name         text not null check (name <> ''),
    reason       text not null check (reason <> ''),
    target_kind  text not null check (target_kind in ('member', 'channel')),
    target_id    uuid not null,
    created_by   uuid not null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    released_by  uuid,
    released_at  timestamptz,
    check (released_by is null or released_at is not null),
    foreign key (workspace_id, created_by) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, released_by) references members (workspace_id, id) on delete set null (released_by)
);
create index legal_holds_workspace on legal_holds (workspace_id, id desc);
create index legal_holds_active_target on legal_holds (workspace_id, target_kind, target_id) where released_at is null;

-- Preserved snapshots of messages edited, deleted, expired or in deleted channels while covered by a hold.
-- Intentionally has no foreign keys to `messages` or `channels` so hard deletes cannot wipe held content.
create table preserved_messages (
    id                   uuid primary key,
    workspace_id         uuid not null references workspaces on delete cascade,
    message_id           uuid not null,
    channel_id           uuid not null,
    author_id            uuid not null,
    seq                  bigint not null,
    kind                 text not null check (kind in ('text', 'joined', 'left', 'notice')),
    text                 text not null,
    thread_id            uuid,
    broadcast            boolean not null default false,
    forwarded_message_id uuid,
    forwarded_channel_id uuid,
    forwarded_author_id  uuid,
    forwarded_created_at timestamptz,
    forwarded_text       text,
    message_created_at   timestamptz not null,
    message_edited_at    timestamptz,
    reason               text not null check (reason in ('edited', 'deleted', 'expired', 'channel_deleted')),
    captured_at          timestamptz not null default now(),
    check (
        (forwarded_message_id is null) = (forwarded_channel_id is null)
        and (forwarded_message_id is null) = (forwarded_author_id is null)
        and (forwarded_message_id is null) = (forwarded_created_at is null)
        and (forwarded_message_id is null) = (forwarded_text is null)
    )
);
create index preserved_messages_workspace_channel on preserved_messages (workspace_id, channel_id, id desc);
create index preserved_messages_workspace_author on preserved_messages (workspace_id, author_id, id desc);
create index preserved_messages_workspace_id on preserved_messages (workspace_id, id);

-- Preserved metadata and storage keys for files deleted, expired or in deleted channels while covered by a hold.
create table preserved_files (
    id                   uuid primary key,
    workspace_id         uuid not null references workspaces on delete cascade,
    file_id              uuid not null,
    message_id           uuid,
    channel_id           uuid,
    author_id            uuid,
    uploaded_by          uuid not null,
    name                 text not null,
    size                 bigint not null check (size >= 0),
    media_type           text not null,
    kind                 text not null check (kind in ('image', 'video', 'audio', 'text', 'pdf', 'other')),
    width                integer,
    height               integer,
    storage_key          text not null,
    thumbnail_key        text,
    thumbnail_media_type text,
    thumbnail_size       bigint check (thumbnail_size >= 0),
    file_created_at      timestamptz not null,
    reason               text not null check (reason in ('deleted', 'expired', 'channel_deleted')),
    captured_at          timestamptz not null default now(),
    check ((thumbnail_key is null) = (thumbnail_media_type is null)
       and (thumbnail_key is null) = (thumbnail_size is null))
);
create index preserved_files_storage_key on preserved_files (storage_key);
create index preserved_files_thumbnail_key on preserved_files (thumbnail_key) where thumbnail_key is not null;
create index preserved_files_workspace_channel on preserved_files (workspace_id, channel_id, id desc) where channel_id is not null;
create index preserved_files_workspace_author on preserved_files (workspace_id, author_id, id desc) where author_id is not null;
create index preserved_files_workspace_uploader on preserved_files (workspace_id, uploaded_by, id desc);
create index preserved_files_workspace_file on preserved_files (workspace_id, file_id);

-- Skip queueing file bytes for deletion while any preserved file record still holds those keys.
create or replace function queue_file_deletions() returns trigger language plpgsql as $$
begin
    if not exists (
        select 1 from preserved_files pf
         where pf.storage_key = old.storage_key or pf.thumbnail_key = old.storage_key
    ) then
        insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    end if;
    if old.thumbnail_key is not null and not exists (
        select 1 from preserved_files pf
         where pf.storage_key = old.thumbnail_key or pf.thumbnail_key = old.thumbnail_key
    ) then
        insert into storage_deletions (storage_key) values (old.thumbnail_key) on conflict do nothing;
    end if;
    return null;
end;
$$;

-- Queue preserved file bytes for deletion once the last preserved row and every live file row are gone.
create function queue_preserved_file_deletions() returns trigger language plpgsql as $$
begin
    if not exists (
        select 1 from files f
         where f.storage_key = old.storage_key or f.thumbnail_key = old.storage_key
    ) and not exists (
        select 1 from preserved_files pf
         where pf.storage_key = old.storage_key or pf.thumbnail_key = old.storage_key
    ) then
        insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    end if;
    if old.thumbnail_key is not null
       and not exists (
           select 1 from files f
            where f.storage_key = old.thumbnail_key or f.thumbnail_key = old.thumbnail_key
       )
       and not exists (
           select 1 from preserved_files pf
            where pf.storage_key = old.thumbnail_key or pf.thumbnail_key = old.thumbnail_key
       ) then
        insert into storage_deletions (storage_key) values (old.thumbnail_key) on conflict do nothing;
    end if;
    return null;
end;
$$;

create trigger preserved_files_queue_deletions
    after delete on preserved_files
    for each row execute function queue_preserved_file_deletions();
