-- Accounts, organisations, workspaces, channels, messages, and the log of what changed.
--
-- Text columns that hold an enum have a check constraint naming every value, so a typo in the code
-- fails loudly. IDs are UUIDv7, made by the server, so they sort by age.

create extension if not exists citext;
create extension if not exists pg_trgm;

create table accounts (
    id            uuid primary key,
    email         citext not null unique,
    name          text not null,
    -- An Argon2id hash in PHC form. Null for accounts that sign in some other way.
    password_hash text,
    created_at    timestamptz not null default now()
);

create table sessions (
    id           uuid primary key,
    account_id   uuid not null references accounts on delete cascade,
    -- SHA-256 of the token. The token itself is never stored.
    token_hash   bytea not null unique,
    user_agent   text not null default '',
    created_at   timestamptz not null default now(),
    last_used_at timestamptz not null default now(),
    expires_at   timestamptz not null
);
create index sessions_account on sessions (account_id);

create table organizations (
    id         uuid primary key,
    name       text not null,
    created_at timestamptz not null default now()
);

create table org_members (
    org_id     uuid not null references organizations on delete cascade,
    account_id uuid not null references accounts on delete cascade,
    role       text not null check (role in ('member', 'admin', 'owner')),
    primary key (org_id, account_id)
);
create index org_members_account on org_members (account_id);

create table workspaces (
    id         uuid primary key,
    org_id     uuid not null references organizations on delete cascade,
    name       text not null,
    slug       text not null unique,
    -- The position of the newest event. See src/change.rs, the only code that moves it.
    event_seq  bigint not null default 0,
    created_at timestamptz not null default now()
);
create index workspaces_org on workspaces (org_id);

create table members (
    id             uuid primary key,
    workspace_id   uuid not null references workspaces on delete cascade,
    account_id     uuid not null references accounts on delete cascade,
    role           text not null check (role in ('guest', 'member', 'admin', 'owner')),
    display_name   text not null,
    full_name      text not null,
    title          text not null default '',
    deactivated_at timestamptz,
    joined_at      timestamptz not null default now(),
    unique (workspace_id, account_id)
);
create index members_account on members (account_id);

create table invites (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    created_by   uuid not null references members on delete cascade,
    code_hash    bytea not null unique,
    role         text not null check (role in ('guest', 'member', 'admin', 'owner')),
    uses         integer not null default 0,
    max_uses     integer,
    expires_at   timestamptz not null,
    revoked_at   timestamptz,
    created_at   timestamptz not null default now()
);
create index invites_workspace on invites (workspace_id);

create table channels (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    kind         text not null check (kind in ('public', 'private', 'dm', 'group')),
    name         text not null default '',
    topic        text not null default '',
    purpose      text not null default '',
    created_by   uuid references members on delete set null,
    created_at   timestamptz not null default now(),
    archived_at  timestamptz,
    -- New members are added to it.
    auto_join    boolean not null default false,
    -- Kept by the code that adds and removes members: counting them for every channel is slow.
    member_count bigint not null default 0,
    last_seq     bigint not null default 0,
    -- Direct messages: the sorted IDs of who's in it, so that the same people always share one.
    dm_key       text,
    check ((kind in ('dm', 'group')) = (dm_key is not null)),
    unique (workspace_id, dm_key)
);
create unique index channels_name on channels (workspace_id, name) where kind in ('public', 'private');
create index channels_search on channels using gin (name gin_trgm_ops);

create table channel_members (
    channel_id uuid not null references channels on delete cascade,
    member_id  uuid not null references members on delete cascade,
    last_read  bigint not null default 0,
    muted      boolean not null default false,
    starred    boolean not null default false,
    joined_at  timestamptz not null default now(),
    primary key (channel_id, member_id)
);
create index channel_members_member on channel_members (member_id);

