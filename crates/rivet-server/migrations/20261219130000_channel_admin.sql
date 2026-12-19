-- Support channel administration: hiding channels made private from outsiders, ignoring notices in
-- direct-message mention counts, and fast paging/search over large channel member lists.

alter table events drop constraint events_audience_check;
alter table events add constraint events_audience_check
    check (audience in ('workspace', 'regulars', 'channel', 'outsiders', 'member'));

-- Notices (such as changing a direct message's topic) don't count as unread mentions.
create or replace function unread_mentions(of_channel uuid, of_member uuid, read bigint) returns bigint
language sql stable as $$
    select case when (select kind from channels where id = of_channel) in ('dm', 'group')
        then (select count(*) from messages
               where channel_id = of_channel and seq > read and author_id <> of_member
                 and kind = 'text' and deleted_at is null and (thread_id is null or broadcast))
        else (select count(*) from (
                 select seq from mentions where member_id = of_member and channel_id = of_channel and seq > read
                 union
                 select seq from messages
                  where channel_id = of_channel and seq > read and mentions_everyone
                    and author_id <> of_member and deleted_at is null) unread)
    end
$$;

-- Recompute `last_seq` so channels whose position was moved by earlier notices are no longer unread.
update channels c
   set last_seq = coalesce(
           (select max(seq) from messages
             where channel_id = c.id and kind = 'text' and (thread_id is null or broadcast)),
           0
       );

-- Paging and searching a channel's members by display name or full name.
create index members_name on members (workspace_id, lower(display_name), id);
create index members_display_search on members using gin (display_name gin_trgm_ops);
create index members_full_search on members using gin (full_name gin_trgm_ops);
