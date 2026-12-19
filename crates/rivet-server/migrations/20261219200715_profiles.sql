-- Member profiles, statuses, and do not disturb settings.

alter table members
    add column pronouns         text not null default '',
    add column phone            text not null default '',
    add column time_zone        text check (time_zone is null or time_zone <> ''),
    add column status_emoji     text not null default '',
    add column status_text      text not null default '',
    add column status_until     timestamptz,
    add column dnd_paused_until timestamptz,
    add column dnd_schedule     jsonb,
    add constraint members_status_until_requires_status
        check (status_until is null or status_emoji <> '' or status_text <> '');

-- Finds expiring statuses quickly without scanning members who don't have one.
create index members_status_until on members (status_until, workspace_id) where status_until is not null;
