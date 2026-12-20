-- Workspace data exports in Slack's ZIP format, short-lived download links,
-- deletion queueing, and paging indexes for streaming exports.

create table workspace_exports (
    id               uuid primary key,
    workspace_id     uuid not null references workspaces on delete cascade,
    requested_by     uuid not null,
    status           text not null default 'pending'
                     check (status in ('pending', 'running', 'ready', 'failed', 'cancelled', 'expired')),
    -- Optional inclusive UTC date bounds and explicit channel filter.
    from_date        date,
    to_date          date,
    channel_ids      uuid[] not null default '{}',
    include_private  boolean not null default false,
    include_files    boolean not null default false,
    include_held     boolean not null default false,
    -- Snapshot boundary recorded when the export was requested so new posts do not bleed in.
    snapshot_at      timestamptz not null,
    snapshot_seq     bigint not null check (snapshot_seq >= 0),
    -- Progress counters updated periodically while the worker runs.
    channels_done    bigint not null default 0 check (channels_done >= 0),
    channels_total   bigint not null default 0 check (channels_total >= 0),
    messages_written bigint not null default 0 check (messages_written >= 0),
    files_written    bigint not null default 0 check (files_written >= 0),
    bytes_written    bigint not null default 0 check (bytes_written >= 0),
    -- Multi-server lease state for claiming once and taking over after a crash.
    lease_token      uuid,
    lease_expires_at timestamptz,
    attempts         integer not null default 0 check (attempts >= 0),
    -- Completed ZIP artifact details (`storage_key` is cleared when expired).
    storage_key      text unique,
    size_bytes       bigint check (size_bytes is null or size_bytes >= 0),
    failure_reason   text,
    -- Lifecycle timestamps.
    created_at       timestamptz not null default now(),
    updated_at       timestamptz not null default now(),
    started_at       timestamptz,
    finished_at      timestamptz,
    cancelled_by     uuid,
    cancelled_at     timestamptz,
    expires_at       timestamptz,
    check (from_date is null or to_date is null or from_date <= to_date),
    check ((lease_token is null) = (lease_expires_at is null)),
    check (status <> 'running' or lease_token is not null),
    check (status <> 'ready' or (storage_key is not null and size_bytes is not null and expires_at is not null)),
    check (status <> 'failed' or failure_reason is not null),
    check (cancelled_by is null or cancelled_at is not null),
    foreign key (workspace_id, requested_by) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, cancelled_by) references members (workspace_id, id) on delete set null (cancelled_by)
);

-- Newest-first workspace listing (`exports.list`).
create index workspace_exports_workspace on workspace_exports (workspace_id, id desc);
-- Claiming pending exports or stale running leases across servers.
create index workspace_exports_claimable on workspace_exports (created_at, id)
    where status in ('pending', 'running');
-- Enforcing per-workspace concurrency across servers.
create index workspace_exports_running on workspace_exports (workspace_id, lease_expires_at)
    where status = 'running';
-- Sweeping expired finished exports without scanning active or old rows.
create index workspace_exports_expires on workspace_exports (expires_at)
    where status = 'ready' and expires_at is not null;

-- Short-lived, token-hashed download links tied to the member and session that created them.
create table export_downloads (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    export_id    uuid not null references workspace_exports on delete cascade,
    member_id    uuid not null,
    session_id   uuid not null references sessions on delete cascade,
    -- SHA-256 of the `rve_...` download token. The raw token is never stored.
    token_hash   bytea not null unique,
    expires_at   timestamptz not null,
    created_at   timestamptz not null default now(),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade
);
create index export_downloads_export on export_downloads (export_id);
create index export_downloads_expires on export_downloads (expires_at);

-- Keyset paging indexes for streaming live and legal-hold messages and files in chronological order.
create index messages_export_order on messages (channel_id, created_at, seq, id);
create index messages_thread_export_order on messages (thread_id, created_at, seq, id)
    where thread_id is not null;
create index preserved_messages_export_order on preserved_messages (workspace_id, channel_id, message_created_at, seq, captured_at, id);
create index preserved_files_workspace_message on preserved_files (workspace_id, message_id, id)
    where message_id is not null;

-- Queue an export's ZIP bytes in `storage_deletions` when the row is deleted or expires.
create function queue_export_deletions() returns trigger language plpgsql as $$
begin
    if tg_op = 'DELETE' then
        if old.storage_key is not null then
            insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
        end if;
    elsif tg_op = 'UPDATE' then
        if old.storage_key is not null and old.storage_key is distinct from new.storage_key then
            insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
        end if;
    end if;
    return null;
end;
$$;

create trigger workspace_exports_queue_deletions
    after delete or update of storage_key on workspace_exports
    for each row execute function queue_export_deletions();
