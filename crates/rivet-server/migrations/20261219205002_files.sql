-- Uploaded files, their thumbnails, and storage keys waiting to be removed.

create table files (
    id                   uuid primary key,
    workspace_id         uuid not null references workspaces on delete cascade,
    uploaded_by          uuid not null references members on delete cascade,
    -- Where it was shared. Both are null until a message attaches it.
    message_id           uuid references messages on delete set null,
    channel_id           uuid references channels on delete cascade,
    -- Order on the message, starting at 0.
    position             smallint,
    name                 text not null,
    size                 bigint not null check (size >= 0),
    media_type           text not null,
    kind                 text not null check (kind in ('image', 'video', 'audio', 'text', 'pdf', 'other')),
    width                integer,
    height               integer,
    -- Random key in object storage; holds nothing the uploader typed.
    storage_key          text not null unique,
    thumbnail_key        text unique,
    thumbnail_media_type text,
    thumbnail_size       bigint check (thumbnail_size >= 0),
    created_at           timestamptz not null default now(),
    check ((message_id is null) = (channel_id is null)),
    check ((thumbnail_key is null) = (thumbnail_media_type is null)
       and (thumbnail_key is null) = (thumbnail_size is null))
);
create index files_message on files (message_id, position) where message_id is not null;
create index files_workspace_shared on files (workspace_id, id desc) where channel_id is not null;
create index files_channel on files (channel_id, id desc) where channel_id is not null;
create index files_unshared on files (created_at) where message_id is null;

-- Storage keys that no row in files holds: those of deleted files, and those of bytes on their way
-- in. An upload adds its key here first, due a day later, and takes it out when its row is saved.
-- The background sweep removes the bytes of every key that is due.
create table storage_deletions (
    storage_key text primary key,
    created_at  timestamptz not null default now(),
    retry_after timestamptz not null default now()
);
create index storage_deletions_retry on storage_deletions (retry_after, created_at);

-- Every deleted file row queues its keys, including cascades from channels, members and workspaces.
create function queue_file_deletions() returns trigger language plpgsql as $$
begin
    insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    if old.thumbnail_key is not null then
        insert into storage_deletions (storage_key) values (old.thumbnail_key) on conflict do nothing;
    end if;
    return null;
end;
$$;

create trigger files_queue_deletions
    after delete on files
    for each row execute function queue_file_deletions();

-- A message with everything `rivet_core::message::Message` holds, now including attached files.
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
          from files f where f.message_id = m.id) as files
  from messages m;
