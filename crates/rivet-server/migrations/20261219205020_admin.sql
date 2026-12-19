-- Member administration, guest expiry, email and domain invites, workspace settings, and audit logs.

alter table workspaces
    add column icon_file_id             uuid references files (id) on delete set null,
    add column who_can_create_channels  text not null default 'members'
        check (who_can_create_channels in ('members', 'admins', 'owners')),
    add column who_can_invite           text not null default 'members'
        check (who_can_invite in ('members', 'admins', 'owners')),
    add column who_can_mention_everyone text not null default 'members'
        check (who_can_mention_everyone in ('members', 'admins', 'owners')),
    -- Null means always editable; 0 means never editable; positive values are seconds after posting.
    add column message_edit_window_secs integer
        check (message_edit_window_secs is null or message_edit_window_secs >= 0),
    -- Lowercase company email domains whose verified accounts may join without an invite.
    add column allowed_domains          text[] not null default '{}';

create index workspaces_allowed_domains on workspaces using gin (allowed_domains);
create index workspaces_icon_file on workspaces (icon_file_id) where icon_file_id is not null;

alter table members
    -- Optional end date for guest access. Checked on every request alongside `deactivated_at`.
    add column guest_expires_at timestamptz,
    -- Admin who deactivated this member. Null while active or when they left voluntarily.
    add column deactivated_by   uuid references members (id) on delete set null,
    -- True only when `deactivated_at` was set by `members.leave`, separating self-departure from
    -- admin deactivation.
    add column left_voluntarily boolean not null default false;

alter table invites
    -- Target email for an email invite; null for a shareable link invite.
    add column email            citext,
    -- Channels a guest invited with this invite starts in.
    add column guest_channels   uuid[] not null default '{}',
    -- Optional end date for guests who join with this invite.
    add column guest_expires_at timestamptz;

-- Administrative actions written in the same transaction as the change they describe.
create table audit_logs (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    actor_id     uuid not null references members on delete cascade,
    action       text not null,
    target_kind  text not null default '',
    target_id    uuid,
    -- Small structured metadata; never holds tokens, passwords, invite secrets or message text.
    details      jsonb not null default '{}',
    created_at   timestamptz not null default now()
);
create index audit_logs_workspace on audit_logs (workspace_id, id desc);
