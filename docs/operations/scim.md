# SCIM 2.0 provisioning

Rivet supports SCIM 2.0 (RFC 7643 and RFC 7644) under `/scim/v2` so your identity provider can create, update, deactivate, and group people automatically.

## Prerequisites

1. Set `RIVET_PUBLIC_URL` to your server's HTTPS URL, such as `https://chat.acme.com`.
2. Add your company email domains to `RIVET_SSO_VERIFIED_DOMAINS` in `<org_slug_or_id>:<domain>` form.
3. Configure your organisation's OpenID Connect provider with `sso.setProvider` and set `default_workspace_id`.

Rivet refuses to read, link, update, or deactivate any account whose email domain is not in `RIVET_SSO_VERIFIED_DOMAINS` for that organisation.

## Create a SCIM bearer token

Only an organisation's admins and owners can manage SCIM tokens.

1. Call `scim.createToken` with your `org_id`, a `name`, and an optional future `expires_at`.
2. Copy the returned `rvsc_...` token and store it in your identity provider.
   Rivet stores only a SHA-256 hash and shows the token once.
3. Call `scim.listTokens` to review active tokens, expiry dates, and approximate last-use times.
4. Call `scim.revokeToken` to stop a token immediately.

Rivet records every token creation and revocation in the workspace audit log without storing the token value.

## Connect Okta

1. Open your Rivet application in the Okta Admin Console.
2. Open the **Provisioning** tab and turn on **SCIM** integration.
3. Set **SCIM connector base URL** to `https://<your-rivet-host>/scim/v2`.
4. Set **Unique identifier field for users** to `userName`.
5. Select **Push New Users**, **Push Profile Updates**, and **Push Groups**.
6. Set **Authentication Mode** to **HTTP Header** and paste your `rvsc_...` token as the Bearer token.
7. Click **Test Connector Configuration** and save.
8. Assign people and push groups to Rivet.

## Connect Microsoft Entra ID

1. Open your Rivet enterprise application in the Microsoft Entra admin center.
2. Open **Provisioning** and set **Provisioning Mode** to **Automatic**.
3. Set **Tenant URL** to `https://<your-rivet-host>/scim/v2`.
4. Paste your `rvsc_...` token into **Secret Token**.
5. Click **Test Connection** and save.
6. Keep the default **Users** and **Groups** attribute mappings, then turn **Provisioning Status** on.

Rivet accepts Microsoft Entra ID's PATCH conventions, including capitalized `Add`/`Replace`/`Remove` verbs, pathless `Replace` operations, string booleans such as `"False"`, and `members[value eq "..."]` filters.

## What Rivet maps

### Users (`/scim/v2/Users`)

New users are created or linked by email address and added to the organisation's `default_workspace_id`. If an existing account never confirmed its email address, Rivet removes its password, two-factor setup, reset codes, and active sessions before linking it.

| SCIM attribute | Rivet field | Notes |
| --- | --- | --- |
| `id` | `account_id` | Stable UUID across the organisation. |
| `userName` | SCIM username | Unique per organisation; falls back as email when `emails` is empty. |
| `externalId` | SCIM external ID | Unique per organisation when set. |
| `emails` | `accounts.email` | Primary or work email; domain must be operator-verified. |
| `name` | `members.full_name` | Uses `formatted`, else `givenName` + `familyName`. |
| `displayName` | `members.display_name` | Falls back to `givenName` or first word of full name. |
| `title` | `members.title` | Optional, up to 120 characters. |
| `phoneNumbers` | `members.phone` | Primary or work number, up to 40 characters. |
| `timezone` | `members.time_zone` | Canonical IANA name, such as `America/New_York`. |
| `active` | Member active state | Controls workspace access across the organisation. |

Rivet remembers the last profile values your identity provider sent. When a person edits their own profile in Rivet, later syncs keep their edits until the provider sends a changed value.

### Groups (`/scim/v2/Groups`)

SCIM groups map to Rivet user groups in `default_workspace_id`.

| SCIM attribute | Rivet field | Notes |
| --- | --- | --- |
| `id` | `user_groups.id` | Group UUID in the default workspace. |
| `externalId` | SCIM external ID | Unique per organisation when set. |
| `displayName` | `user_groups.name` | Also used to derive a valid, unique `@handle`. |
| `members` | `group_members` | Active users in `default_workspace_id` with verified domains. |

Rivet generates each group's `@handle` from `displayName` and appends `-2`, `-3`, and so on when a handle is reserved or already in use.

Rivet never exposes, modifies, or disables a human-created group through SCIM. Searches, reads by ID, updates, and deletes match only groups managed by SCIM, and `POST /Groups` creates a separate group with a numbered handle when a human group has the same name.

## What happens when a person is removed

Setting `active` to `false` (with `PATCH` or `PUT`) or calling `DELETE /scim/v2/Users/{id}` runs the same deactivation flow as an admin deactivation:

- Rivet deactivates the person in every workspace belonging to that organisation.
- Rivet revokes open workspace invites that the person created and writes `member.deactivated` audit entries.
- Rivet closes the person's open gateway connections in all workspaces of that organisation immediately.
- Rivet ends the person's login sessions if they have no active access to any other organisation.
- Rivet blocks single sign-on, workspace invites, domain joins, workspace creation in that organisation, and manual admin reactivation while the person remains deactivated by SCIM.
- Rivet never modifies workspaces, memberships, or gateways belonging to another organisation.
- Rivet refuses to deactivate the last active owner of any workspace and answers HTTP `409 Conflict`.

Setting `active` back to `true` reactivates the person's memberships in that organisation's workspaces.

## Limits and observability

- **Authentication first**: Rivet checks the bearer token and rate limit before reading the request body.
- **Body size limit**: Requests over 1 MiB fail with HTTP `413`.
- **Rate limit**: Each token allows up to 300 requests per minute.
- **Group member limit**: One request accepts at most 500 member entries and applies large changes in batches of 50 so workspace locks stay short.
- **Metrics and logs**: Request logs and Prometheus metrics record static route templates (`scim.users.*`, `scim.groups.*`) and never include tokens, emails, or user IDs.
