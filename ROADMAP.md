# Roadmap: oauth

Owned by Jody; changed only by an agent at Jody's request. Loopers propose in PROPOSALS.md.

## Now
The authentication and token broker (Rust): OAuth2/OIDC browser flows and CLI/device token brokering; kernel mints the tokens.
Offers fleet-wide providers plus each tenant's IdPs from its config slice. Unreleased; tacplus floor 2.4.

## Next
- Sign-in: per-tenant OIDC IdPs, Custom domain lookup, fresh-sign-in legs (#15)
- Tenant providers: a deleted tenant leaves nothing behind (#11)
- `gates` recipe in the justfile (#10; a `gates` recipe is already on main since b6e6a36)
- Sign in with Microsoft without a client secret: a kernel-issued client assertion trusted by an Entra federated credential (#41; kernel#27; Jody 2026-11-28). Hub, on its recommendation with Jody's standing agreement (tp-act-on-recommendations), 2026-11-27.
- Inherited (looper#264): ClaimMatcher: name origin_tid for an Entra directory; refuse or warn on a tid matcher (kernel#79) (#42), the other half of tacplus-dev/kernel#79, which a ROADMAP.md links and Jody approved; its approval came with it. The looper, 2026-11-29.
- Inherited (looper#264): Retire GitHub Actions here: planning-files.yml goes to the build pipeline (looper#18) (#58), the other half of tacplus-dev/looper#18, which is approved; its approval came with it (looper#342). The looper, 2026-12-02.

## Later
- Release: tag from v0.1.0 and publish the image (#5; blocked on tacplus-dev/looper#12)
- Port SeaBeam oauth 7d4d37e..0c3c34b3 (#6; blocked on #5)
- RUSTSEC-2023-0071 (rsa) and RUSTSEC-2026-0387 (crypto-bigint 0.5) via generated chassis crates (#9; blocked on tacplus-dev/tacplus#186)
- Microsoft and Apple registrations for tacplus-dev, a login through each proven (tacplus-dev/roadmap:decisions/tacplus-dev-stable-gate-2026-10-25.md)

## Not doing
- Nothing recorded yet.
