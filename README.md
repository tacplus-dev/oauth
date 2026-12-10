# OAuth

OAuth is the unified authentication and token broker for the control plane.
It handles OAuth2/OIDC browser flows (provider discovery, authorization code
exchange with PKCE, IDP token verification, kernel token minting delegation)
and CLI/device token brokering via bidirectional streaming.

## Architecture

```
  Browser                          CLI/Device
    │                                  │
    │  1. redirect to /authorize       │  1. open bidi stream
    │  2. IDP login + callback         │  2. receive auth URL
    │  3. exchange code → IDP token    │  3. user authenticates in browser
    │  4. verify IDP token (JWKS)      │  4. OAuth relays token
    │  5. kernel.MintUserToken         │  5. kernel.MintUserToken
    │  6. redirect with token          │  6. stream delivers token
    ▼                                  ▼
              ┌──────────────┐
              │    OAuth     │
              │              │
              │  OIDC flows  │──► kernel.Mint (token delegation)
              │  Session mgmt│
              │  Nonce store │
              └──────────────┘
```

## RPCs

### oauth.Auth

| RPC | Description |
|-----|-------------|
| `ListProviders` | Returns configured OAuth/OIDC providers |
| `Authorize` | Initiates OAuth flow — returns authorization URL |
| `MintCallbackTokens` | Handles IDP callback — exchanges code, verifies token, mints (or answers `binding_pending`) |
| `MintBoundSignIn` | The binding step of a first company sign-in: names both identities, binds on confirm |
| `RevokeSession` | Invalidates session |

### oauth.Session

| RPC | Description |
|-----|-------------|
| `Session` | Bidirectional stream for CLI/device token brokering |

### oauth.Token

| RPC | Description |
|-----|-------------|
| `InstallToken` | Installs a pre-minted token (used by CLI after browser auth) |

## Configuration

| Field | Default | Description |
|-------|---------|-------------|
| `session_timeout_seconds` | 300 | Session timeout (30s–600s) |
| `refresh_token_lifetime_seconds` | 604800 | Refresh token lifetime (1h–30d) |
| `auto_refresh_before_seconds` | 3600 | Auto-refresh window (60s–24h) |
| `enable` | false | Enable OAuth auth flows |
| `providers` | — | List of OAuth/OIDC provider configurations (fleet-wide) |
| `tenant_redirect_uri_prefixes` | — | Redirect allowlist for providers from tenant slices; empty offers none |
| `nonce_expire_seconds` | 300 | CSRF nonce expiry |
| `jwk_refetch_interval_seconds` | 300 | IDP JWKS refresh interval |

Each tenant's own IdPs come from its `oauth.OAuthTenantConfig` slice in kernel's
`ConfigState.tenant_configs` and are offered after `providers`. A tenant provider
with the issuer and client id of a fleet-wide provider (or another tenant's) is
refused and logged with its tenant; a slice that would take the list past 256 is
refused whole; the `people` tenant's slice is not read (its providers stay in
`providers`). An enabled provider missing its credential disables only itself.

A tenant routes users of a fleet-wide IdP to itself with the slice's
`claim_matchers` (`provider_issuer_url`, `claim_key`, `claim_value`), which OPA
applies. An Entra directory is matched on `origin_tid`, the directory's GUID:

```yaml
claim_matchers:
  - provider_issuer_url: https://login.microsoftonline.com/common/v2.0
    claim_key: origin_tid
    claim_value: 72f988bf-86f1-41af-91ab-2d7cd011db47
```

Not on `tid`: that is kernel's claim, the tid of the token's own tenant, and
kernel keeps the IdP's as `origin_tid` (kernel#79). The CLI re-auth reads the
claims back off the Schematic token, which carries `origin_tid` and not the
directory's `tid`, so a `tid` matcher would route the fresh sign-in and not the
re-auth. oauth logs a warning, with the tenant, for each such matcher at every
load; the slice still loads.

## Tenant providers: where they live

A tenant's sign-in providers live in one place: its `oauth.OAuthTenantConfig`
slice in kernel's `ConfigState.tenant_configs`, which the tenant edits with
`UpdateTenantConfig` and kernel's `DeleteTenant` removes. oauth persists no
tenant-provider data of its own: it writes nothing to disk or to kernel, and
holds the slices only in memory, as the provider list, OIDC clients (with their
discovery and JWKS caches) and state codec that every Config delivery and
tenant config snapshot rebuilds whole. A provider its tenant removed, or a
deleted tenant's, is in nothing built after (`src/auth.rs`
`tenant_removal_tests`). A tenant change is applied over the last Config that
built, so a Config that fails to build does not hold a deleted tenant's
providers in place.

A sign-in in flight names its provider by a stable key (tenant, issuer and
client id; `fleet` for a fleet-wide provider) in its sealed `state`, not by an
index in the list. If that provider is gone or moved to another issuer or
client when the IdP answers, `MintCallbackTokens` answers FAILED_PRECONDITION
"this sign-in option no longer exists" (Apple's form_post callback sends the
browser to `/`), never another provider's login. The state is keyed by the
operator's secrets (fleet-wide client secrets and the Apple .p8), so a tenant's
edit does not void other sign-ins in flight; only with no operator secret at
all do the tenants' secrets key it.

