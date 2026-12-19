-- Email verification, password resets, two-factor authentication, and recovery codes.

alter table accounts
    add column email_verified_at       timestamptz,
    -- XChaCha20-Poly1305 ciphertext of the raw TOTP secret, bound to the account ID.
    add column totp_secret             bytea,
    -- Highest 30-second TOTP step accepted, so a code cannot be used twice.
    add column totp_last_step          bigint,
    -- Encrypted secret waiting for confirmation before two-factor turns on.
    add column totp_pending_secret     bytea,
    add column totp_pending_expires_at timestamptz;

-- Single-use codes sent by email, stored only as SHA-256 hashes.
create table account_codes (
    id           uuid primary key,
    account_id   uuid not null references accounts on delete cascade,
    purpose      text not null check (purpose in ('verify_email', 'reset_password')),
    email        citext not null,
    code_hash    bytea not null,
    attempts     integer not null default 0,
    max_attempts integer not null,
    expires_at   timestamptz not null,
    used_at      timestamptz,
    created_at   timestamptz not null default now()
);
create index account_codes_active on account_codes (account_id, purpose) where used_at is null;

-- Short-lived tokens bridging password verification and the second sign-in step.
create table two_factor_challenges (
    id           uuid primary key,
    account_id   uuid not null references accounts on delete cascade,
    token_hash   bytea not null unique,
    attempts     integer not null default 0,
    max_attempts integer not null,
    expires_at   timestamptz not null,
    used_at      timestamptz,
    created_at   timestamptz not null default now()
);
create index two_factor_challenges_account on two_factor_challenges (account_id) where used_at is null;

-- Single-use recovery codes for accounts with two-factor turned on, stored only as SHA-256 hashes.
create table recovery_codes (
    id         uuid primary key,
    account_id uuid not null references accounts on delete cascade,
    code_hash  bytea not null,
    used_at    timestamptz,
    created_at timestamptz not null default now()
);
create index recovery_codes_active on recovery_codes (account_id) where used_at is null;
