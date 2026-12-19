-- Member workspace-wide notification preferences and per-channel notification overrides.
--
-- These columns are private to each member: queries that return members to other people must never
-- select them.

alter table members
    add column notify_level          text not null default 'mentions'
        check (notify_level in ('all', 'mentions', 'nothing')),
    add column notify_thread_replies boolean not null default true,
    add column notify_keywords       text[] not null default '{}',
    add column notify_show_preview   boolean not null default true,
    add column notify_sound          boolean not null default true;

alter table channel_members
    add column notify_level    text not null default 'default'
        check (notify_level in ('default', 'all', 'mentions', 'nothing')),
    add column notify_everyone boolean not null default true;
