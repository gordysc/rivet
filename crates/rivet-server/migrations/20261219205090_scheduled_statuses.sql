-- Scheduled member statuses, status-driven notification pausing, and saved earlier statuses.

alter table members
    add column status_pause_notifications      boolean not null default false,
    add column prev_status_emoji               text not null default '',
    add column prev_status_text                text not null default '',
    add column prev_status_until               timestamptz,
    add column prev_status_pause_notifications boolean not null default false,
    add constraint members_status_pause_requires_status
        check (not status_pause_notifications or status_emoji <> '' or status_text <> ''),
    add constraint members_prev_status_until_requires_status
        check (prev_status_until is null or prev_status_emoji <> '' or prev_status_text <> ''),
    add constraint members_prev_status_pause_requires_status
        check (not prev_status_pause_notifications or prev_status_emoji <> '' or prev_status_text <> '');

-- Member statuses scheduled to start at a future time.
-- Rows start as `pending`, move to `active` while running (when `ends_at` is set), and move to
-- `ended` once finished, superseded, overridden by a manual status change, or skipped for an
-- inactive member.
create table scheduled_statuses (
    id                  uuid primary key,
    workspace_id        uuid not null references workspaces on delete cascade,
    member_id           uuid not null,
    emoji               text not null default '',
    text                text not null default '',
    starts_at           timestamptz not null,
    ends_at             timestamptz,
    pause_notifications boolean not null default false,
    state               text not null default 'pending' check (state in ('pending', 'active', 'ended')),
    created_at          timestamptz not null default now(),
    updated_at          timestamptz not null default now(),
    check (emoji <> '' or text <> ''),
    check (ends_at is null or ends_at > starts_at),
    check (state <> 'active' or ends_at is not null),
    foreign key (workspace_id, member_id) references members (workspace_id, id) on delete cascade
);

-- Lists a member's pending scheduled statuses soonest first and enforces the per-member cap.
create index scheduled_statuses_member_pending
    on scheduled_statuses (workspace_id, member_id, starts_at, id)
    where state = 'pending';

-- Finds pending scheduled statuses whose start time has arrived.
create index scheduled_statuses_due_start
    on scheduled_statuses (starts_at, workspace_id, member_id, id)
    where state = 'pending';

-- Finds active scheduled statuses whose end time has arrived.
create index scheduled_statuses_due_end
    on scheduled_statuses (ends_at, workspace_id, member_id, id)
    where state = 'active';

-- Finds a member's active scheduled statuses for overlap resolution, manual override, and expiry exclusion.
create index scheduled_statuses_member_active
    on scheduled_statuses (workspace_id, member_id, starts_at, id)
    where state = 'active';
