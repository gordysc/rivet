-- Add forwarded message snapshots and forwarded file references, preserving forwarded files when
-- the original message or channel is deleted, snapshotting forwarded file names, and indexing
-- forwarded text and file names for search and listing.

alter table messages
    add column forwarded_message_id uuid,
    add column forwarded_channel_id uuid,
    add column forwarded_author_id  uuid,
    add column forwarded_created_at timestamptz,
    add column forwarded_text       text,
    add constraint messages_forwarded_complete check (
        (forwarded_message_id is null) = (forwarded_channel_id is null)
        and (forwarded_message_id is null) = (forwarded_author_id is null)
        and (forwarded_message_id is null) = (forwarded_created_at is null)
        and (forwarded_message_id is null) = (forwarded_text is null)
    );

-- Rebuild `messages.search_tsv` so full-text search indexes both the caller's commentary and any
-- copied forwarded text using the same `message_search_text` helper.
drop index messages_search_tsv;
alter table messages drop column search_tsv;
alter table messages
    add column search_tsv tsvector
    generated always as (
        to_tsvector(
            'public.rivet_search',
            public.message_search_text(text)
                || case
                    when forwarded_text is null or forwarded_text = '' then ''
                    else ' ' || public.message_search_text(forwarded_text)
                end
        )
    ) stored;
create index messages_search_tsv
    on messages using gin (workspace_id, search_tsv)
    where deleted_at is null and kind = 'text';

-- Links a forwarded message to files from the original message, keeping the file's name as it was
-- at the moment of the forward so later `files.rename` calls do not mutate earlier forwards.
create table forwarded_files (
    workspace_id uuid not null references workspaces on delete cascade,
    message_id   uuid not null,
    channel_id   uuid not null,
    file_id      uuid not null references files on delete cascade,
    position     smallint not null check (position >= 0),
    name         text not null,
    name_tsv     tsvector generated always as (to_tsvector('public.rivet_search', public.search_words(name))) stored,
    primary key (message_id, file_id),
    foreign key (workspace_id, channel_id, message_id)
        references messages (workspace_id, channel_id, id) on delete cascade
);
create index forwarded_files_file on forwarded_files (file_id);
create index forwarded_files_message on forwarded_files (message_id, position, file_id);
create index forwarded_files_workspace on forwarded_files (workspace_id, file_id desc, message_id desc);
create index forwarded_files_channel on forwarded_files (channel_id, file_id desc, message_id desc);
create index forwarded_files_search_name on forwarded_files using gin (workspace_id, name_tsv);

-- Before any channel deletion (via `channels.delete` or direct SQL), delete unforwarded files in
-- that channel (queueing their bytes via `files_queue_deletions`), detach files still shown by a
-- forward in another channel in one atomic update (so `files_check` holds and later FK cascades
-- never touch them), and remove detached files whose last remaining forward was in this channel.
create function preserve_forwarded_files_on_channel_delete() returns trigger language plpgsql as $$
begin
    delete from files f
     where f.channel_id = old.id
       and not exists (
           select 1 from forwarded_files ff
            where ff.file_id = f.id and ff.channel_id <> old.id
       );
    update files
       set message_id = null, channel_id = null, position = null
     where channel_id = old.id;
    delete from files f
     where f.message_id is null
       and exists (select 1 from forwarded_files ff where ff.file_id = f.id and ff.channel_id = old.id)
       and not exists (select 1 from forwarded_files ff where ff.file_id = f.id and ff.channel_id <> old.id)
       and not exists (select 1 from scheduled_message_files smf where smf.file_id = f.id)
       and not exists (select 1 from workspaces w where w.id = f.workspace_id and w.icon_file_id = f.id);
    return old;
end;
$$;

create trigger channels_preserve_forwarded_files
    before delete on channels
    for each row execute function preserve_forwarded_files_on_channel_delete();

-- Extend `message_view` with the forwarded snapshot and its live file list (using each forward's
-- snapshotted file name).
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
       ) end as forwarded
  from messages m;
