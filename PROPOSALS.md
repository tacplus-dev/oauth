# Proposals: oauth

Written by loopers. Each proposal: what, why, links. Jody promotes accepted ones into ROADMAP.md (via an agent);
the looper then marks it `promoted` or `declined` here with the date.

## Open
- **Authorize by stable provider key** (2026-10-27, #11): the sign-in state now names its provider by key, but
  `AuthorizeRequest.provider_index` is still the index ListProviders gave. If a tenant is deleted or edits its slice
  between the two calls, the index can name another provider, and the person is sent to that IdP (its allowlist
  still applies). Proposal: an additive `ProviderInfo.key` / `AuthorizeRequest.provider_key` in oauth.proto, which
  the webapp would send. That is a public contract change, so it is not made here.
- **ROADMAP.md "Now" line: tacplus floor 2.6, pinned 2.6.1** (2026-10-29, #13; 2026-11-07, #20, #21): the floor
  is 2.6 in tacplus.yaml, pinned to 2.6.1 and its build image by digest in tacplus.lock, but ROADMAP.md's "Now"
  line still says "Unreleased; tacplus floor 2.4" (v0.1.0 is tagged). #21 asks for that line to follow the floor;
  the looper may not change ROADMAP.md (its push is refused), so an agent changes it at Jody's request. Proposed:
  "Released v0.1.x (source tags); tacplus floor 2.6, pinned 2.6.1 in tacplus.lock." 2026-12-01 (#39): the floor
  is now 2.7, pinned to 2.7.2; the line should read "Released v0.2.x (source tags); tacplus floor 2.7, pinned
  2.7.2 in tacplus.lock." 2026-12-02 (#52): the floor is 2.8, pinned to 2.8.0.
- **ROADMAP.md "Later" line: #5's blockers** (2026-11-13, #25): "Release: tag from v0.1.0 and publish the image
  (#5; blocked on tacplus-dev/looper#12)" names a blocker closed 2026-10-29; #5 now waits on
  tacplus-dev/looper#115 and tacplus-dev/looper#112 (its `Blocked-by:` lines). #25 fixes the same line in
  STATE.md. Proposed: "(#5; blocked on tacplus-dev/looper#115 and tacplus-dev/looper#112)". 2026-11-15: looper#115
  closed (2026-11-15T03:16Z), so the line should now read "(#5; blocked on tacplus-dev/looper#112)". 2026-11-20:
  looper#112 closed too (2026-11-15T22:36Z); #5's open `Blocked-by:` lines are now this repository's #22, #23, #26
  and #27 (the security checks failing on main), so the line should read "(#5; blocked on #22, #23, #26 and #27)".
- **ROADMAP.md "Later" line: #9 is done on main** (2026-11-15): "RUSTSEC-2023-0071 (rsa) and RUSTSEC-2026-0387
  (crypto-bigint 0.5) via generated chassis crates (#9; blocked on tacplus-dev/tacplus#186)" names a blocker closed
  2026-10-29 and work that landed: 8c44719 (#20, 2026-11-07) relocked Cargo.lock against the tacplus 2.6.1 chassis,
  which is on aws-lc-rs; rsa, crypto-bigint and elliptic-curve are gone from the lock, and neither OSV-Scanner on
  main nor the build's security checks report either advisory (comment on #9). Proposed: drop the line, or move it
  to a done note once #9 is closed.
- **looper-scan: CodeQL findings in test code are not counted** (2026-11-17, #31; a tacplus-dev/looper change):
  the nightly's CodeQL fails oauth on 13 findings in `#[cfg(test)]` modules (literal nonces passed to
  `build_authorize_url`, a test's panic message), all CRITICAL or HIGH, so none can be baselined, and an exception
  matches by rule id, so it would also accept a real finding later. Every Rust service's tests will trip the same
  rules. Proposal: looper-scan keeps CodeQL's (and the other SAST tools') findings in test code (`#[cfg(test)]`
  modules, `tests/`, `*_test.go`, `src/test/`) aside, the way it sets the generated tree aside (looper#108), and
  reports them uncounted. Raised here for Jody to take to tacplus-dev/looper. 2026-11-17: accepted by Jody (#31),
  filed as tacplus-dev/looper#179 (SAST findings in test code listed, never blocking).
- **looper-scan: an exception scoped to a location** (2026-11-17, #31; a tacplus-dev/looper change): Jody's decision
  on #31 grants an exception for `src/nonce.rs:106` only, "scoped to that location", but looper-scan matches an
  exception by finding id alone (`id`, `reason`, `decided_by`, `expires`), and a CodeQL finding's id is its rule
  (`rust/hard-coded-cryptographic-value`): any entry would accept every such finding in the repository, a real
  hard-coded nonce included. Proposal: an optional `where` key (a path, or path:line) that an entry must also match.
  #31 rewrote the nonce (`Aes256Gcm::generate_nonce`), which should leave no literal for CodeQL to flag, so oauth
  may not need it; the next nightly says. 2026-11-18: done as tacplus-dev/looper#182 (an optional `where`, a path
  or a glob).
- **looper-scan: scan the image the Dockerfile builds, not its `FROM` tags by name** (2026-11-17, #29, #30; a
  tacplus-dev/looper change): Trivy reads the Dockerfiles' base images by name, so a build stage that ships
  nothing (`Dockerfile.cross`'s `rust:trixie`, 2695 findings) counts like the release base. A fix the Dockerfile
  applies (`apt-get upgrade`) cannot clear a finding either, until Docker Hub rebuilds the tag. Proposal: scan the
  final stage's built image (or only the final stage's base), as a release's SBOM already reads the built image.
- **looper-scan: a land's base without a build of its own compares with its nearest published ancestor**
  (2026-11-20, #31; a tacplus-dev/looper change): a land marks main's findings standing only when its base commit
  has published findings (looper#180), and only a build of that commit publishes them. The nightly scan pushes its
  PROPOSALS.md commit to main after the nightly build (d269b08, 09:54Z on 2026-11-20), so main's head is a commit no
  build has published, and every land on it fails on all of main's findings until the next nightly builds it:
  build https://gitlab.com/tacplus-dev/build/-/pipelines/3094172067 of #31 failed on the 43 standing findings for
  that reason. Proposal: when the base has none, compare with the nearest ancestor that has, if the commits between
  them touch only the planning files (or the nightly scan's commit, which changes no code, publishes its parent's
  findings under its own sha).
- **looper-trace cannot see oauth's kernel calls** (2026-11-03, #16): the Auth handlers now reach kernel through
  the `Kernel` seam in src/auth.rs (`self.kernel.mint_user_token`, `self.kernel.broker_send`), so a handler test can
  run them against a recording kernel. `looper-trace check` reads only direct calls on a generated client, so it
  lists no handler here (`verdict: pass (0 handlers)`); it never saw the `BrokerStreamBidiHandle` sends either.
  The handler tests (`entra_signin_tests::the_callback_trace_id_arrives_on_*`) are the real check. Proposal, for
  tacplus-dev/looper: let looper-trace follow a call through a trait object whose implementation calls a generated
  client, or a send on a generated bidi handle, so the nightly scan sees these again.
- **A ClaimMatcher on Entra's `tid` does not match on the cached re-auth path** (2026-11-28, #40): since tacplus
  2.6.16 (tacplus#284) `tid` is a Schematic claim, and kernel stamps the token's own tenant's tid and drops the
  IdP's at mint (kernel#32). A fresh Entra login still hands OPA the directory's `tid`, but `reauth_claims` reads
  the claims back off the Schematic token, which no longer carries it, so a tenant routed by a `ClaimMatcher`
  with `claim_key: "tid"` resolves on the first login and not on the re-auth. `hd`, `email` and the `origin_`
  claims are unaffected. Proposal: kernel keeps the relayed IdP `tid` as `origin_tid` (oauth already forwards
  `origin_*`), and oauth's matcher docs name `origin_tid` for Entra; or ClaimMatcher refuses `tid` as a key. A
  kernel contract change, so not made here. 2026-11-29: done by kernel#79 and this issue (#42): kernel keeps the
  relayed `tid` as `origin_tid`; `ClaimMatcher.claim_key`, the README and `reauth_claims` name `origin_tid` for an
  Entra directory, the re-auth test asserts it is forwarded, and a `tid` matcher is warned about at every load
  (`providers::warn_on_tid_matchers`).
- **Refuse a `tid` ClaimMatcher in the schema, not only warn** (2026-11-29, #42): oauth warns at load about a
  `ClaimMatcher` with `claim_key: "tid"`, but cannot refuse it: OPA applies the matchers, and oauth reading a
  slice it does not own cannot keep kernel from storing it. tacplus has `assert_enum_not_in` and
  `assert_numeric` `not_in`, no string counterpart. Proposal, for tacplus-dev/tacplus: a string `assert_not_in`
  (exact values a field refuses), so `claim_key` could carry `[(spec.assert_not_in) = "tid"]` and kernel's
  `UpdateTenantConfig` would refuse the slice. A tacplus feature, so not made here.
- **A sign-in state key of its own, not derived from the client secrets** (2026-11-28, #41): `StateCodec`'s
  AES-GCM key is SHA-256 of the fleet providers' client secrets and the Apple .p8. A `CLIENT_AUTH_FEDERATED`
  provider has no secret, so with #41 the key loses the Microsoft secret, and a fleet whose providers were all
  federated would have none: #41 refuses that config rather than keying the state with a constant. Rotating any
  client secret also voids every sign-in in flight. Proposal: a `Secrets.state_key` (32 random bytes, generated
  once by the fleet's pipeline and never expiring), the key when set, the secrets kept as the fallback. A new
  secret input in oauth.proto, so not made here.
- **Entra and ES256 client assertions** (2026-11-28, #41): kernel signs `MintExternalServiceToken` tokens ES256
  (kernel.proto: "Anthropic WIF rejects EdDSA"). Microsoft documents RS256 as the only tested algorithm for
  workload identity federation ("exchanging tokens signed with other algorithms may work, but haven't been
  tested"); kernel#27 already plans RS256 for external audiences "if the clouds require it". If Entra refuses
  the ES256 assertion (an `invalid_client` on the token exchange, logged with its AADSTS code), RS256 for the
  `api://AzureADTokenExchange` audience is kernel#27's to add; oauth sends whatever kernel mints, unchanged.
- **tacplus floor 2.8** (2026-12-01, #39): v2.8.0 was released on 2026-12-01 (GitHub Latest) and `build:2.8.0`
  is published, after #39 was written for 2.7. The floor follows the newest released line, so the next move is
  2.8: `tacplus.yaml` to "2.8", `tacplus pin` to its newest patch, Cargo.lock relocked from a build. Left to the
  nightly scan's finding of its own, so #39's 2.7 move ships as asked. 2026-12-02: v2.7.3 is released too, but
  no `build:2.7.3` image is tagged yet (`build:2.7` moved to a new digest without it), so the pin stays 2.7.2 until
  the nightly relock finds its image. 2026-12-02 (#52): done, the floor is 2.8, pinned to 2.8.0.
- **Secrets from the pod env: drop the fallback** (2026-12-02, #52): since tacplus 2.8 a service reads its
  `Secrets` from `SECRETS_PATH` (`/etc/tacplus/secrets.yaml`, tacplus#262). oauth reads that file when it exists,
  and otherwise still `PROTO_SERVICES_OAUTH_SECRETS_APPLE_SIGNIN_KEY_P8` from the pod env, because the operator
  renders only the env var today (`serviceSpec.SecretEnvVars`; tacplus-dev/operator#17 drops it "until the services
  read SECRETS_PATH"). Once the operator mounts the oauth Secret at `SECRETS_PATH` in every deployment,
  `load_secrets`' env fallback (src/auth.rs) goes, and the pod env carries no secret.
- **dependencies.yaml: drop the pins nothing generated references** (2026-12-01, #39): since 2.7, the Rust
  inventory's `chrono`, `prost-wkt-types` and `serde_yaml` pins are unused (tacplus USER.md, "Moving a Rust
  service to 2.7"; serde-saphyr replaced serde_yaml, tacplus#320). They stay out of the generated workspace, so
  this is tidiness only.
- **Chassis x509: a self-signed CA in one call** (2026-11-14, #26): the oidc TLS tests now issue their
  certificates at run time with the chassis signer, but `ImmutableCertChain::self_sign` never sets `is_ca`, so the
  test root takes two steps (a self-signed bootstrap cert that issues the CA cert over the same key), and
  `X509CertRequest` has no IP SANs. Proposal for tacplus-dev/tacplus: `self_sign` taking `is_ca` (Go/Java parity
  permitting), so any service's tests can make a CA directly.
- **Cargo.toml: drop `dashmap`** (2026-12-02, #26): cargo warns `unused dependency dashmap` on every build (no
  `dashmap` in src/); tidiness only.
- **tacplus: generate `rmcp = "3.9"` for the Rust model** (2026-11-11, #23): tacplus 2.6.1 generates
  `rmcp = "3.4.1"` (a caret requirement) in the model's Cargo.toml, so a lock may keep 3.4.x–3.8.x, which carry
  RUSTSEC-2026-0457, -0461 and -0462, until someone relocks by hand. #39's relock against 2.7.2 still kept 3.4.1;
  oauth's Cargo.lock is relocked to 3.9.0 (#23, 2026-12-02);
  a floor of 3.9 in the generator would make cargo move every such lock forward. That is a change in tacplus-dev/tacplus, not here.
- **Registered domains can be enumerated through AuthorizeSignInDomain** (2026-12-01, #15): the lookup answers only
  "continue" or "not registered" and never names the tenant, and it is rate-limited per domain (a burst of 5, then 1 a
  minute) and in total (10 a second), but within those limits anyone can learn which domains are registered. The panel
  (SYNTHESIS.md point 11) says writing that down is a decision. Proposal: Jody records it as accepted, or asks for a
  stronger limit (per client address, which oauth does not see behind the gateway today).
- **A Google Workspace tenant's `idp_tenant` is matched against `hd`** (2026-12-01, #15): signin.OidcIdp says
  `idp_tenant` is the Workspace "customer", but a Google id_token carries no customer id, only `hd` (the primary
  domain). oauth matches a multi-tenant IdP's proof on `tid` (Entra) or, without one, `hd`, so a Workspace tenant must
  set `idp_tenant` to its `hd` domain. Proposal: say so in tacplus's signin.proto comment (tacplus-dev/tacplus), or add
  a field naming which claim holds the IdP tenant.
- **A tenant sign-in IdP authenticates with a client secret only** (2026-12-01, #15): signin.OidcIdp has no client
  credential, so its secret is `OAuthTenantConfig.signin_idp_client_secret` (the secrets overlay, as
  `OAuthProvider.client_secret`). Proposal: a federated client assertion (as #41 for a fleet-wide Entra provider) or
  private_key_jwt, so a tenant's IdP needs no secret either.
- **The binding step's browser half** (2026-12-01, #15): oauth seals each leg's transaction id in `state`, checks the
  leg's nonce and the personal leg's `auth_time`, stamps `signin_leg`, `signin_transaction_id` and `signin_tenant` on
  the claims kernel mints from (tacplus-dev/kernel#26 consumes them), and echoes the transaction in CallbackResponse.
  The cookie that binds the transaction to the browser, the confirmation screen naming both identities and the "show
  the IdP's host before redirecting" step are the webapp's: no repository of tacplus-dev holds that work yet.
- **The gateway's binding UI (G3) and what it must keep** (2026-12-10, #67): oauth answers the binding step
  (README, "The binding step of a first company sign-in"); the page (tacplus-dev/gateway, webapp-login) must:
  draw the `transaction_id` (32-128 URL-safe random characters) and keep it in an HttpOnly, Secure, SameSite=Lax
  cookie scoped to the sign-in path, sent with AuthorizeSignInDomain and the personal leg's Authorize, and check it
  against `CallbackResponse.transaction_id` on each return; keep the two `binding_receipt`s server side or in that
  cookie, never in localStorage or a URL, and clear the cookie on confirm, skip, cancel or error; on
  `binding_pending` without a personal receipt show the "link your personal account" prompt (Authorize with
  `leg: SIGN_IN_LEG_BINDING`, same transaction) and a skip; after the personal leg show the confirmation naming both
  identities from `binding` (`company_email` at `tenant_namespace`, `personal_email`, and whether that account
  exists already); confirm or skip with `MintBoundSignIn` and take its session as MintCallbackTokens' (store the
  tokens, follow `callback_url`); a NOT_FOUND or an expired receipt (UNAUTHENTICATED) restarts from the company
  sign-in (10 minutes). The new rpc and fields reach the page only after a fleet relock and a FLEET_COMMIT bump.
- **A re-bind has no "binding opened" signal** (2026-12-10, #67): kernel 61e8312 opens a re-bind (a company mapping
  whose person is gone, IdentityServiceImpl `mintCompanySignIn`) and answers FAILED_PRECONDITION with the message
  "this account needs re-linking...", where a first binding answers OK and empty. oauth does not match message text,
  so a re-bind gets no receipt and cannot reach MintBoundSignIn: the person sees the refusal. Proposal (kernel): answer
  a re-bind as a first binding (OK, empty, with the rebind kept on kernel's side), or give the refusal a stable reason
  code (gateway#19's G4 needs one too).
- **The `_tacplus.<domain>` record, part 2: registration, the re-check and the write-back** (2026-12-09, #66): part 1
  is in (`src/signin_domain.rs`, the reader and its refusals, called by nothing). Open before part 2: (a) where
  registration and the periodic re-check live, oauth or kernel, and who writes `Domain.state` / `lapsed_at` (oauth
  reads `OAuthTenantConfig.signin`, kernel `KernelTenantSettings.signin`; the 12-08 grant names only client-steps and
  Skipper as writers, so a checker marking LAPSED has no write path until tacplus-dev/tacplus#1256 lands and every
  service re-pins); (b) whether the record is the design's point 5 proof of control of a Custom IdP; (c) where "the
  record names another issuer, awaiting the admin" is kept and shown (a `sys/signin.proto` field re-pins every
  service; an event or alert does not). The re-check's rules are set: a new issuer changes nothing and is reported,
  `Refusal::is_absent` (NXDOMAIN, NODATA, no TAC1 record) starts the `dns_lapse_grace_seconds` clock, a failed lookup
  or discovery changes nothing and is reported. A refused record that is there (malformed, conflicting, a bad
  issuer) is not `is_absent`; whether it should count toward the lapse is part 2's call.

## Promoted / declined