create table messages (
    id                uuid primary key,
    workspace_id      uuid not null references workspaces on delete cascade,
    channel_id        uuid not null references channels on delete cascade,
    seq               bigint not null,
    author_id         uuid not null references members on delete cascade,
    kind              text not null default 'text' check (kind in ('text', 'joined', 'left', 'notice')),
    text              text not null,
    -- The message that began the thread this replies in.
    thread_id         uuid references messages on delete cascade,
    broadcast         boolean not null default false,
    mentions_everyone boolean not null default false,
    reply_count       bigint not null default 0,
    last_reply_seq    bigint,
    last_reply_at     timestamptz,
    -- Made by the client, so that sending the same message twice posts it once.
    nonce             uuid not null,
    created_at        timestamptz not null default now(),
    edited_at         timestamptz,
    deleted_at        timestamptz,
    unique (author_id, nonce)
);
-- A channel's history, without the replies that show only in threads.
create index messages_history on messages (channel_id, seq desc) where thread_id is null or broadcast;
create index messages_thread on messages (thread_id, seq) where thread_id is not null;
create index messages_everyone on messages (channel_id, seq) where mentions_everyone;

-- One row for each person a message mentions by name.
create table mentions (
    member_id  uuid not null references members on delete cascade,
    channel_id uuid not null references channels on delete cascade,
    seq        bigint not null,
    message_id uuid not null references messages on delete cascade,
    primary key (member_id, channel_id, seq)
);
create index mentions_message on mentions (message_id);

create table reactions (
    message_id uuid not null references messages on delete cascade,
    member_id  uuid not null references members on delete cascade,
    emoji      text not null,
    created_at timestamptz not null default now(),
    primary key (message_id, emoji, member_id)
);

-- What changed, in order, for clients to follow. See src/change.rs.
create table events (
    workspace_id uuid not null references workspaces on delete cascade,
    seq          bigint not null,
    audience     text not null check (audience in ('workspace', 'regulars', 'channel', 'member')),
    -- The channel or member it's for.
    audience_id  uuid,
    -- `json`, not `jsonb`: it's only ever passed on as it is.
    payload      json not null,
    created_at   timestamptz not null default now(),
    primary key (workspace_id, seq)
);
create index events_age on events (created_at);

-- A message with everything `rivet_core::message::Message` holds.
create view message_view as
select m.id, m.workspace_id, m.channel_id, m.seq, m.author_id, m.kind, m.text, m.thread_id, m.broadcast,
       m.reply_count, m.last_reply_seq, m.last_reply_at, m.created_at, m.edited_at,
       m.deleted_at is not null as deleted,
       (select coalesce(json_agg(json_build_object('emoji', r.emoji, 'members', r.members) order by r.first), '[]')
          from (select emoji, json_agg(member_id order by created_at) as members, min(created_at) as first
                  from reactions where message_id = m.id group by emoji) r) as reactions,
       case when m.reply_count = 0 then '{}' else
           array(select author_id from messages where thread_id = m.id and deleted_at is null
                  group by author_id order by max(seq) desc limit 5)
       end as repliers
  from messages m;

-- A channel with everything `rivet_core::channel::Channel` holds.
create view channel_view as
select id, workspace_id, kind, name, topic, purpose, created_by, created_at, archived_at is not null as archived,
       auto_join, member_count, last_seq, dm_key,
       case when dm_key is null then '{}' else string_to_array(dm_key, ',')::uuid[] end as dm_members
  from channels;

-- How many unread messages in a channel call for a member: those that mention them, or in a direct
-- message every one they didn't write.
create function unread_mentions(of_channel uuid, of_member uuid, read bigint) returns bigint
language sql stable as $$
    select case when (select kind from channels where id = of_channel) in ('dm', 'group')
        then (select count(*) from messages
               where channel_id = of_channel and seq > read and author_id <> of_member
                 and deleted_at is null and (thread_id is null or broadcast))
        else (select count(*) from (
                 select seq from mentions where member_id = of_member and channel_id = of_channel and seq > read
                 union
                 select seq from messages
                  where channel_id = of_channel and seq > read and mentions_everyone
                    and author_id <> of_member and deleted_at is null) unread)
    end
$$;