The one fleet-level knob for tenant providers is `tenant_redirect_uri_prefixes`:
the fleet webapp's own addresses, set by the operator.

## A company's own IdP: the `_tacplus.<domain>` record

A company that signs in with its own OIDC IdP (not Google or Microsoft) names it
in one TXT record under its domain (oauth#66; roadmap
`decisions/own-idp-by-dns-txt-2026-12-08.md`):

    _tacplus.example.com.  TXT  "v=TAC1;iss=https://idp.example.com"

`src/signin_domain.rs` reads it: `;`-separated `name=value` tags, `v=TAC1`
first (a record that does not start so is not ours), exactly one `iss`, names
case-insensitive, other tags ignored. Then it fetches the issuer's
`/.well-known/openid-configuration` (https only, public addresses only, no
redirects, 5 s, 64 KiB) and requires its `issuer` to equal `iss` exactly. It
refuses: no record (NXDOMAIN, NODATA or no `v=TAC1` record: the one refusal the
lapse rule, `dns_lapse_grace_seconds`, counts); a lookup that failed (changes
nothing, reported); a malformed record; two records naming different issuers
(two naming the same one are one); an issuer that is not https, has userinfo, a
query or a fragment, is an IP address, or whose host is not public; a discovery
that fails or names another issuer. DNS carries no secret: the client id and
secret stay in the tenant's config.

The record is read at registration and on the periodic re-check, never at
sign-in: AuthorizeSignInDomain answers from the configured domains only, and a
test proves it makes no DNS query. A changed issuer is to be reported and never
followed on its own. Part 2 is pending: registration, the re-check and writing
the domain's state back (where they live, oauth or kernel, and tacplus#1256);
nothing calls the reader yet.

## The binding step of a first company sign-in

A person's first sign-in through a tenant's own IdP (oauth#67, kernel#26; roadmap
`decisions/login-flow-panel-2026-10-29/SYNTHESIS.md`, point 1) binds that
company subject to a person in kernel. Only kernel writes the mapping; oauth
brokers the two legs and checks they belong together. What the webapp sees:

1. **Company leg.** `AuthorizeSignInDomain` with a `transaction_id` the webapp
   drew and bound to its cookie; the IdP returns; `MintCallbackTokens`.
   Kernel has no mapping for the subject, opens a binding and mints nothing
   (MintUserToken answers OK, no tokens). oauth answers `binding_pending: true`,
   no tokens, the `transaction_id`, a sealed `binding_receipt` of this leg and
   `binding`: the identities kernel names (its `Mint.MintBoundSignIn` without
   `confirm`). A mapped subject gets its session as before.
2. **Personal leg.** `Authorize` with `leg: SIGN_IN_LEG_BINDING` and the same
   `transaction_id` (a fresh sign-in: `prompt=login`, `max_age=0`, a nonce of
   its own); `MintCallbackTokens` again answers `binding_pending` with a
   personal receipt and both identities.
3. **Confirmation.** `MintBoundSignIn` with the `transaction_id`, both receipts
   and the person's choice. Without `confirm` it only names the identities;
   with `confirm` it binds them and returns the session (`signed_in`, the
   tokens, `callback_url`), as `MintCallbackTokens` does; `skip_personal` binds
   the company subject to a new person with no personal account (the personal
   receipt may then be left out).

A receipt is oauth's own record of a leg kernel accepted, sealed with a key of
its own (derived like the state key, so every instance opens it) and good for
10 minutes, kernel's binding lifetime. Before forwarding, oauth refuses
(nothing reaches kernel): a receipt it cannot open or that expired; a receipt
of another transaction or of the other leg; a personal leg recorded before the
company leg, or whose `auth_time` is older than the company leg (kernel checks
that too, against its own opening); `confirm` without a personal receipt or
`skip_personal`. Neither identity is taken from the browser: both come from
kernel. The forward carries the request's `trace_id`.

A re-bind (a mapping whose person kernel no longer knows) also opens a binding,
but kernel answers it FAILED_PRECONDITION with a message, not OK: oauth passes
that refusal through and gives no receipt (PROPOSALS.md).

## Key Files

- `src/main.rs` — Server startup
- `src/service.rs` — Handler implementations
- `src/auth.rs` — OAuth flow logic
- `src/oidc.rs` — OIDC discovery and token verification
- `src/providers.rs` — The fleet-wide and tenant-slice provider list
- `src/signin_domain.rs` — The `_tacplus.<domain>` TXT reader (a company's own IdP)
- `src/session.rs` — Bidirectional session stream management
- `src/nonce.rs` — CSRF nonce generation and validation

## Build

```bash
just        # generate + compile
```

## Proto

[`services/oauth.proto`](../../proto/services/oauth.proto)
