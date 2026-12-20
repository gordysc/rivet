-- OpenID Connect single sign-on: organisation slugs, providers, covered domains, linked identities,
-- short-lived authorization flows, one-time desktop exchange codes, and session auth methods.

-- Give every organisation a unique URL slug so desktop sign-in can look up a provider by slug.
alter table organizations
    add column slug text;

-- Backfill using the full UUIDv7 (not its shared 8-hex timestamp prefix) so organisations with the
-- same normalised name created within the same minute never collide.
update organizations
   set slug = coalesce(
           nullif(trim(both '-' from regexp_replace(lower(name), '[^a-z0-9]+', '-', 'g')), ''),
           'org'
       ) || '-' || replace(id::text, '-', '')
 where slug is null;

alter table organizations
    alter column slug set not null,
    add constraint organizations_slug_key unique (slug);

-- Record how a session was made so turning on required SSO ends only password sessions.
alter table sessions
    add column auth_method text not null default 'password'
        check (auth_method in ('password', 'sso'));

-- One OpenID Connect identity provider per organisation.
create table sso_providers (
    id                   uuid primary key,
    org_id               uuid not null unique references organizations on delete cascade,
    issuer_url           text not null,
    client_id            text not null,
    -- XChaCha20-Poly1305 ciphertext of the client secret, bound to `org_id`. Null for public clients.
    client_secret        bytea,
    auto_provision       boolean not null default false,
    default_workspace_id uuid references workspaces on delete set null,
    required             boolean not null default false,
    created_at           timestamptz not null default now(),
    updated_at           timestamptz not null default now()
);

-- Email domains covered by an organisation's SSO provider. Each domain belongs to at most one provider.
create table sso_domains (
    domain      citext primary key,
    provider_id uuid not null references sso_providers on delete cascade,
    org_id      uuid not null references organizations on delete cascade
);
create index sso_domains_provider on sso_domains (provider_id);

-- Links a Rivet account to an external OpenID Connect identity `(provider_id, issuer, subject)`.
-- Scoping uniqueness to `provider_id` matches the runtime lookup and lets two organisations share
-- a multi-tenant issuer (such as Google Workspace) without blocking sign-ins or cascading deletes
-- across organisations.
create table sso_identities (
    id          uuid primary key,
    provider_id uuid not null references sso_providers on delete cascade,
    account_id  uuid not null references accounts on delete cascade,
    issuer      text not null,
    subject     text not null,
    created_at  timestamptz not null default now(),
    unique (provider_id, issuer, subject),
    unique (provider_id, account_id)
);
create index sso_identities_account on sso_identities (account_id);

-- Short-lived, single-use OIDC authorization flows bridging `auth.sso.start` and `/auth/sso/callback`.
create table sso_flows (
    id                 uuid primary key,
    provider_id        uuid not null references sso_providers on delete cascade,
    org_id             uuid not null references organizations on delete cascade,
    -- SHA-256 of the random `state` query parameter.
    state_hash         bytea not null unique,
    -- SHA-256 of the random `nonce` claim expected in the ID token.
    nonce_hash         bytea not null,
    -- PKCE verifier sent by this server to the provider's token endpoint (encrypted when RIVET_SECRET_KEY is set).
    provider_verifier  bytea not null,
    -- True when `provider_verifier` is XChaCha20-Poly1305 ciphertext rather than plain UTF-8 bytes.
    verifier_encrypted boolean not null default false,
    -- Desktop app's PKCE S256 challenge checked during `auth.sso.finish`.
    app_challenge      text not null,
    -- Validated RFC 8252 loopback redirect URI owned by the desktop app.
    app_redirect_uri   text not null,
    expires_at         timestamptz not null,
    consumed_at        timestamptz,
    created_at         timestamptz not null default now()
);
-- Full index on `expires_at` so the periodic sweep removes both abandoned and consumed expired flows.
create index sso_flows_expires on sso_flows (expires_at);

-- Short-lived, single-use exchange codes returned on the loopback redirect and traded via `auth.sso.finish`.
create table sso_exchange_codes (
    id            uuid primary key,
    code_hash     bytea not null unique,
    account_id    uuid not null references accounts on delete cascade,
    provider_id   uuid not null references sso_providers on delete cascade,
    app_challenge text not null,
    expires_at    timestamptz not null,
    used_at       timestamptz,
    created_at    timestamptz not null default now()
);
-- Full index on `expires_at` so the periodic sweep removes both unused and used expired codes.
create index sso_exchange_codes_expires on sso_exchange_codes (expires_at);
