-- Workspace Slack imports: unclaimed imported members, import job state and leases,
-- Slack-to-Rivet ID deduplication mappings, and archive deletion queueing.

-- Imported human members start without a login account (`imported_unclaimed = true`) so they
-- cannot sign in until an admin invites them or single sign-on matches their verified email.
alter table members
    add column import_email       citext,
    add column imported_unclaimed boolean not null default false,
    drop constraint members_human_has_account,
    add constraint members_human_has_account check (is_bot or imported_unclaimed or account_id is not null),
    add constraint members_unclaimed_rules check (not imported_unclaimed or (not is_bot and account_id is null)),
    add constraint members_import_email_only_unclaimed check (import_email is null or imported_unclaimed);

create unique index members_workspace_import_email
    on members (workspace_id, import_email)
    where import_email is not null and imported_unclaimed;

-- Slack workspace import jobs, resumable cursors, progress counters, dry-run checks, reports,
-- encrypted optional Slack download tokens, and multi-server worker leases.
create table workspace_imports (
    id                    uuid primary key,
    workspace_id          uuid not null references workspaces on delete cascade,
    requested_by          uuid not null,
    status                text not null default 'uploaded'
                          check (status in ('uploaded', 'checked', 'pending', 'running', 'stopped', 'completed', 'failed')),
    archive_name          text not null default 'export.zip',
    storage_key           text unique,
    archive_size_bytes    bigint not null check (archive_size_bytes >= 0),
    slack_team_id           text not null default '',
    download_files          boolean not null default false,
    skip_unverified_matches boolean not null default false,
    -- XChaCha20-Poly1305 ciphertext bound to `id`; never stored in clear text, cleared when finished.
    encrypted_slack_token bytea,
    check_report          jsonb,
    cursor_state          jsonb not null default '{}',
    progress_state        jsonb not null default '{}',
    report_state          jsonb not null default '{}',
    -- Multi-server lease state for claiming once and taking over after a crash.
    lease_token           uuid,
    lease_expires_at      timestamptz,
    attempts              integer not null default 0 check (attempts >= 0),
    failure_reason        text,
    -- Lifecycle timestamps.
    created_at            timestamptz not null default now(),
    updated_at            timestamptz not null default now(),
    started_at            timestamptz,
    finished_at           timestamptz,
    stopped_by            uuid,
    stopped_at            timestamptz,
    check ((lease_token is null) = (lease_expires_at is null)),
    check (status <> 'running' or lease_token is not null),
    check (status <> 'failed' or failure_reason is not null),
    check (stopped_by is null or stopped_at is not null),
    foreign key (workspace_id, requested_by) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, stopped_by) references members (workspace_id, id) on delete set null (stopped_by)
);

-- Newest-first workspace listing (`imports.list`).
create index workspace_imports_workspace on workspace_imports (workspace_id, id desc);
-- Claiming pending imports or stale running leases across servers.
create index workspace_imports_claimable on workspace_imports (created_at, id)
    where status in ('pending', 'running');
-- Enforcing per-workspace concurrency across servers.
create index workspace_imports_running on workspace_imports (workspace_id, lease_expires_at)
    where status = 'running';

-- Maps every imported Slack entity (user, bot, channel, message ts, file, pin) to its Rivet ID
-- within one workspace and Slack team so reruns and newer exports never create duplicates or
-- overwrite later changes.
create table import_mappings (
    workspace_id  uuid not null references workspaces on delete cascade,
    slack_team_id text not null,
    entity_kind   text not null check (entity_kind in ('user', 'bot', 'channel', 'channel_member', 'message', 'file', 'pin')),
    slack_id      text not null,
    rivet_id      uuid not null,
    created_at    timestamptz not null default now(),
    primary key (workspace_id, slack_team_id, entity_kind, slack_id)
);

create index import_mappings_rivet on import_mappings (workspace_id, entity_kind, rivet_id);

-- Queue an import archive's storage key in `storage_deletions` when the row is deleted or cleared.
create function queue_import_deletions() returns trigger language plpgsql as $$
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

create trigger workspace_imports_queue_deletions
    after delete or update of storage_key on workspace_imports
    for each row execute function queue_import_deletions();
