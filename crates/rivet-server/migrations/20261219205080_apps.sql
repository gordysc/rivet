-- Workspace apps with bot users, scoped bot tokens, and incoming webhooks.

alter table workspaces
    add column who_can_manage_apps text not null default 'admins'
        check (who_can_manage_apps in ('members', 'admins', 'owners'));

-- Bots are workspace members without a login account. They always hold the `member` role and
-- never have guest expiry dates.
alter table members
    alter column account_id drop not null,
    add column is_bot boolean not null default false,
    add constraint members_bot_no_account check (not is_bot or account_id is null),
    add constraint members_human_has_account check (is_bot or account_id is not null),
    add constraint members_bot_role check (not is_bot or role = 'member'),
    add constraint members_bot_no_guest_expiry check (not is_bot or guest_expires_at is null);

create table apps (
    id            uuid primary key,
    workspace_id  uuid not null references workspaces on delete cascade,
    bot_member_id uuid not null unique references members on delete cascade,
    created_by    uuid not null references members on delete cascade,
    name          text not null,
    description   text not null default '',
    scopes        text[] not null default '{}',
    disabled_at   timestamptz,
    created_at    timestamptz not null default now(),
    updated_at    timestamptz not null default now(),
    -- Keep stored scope strings limited to the known bot scopes.
    check (scopes <@ array[
        'channels:read',
        'messages:read',
        'messages:write',
        'reactions:write',
        'people:read',
        'files:read',
        'files:write'
    ]::text[])
);
create index apps_workspace on apps (workspace_id, id desc);

create table bot_tokens (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    app_id       uuid not null references apps on delete cascade,
    created_by   uuid not null references members on delete cascade,
    name         text not null,
    -- SHA-256 of the `rvb_...` token. Shown once on creation and never stored in plain text.
    token_hash   bytea not null unique,
    created_at   timestamptz not null default now(),
    last_used_at timestamptz,
    revoked_at   timestamptz
);
create index bot_tokens_app on bot_tokens (app_id, id desc);
create index bot_tokens_workspace on bot_tokens (workspace_id);

create table webhooks (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    app_id       uuid not null references apps on delete cascade,
    channel_id   uuid not null references channels on delete cascade,
    created_by   uuid not null references members on delete cascade,
    name         text not null,
    -- SHA-256 of the `rvw_...` webhook secret. Shown once on create or rotate and never stored.
    secret_hash  bytea not null,
    created_at   timestamptz not null default now(),
    rotated_at   timestamptz,
    last_used_at timestamptz,
    revoked_at   timestamptz
);
create index webhooks_app on webhooks (app_id, id desc);
create index webhooks_workspace on webhooks (workspace_id);
create index webhooks_channel on webhooks (channel_id);
