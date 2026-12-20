-- Outgoing signed app event subscriptions, signing secrets with rotation grace windows,
-- ordered per-app per-channel delivery outbox, delivery history, and semantic event tags.

-- Semantic outgoing event tag for overloaded internal event rows (`message_updated`,
-- `channel_updated`, `member_updated`). Null for all other events so workspaces without apps pay
-- nothing extra.
alter table events
    add column app_event_kind text
        check (app_event_kind is null or app_event_kind in (
            'message.edited',
            'message.deleted',
            'channel.created',
            'channel.renamed',
            'channel.archived',
            'member.joined_workspace'
        ));

-- Signing secrets for an app's outgoing event callbacks, kept separate from the subscription so
-- managers can provision a secret before running the initial URL verification challenge and rotate
-- secrets with an overlap window where both old and new secrets sign requests.
create table app_event_secrets (
    app_id                    uuid primary key references apps on delete cascade,
    workspace_id              uuid not null references workspaces on delete cascade,
    -- Current HMAC-SHA256 signing secret (encrypted with RIVET_SECRET_KEY when configured).
    signing_secret            bytea not null,
    signing_secret_encrypted  boolean not null,
    -- Previous signing secret kept only during the short rotation grace window.
    previous_secret           bytea,
    previous_secret_encrypted boolean not null default false,
    previous_expires_at       timestamptz,
    rotated_at                timestamptz not null default now(),
    check ((previous_secret is null) = (previous_expires_at is null))
);

create index app_event_secrets_workspace on app_event_secrets (workspace_id);

-- One verified HTTPS event subscription per workspace app, tracking its position in the workspace
-- event log and automatic failure-pause state.
create table app_event_subscriptions (
    app_id               uuid primary key references apps on delete cascade,
    workspace_id         uuid not null references workspaces on delete cascade,
    url                  text not null,
    -- Incremented whenever `url` changes so late responses for an old URL never affect the new one.
    version              bigint not null default 1 check (version >= 1),
    events               text[] not null,
    cursor_seq           bigint not null default 0,
    consecutive_failures integer not null default 0 check (consecutive_failures >= 0),
    paused_at            timestamptz,
    pause_reason         text,
    paused_by            uuid references members on delete set null,
    verified_at          timestamptz not null,
    created_at           timestamptz not null default now(),
    updated_at           timestamptz not null default now(),
    check (cardinality(events) >= 1),
    check (events <@ array[
        'message.posted',
        'message.edited',
        'message.deleted',
        'app.mention',
        'message.dm',
        'reaction.added',
        'reaction.removed',
        'member.joined_channel',
        'member.left_channel',
        'channel.created',
        'channel.renamed',
        'channel.archived',
        'member.joined_workspace'
    ]::text[])
);

create index app_event_subscriptions_active on app_event_subscriptions (workspace_id, cursor_seq) where paused_at is null;

-- Durable delivery queue materialized from `events` per active subscription. Each row carries a
-- stable `id` sent as `event_id` across retries and crash takeovers. Ordering is enforced per
-- `(app_id, order_key)` by claiming only the earliest pending `(event_seq, event_type)`.
create table app_event_deliveries (
    id               uuid primary key,
    workspace_id     uuid not null references workspaces on delete cascade,
    app_id           uuid not null references app_event_subscriptions (app_id) on delete cascade,
    event_seq        bigint not null,
    event_type       text not null,
    -- Channel ID for channel-scoped events, or the nil UUID for workspace-scoped events.
    order_key        uuid not null,
    event_created_at timestamptz not null,
    attempts         integer not null default 0 check (attempts >= 0),
    next_attempt_at  timestamptz not null,
    lease_until      timestamptz,
    lease_token      uuid,
    created_at       timestamptz not null default now(),
    unique (app_id, event_seq, event_type),
    check ((lease_until is null) = (lease_token is null))
);

create index app_event_deliveries_order on app_event_deliveries (app_id, order_key, event_seq, event_type);
create index app_event_deliveries_due on app_event_deliveries (next_attempt_at, event_seq) where lease_until is null;
create index app_event_deliveries_lease on app_event_deliveries (lease_until) where lease_until is not null;
create index app_event_deliveries_workspace_age on app_event_deliveries (workspace_id, event_created_at, event_seq);

-- Short bounded delivery history for app managers: time, type, status, error label, and duration.
-- Never stores URLs, secrets, request bodies, or response bodies. Keyed on `apps(id)` so managers
-- can still inspect a `410 Gone` failure after it ends the subscription.
create table app_event_delivery_history (
    id           uuid primary key,
    workspace_id uuid not null references workspaces on delete cascade,
    app_id       uuid not null references apps on delete cascade,
    event_id     uuid not null,
    event_type   text not null,
    attempt      integer not null check (attempt >= 1),
    succeeded    boolean not null,
    status_code  smallint,
    error        text,
    duration_ms  integer not null check (duration_ms >= 0),
    attempted_at timestamptz not null default now()
);

create index app_event_delivery_history_app on app_event_delivery_history (app_id, id desc);
