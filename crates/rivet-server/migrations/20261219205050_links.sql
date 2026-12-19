-- Link previews: workspace setting, cached preview images and page metadata, background fetch
-- queue, per-message previews and dismissals, and updated message_view.

alter table workspaces
    add column link_previews boolean not null default true;

-- Re-encoded raster copies of remote preview images stored in object storage. Never SVG or HTML.
create table link_preview_images (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    storage_key  text not null unique,
    media_type   text not null check (media_type in ('image/jpeg', 'image/png')),
    size         bigint not null check (size >= 0),
    width        integer not null check (width > 0),
    height       integer not null check (height > 0),
    created_at   timestamptz not null default now()
);
create index link_preview_images_workspace on link_preview_images (workspace_id);

-- Every deleted preview image row queues its storage key for cleanup, including workspace cascades.
create function queue_link_preview_image_deletions() returns trigger language plpgsql as $$
begin
    insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    return null;
end;
$$;

create trigger link_preview_images_queue_deletions
    after delete on link_preview_images
    for each row execute function queue_link_preview_image_deletions();

-- Per-workspace cache of fetched page metadata and short-lived failure records. Doubles as a
-- time-bounded lease ('fetching') so multiple servers do not fetch the same URL concurrently.
create table link_cache (
    workspace_id uuid not null references workspaces on delete cascade,
    url          text not null,
    status       text not null check (status in ('fetching', 'ok', 'empty')),
    site_name    text,
    title        text,
    description  text,
    image_id     uuid references link_preview_images (id) on delete set null,
    expires_at   timestamptz not null,
    updated_at   timestamptz not null default now(),
    primary key (workspace_id, url)
);
create index link_cache_expires on link_cache (expires_at);
create index link_cache_image on link_cache (image_id) where image_id is not null;

-- Durable queue of external URLs waiting to be fetched and attached to messages. Coordinated
-- across servers via `for update skip locked` and `available_at` leases.
create table link_fetch_jobs (
    message_id   uuid not null references messages on delete cascade,
    workspace_id uuid not null references workspaces on delete cascade,
    url          text not null,
    position     smallint not null check (position >= 0),
    attempts     smallint not null default 0 check (attempts >= 0),
    available_at timestamptz not null default now(),
    created_at   timestamptz not null default now(),
    primary key (message_id, url)
);
create index link_fetch_jobs_available on link_fetch_jobs (available_at, created_at);
create index link_fetch_jobs_workspace on link_fetch_jobs (workspace_id);

-- External link previews currently attached to messages.
create table message_link_previews (
    message_id   uuid not null references messages on delete cascade,
    workspace_id uuid not null references workspaces on delete cascade,
    url          text not null,
    position     smallint not null check (position >= 0),
    site_name    text,
    title        text,
    description  text,
    image_id     uuid references link_preview_images (id) on delete set null,
    created_at   timestamptz not null default now(),
    primary key (message_id, url)
);
create index message_link_previews_message on message_link_previews (message_id, position);
create index message_link_previews_image on message_link_previews (image_id) where image_id is not null;

-- URLs whose preview was removed by the sender or an admin; survives edits so removed previews do
-- not return.
create table message_dismissed_links (
    message_id uuid not null references messages on delete cascade,
    url        text not null,
    created_at timestamptz not null default now(),
    primary key (message_id, url)
);

-- A message with everything `rivet_core::message::Message` holds, now including external link previews.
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
         where lp.message_id = m.id) as previews
  from messages m;
