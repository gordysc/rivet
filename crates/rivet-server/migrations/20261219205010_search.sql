-- Full-text message and file search, and fast quick-switcher lookup.
--
-- Text search uses the `simple` dictionary behind `unaccent`, paired with prefix (`:*`) lexemes at
-- query time:
-- - Workspaces mix languages, product names and code identifiers, so a single-language stemmer
--   would mangle other languages and drop short words as stopwords. `simple` keeps every word as
--   it was written, lowercased.
-- - Layering `unaccent` before `simple` for non-ASCII words folds Latin accents (`café` -> `cafe`)
--   while leaving Cyrillic, Greek, Hebrew, Arabic and CJK scripts untouched.
-- - Prefix queries (`deploy:*`, `caf:*`, `прив:*`) match word beginnings using the GIN index's
--   prefix scan, giving cross-language prefix matching without guessing a stemmer.

create extension if not exists unaccent;
create extension if not exists btree_gin;

create text search configuration rivet_search (copy = pg_catalog.simple);
alter text search configuration rivet_search
    alter mapping for hword, hword_part, word
    with public.unaccent, pg_catalog.simple;

-- Turns stored mrkdwn into the words people read: drops mention IDs and link syntax, keeps link
-- labels and unlabelled addresses, and unescapes entities.
create function message_search_text(raw text) returns text
language sql immutable parallel safe as $$
    select replace(
        replace(
            replace(
                regexp_replace(
                    regexp_replace(
                        regexp_replace(
                            raw,
                            '<[@#][0-9a-fA-F-]+>|<!(here|channel|everyone)>',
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

-- Lowercase, accent-folded text for prefix and trigram indexes.
create function search_fold(raw text) returns text
language sql immutable parallel safe as $$
    select lower(public.unaccent('public.unaccent', raw))
$$;

-- Folded text with common separators turned into spaces, so word-prefix matching finds parts of
-- hyphenated, underscored and dotted names.
create function search_words(raw text) returns text
language sql immutable parallel safe as $$
    select translate(lower(public.unaccent('public.unaccent', raw)), '-_.', '   ')
$$;

-- Exclusive upper bound for a C-collation prefix scan (`col >= prefix and col < upper`).
create function search_prefix_upper(prefix text) returns text
language sql immutable parallel safe as $$
    select case
        when prefix = '' then ''
        when ascii(right(prefix, 1)) = x'10ffff'::int then prefix || chr(x'10ffff'::int)
        when ascii(right(prefix, 1)) = x'd7ff'::int then left(prefix, -1) || chr(x'e000'::int)
        else left(prefix, -1) || chr(ascii(right(prefix, 1)) + 1)
    end
$$;

-- Turns one search word into a prefix tsquery using `rivet_search`, returning null when it holds
-- no searchable lexemes.
create function search_word_query(word text) returns tsquery
language sql immutable parallel safe as $$
    select string_agg(
        '''' || replace(replace(lexeme, '\', '\\'), '''', '''''') || ''':*',
        ' & '
    )::tsquery
    from unnest(tsvector_to_array(to_tsvector('public.rivet_search', word))) as lexeme
$$;

-- Builds the positive tsquery from prefix words and ordered phrases.
create function search_build_query(words text[], phrases text[]) returns tsquery
language sql immutable parallel safe as $$
    select string_agg('(' || q::text || ')', ' & ')::tsquery
    from (
        select public.search_word_query(w) as q from unnest(words) as w
        union all
        select phraseto_tsquery('public.rivet_search', p) as q
        from unnest(phrases) as p
        where length(to_tsvector('public.rivet_search', p)) > 0
    ) parts
    where q is not null
$$;

-- Builds the excluded tsquery (any matching excluded term disqualifies a row).
create function search_build_excluded(excluded text[]) returns tsquery
language sql immutable parallel safe as $$
    select string_agg('(' || q::text || ')', ' | ')::tsquery
    from (
        select phraseto_tsquery('public.rivet_search', e) as q
        from unnest(excluded) as e
        where length(to_tsvector('public.rivet_search', e)) > 0
    ) parts
    where q is not null
$$;

alter table messages add column has_link boolean not null default false;
update messages
   set has_link = (text ~* '(^|[^[:alnum:]])https?://[^[:space:]<>]+|<mailto:[^[:space:]<>]+>')
 where deleted_at is null and text <> '';

alter table messages
    add column search_tsv tsvector
    generated always as (to_tsvector('public.rivet_search', public.message_search_text(text))) stored;

create index messages_search_tsv
    on messages using gin (workspace_id, search_tsv)
    where deleted_at is null and kind = 'text';
create index messages_workspace_seq
    on messages (workspace_id, seq desc)
    where deleted_at is null and kind = 'text';
create index messages_workspace_author_seq
    on messages (workspace_id, author_id, seq desc)
    where deleted_at is null and kind = 'text';
create index messages_workspace_created
    on messages (workspace_id, created_at desc)
    where deleted_at is null and kind = 'text';

-- File name search, limited to shared files (`channel_id is not null and message_id is not null`).
alter table files
    add column name_tsv tsvector
    generated always as (to_tsvector('public.rivet_search', public.search_words(name))) stored;

create index files_search_name
    on files using gin (workspace_id, name_tsv)
    where channel_id is not null and message_id is not null;

-- Quick-switcher and name-resolution indexes, scoped by workspace.
create index members_workspace_display_prefix
    on members (workspace_id, (public.search_fold(display_name) collate "C")) include (id)
    where deactivated_at is null;
create index members_workspace_full_prefix
    on members (workspace_id, (public.search_fold(full_name) collate "C")) include (id)
    where deactivated_at is null;
create index members_workspace_quick_trgm
    on members using gin (workspace_id, public.search_words(display_name || ' ' || full_name) gin_trgm_ops)
    where deactivated_at is null;
create index members_workspace_display_all
    on members (workspace_id, (public.search_fold(display_name) collate "C")) include (id);

create index channels_workspace_name_prefix
    on channels (workspace_id, (public.search_fold(name) collate "C")) include (id)
    where kind in ('public', 'private') and archived_at is null;
create index channels_workspace_name_trgm
    on channels using gin (workspace_id, public.search_words(name) gin_trgm_ops)
    where kind in ('public', 'private') and archived_at is null;
