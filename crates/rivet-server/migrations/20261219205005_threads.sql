-- Followed threads, read positions, and indexes for listing threads and counting unread ones.

create table thread_follows (
    thread_id  uuid not null references messages on delete cascade,
    member_id  uuid not null references members on delete cascade,
    channel_id uuid not null references channels on delete cascade,
    -- False records an explicit unfollow so later replies by others do not re-follow the thread.
    following  boolean not null default true,
    last_read  bigint not null default 0,
    primary key (member_id, thread_id)
);

-- Serves workspaces.boot and threads.list with an index-only scan of one member's followed threads.
create index thread_follows_active on thread_follows (member_id, channel_id, thread_id)
    include (last_read) where following;
-- Keeps channel and message cascade deletes from scanning thread_follows.
create index thread_follows_channel on thread_follows (channel_id);
create index thread_follows_thread on thread_follows (thread_id);

-- Serves boot and threads.list joins from followed thread IDs to active thread summaries.
create unique index messages_active_threads on messages (id)
    include (last_reply_seq, reply_count)
    where thread_id is null and reply_count > 0;

-- Serves unread reply counts, unread existence checks, and latest-reply previews per thread.
create index messages_thread_live on messages (thread_id, seq desc)
    include (author_id)
    where thread_id is not null and deleted_at is null;

-- Serves unread @channel/@here checks inside a thread without scanning every unread reply.
create index messages_thread_everyone on messages (thread_id, seq)
    include (author_id)
    where thread_id is not null and deleted_at is null and mentions_everyone;

-- Lets threads.list check for unread direct mentions in one thread with an index-only lookup.
alter table mentions add column thread_id uuid references messages on delete cascade;
update mentions mn
   set thread_id = m.thread_id
  from messages m
 where m.id = mn.message_id and m.thread_id is not null;
create index mentions_thread on mentions (member_id, thread_id, seq) where thread_id is not null;
create index mentions_thread_id on mentions (thread_id) where thread_id is not null;
