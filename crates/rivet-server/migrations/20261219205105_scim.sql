-- SCIM 2.0 provisioning: bearer tokens per organisation, linked SCIM users, and SCIM-managed groups.

-- Long-lived bearer tokens issued by an organisation's admins for SCIM 2.0 identity providers.
create table scim_tokens (
    id           uuid primary key,
    org_id       uuid not null references organizations on delete cascade,
    name         text not null check (name <> ''),
    -- SHA-256 of the `rvsc_...` bearer token. Shown once on creation and never stored in plain text.
    token_hash   bytea not null unique,
    created_by   uuid not null references accounts on delete cascade,
    created_at   timestamptz not null default now(),
    expires_at   timestamptz,
    last_used_at timestamptz,
    revoked_at   timestamptz
);
create index scim_tokens_org on scim_tokens (org_id, id desc);

-- Links an organisation's SCIM User resource to a Rivet account and records the last profile
-- values sent by the identity provider so a person's own later edits stay intact until the
-- provider sends a changed value.
create table scim_users (
    org_id              uuid not null references organizations on delete cascade,
    account_id          uuid not null references accounts on delete cascade,
    external_id         text check (external_id is null or external_id <> ''),
    user_name           citext not null check (user_name <> ''),
    given_name          text not null default '',
    family_name         text not null default '',
    synced_display_name text not null default '',
    synced_full_name    text not null default '',
    synced_title        text not null default '',
    synced_phone        text not null default '',
    synced_time_zone    text check (synced_time_zone is null or synced_time_zone <> ''),
    active              boolean not null default true,
    created_at          timestamptz not null default now(),
    updated_at          timestamptz not null default now(),
    primary key (org_id, account_id),
    unique (org_id, user_name)
);
create unique index scim_users_org_external_id
    on scim_users (org_id, external_id)
    where external_id is not null;
create index scim_users_account on scim_users (account_id);

-- Tracks which Rivet user groups are managed by SCIM for an organisation and stores their
-- provider `externalId`. Groups made by people have no row here and are never taken over silently.
create table scim_groups (
    org_id      uuid not null references organizations on delete cascade,
    group_id    uuid not null unique references user_groups on delete cascade,
    external_id text check (external_id is null or external_id <> ''),
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now(),
    primary key (org_id, group_id)
);
create unique index scim_groups_org_external_id
    on scim_groups (org_id, external_id)
    where external_id is not null;
