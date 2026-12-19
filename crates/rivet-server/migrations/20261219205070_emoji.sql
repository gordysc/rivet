-- Custom workspace emoji, aliases, and the setting for who may add them.

alter table workspaces
    add column who_can_add_emoji text not null default 'members'
        check (who_can_add_emoji in ('members', 'admins', 'owners'));

create table custom_emoji (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces on delete cascade,
    name            text not null,
    -- Processed picture object under `emoji/...`; null for an alias.
    storage_key     text unique,
    media_type      text check (media_type in ('image/png', 'image/jpeg', 'image/gif')),
    size            bigint check (size >= 0 and size <= 262144),
    width           integer check (width > 0 and width <= 128),
    height          integer check (height > 0 and height <= 128),
    animated        boolean not null default false,
    -- Target custom emoji when aliasing another custom emoji in this workspace.
    alias_target_id uuid,
    -- Target built-in short name when aliasing a standard Unicode emoji.
    alias_builtin   text,
    created_by      uuid not null,
    created_at      timestamptz not null default now(),
    unique (workspace_id, id),
    unique (workspace_id, name),
    foreign key (workspace_id, created_by) references members (workspace_id, id) on delete cascade,
    foreign key (workspace_id, alias_target_id) references custom_emoji (workspace_id, id) on delete cascade,
    check (alias_target_id is distinct from id),
    check (
        -- Picture emoji: image metadata set, alias columns null.
        (storage_key is not null and media_type is not null and size is not null
         and width is not null and height is not null
         and alias_target_id is null and alias_builtin is null)
        or
        -- Alias to a custom emoji in the same workspace.
        (storage_key is null and media_type is null and size is null
         and width is null and height is null and not animated
         and alias_target_id is not null and alias_builtin is null)
        or
        -- Alias to a built-in Unicode emoji short name.
        (storage_key is null and media_type is null and size is null
         and width is null and height is null and not animated
         and alias_target_id is null and alias_builtin is not null)
    )
);
create index custom_emoji_alias_target on custom_emoji (workspace_id, alias_target_id) where alias_target_id is not null;

-- Every deleted picture emoji queues its storage key for removal, including workspace cascades.
create function queue_emoji_deletions() returns trigger language plpgsql as $$
begin
    if old.storage_key is not null then
        insert into storage_deletions (storage_key) values (old.storage_key) on conflict do nothing;
    end if;
    return null;
end;
$$;

create trigger custom_emoji_queue_deletions
    after delete on custom_emoji
    for each row execute function queue_emoji_deletions();
