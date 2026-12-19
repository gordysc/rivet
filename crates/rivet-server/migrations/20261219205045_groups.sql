-- User groups such as `@design`: handle, members, default public channels, and workspace policy.

alter table workspaces
    add column who_can_manage_groups text not null default 'admins'
        check (who_can_manage_groups in ('members', 'admins', 'owners'));

-- Mentionable groups of workspace members. Disabled groups keep their row, members and default
-- channels so old messages still show their handle and re-enabling restores them intact.
create table user_groups (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    name         text not null check (name <> ''),
    handle       text not null check (handle <> '' and handle = lower(handle)),
    description  text not null default '',
    -- Kept in step with `group_members` so listing groups stays O(1) at thousands of members.
    member_count bigint not null default 0 check (member_count >= 0),
    created_by   uuid references members on delete set null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    disabled_at  timestamptz
);
-- Handles are unique across the workspace (including disabled groups) so re-enabling can never
-- collide and handle lookups stay unambiguous.
create unique index user_groups_handle on user_groups (workspace_id, handle);
create index user_groups_workspace_active on user_groups (workspace_id, handle) where disabled_at is null;

-- Normalized join table so groups with thousands of members join directly against
-- `channel_members (channel_id, member_id)` during mention expansion without rewriting group rows.
create table group_members (
    group_id  uuid not null references user_groups on delete cascade,
    member_id uuid not null references members on delete cascade,
    added_at  timestamptz not null default now(),
    primary key (group_id, member_id)
);
create index group_members_member on group_members (member_id);

-- Public channels that newly added full members of a group join automatically.
create table group_channels (
    group_id   uuid not null references user_groups on delete cascade,
    channel_id uuid not null references channels on delete cascade,
    primary key (group_id, channel_id)
);
create index group_channels_channel on group_channels (channel_id);

-- Lets group create and update check for collisions with member handles in O(log n) even in large
-- workspaces.
create index members_workspace_lower_display_name on members (workspace_id, lower(display_name));

-- Strip `<!subteam^uuid>` group mentions from indexed search text alongside member, channel and
-- broadcast mentions.
create or replace function message_search_text(raw text) returns text
language sql immutable parallel safe as $$
    select replace(
        replace(
            replace(
                regexp_replace(
                    regexp_replace(
                        regexp_replace(
                            raw,
                            '<[@#][0-9a-fA-F-]+>|<!(here|channel|everyone)>|<!subteam\^[0-9a-fA-F-]+(?:\|[^<>\n]+)?>',
                            ' ',
                            'g'
                        ),
                        '<(?:https?://|mailto:)[^|>\s]+\|([^>]+)>',
                        ' \1 ',
                        'g'
                    ),
                    '<(?:https?://|mailto:)([^>\s]+)>',
                    ' \1 ',
                    'g'
                ),
                '&lt;', '<'
            ),
            '&gt;', '>'
        ),
        '&amp;', '&'
    )
$$;
