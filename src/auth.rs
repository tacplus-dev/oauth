use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{oneshot, RwLock};
use tracing::{error, info, warn};

use oauth_model::s2sm::internal::grpc::servers::services::oauth::auth::AuthHandler;
use oauth_model::s2sm::ServiceManager;
use oauth_model::types::sys::grpcconfig::SECRETS_PATH;
use oauth_model::types::sys::token::JwtPayloadType;
use oauth_model::types::sys::tokenrequest::tokenrequest::{
    AuthBrokerKind, MintExternalServiceTokenRequest, MintUserTokenRequest, TokenMintResponse,
};
use oauth_model::types::services::oauth::helpers::{secrets_from_env_var, secrets_from_file};
use oauth_model::types::services::oauth::oauth::{
    AuthorizeRequest, AuthorizeResponse, BoundSignInRequest, BoundSignInResponse, CallbackRequest, CallbackResponse,
    ClassifySignInEmailRequest, ClassifySignInEmailResponse, Config,
    FormPostCallbackRequest, FormPostCallbackResponse, ListProvidersResponse, LogoutRequest,
    LogoutResponse, AuthorizeSignInDomainRequest, AuthorizeSignInDomainResponse, ProviderConfig, ProviderInfo,
    Secrets, SignInBindingView, SignInDomainResult, SignInLeg,
};
use oauth_model::types::sys::signin::signin::{OidcIdp, Tenant as SigninTenant};
use oauth_model::types::services::kernel::kernel::{
    CliTokenBrokerRequest, cli_token_broker_request, CliTokenBrokerCompleteNonce, MintBoundSignInRequest,
    MintBoundSignInResponse, TenantConfigEntry,
};
use oauth_model::s2sm::internal::grpc::clients::services::kernel::cli_token_broker::BrokerStreamBidiHandle;
use oauth_model::types::services::oauth::oauth::{
    CompleteCliAuthRequest, CompleteCliAuthResponse,
};

use crate::nonce::{generate_code_verifier, generate_nonce, unix_now, BindingReceipt, Leg, ReceiptLeg, StateCodec, StatePayload};
use crate::oidc::{with_query, ExchangeError, ExchangeErrorKind, OidcClient};
use crate::providers::{domain_serves, effective_providers, tenant_slices, ProviderKey, ProviderOwner, TenantSlice};
use crate::signin_email::{DnsResolver, EmailRateLimiter, GlobalRateLimiter, IssuerFinder};

/// A `session_id` is completable only where its CLI session is pending.
///
/// `broker_cli_auth` takes the `session_id` verbatim from the request, so
/// without this check any authenticated caller who learns a nonce can complete
/// someone else's CLI login and have that login's token delivered to the CLI
/// that is waiting on it. `pending` is per-process: this closes the
/// same-instance angle, and the kernel's `REGISTER_NONCE` `putIfAbsent` covers
/// a registration that landed on a different oauth instance.
async fn check_pending_session(
    pending: &RwLock<HashMap<String, oneshot::Sender<String>>>,
    session_id: &str,
) -> Result<(), tonic::Status> {
    if pending.read().await.contains_key(session_id) {
        return Ok(());
    }
    warn!(session_id = %session_id, "BrokerCliAuth for a session_id with no pending CLI session, refusing");
    Err(tonic::Status::not_found(
        "no pending CLI login session for the supplied session_id",
    ))
}

/// How long a federated provider's client assertion lives. It is minted for
/// one token exchange, sent at once and never cached; kernel refuses more than
/// 600 seconds.
const CLIENT_ASSERTION_LIFETIME_SECS: i64 = 300;

/// Kernel, as the sign-in handlers call it: MintUserToken, MintBoundSignIn, the client
/// assertion of a federated provider, and the CliTokenBroker stream.
///
/// A trait so the tests can run a handler and see what reaches kernel; the
/// service uses `ClusterKernel`.
#[tonic::async_trait]
trait Kernel: Send + Sync {
    async fn mint_user_token(&self, req: &MintUserTokenRequest) -> Result<TokenMintResponse, tonic::Status>;
    /// Ask kernel for the binding view and, on confirmation, the session tokens.
    async fn mint_bound_sign_in(&self, req: &MintBoundSignInRequest) -> Result<MintBoundSignInResponse, tonic::Status>;
    /// A token of oauth's own identity for `audience`, from
    /// MintExternalServiceToken: sub = oauth's SPIFFE ID, a fresh jti.
    async fn mint_client_assertion(&self, audience: &str, trace_id: &str) -> Result<String, tonic::Status>;
    async fn broker_send(&self, msg: &CliTokenBrokerRequest) -> Result<(), tonic::Status>;
}

/// Kernel over the cluster: its Mint service, and the CliTokenBroker stream
/// `OauthImpl` holds open.
struct ClusterKernel {
    sm: Arc<ServiceManager>,
    broker: BrokerStreamBidiHandle,
}

#[tonic::async_trait]
impl Kernel for ClusterKernel {
    async fn mint_user_token(&self, req: &MintUserTokenRequest) -> Result<TokenMintResponse, tonic::Status> {
        Ok(self.sm.s2s().kernel().mint_client().mint_user_token(req.clone()).await?.into_inner())
    }

    async fn mint_bound_sign_in(&self, req: &MintBoundSignInRequest) -> Result<MintBoundSignInResponse, tonic::Status> {
        Ok(self.sm.s2s().kernel().mint_client().mint_bound_sign_in(req.clone()).await?.into_inner())
    }

    async fn mint_client_assertion(&self, audience: &str, trace_id: &str) -> Result<String, tonic::Status> {
        let input_token = self
            .sm
            .get_token()
            .await
            .map_err(|e| tonic::Status::unavailable(format!("oauth's own service token: {e}")))?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        let request = MintExternalServiceTokenRequest {
            input_token,
            aud: audience.to_string(),
            exp: now + CLIENT_ASSERTION_LIFETIME_SECS,
            trace_id: trace_id.to_string(),
            ..Default::default()
        };
        let resp = self.sm.s2s().kernel().minter_client().mint_external_service_token(request).await?.into_inner();
        resp.access_token
            .map(|t| t.base64)
            .filter(|b| !b.is_empty())
            .ok_or_else(|| tonic::Status::internal("MintExternalServiceToken returned no token"))
    }

    async fn broker_send(&self, msg: &CliTokenBrokerRequest) -> Result<(), tonic::Status> {
        self.broker.send(msg.clone()).await
    }
}

/// AuthImpl implements the Auth gRPC service (OAuth2/OIDC browser flows).
pub struct AuthImpl {
    kernel: Arc<dyn Kernel>,
    /// The same map `OauthImpl` registers CLI sessions in — shared, not a copy,
    /// so `broker_cli_auth` can tell a session this instance is actually
    /// holding open from a `session_id` the caller merely knows.
    pending: Arc<RwLock<HashMap<String, oneshot::Sender<String>>>>,
    flow: Flow,
    dns_resolver: Arc<dyn DnsResolver>,
    issuer_finder: Arc<dyn IssuerFinder>,
    sign_in_email_limiter: EmailRateLimiter,
    sign_in_global_limiter: GlobalRateLimiter,
    /// AuthorizeSignInDomain's limits: per domain typed, and in total.
    sign_in_domain_limiter: EmailRateLimiter,
    sign_in_domain_global_limiter: GlobalRateLimiter,
}

/// Initialized state — created on first config delivery.
struct AuthState {
    oidc_client: OidcClient,
    state_codec: StateCodec,
    /// The delivered Config with `providers` the effective list
    /// (crate::providers::effective_providers): the fleet-wide providers at
    /// their own indexes, then the tenant slices'.
    config: Config,
    /// The key of each of `config.providers`, at the same index.
    keys: Vec<ProviderKey>,
    /// How many of `config.providers` are the fleet-wide ones.
    fleet_providers: usize,
    /// The sign-in configuration of each tenant whose authorized IdP is
    /// offered (a `ProviderOwner::TenantIdp` key), by tenant.
    signin: HashMap<String, SigninTenant>,
}

/// The flow state and the two inputs it is built from: the Config in use and
/// the tenant slices last delivered. Either changing rebuilds it from both,
/// and each rebuild replaces the whole state (provider list, OIDC clients with
/// their discovery and JWKS caches, state codec), so nothing of a provider
/// that left the inputs outlives the rebuild.
struct Flow {
    state: RwLock<Option<AuthState>>,
    /// The last Config a state was built from. A Config that fails to build
    /// is not kept, so a tenant change is applied over the Config in use and
    /// a deleted tenant's providers never stay because a broken Config was
    /// delivered in between.
    fleet_config: std::sync::Mutex<Option<Config>>,
    tenant_slices: std::sync::Mutex<Vec<TenantSlice>>,
    /// Serializes rebuilds, so the state last installed is built from the
    /// latest inputs.
    rebuild_lock: tokio::sync::Mutex<()>,
}

impl Flow {
    fn new() -> Self {
        Self {
            state: RwLock::new(None),
            fleet_config: std::sync::Mutex::new(None),
            tenant_slices: std::sync::Mutex::new(Vec::new()),
            rebuild_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Build the flow state from `cfg` and the tenant slices last recorded,
    /// and install it.
    async fn apply_config(&self, cfg: &Config) -> Result<(), Box<dyn std::error::Error>> {
        self.rebuild(Some(cfg)).await
    }

    /// Record kernel's tenant config slices.
    fn set_tenant_configs(&self, entries: &HashMap<String, TenantConfigEntry>) {
        *self.tenant_slices.lock().unwrap() = tenant_slices(entries);
    }

    /// Rebuild the flow state with the tenant slices last recorded.
    async fn reload_tenants(&self) {
        if let Err(e) = self.rebuild(None).await {
            error!(error = %e, "tenant config change not applied, keeping the providers in use");
        }
    }

    /// Build the flow state from `cfg` (or the Config in use) and the last
    /// tenant slices, and install it. Before the first Config there is nothing
    /// to build.
    async fn rebuild(&self, cfg: Option<&Config>) -> Result<(), Box<dyn std::error::Error>> {
        let _rebuilding = self.rebuild_lock.lock().await;
        let Some(cfg) = cfg.cloned().or_else(|| self.fleet_config.lock().unwrap().clone()) else {
            return Ok(());
        };
        let slices = self.tenant_slices.lock().unwrap().clone();
        let state = auth_state(&cfg, &slices, Path::new(SECRETS_PATH)).await?;
        *self.fleet_config.lock().unwrap() = Some(cfg);
        match &state {
            None => info!("OAuth2/OIDC disabled in config"),
            Some(s) => info!(
                "OAuth2/OIDC initialized with {} providers ({} from tenant slices)",
                s.config.providers.len(),
                s.config.providers.len() - s.fleet_providers
            ),
        }
        *self.state.write().await = state;
        Ok(())
    }
}

impl AuthImpl {
    pub fn new(
        sm: Arc<ServiceManager>,
        broker: &BrokerStreamBidiHandle,
        pending: Arc<RwLock<HashMap<String, oneshot::Sender<String>>>>,
        dns_resolver: Arc<dyn DnsResolver>,
        issuer_finder: Arc<dyn IssuerFinder>,
    ) -> Self {
        let kernel = Arc::new(ClusterKernel { sm, broker: broker.clone() });
        Self::with_kernel(kernel, pending, dns_resolver, issuer_finder)
    }

    fn with_kernel(
        kernel: Arc<dyn Kernel>,
        pending: Arc<RwLock<HashMap<String, oneshot::Sender<String>>>>,
        dns_resolver: Arc<dyn DnsResolver>,
        issuer_finder: Arc<dyn IssuerFinder>,
    ) -> Self {
        Self {
            kernel,
            pending,
            flow: Flow::new(),
            dns_resolver,
            issuer_finder,
            sign_in_email_limiter: EmailRateLimiter::new(),
            sign_in_global_limiter: GlobalRateLimiter::new(),
            sign_in_domain_limiter: EmailRateLimiter::new(),
            sign_in_domain_global_limiter: GlobalRateLimiter::new(),
        }
    }

    /// Initialize OIDC client and state codec from config.
    pub async fn apply_config(&self, cfg: &Config) -> Result<(), Box<dyn std::error::Error>> {
        self.flow.apply_config(cfg).await
    }

    /// Record kernel's tenant config slices. Synchronous, so snapshots are kept
    /// in the order the watch delivers them; `reload_tenants` applies them.
    pub fn set_tenant_configs(&self, entries: &HashMap<String, TenantConfigEntry>) {
        self.flow.set_tenant_configs(entries);
    }

    /// Rebuild the flow state with the tenant slices last recorded.
    pub async fn reload_tenants(&self) {
        self.flow.reload_tenants().await
    }

    /// Helper to get initialized state or return error.
    async fn require_state(&self) -> Result<tokio::sync::RwLockReadGuard<'_, Option<AuthState>>, tonic::Status> {
        let guard = self.flow.state.read().await;
        if guard.is_none() {
            return Err(tonic::Status::failed_precondition("OAuth2 not enabled"));
        }
        Ok(guard)
    }
}

/// The flow state a config yields. None while `enable` is off, and every
/// sign-in RPC refuses on None (`require_state`): that is the sign-in, and so
/// sign-up, kill switch (ops/datagate/README.md).
async fn auth_state(
    cfg: &Config,
    slices: &[TenantSlice],
    secrets_path: &Path,
) -> Result<Option<AuthState>, Box<dyn std::error::Error>> {
    if !cfg.enable {
        return Ok(None);
    }

    // Secret inputs come from the operator's secrets, never from Config,
    // which every config-holder in the fleet can read.
    let secrets = load_secrets(secrets_path, &std::env::vars().collect())?;
    Ok(Some(flow_state(cfg, slices, &secrets.apple_signin_key_p8).await?))
}

/// The operator's secrets: the platform's secrets file (`SECRETS_PATH`, the
/// uni-config's delivery since tacplus 2.8) when it exists. Without it, the pod
/// env the operator renders until it mounts the file (serviceSpec.SecretEnvVars,
/// tacplus-dev/operator#17), so a deployment's secrets keep loading while it
/// moves. A file that is there but cannot be read or parsed is an error.
fn load_secrets(path: &Path, env: &HashMap<String, String>) -> Result<Secrets, String> {
    match std::fs::metadata(path) {
        Ok(_) => secrets_from_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(secrets_from_env_var(env)),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// The flow state for an enabled config, over the effective provider list.
async fn flow_state(
    cfg: &Config,
    slices: &[TenantSlice],
    apple_key_p8: &str,
) -> Result<AuthState, Box<dyn std::error::Error>> {
    let (keys, providers): (Vec<ProviderKey>, Vec<ProviderConfig>) =
        effective_providers(cfg, slices, apple_key_p8).into_iter().unzip();
    let config = Config { providers, ..cfg.clone() };
    let signin = slices
        .iter()
        .filter(|s| keys.iter().any(|k| k.owner == ProviderOwner::TenantIdp(s.tenant.clone())))
        .filter_map(|s| Some((s.tenant.clone(), s.config.signin.clone()?)))
        .collect();

    let oidc_client = OidcClient::new(
        &config.providers,
        &config.scopes,
        config.jwk_refetch_interval_seconds,
        apple_key_p8,
    )
    .await
    .map_err(|e| format!("oidc client: {e}"))?;

    // The state key comes from the operator's secrets, the fleet-wide client
    // secrets and the .p8, so a tenant editing or deleting its slice neither
    // voids every sign-in in flight nor keys the state with a secret the
    // tenant knows. Only an operator who gave none leaves it to the tenants'.
    let operator_keyed = !apple_key_p8.is_empty() || cfg.providers.iter().any(|p| !p.client_secret.is_empty());
    let key_providers = if operator_keyed { &cfg.providers } else { &config.providers };
    // A federated provider has no secret, so a list of only those would key
    // the state with a constant anyone can compute, and anyone could seal a
    // state (a CLI session's included). Refused rather than offered.
    let keyed = operator_keyed || key_providers.iter().any(|p| !p.client_secret.is_empty());
    if !keyed && config.providers.iter().any(|p| p.enable) {
        return Err("no secret keys the sign-in state: a federated provider has no client_secret, \
                    so another provider's client_secret or the Apple .p8 key must be set"
            .into());
    }
    let state_codec = StateCodec::new(key_providers, apple_key_p8, config.nonce_expire_seconds);

    Ok(AuthState {
        oidc_client,
        state_codec,
        config,
        keys,
        fleet_providers: cfg.providers.len(),
        signin,
    })
}

/// Where the browser goes after a form_post IDP (Apple) POSTs its response.
///
/// The webapp already completes a query-mode login from `?code=&state=` on its
/// own page with MintCallbackTokens, so the POST is turned into exactly that
/// redirect rather than given a second handoff. The state is checked here as it
/// is again in MintCallbackTokens, and re-sealed carrying the first-
/// authorization name, which Apple sends only in this POST. An unusable state
/// sends the browser to "/", never to a URL the request named.
fn form_post_redirect(
    codec: &StateCodec,
    config: &Config,
    keys: &[ProviderKey],
    req: &FormPostCallbackRequest,
) -> String {
    let mut payload = match codec.decode(&req.state) {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "form_post callback without a usable state, redirecting to /");
            return "/".to_string();
        }
    };
    let Ok(provider_index) = resolve_provider(config, keys, &payload.provider) else {
        return "/".to_string();
    };
    if check_callback_url(config, provider_index, &payload.callback_url).is_err() {
        return "/".to_string();
    }
    if config.providers[provider_index as usize].apple.is_none() {
        warn!(
            provider_index,
            "form_post callback for a provider that does not use form_post, redirecting to /"
        );
        return "/".to_string();
    }

    if req.code.is_empty() {
        info!(error = %req.error, "form_post callback carried no code, returning to the webapp");
        return payload.callback_url;
    }

    if !req.user.is_empty() {
        match crate::apple::parse_user_name(&req.user) {
            Ok((given, family)) => {
                payload.given_name = given;
                payload.family_name = family;
            }
            Err(e) => warn!(error = %e, "ignoring the form_post user field"),
        }
    }

    let query = serde_urlencoded::to_string([
        ("code", req.code.as_str()),
        ("state", codec.seal(&payload).as_str()),
    ])
    .unwrap_or_default();
    with_query(&payload.callback_url, &query)
}

/// The IDP's end_session_endpoint with the logout parameters. The endpoint
/// comes from discovery and may carry a query of its own (RP-Initiated Logout
/// 1.0 §2 allows one): the parameters join it with '&', before any fragment.
fn logout_redirect(endpoint: &str, post_logout_redirect_url: &str, id_token_hint: &str) -> String {
    let mut params = vec![("post_logout_redirect_uri", post_logout_redirect_url)];
    if !id_token_hint.is_empty() {
        params.push(("id_token_hint", id_token_hint));
    }
    let query = serde_urlencoded::to_string(&params).unwrap_or_default();
    with_query(endpoint, &query)
}

/// Add the first-authorization name a form_post IDP relayed through the state.
///
/// Apple sends the name once and never in the id_token, so this login's mint is
/// the only one that can carry it. A claim the id_token already has is kept.
fn add_first_authorization_name(claims: &mut wkt::Struct, payload: &StatePayload) {
    let string_value = |s: &str| wkt::Value {
        kind: Some(wkt::value::Kind::StringValue(s.to_string())),
    };
    let full_name = [payload.given_name.as_deref(), payload.family_name.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    for (claim, value) in [
        ("given_name", payload.given_name.as_deref().unwrap_or("")),
        ("family_name", payload.family_name.as_deref().unwrap_or("")),
        ("name", full_name.as_str()),
    ] {
        if !value.is_empty() {
            claims
                .fields
                .entry(claim.to_string())
                .or_insert_with(|| string_value(value));
        }
    }
}

/// Stamp the configured issuer of the provider this login came through as
/// `provider_iss`.
///
/// `origin_iss` is the token's own `iss`, which for an Entra multi-tenant
/// provider is per directory (`.../<tid>/v2.0`), so it never equals the
/// configured `.../common/v2.0`. A tenant claim matcher names the
/// configured provider issuer, and matches on this claim. Inserted after the
/// IdP claims, so an id_token carrying its own `provider_iss` cannot set it.
fn add_provider_issuer(claims: &mut wkt::Struct, provider: &ProviderConfig) {
    claims.fields.insert(
        "provider_iss".to_string(),
        wkt::Value {
            kind: Some(wkt::value::Kind::StringValue(provider.issuer.clone())),
        },
    );
}

/// Stamp `email_domain`: the ASCII-lowercased part after the last `@` of the
/// forwarded `email`.
///
/// It is the input for OPA's per-tenant `email_domain` claim matcher, which
/// maps a person to a tenant by the domain of their email. Identity is still
/// `sub`. The domain is set only for an email the IdP verified: when the
/// provider has an `email_verified_claim`, `drop_unverified_email` already
/// removed an unverified `email`; otherwise the standard `email_verified` must
/// be `true` (Apple sends the string `"true"`). `email` itself is still
/// forwarded as before. An IdP's own `email_domain` is always removed first, so
/// an id_token cannot set it.
fn add_email_domain(claims: &mut wkt::Struct, email_verified_claim: &str) {
    use wkt::value::Kind;
    claims.fields.remove("email_domain");
    let verified = !email_verified_claim.is_empty()
        || matches!(
            claims.fields.get("email_verified").and_then(|v| v.kind.as_ref()),
            Some(Kind::BoolValue(true))
        )
        || matches!(
            claims.fields.get("email_verified").and_then(|v| v.kind.as_ref()),
            Some(Kind::StringValue(v)) if v == "true"
        );
    if !verified {
        return;
    }
    let domain = match claims.fields.get("email").and_then(|v| v.kind.as_ref()) {
        Some(Kind::StringValue(email)) => email.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase()),
        _ => None,
    };
    if let Some(domain) = domain.filter(|d| !d.is_empty()) {
        claims.fields.insert(
            "email_domain".to_string(),
            wkt::Value {
                kind: Some(Kind::StringValue(domain)),
            },
        );
    }
}

/// Well-known JWT claims that get `origin_` prefix when forwarding from an
/// external IDP token to avoid collision with Schematic claims.
const WELL_KNOWN_JWT_CLAIMS: &[&str] = &["iss", "sub", "aud", "exp", "nbf", "iat", "jti", "nonce"];

/// Recursively convert a serde_json::Value to a wkt::Value.
/// Empty strings are dropped (return None). All other types are supported:
/// booleans, numbers, strings, arrays, objects, and null.
fn json_to_proto_value(val: &serde_json::Value) -> Option<wkt::Value> {
    use wkt::value::Kind;
    let kind = match val {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(b) => Kind::BoolValue(*b),
        serde_json::Value::Number(n) => Kind::NumberValue(n.as_f64()?),
        serde_json::Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            Kind::StringValue(s.clone())
        }
        serde_json::Value::Array(arr) => {
            let values: Vec<wkt::Value> =
                arr.iter().filter_map(json_to_proto_value).collect();
            if values.is_empty() {
                return None;
            }
            Kind::ListValue(wkt::ListValue { values })
        }
        serde_json::Value::Object(_) => {
            // Objects are JSON-serialized; kernel can only store strings.
            Kind::StringValue(serde_json::to_string(val).ok()?)
        }
    };
    Some(wkt::Value { kind: Some(kind) })
}

/// Build a wkt::Struct from IDP token claims.
/// Well-known JWT claims are prefixed with `origin_` to preserve the IDP's
/// values without colliding with Schematic's own standard claims.
/// All JSON value types are supported (strings, numbers, booleans, arrays, objects).
fn build_claims_struct(payload: &HashMap<String, serde_json::Value>) -> Option<wkt::Struct> {
    let mut fields = HashMap::new();

    for (key, val) in payload {
        let output_key = if WELL_KNOWN_JWT_CLAIMS.contains(&key.as_str()) {
            format!("origin_{key}")
        } else {
            key.clone()
        };
        if let Some(proto_val) = json_to_proto_value(val) {
            fields.insert(output_key, proto_val);
        }
    }

    if fields.is_empty() {
        None
    } else {
        Some(wkt::Struct { fields })
    }
}

#[cfg(test)]
mod logout_redirect_tests {
    use super::logout_redirect;

    /// An end_session_endpoint without a query gets the parameters after a '?'.
    #[test]
    fn an_end_session_endpoint_without_a_query_gets_a_question_mark() {
        let url = logout_redirect("https://idp.test/logout", "https://app.test/bye", "tok");
        assert_eq!(url, "https://idp.test/logout?post_logout_redirect_uri=https%3A%2F%2Fapp.test%2Fbye&id_token_hint=tok");
    }

    /// One with a query keeps it, and the parameters join it with '&'.
    #[test]
    fn an_end_session_endpoint_with_a_query_gets_an_ampersand() {
        let url = logout_redirect("https://idp.test/logout?p=B2C_1_signin", "https://app.test/bye", "");
        assert_eq!(url, "https://idp.test/logout?p=B2C_1_signin&post_logout_redirect_uri=https%3A%2F%2Fapp.test%2Fbye");
    }
}

#[cfg(test)]
mod build_claims_struct_tests {
    use super::*;
    use serde_json::json;

    /// A device/person link (identity §2/§3) proves two IdP logins share a
    /// nonce by comparing the `origin_nonce` claim kernel reads off each
    /// minted token. If `nonce` is not well-known, it passes through
    /// unprefixed and kernel never sees `origin_nonce` — every link request
    /// then fails `UNAUTHENTICATED` for a claim that was never missing on
    /// the IDP side, only mislabeled on the way through oauth.
    #[test]
    fn nonce_claim_is_forwarded_as_origin_nonce() {
        let mut payload = HashMap::new();
        payload.insert("nonce".to_string(), json!("device-key-thumbprint"));
        payload.insert("email".to_string(), json!("user@example.com"));

        let claims = build_claims_struct(&payload).expect("non-empty payload yields a Struct");

        assert!(
            !claims.fields.contains_key("nonce"),
            "nonce must not survive unprefixed"
        );
        let origin_nonce = claims
            .fields
            .get("origin_nonce")
            .expect("nonce must be forwarded as origin_nonce");
        assert_eq!(
            origin_nonce.kind,
            Some(wkt::value::Kind::StringValue(
                "device-key-thumbprint".to_string()
            ))
        );
        // A claim that isn't well-known still passes through unprefixed.
        assert!(claims.fields.contains_key("email"));
    }
}

/// Parse a JWT's payload without signature verification (claims extraction).
/// Returns the payload as a map. We verify signatures separately using IDP JWKS.
fn parse_jwt_payload(token: &str) -> Result<HashMap<String, serde_json::Value>, String> {
    use base64::Engine;

    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err("invalid JWT: expected 3 parts".to_string());
    }

    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|e| format!("invalid JWT payload encoding: {e}"))?;

    serde_json::from_slice(&payload_bytes).map_err(|e| format!("invalid JWT payload JSON: {e}"))
}

/// True when the token's audience contains the expected client_id.
///
/// `aud` is either a string or an array of strings in the JWT spec. The typed
/// payload models it as a single string, so the array shape is read from the
/// custom claims — an IdP that sends an array must not silently fail open.
fn audience_matches(claims: &HashMap<String, serde_json::Value>, expected: &str) -> bool {
    match claims.get("aud") {
        Some(serde_json::Value::String(s)) => s == expected,
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .any(|v| v.as_str().map(|s| s == expected).unwrap_or(false)),
        _ => false,
    }
}

/// Extract the `kid` header from a JWT.
fn jwt_kid(token: &str) -> Option<String> {
    use base64::Engine;

    let header_part = token.split('.').next()?;
    let header_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(header_part)
        .ok()?;
    let header: HashMap<String, serde_json::Value> = serde_json::from_slice(&header_bytes).ok()?;
    header.get("kid")?.as_str().map(|s| s.to_string())
}

/// True for a GUID in its canonical 8-4-4-4-12 hex form, the only form Entra
/// ID emits a `tid` in. Nothing else may be spliced into an issuer template.
fn is_guid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The issuer a verified token must carry.
///
/// A provider whose issuer is per directory (Entra ID multi-tenant,
/// `https://login.microsoftonline.com/{tid}/v2.0`) is configured with a
/// template; "{tid}" is filled from the token's own `tid` claim, which must be
/// a GUID. The token's `iss` is then compared exactly with the result, so a
/// token from one directory cannot name another. Any other expected issuer is
/// returned unchanged.
fn resolve_expected_issuer(
    expected_issuer: &str,
    claims: &HashMap<String, serde_json::Value>,
) -> Result<String, tonic::Status> {
    if !expected_issuer.contains("{tid}") {
        return Ok(expected_issuer.to_string());
    }
    let tid = claims
        .get("tid")
        .and_then(|v| v.as_str())
        .filter(|t| is_guid(t))
        .ok_or_else(|| {
            warn!(tid = ?claims.get("tid"), "IDP id_token has no GUID tid for the issuer template");
            tonic::Status::unauthenticated("IDP id_token carries no usable tid claim")
        })?;
    Ok(expected_issuer.replace("{tid}", tid))
}

/// The Entra ID tenant personal Microsoft accounts (MSA) sign in to: the `tid`
/// of every MSA token, and the GUID in its `iss`.
///
/// Microsoft counts an MSA's email as domain-owner verified (the nOAuth
/// guidance, "Migrate away from using email claims"), so an MSA token without
/// `xms_edov` keeps its `email`; see `drop_unverified_email`.
const MSA_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

/// Drop `email` unless the provider's `email_verified_claim` is true.
///
/// Policy maps a person to a tenant by `origin_iss` + `email`, and Entra ID
/// sends an `email` it does not vouch for: it is a directory attribute any
/// tenant admin can set. `xms_edov` (email domain owner verified) is the claim
/// that says the address's domain is verified. Only a JSON `true` counts. An
/// empty `email_verified_claim` leaves the claims unchanged. `preferred_username`
/// is never promoted to `email`: Microsoft documents it as mutable and unusable
/// for authorization.
///
/// The one exception is a personal Microsoft account: a token whose verified
/// `iss` is the provider's `issuer_template` filled with `MSA_TENANT_ID`, and
/// which carries no `email_verified_claim` at all, keeps its `email`. A present
/// claim is honoured as for any directory. The check is on `iss`, which
/// `verify_id_token` bound to the template, never on an unverified `tid`.
fn drop_unverified_email(
    claims: &mut HashMap<String, serde_json::Value>,
    email_verified_claim: &str,
    issuer_template: &str,
) {
    if email_verified_claim.is_empty() {
        return;
    }
    let msa = issuer_template.contains("{tid}")
        && claims.get("iss").and_then(|v| v.as_str()).map(|s| s.trim_end_matches('/'))
            == Some(issuer_template.trim_end_matches('/').replace("{tid}", MSA_TENANT_ID).as_str());
    match claims.get(email_verified_claim) {
        Some(serde_json::Value::Bool(true)) => return,
        None if msa => return,
        _ => {}
    }
    if claims.remove("email").is_some() {
        warn!(claim = %email_verified_claim, "IDP email is not verified, not forwarding it");
    }
}

/// The algorithms a JWKS key verifies with.
///
/// Built from the key, never from the token: its family (`kty`, and `crv` for
/// EC and OKP) as the chassis verifier implements it, narrowed to the key's
/// declared `alg`, or, when it declares none, to the provider's discovery
/// `id_token_signing_alg_values_supported`. Microsoft's JWKS carries no `alg`
/// and its discovery lists `["RS256"]`; the chassis would otherwise derive one
/// from the key size (2048-bit: RS384), which suits keys we issue but not an
/// IdP's. `none` and HMAC are in no family, so no provider list can admit them.
/// Matching is exact: `rs256` or `RS256 ` is not RS256.
fn accepted_algs(key: &crate::oidc::JwkEntry, discovery_algs: &[String]) -> Vec<&'static str> {
    let crv = key.raw.get("crv").and_then(|c| c.as_str());
    let family: &[&'static str] = match (key.kty.as_deref(), crv) {
        (Some("RSA"), _) => &["RS256", "RS384", "RS512"],
        (Some("EC"), Some("P-256")) => &["ES256"],
        (Some("EC"), Some("P-384")) => &["ES384"],
        (Some("OKP"), Some("Ed25519")) => &["EdDSA"],
        _ => &[],
    };
    family
        .iter()
        .copied()
        .filter(|alg| match key.alg.as_deref() {
            Some(declared) => declared == *alg,
            None => discovery_algs.iter().any(|d| d == alg),
        })
        .collect()
}

/// Verify an IdP id_token and return its claims.
///
/// The token's `alg` must be one the key accepts (see `accepted_algs`); that
/// alg is then written onto the key, so the chassis token library verifies the
/// signature with it explicitly against the JWKS key named by the token's
/// `kid`, plus `exp` and `nbf`. On top of that the token is bound to the
/// provider whose code was just exchanged: a signature check alone would
/// accept a validly-signed token from one configured IdP for another
/// provider_index, since nothing else in this flow ties the two together.
///
/// `discovery_algs` is the provider's `id_token_signing_alg_values_supported`.
/// `expected_issuer` may be an issuer template (see `resolve_expected_issuer`).
///
/// Every failure path rejects. Claims are read only once all checks have passed.
fn verify_id_token(
    id_token_str: &str,
    jwks: &[crate::oidc::JwkEntry],
    discovery_algs: &[String],
    expected_issuer: &str,
    expected_audience: &str,
) -> Result<HashMap<String, serde_json::Value>, tonic::Status> {
    // Find the signing key by kid. FAIL CLOSED when there is no match: an
    // unmatched kid means we cannot verify, and "cannot verify" is not "accept".
    let kid = jwt_kid(id_token_str).ok_or_else(|| {
        tonic::Status::unauthenticated("IDP id_token has no kid; cannot select a verification key")
    })?;
    let matching_key = jwks
        .iter()
        .find(|j| j.kid.as_deref() == Some(kid.as_str()))
        .ok_or_else(|| {
            warn!(kid = %kid, "no IDP JWKS key matches the id_token kid");
            tonic::Status::unauthenticated("no IDP signing key matches the id_token kid")
        })?;

    // The accepted set comes from the key first; the token's alg is only
    // checked against it. A header alg that is absent, empty or not a string
    // never matches (a non-string one already fails the parse).
    let accepted = accepted_algs(matching_key, discovery_algs);
    let id_token = token::Token::parse(id_token_str).map_err(|e| {
        tonic::Status::unauthenticated(format!("IDP id_token is not a well-formed JWT: {e}"))
    })?;
    let token_alg = id_token.alg().unwrap_or_default();
    let alg = accepted.iter().copied().find(|a| *a == token_alg).ok_or_else(|| {
        warn!(kid = %kid, token_alg = ?token_alg, accepted = ?accepted, "IDP id_token alg is not one its key accepts");
        tonic::Status::unauthenticated("IDP id_token alg is not accepted for its signing key")
    })?;

    let mut key_json = matching_key.to_json_value();
    key_json["alg"] = serde_json::Value::String(alg.to_string());
    let parsed_jwk: jwk::jwk::Jwk = serde_json::from_value(key_json).map_err(|e| {
        tonic::Status::unauthenticated(format!("IDP JWKS entry is not a usable JWK: {e}"))
    })?;
    let verifying_key = jwk::ImmutableJwk::new(parsed_jwk).map_err(|e| {
        tonic::Status::unauthenticated(format!("IDP JWKS key could not be parsed: {e}"))
    })?;
    if verifying_key.alg() != alg {
        // The chassis fixes EC and OKP algs from the curve; it must agree.
        return Err(tonic::Status::unauthenticated("IDP JWKS key does not verify with the accepted alg"));
    }
    id_token.verify(&verifying_key).map_err(|e| {
        warn!(error = %e, "IDP id_token verification failed");
        tonic::Status::unauthenticated("IDP id_token failed verification")
    })?;

    let id_claims = parse_jwt_payload(id_token_str)
        .map_err(|e| tonic::Status::unauthenticated(format!("failed to parse IDP ID token: {e}")))?;

    let expected_issuer = resolve_expected_issuer(expected_issuer, &id_claims)?;
    let token_issuer = id_token.issuer().unwrap_or_default();
    if token_issuer.trim_end_matches('/') != expected_issuer {
        warn!(expected = %expected_issuer, got = %token_issuer, "IDP id_token issuer mismatch");
        return Err(tonic::Status::unauthenticated("IDP id_token issuer mismatch"));
    }

    if !audience_matches(&id_claims, expected_audience) {
        warn!(expected = %expected_audience, "IDP id_token audience mismatch");
        return Err(tonic::Status::unauthenticated("IDP id_token audience mismatch"));
    }

    Ok(id_claims)
}

/// Extract `exp` from a token's payload and compute remaining seconds.
fn expires_in_from_token(token_proto: &oauth_model::types::sys::token::token::Token, now: i64) -> i64 {
    for (k, v) in &token_proto.payload {
        if k == "exp" {
            if let Ok(exp) = v.parse::<i64>() {
                if exp > now {
                    return exp - now;
                }
            }
        }
    }
    0
}

/// A minted token and its remaining lifetime as returned to the browser.
/// A missing token gives an empty string and a lifetime of zero seconds.
fn session_token(token: Option<oauth_model::types::sys::token::token::Token>, now: i64) -> (String, i64) {
    token.map(|t| {
        let expires_in = expires_in_from_token(&t, now);
        (t.base64, expires_in)
    }).unwrap_or_default()
}

/// Copy the company and personal identity fields from kernel into the browser's binding view.
fn binding_view(resp: MintBoundSignInResponse) -> SignInBindingView {
    SignInBindingView {
        tenant_namespace: resp.tenant_namespace,
        company_email: resp.company_email,
        personal_idp_id: resp.personal_idp_id,
        personal_email: resp.personal_email,
        personal_has_account: resp.personal_has_account,
        ..Default::default()
    }
}

/// Check a caller-supplied `callback_url` against a provider's configured
/// redirect allowlist.
///
/// `Authorize` is unauthenticated and its `callback_url` is handed to the IdP
/// as `redirect_uri`, so an unchecked value delivers the authorization code to
/// whatever host the caller names. Matching is exact and case-sensitive:
///
///   - an entry that does not end in `/` matches only a byte-identical URL;
///   - an entry that ends in `/` also matches any URL beginning with it.
///
/// The trailing slash is what ends the prefix on a path boundary, so a bare
/// `starts_with` cannot be walked past the allowlisted origin or path segment.
/// An empty allowlist matches nothing — no provider config means no redirect.
fn callback_url_allowed(allowed_prefixes: &[String], callback_url: &str) -> bool {
    allowed_prefixes.iter().any(|entry| {
        if entry.ends_with('/') {
            callback_url.starts_with(entry.as_str())
        } else {
            callback_url == entry
        }
    })
}

/// The index, in the list now offered, of the provider a sign-in state names.
///
/// A sign-in outlives the list it started from: its tenant may have edited the
/// provider's issuer or client, disabled it or been deleted before the IdP
/// answers. That sign-in fails here, as one to start again, rather than going
/// on with whichever provider now has the index it started at.
fn resolve_provider(config: &Config, keys: &[ProviderKey], key: &ProviderKey) -> Result<i32, tonic::Status> {
    keys.iter()
        .zip(&config.providers)
        .position(|(k, p)| p.enable && k == key)
        .map(|i| i as i32)
        .ok_or_else(|| {
            info!(provider = ?key, "sign-in state names a provider no longer offered");
            tonic::Status::failed_precondition("this sign-in option no longer exists; sign in again")
        })
}

/// Resolve a provider by the index the caller supplied and reject the request
/// unless its allowlist covers `callback_url`.
fn check_callback_url(
    config: &Config,
    provider_index: i32,
    callback_url: &str,
) -> Result<(), tonic::Status> {
    let provider = usize::try_from(provider_index)
        .ok()
        .and_then(|i| config.providers.get(i))
        .ok_or_else(|| {
            tonic::Status::invalid_argument(format!("unknown provider index {provider_index}"))
        })?;

    if !callback_url_allowed(&provider.allowed_redirect_uri_prefixes, callback_url) {
        warn!(
            provider = %provider.name,
            callback_url = %callback_url,
            "callback_url is not in the provider's redirect allowlist"
        );
        return Err(tonic::Status::invalid_argument(
            "callback_url is not permitted for this provider",
        ));
    }

    Ok(())
}

/// The status MintCallbackTokens answers for a failed code exchange, logged.
///
/// A provider refusing the exchange is not an internal error: the gateway maps
/// these to a 4xx and the login page tells the person which of "this provider
/// is not available right now" (FAILED_PRECONDITION) or "sign-in was refused,
/// try again" (UNAUTHENTICATED) applies. The message names the provider and
/// the reason class only; what the provider answered goes to the log.
/// A federated provider's client assertion kernel would not mint, as the
/// token exchange it stops. Kernel refusing it (oauth's delegate does not list
/// the audience in external_audiences, say) is the operator's to fix, as a
/// refused client secret is.
fn assertion_error(provider: &str, e: tonic::Status) -> ExchangeError {
    use tonic::Code;
    let kind = match e.code() {
        Code::Unavailable | Code::DeadlineExceeded | Code::ResourceExhausted => ExchangeErrorKind::Unavailable,
        Code::Internal | Code::Unknown | Code::DataLoss => ExchangeErrorKind::Internal,
        _ => ExchangeErrorKind::Misconfigured,
    };
    ExchangeError {
        kind,
        provider: provider.to_string(),
        reason: "client assertion not minted",
        detail: format!("kernel MintExternalServiceToken: {e}"),
    }
}

fn exchange_status(e: ExchangeError) -> tonic::Status {
    let (provider, reason) = (&e.provider, e.reason);
    match e.kind {
        ExchangeErrorKind::Misconfigured => {
            error!(provider = %provider, reason, error = %e.detail, "token exchange refused: provider misconfigured");
            tonic::Status::failed_precondition(format!(
                "{provider} sign-in is not available: the provider refused this service's client ({reason})"
            ))
        }
        ExchangeErrorKind::Refused => {
            info!(provider = %provider, reason, error = %e.detail, "token exchange refused the code");
            tonic::Status::unauthenticated(format!("{provider} refused the sign-in code ({reason}); sign in again"))
        }
        ExchangeErrorKind::Unavailable => {
            warn!(provider = %provider, reason, error = %e.detail, "token exchange failed: provider unavailable");
            tonic::Status::unavailable(format!("{provider} sign-in is not reachable right now ({reason})"))
        }
        ExchangeErrorKind::Internal => {
            error!(provider = %provider, reason, error = %e.detail, "token exchange failed");
            tonic::Status::internal(format!("{provider} token exchange failed ({reason})"))
        }
    }
}

/// The status a sign-in handler answers for a failed kernel mint RPC, logged.
///
/// Kernel refusing the session (a sign-in no tenant claims is
/// PERMISSION_DENIED) is the caller's to act on, not an internal error: its
/// code and message pass through, and the gateway maps them to a 4xx. Kernel
/// unreachable stays UNAVAILABLE; anything else is INTERNAL.
fn kernel_mint_status(rpc: &str, e: tonic::Status) -> tonic::Status {
    use tonic::Code;
    match e.code() {
        Code::PermissionDenied
        | Code::Unauthenticated
        | Code::FailedPrecondition
        | Code::InvalidArgument
        | Code::NotFound => {
            info!(rpc, code = ?e.code(), error = %e.message(), "kernel refused the session");
            tonic::Status::new(e.code(), e.message())
        }
        Code::Unavailable => {
            warn!(rpc, error = %e, "kernel mint failed: kernel unavailable");
            tonic::Status::unavailable(format!("kernel token mint failed: {}", e.message()))
        }
        _ => {
            warn!(rpc, error = %e, "kernel mint failed");
            tonic::Status::internal(format!("kernel token mint failed: {e}"))
        }
    }
}

/// The OPA claims for an "already authenticated" CLI re-auth, read from the
/// caller's Schematic token.
///
/// Kernel copied the login's claims onto the token (every claim that is not a
/// Schematic payload type, and the origin_-prefixed IdP ones), and clones them
/// through refresh→access→service. All of them are handed back, so OPA sees the
/// same claims as on the fresh login (origin_iss, provider_iss, hd,
/// groups, ...) and resolves the same tenant and namespace. Schematic's own
/// claims (iss, namespace, entitlements, azp, typ, ...) are left out, as
/// kernel's claim copy leaves them out; `sub` is the token's subject. `tid` is
/// one of them since tacplus 2.6.16 (tacplus#284, kernel#32): the tid of the
/// token's own tenant, stamped by kernel, so the token never carries the
/// login's. Kernel keeps the IdP's `tid` (Entra's directory) as `origin_tid`
/// (kernel#79), which is forwarded with the other origin_ claims: on this path
/// `origin_tid` is the directory's claim, and the one a ClaimMatcher names.
fn reauth_claims(token: &token::Token, subject: &str) -> wkt::Struct {
    let mut fields: HashMap<String, wkt::Value> = token
        .claims()
        .iter()
        .filter(|(k, _)| {
            k.starts_with("origin_") || (k.as_str() != "typ" && k.parse::<JwtPayloadType>().is_err())
        })
        .filter_map(|(k, v)| Some((k.clone(), json_to_proto_value(v)?)))
        .collect();
    fields.insert(
        "sub".to_string(),
        wkt::Value {
            kind: Some(wkt::value::Kind::StringValue(subject.to_string())),
        },
    );
    wkt::Struct { fields }
}

/// Build the kernel MintUserToken request for an IdP-brokered login.
///
/// `broker_kind` is set explicitly: kernel refuses the mint unless the request's
/// kind appears in the resolved Delegate's `auth_broker_kinds`, and the
/// `Default` zero value is `AUTH_BROKER_KIND_UNSPECIFIED`, which never matches.
fn idp_mint_request(
    subject: &str,
    claims: wkt::Struct,
    trace_id: &str,
) -> MintUserTokenRequest {
    MintUserTokenRequest {
        subject: subject.to_string(),
        claims: Some(claims),
        broker_kind: AuthBrokerKind::Idp as i32,
        // Propagate trace_id so kernel and opa appear in the trace.
        trace_id: trace_id.to_string(),
        ..Default::default()
    }
}

/// Build the kernel CliTokenBroker CompleteNonce request that hands a CLI
/// session's identity to kernel. `trace_id` is set on the stream message and on
/// the CompleteNonce inside it, so kernel's half of the CLI login appears in the
/// caller's trace.
fn complete_nonce_request(
    nonce: &str,
    subject: &str,
    claims: wkt::Struct,
    trace_id: &str,
) -> CliTokenBrokerRequest {
    CliTokenBrokerRequest {
        msg: Some(cli_token_broker_request::Msg::CompleteNonce(
            CliTokenBrokerCompleteNonce {
                nonce: nonce.to_string(),
                subject: subject.to_string(),
                claims: Some(claims),
                trace_id: trace_id.to_string(),
                ..Default::default()
            },
        )),
        trace_id: trace_id.to_string(),
        ..Default::default()
    }
}

/// How far an IdP's `auth_time` may run behind the state of a fresh leg: the
/// clocks of oauth and the IdP may differ by this much.
const AUTH_TIME_SKEW_SECS: i64 = 60;

/// The claims oauth stamps for kernel's binding step and the company sign-in.
/// They are removed from what an IdP sent before oauth sets any of them, so an
/// id_token cannot set one.
const SIGNIN_LEG_CLAIM: &str = "signin_leg";
const SIGNIN_TRANSACTION_CLAIM: &str = "signin_transaction_id";
const SIGNIN_TENANT_CLAIM: &str = "signin_tenant";

/// A transaction id as sent, checked: empty is none; otherwise 32 to 128
/// URL-safe characters (letters, digits, `-`, `_`, `.`, `~`).
fn transaction_id(id: &str) -> Result<Option<String>, tonic::Status> {
    if id.is_empty() {
        return Ok(None);
    }
    let url_safe = id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'));
    if !(32..=128).contains(&id.len()) || !url_safe {
        return Err(tonic::Status::invalid_argument(
            "transaction_id must be 32 to 128 URL-safe characters",
        ));
    }
    Ok(Some(id.to_string()))
}

/// The leg an Authorize starts, checked against the provider it names.
///
/// A personal leg (binding, link) is a fresh sign-in at a fleet-wide provider,
/// the one a personal account signs in at: it needs a transaction_id, takes no
/// caller nonce (oauth draws the leg's own) and no CLI session_id.
fn authorize_leg(req: &AuthorizeRequest, owner: &ProviderOwner) -> Result<Leg, tonic::Status> {
    let kind = SignInLeg::try_from(req.leg)
        .map_err(|_| tonic::Status::invalid_argument(format!("unknown sign-in leg {}", req.leg)))?;
    let transaction_id = transaction_id(&req.transaction_id)?;
    if kind == SignInLeg::Unspecified {
        return Ok(Leg { transaction_id, ..Default::default() });
    }
    if *owner != ProviderOwner::Fleet {
        return Err(tonic::Status::invalid_argument("a personal sign-in leg is made at a personal account's provider"));
    }
    if transaction_id.is_none() {
        return Err(tonic::Status::invalid_argument("a personal sign-in leg needs a transaction_id"));
    }
    if !req.nonce.is_empty() {
        return Err(tonic::Status::invalid_argument("a personal sign-in leg takes no nonce: oauth draws its own"));
    }
    if !req.session_id.is_empty() {
        return Err(tonic::Status::invalid_argument("a personal sign-in leg takes no session_id"));
    }
    Ok(Leg { nonce: Some(generate_nonce()), transaction_id, kind: kind as i32 })
}

/// Read the numeric `auth_time` claim as whole Unix seconds when present.
fn auth_time(claims: &HashMap<String, serde_json::Value>) -> Option<i64> {
    claims.get("auth_time").and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}

/// Check what a state's leg asks of the verified id_token: the nonce oauth
/// drew for the leg, and for a personal leg an `auth_time` no older than the
/// state (less the clock skew), so a proof made before this leg began, a
/// session the IdP kept, is never taken for a fresh one.
fn check_leg(
    leg: &Leg,
    state_created_at: i64,
    claims: &HashMap<String, serde_json::Value>,
) -> Result<(), tonic::Status> {
    if let Some(nonce) = &leg.nonce {
        if claims.get("nonce").and_then(|v| v.as_str()) != Some(nonce.as_str()) {
            warn!("IDP id_token does not carry the nonce of its sign-in leg");
            return Err(tonic::Status::unauthenticated("IDP id_token nonce does not match this sign-in; sign in again"));
        }
    }
    if leg.kind != SignInLeg::Unspecified as i32 {
        match auth_time(claims) {
            Some(t) if t >= state_created_at - AUTH_TIME_SKEW_SECS => {}
            _ => {
                info!(auth_time = ?claims.get("auth_time"), state_created_at, "personal leg without a fresh auth_time");
                return Err(tonic::Status::unauthenticated(
                    "this step needs a fresh sign-in at the provider; sign in again",
                ));
            }
        }
    }
    Ok(())
}

/// The subject a tenant's authorized IdP proves, checked against what the
/// tenant authorized.
///
/// A multi-tenant IdP's proof must come from exactly the IdP tenant the
/// tenant authorized: the id_token's `tid` (Entra), or without one its `hd`
/// (Google Workspace), compared case-insensitively. The subject is the
/// tenant's `subject_claim`, which must be a string that is not
/// address-shaped: an IdP may reassign an address.
fn signin_idp_subject(idp: &OidcIdp, claims: &HashMap<String, serde_json::Value>) -> Result<String, tonic::Status> {
    if idp.multi_tenant {
        let org = claims.get("tid").or_else(|| claims.get("hd")).and_then(|v| v.as_str()).unwrap_or("");
        if !org.eq_ignore_ascii_case(&idp.idp_tenant) {
            warn!(issuer = %idp.issuer, idp_tenant = %idp.idp_tenant, got = %org, "proof from another IdP tenant than the one authorized");
            return Err(tonic::Status::permission_denied(
                "this account is not from the organization this sign-in is for",
            ));
        }
    }
    claims
        .get(&idp.subject_claim)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && !s.contains('@'))
        .map(str::to_string)
        .ok_or_else(|| {
            warn!(subject_claim = %idp.subject_claim, "IDP id_token has no usable subject claim");
            tonic::Status::unauthenticated("IDP id_token carries no usable subject")
        })
}

/// Stamp the leg and the tenant of a company sign-in onto the mint's claims,
/// for kernel's binding step: `signin_leg` ("binding" or "link"),
/// `signin_transaction_id`, and `signin_tenant` for a sign-in through a
/// tenant's authorized IdP. Whatever the IdP sent under those names is
/// removed first.
fn add_signin_claims(claims: &mut wkt::Struct, leg: &Leg, tenant: Option<&str>) {
    let string_value = |s: &str| wkt::Value {
        kind: Some(wkt::value::Kind::StringValue(s.to_string())),
    };
    for k in [SIGNIN_LEG_CLAIM, SIGNIN_TRANSACTION_CLAIM, SIGNIN_TENANT_CLAIM] {
        claims.fields.remove(k);
    }
    let leg_name = match SignInLeg::try_from(leg.kind) {
        Ok(SignInLeg::Binding) => Some("binding"),
        Ok(SignInLeg::Link) => Some("link"),
        _ => None,
    };
    if let Some(name) = leg_name {
        claims.fields.insert(SIGNIN_LEG_CLAIM.to_string(), string_value(name));
    }
    if let Some(id) = &leg.transaction_id {
        claims.fields.insert(SIGNIN_TRANSACTION_CLAIM.to_string(), string_value(id));
    }
    if let Some(tenant) = tenant {
        claims.fields.insert(SIGNIN_TENANT_CLAIM.to_string(), string_value(tenant));
    }
}

/// The index of the tenant sign-in IdP a typed domain is registered to, if
/// any: the most specific registered domain that serves it (`domain_serves`).
/// Two tenants serving it equally specifically is a conflict no tenant wins:
/// it is logged and the domain answers as not registered.
fn signin_domain_provider(state: &AuthState, typed: &str, now: i64) -> Option<i32> {
    let mut best: Option<(usize, usize)> = None; // (specificity, index)
    let mut tied = false;
    for (i, (key, p)) in state.keys.iter().zip(&state.config.providers).enumerate() {
        let ProviderOwner::TenantIdp(tenant) = &key.owner else { continue };
        let Some(signin) = state.signin.get(tenant).filter(|_| p.enable) else { continue };
        let specificity = signin
            .domains
            .iter()
            .filter(|d| domain_serves(d, typed, now, signin.dns_lapse_grace_seconds))
            .map(|d| d.name.trim_end_matches('.').len())
            .max();
        let Some(specificity) = specificity else { continue };
        match best {
            Some((b, _)) if b > specificity => {}
            Some((b, _)) if b == specificity => tied = true,
            _ => {
                best = Some((specificity, i));
                tied = false;
            }
        }
    }
    if tied {
        warn!(domain = %typed, "more than one tenant registered this domain; it answers as not registered");
        return None;
    }
    best.map(|(_, i)| i as i32)
}

/// The provider at `provider_index` if ListProviders lists it. A tenant's
/// sign-in IdP is never listed, and Authorize answers its index as it does an
/// unknown one, so it cannot be probed for.
fn listed_provider(state: &AuthState, provider_index: i32) -> Result<&ProviderKey, tonic::Status> {
    usize::try_from(provider_index)
        .ok()
        .and_then(|i| state.keys.get(i))
        .filter(|k| !matches!(k.owner, ProviderOwner::TenantIdp(_)))
        .ok_or_else(|| tonic::Status::invalid_argument(format!("unknown provider index {provider_index}")))
}

/// The sign-in options ListProviders answers: every enabled provider but the
/// tenants' sign-in IdPs, with the index Authorize takes.
fn provider_infos(providers: &[ProviderConfig], keys: &[ProviderKey]) -> Vec<ProviderInfo> {
    providers
        .iter()
        .zip(keys)
        .enumerate()
        .filter(|(_, (p, k))| p.enable && !matches!(k.owner, ProviderOwner::TenantIdp(_)))
        .map(|(i, (p, _))| (i, p))
        .map(|(i, p)| ProviderInfo {
            name: p.name.clone(),
            domains: p.domains.clone(),
            provider_index: i as i32,
            ..Default::default()
        })
        .collect()
}

#[tonic::async_trait]
impl AuthHandler for AuthImpl {
    async fn list_providers(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
    ) -> Result<ListProvidersResponse, tonic::Status> {
        let guard = self.flow.state.read().await;
        let state = match guard.as_ref() {
            Some(s) => s,
            None => {
                return Ok(ListProvidersResponse {
                    providers: vec![],
                    ..Default::default()
                })
            }
        };

        Ok(ListProvidersResponse {
            providers: provider_infos(&state.config.providers, &state.keys),
            ..Default::default()
        })
    }

    async fn authorize(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: AuthorizeRequest,
    ) -> Result<AuthorizeResponse, tonic::Status> {
        let guard = self.require_state().await?;
        let state = guard.as_ref().unwrap();

        // Before anything is encoded or sent: the caller-supplied callback_url
        // becomes the IdP redirect_uri, so it must be one the operator
        // allowlisted for this provider.
        let provider = listed_provider(state, req.provider_index)?;
        check_callback_url(&state.config, req.provider_index, &req.callback_url)?;
        let leg = authorize_leg(&req, &provider.owner)?;
        let fresh = leg.kind != SignInLeg::Unspecified as i32;
        let nonce = leg.nonce.clone().unwrap_or_else(|| req.nonce.clone());

        let code_verifier = generate_code_verifier();
        let session_id = if req.session_id.is_empty() {
            None
        } else {
            Some(req.session_id.as_str())
        };
        let encoded_state =
            state
                .state_codec
                .encode_leg(provider, &req.callback_url, &code_verifier, session_id, leg);

        let redirect_url = state
            .oidc_client
            .build_authorize_url(
                req.provider_index,
                &encoded_state,
                &code_verifier,
                &req.callback_url,
                &nonce,
                &req.login_hint,
                fresh,
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("failed to build authorize URL: {e}")))?;

        Ok(AuthorizeResponse {
            redirect_url,
            ..Default::default()
        })
    }

    async fn classify_sign_in_email(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: ClassifySignInEmailRequest,
    ) -> Result<ClassifySignInEmailResponse, tonic::Status> {
        if !self.sign_in_email_limiter.allow(&req.email, Instant::now()) {
            return Err(tonic::Status::resource_exhausted(
                "too many sign-in lookups for this address, try again in a minute",
            ));
        }
        if !self.sign_in_global_limiter.allow(Instant::now()) {
            return Err(tonic::Status::resource_exhausted("too many sign-in lookups, try again shortly"));
        }
        let guard = self.flow.state.read().await;
        // The fleet-wide providers only: the guess is made from any address
        // anyone types, and a tenant's own client (its Google, say) is that
        // tenant's sign-in option, not the route for every address at that IdP.
        let providers = guard.as_ref().map_or(&[][..], |s| &s.config.providers[..s.fleet_providers]);
        Ok(crate::signin_email::classify(self.dns_resolver.as_ref(), self.issuer_finder.as_ref(), providers, &req.email).await)
    }

    async fn authorize_sign_in_domain(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: AuthorizeSignInDomainRequest,
    ) -> Result<AuthorizeSignInDomainResponse, tonic::Status> {
        let domain = req.domain.trim_end_matches('.').to_ascii_lowercase();
        if !self.sign_in_domain_limiter.allow(&domain, Instant::now()) {
            return Err(tonic::Status::resource_exhausted(
                "too many sign-in lookups for this domain, try again in a minute",
            ));
        }
        if !self.sign_in_domain_global_limiter.allow(Instant::now()) {
            return Err(tonic::Status::resource_exhausted("too many sign-in lookups, try again shortly"));
        }
        let guard = self.require_state().await?;
        let state = guard.as_ref().unwrap();
        // Checked before the lookup, against the allowlist every tenant IdP
        // shares, so a refused callback_url says nothing about the domain.
        if !callback_url_allowed(&state.config.tenant_redirect_uri_prefixes, &req.callback_url) {
            warn!(callback_url = %req.callback_url, "callback_url is not in the tenant redirect allowlist");
            return Err(tonic::Status::invalid_argument("callback_url is not permitted"));
        }
        let transaction_id = transaction_id(&req.transaction_id)?;

        let Some(provider_index) = signin_domain_provider(state, &domain, unix_now()) else {
            return Ok(AuthorizeSignInDomainResponse {
                result: SignInDomainResult::NotRegistered as i32,
                ..Default::default()
            });
        };
        check_callback_url(&state.config, provider_index, &req.callback_url)?;
        let provider = &state.keys[provider_index as usize];

        // The company leg: PKCE and a nonce of its own, as every leg.
        let nonce = generate_nonce();
        let code_verifier = generate_code_verifier();
        let leg = Leg { nonce: Some(nonce.clone()), transaction_id, ..Default::default() };
        let encoded_state = state.state_codec.encode_leg(provider, &req.callback_url, &code_verifier, None, leg);
        let redirect_url = state
            .oidc_client
            .build_authorize_url(provider_index, &encoded_state, &code_verifier, &req.callback_url, &nonce, "", false)
            .await
            .map_err(|e| tonic::Status::internal(format!("failed to build authorize URL: {e}")))?;

        Ok(AuthorizeSignInDomainResponse {
            result: SignInDomainResult::Continue as i32,
            redirect_url,
            ..Default::default()
        })
    }

    async fn mint_callback_tokens(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: CallbackRequest,
    ) -> Result<CallbackResponse, tonic::Status> {
        let guard = self.require_state().await?;
        let state = guard.as_ref().unwrap();

        // 1. Decrypt the state to recover nonce data.
        let payload = state
            .state_codec
            .decode(&req.state)
            .map_err(|e| tonic::Status::unauthenticated(format!("invalid or expired state: {e}")))?;
        let provider_index = resolve_provider(&state.config, &state.keys, &payload.provider)?;

        // 2. Re-check the callback_url the state carries. The state is
        // encrypted, so this cannot have been forged, but the redirect_uri sent
        // to the token endpoint gets its own check rather than trusting the
        // decode.
        check_callback_url(&state.config, provider_index, &payload.callback_url)?;

        // 3. Exchange authorization code for IDP tokens. A federated provider
        // authenticates with a client assertion kernel mints for this exchange.
        let client_assertion = match state.oidc_client.client_assertion_audience(provider_index) {
            Some(audience) => Some(
                self.kernel
                    .mint_client_assertion(&audience, &req.trace_id)
                    .await
                    .map_err(|e| exchange_status(assertion_error(&state.config.providers[provider_index as usize].name, e)))?,
            ),
            None => None,
        };
        let token_resp = state
            .oidc_client
            .exchange_code(
                provider_index,
                &req.code,
                &payload.code_verifier,
                &payload.callback_url,
                client_assertion.as_deref(),
            )
            .await
            .map_err(exchange_status)?;

        let id_token_str = token_resp
            .id_token
            .as_deref()
            .ok_or_else(|| tonic::Status::internal("IDP returned no id_token"))?;

        // 4. Verify the IDP id_token: signature against the IDP's JWKS, plus
        // exp/nbf, and bind it to the provider whose code we just exchanged.
        let jwks = state
            .oidc_client
            .fetch_jwks(provider_index)
            .await
            .map_err(|e| tonic::Status::internal(format!("failed to fetch IDP JWKS: {e}")))?;
        let signing_algs = state
            .oidc_client
            .id_token_signing_algs(provider_index)
            .await
            .map_err(|e| tonic::Status::internal(format!("provider lookup failed: {e}")))?;
        let (expected_issuer, expected_audience) = state
            .oidc_client
            .expected_claims(provider_index)
            .map_err(|e| tonic::Status::internal(format!("provider lookup failed: {e}")))?;

        // 5. Claims come from the verified token only — a rejection here never
        // reaches MintUserToken.
        let mut id_claims =
            verify_id_token(id_token_str, &jwks, &signing_algs, &expected_issuer, &expected_audience)?;
        let provider = &state.config.providers[provider_index as usize];
        drop_unverified_email(&mut id_claims, &provider.email_verified_claim, &provider.issuer_template);
        check_leg(&payload.leg, payload.created_at, &id_claims)?;

        // The principal is the raw IDP `sub`, as-is — never the email, which is
        // reassignable and would make an email change into cross-user row
        // inheritance under the store model. No issuer prefix: one human must be
        // one principal. With no usable `sub` there is no identity to mint for.
        // A tenant's authorized IdP names its own subject claim, and its proof
        // must come from the IdP tenant it authorized.
        let signin_tenant = match &state.keys[provider_index as usize].owner {
            ProviderOwner::TenantIdp(tenant) => Some(tenant.as_str()),
            _ => None,
        };
        let subject = match signin_tenant {
            Some(tenant) => {
                let idp = state
                    .signin
                    .get(tenant)
                    .and_then(|s| s.idp.as_ref())
                    .ok_or_else(|| tonic::Status::failed_precondition("this sign-in option no longer exists; sign in again"))?;
                signin_idp_subject(idp, &id_claims)?
            }
            None => id_claims
                .get("sub")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    tonic::Status::unauthenticated("IDP id_token carries no usable sub claim")
                })?
                .to_string(),
        };

        // 6. Build claims struct from IDP token.
        let mut claims = build_claims_struct(&id_claims).unwrap_or_else(|| wkt::Struct {
            fields: HashMap::new(),
        });
        // Set azp (authorized party) — tokens minted via OAuth flow carry azp=oauth
        claims.fields.insert(
            "azp".to_string(),
            wkt::Value {
                kind: Some(wkt::value::Kind::StringValue(
                    "oauth".to_string(),
                )),
            },
        );
        // Set sub — OPA trusted_caller check requires input.claims.sub.
        // build_claims_struct renames "sub" → "origin_sub" to avoid collisions,
        // so we re-inject the resolved subject (the IDP sub) as "sub".
        claims.fields.insert(
            "sub".to_string(),
            wkt::Value {
                kind: Some(wkt::value::Kind::StringValue(
                    subject.clone(),
                )),
            },
        );

        // A form_post IDP's first-authorization name, carried in the state.
        add_first_authorization_name(&mut claims, &payload);
        add_provider_issuer(&mut claims, provider);
        add_email_domain(&mut claims, &provider.email_verified_claim);
        add_signin_claims(&mut claims, &payload.leg, signin_tenant);

        // 7. Call kernel MintUserToken to get signed tokens.
        let mint_resp = self.kernel
            .mint_user_token(&idp_mint_request(&subject, claims.clone(), &req.trace_id))
            .await
            .map_err(|e| kernel_mint_status("MintUserToken", e))?;

        let now = unix_now();
        let (refresh_token, refresh_expires_in) = session_token(mint_resp.refresh_token, now);
        let (access_token, access_expires_in) = session_token(mint_resp.access_token, now);
        let binding_leg = match SignInLeg::try_from(payload.leg.kind) {
            Ok(SignInLeg::Unspecified) if signin_tenant.is_some() => Some(ReceiptLeg::Company),
            Ok(SignInLeg::Binding) => Some(ReceiptLeg::Personal),
            _ => None,
        }.zip(payload.leg.transaction_id.as_ref());
        if let Some((leg, id)) = binding_leg {
            // IdentityServiceImpl returns OK with no tokens when mintCompanySignIn opens a
            // binding or recordPersonalBindingLeg advances it (kernel 61e8312).
            if refresh_token.is_empty() && access_token.is_empty() {
                let view = self.kernel.mint_bound_sign_in(&MintBoundSignInRequest {
                    transaction_id: id.clone(),
                    trace_id: req.trace_id.clone(),
                    ..Default::default()
                }).await.map_err(|e| kernel_mint_status("MintBoundSignIn", e))?;
                let receipt = state.state_codec.seal_receipt(&BindingReceipt {
                    leg,
                    transaction_id: id.clone(),
                    issued_at: now,
                    auth_time: auth_time(&id_claims),
                    callback_url: payload.callback_url.clone(),
                });
                info!(?leg, trace_id = %req.trace_id, "kernel accepted sign-in binding leg");
                return Ok(CallbackResponse {
                    binding_pending: true,
                    binding_receipt: receipt,
                    binding: Some(binding_view(view)),
                    transaction_id: id.clone(),
                    callback_url: payload.callback_url,
                    ..Default::default()
                });
            }
        }

        // If this was a CLI-originated flow, complete the nonce via the
        // kernel CliTokenBroker. Kernel matches the nonce, mints the token,
        // and delivers it to the oauth instance holding the CLI stream.
        if let Some(session_id) = payload.session_id.as_ref().filter(|_| binding_leg.is_none()) {
            self.kernel.broker_send(&complete_nonce_request(session_id, &subject, claims, &req.trace_id)).await.map_err(|e| {
                warn!(session_id = %session_id, error = %e, "failed to complete CLI nonce via broker");
                tonic::Status::internal(format!("failed to complete CLI nonce: {e}"))
            })?;

            info!(sub = %subject, session_id = %session_id, "CLI nonce completed via broker");
        }

        info!(sub = %subject, "OAuth callback completed (delegated to kernel)");

        Ok(CallbackResponse {
            refresh_token,
            access_token,
            callback_url: payload.callback_url,
            access_token_expires_in: access_expires_in,
            refresh_token_expires_in: refresh_expires_in,
            transaction_id: payload.leg.transaction_id.unwrap_or_default(),
            ..Default::default()
        })
    }

    /// Open the company receipt and any personal receipt. Each must be unexpired
    /// and match the requested transaction and its expected leg.
    /// The personal receipt must be issued at or after the company receipt.
    /// Its `auth_time` must be at least the company opening time minus `AUTH_TIME_SKEW_SECS`.
    /// Confirmation requires a personal receipt or `skip_personal`.
    /// Forward the request's `trace_id` to kernel. Only kernel supplies the identities.
    async fn mint_bound_sign_in(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: BoundSignInRequest,
    ) -> Result<BoundSignInResponse, tonic::Status> {
        let guard = self.require_state().await?;
        let state = guard.as_ref().unwrap();
        let id = transaction_id(&req.transaction_id)?
            .ok_or_else(|| tonic::Status::invalid_argument("a sign-in binding needs a transaction_id"))?;
        let open_leg = |sealed: &str, leg| {
            let receipt = state.state_codec.open_receipt(sealed).map_err(|_| {
                tonic::Status::unauthenticated("this sign-in has expired or is not this browser's; sign in again")
            })?;
            if receipt.leg != leg || receipt.transaction_id != id {
                return Err(tonic::Status::permission_denied("receipt does not belong to this sign-in leg"));
            }
            Ok(receipt)
        };
        let company = open_leg(&req.company_receipt, ReceiptLeg::Company)?;
        if !req.personal_receipt.is_empty() {
            let personal = open_leg(&req.personal_receipt, ReceiptLeg::Personal)?;
            if personal.issued_at < company.issued_at
                || !personal.auth_time.is_some_and(|t| t >= company.issued_at - AUTH_TIME_SKEW_SECS)
            {
                return Err(tonic::Status::permission_denied("this binding needs a fresh personal sign-in"));
            }
        } else if req.confirm && !req.skip_personal {
            return Err(tonic::Status::failed_precondition("sign in with your personal account first, or choose to skip it"));
        }

        let mut resp = self.kernel.mint_bound_sign_in(&MintBoundSignInRequest {
            transaction_id: id,
            confirm: req.confirm,
            skip_personal: req.skip_personal,
            trace_id: req.trace_id,
            ..Default::default()
        }).await.map_err(|e| kernel_mint_status("MintBoundSignIn", e))?;
        let mut session = BoundSignInResponse {
            callback_url: company.callback_url,
            ..Default::default()
        };
        if req.confirm {
            let tokens = resp.tokens.take().unwrap_or_default();
            let now = unix_now();
            (session.refresh_token, session.refresh_token_expires_in) = session_token(tokens.refresh_token, now);
            (session.access_token, session.access_token_expires_in) = session_token(tokens.access_token, now);
            if session.refresh_token.is_empty() || session.access_token.is_empty() {
                return Err(tonic::Status::internal("kernel bound the sign-in but minted no session"));
            }
            session.signed_in = true;
        }
        session.binding = Some(binding_view(resp));
        Ok(session)
    }

    async fn broker_form_post_callback(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: FormPostCallbackRequest,
    ) -> Result<FormPostCallbackResponse, tonic::Status> {
        let guard = self.require_state().await?;
        let state = guard.as_ref().unwrap();
        Ok(FormPostCallbackResponse {
            redirect_url: form_post_redirect(&state.state_codec, &state.config, &state.keys, &req),
            ..Default::default()
        })
    }

    async fn revoke_session(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        req: LogoutRequest,
    ) -> Result<LogoutResponse, tonic::Status> {
        let mut redirect_url = String::new();

        let guard = self.flow.state.read().await;
        if let Some(state) = guard.as_ref() {
            if !req.post_logout_redirect_url.is_empty() {
                for i in 0..state.config.providers.len() {
                    let endpoint = state.oidc_client.end_session_endpoint(i as i32).await;
                    if !endpoint.is_empty() {
                        redirect_url = logout_redirect(&endpoint, &req.post_logout_redirect_url, &req.id_token_hint);
                        break;
                    }
                }
            }
        }

        Ok(LogoutResponse {
            redirect_url,
            ..Default::default()
        })
    }

    async fn broker_cli_auth(
        &self,
        caller: Option<&servicemanager::auth::Caller>,
        req: CompleteCliAuthRequest,
    ) -> Result<CompleteCliAuthResponse, tonic::Status> {
        let caller = caller.ok_or_else(|| {
            tonic::Status::unauthenticated("BrokerCliAuth requires authentication")
        })?;
        let token = caller.token();
        // Same rule as the callback path: no usable subject means no identity to
        // broker, not a shared "unknown" principal.
        let subject = token
            .subject()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                tonic::Status::unauthenticated("caller token carries no usable subject")
            })?
            .to_string();

        let claims = reauth_claims(token, &subject);

        check_pending_session(&self.pending, &req.session_id).await?;

        self.kernel.broker_send(&complete_nonce_request(&req.session_id, &subject, claims, &req.trace_id)).await?;

        info!(sub = %subject, session_id = %req.session_id, "CLI auth completed via broker (already authenticated)");

        Ok(CompleteCliAuthResponse {
            success: true,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod idp_token_verification_tests {
    use super::*;
    use base64::Engine;
    use serde_json::json;

    pub(super) const TEST_KID: &str = "oauth-test-key";
    const TEST_ISSUER: &str = "https://idp.example.com/realms/schematic";
    const TEST_AUDIENCE: &str = "schematic";

    /// Fixture P-256 keypair, generated once per run (oauth#26). Test-only,
    /// never used outside these tests — it stands in for the IdP's signing key
    /// so the crypto path runs for real instead of being mocked out.
    fn test_key() -> &'static key::keys::ImmutableKey {
        static KEY: std::sync::OnceLock<key::keys::ImmutableKey> = std::sync::OnceLock::new();
        KEY.get_or_init(|| key::keys::generate_ec_p256_key().unwrap())
    }

    pub(super) fn test_public_pem() -> String {
        crate::test_keys::public_pem(test_key())
    }

    pub(super) fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    pub(super) fn b64_pem(pem: &str) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pem.as_bytes())
    }

    pub(super) fn signing_key() -> key::keys::ImmutableKey {
        let pem = crate::test_keys::private_pem(test_key());
        key::keys::ImmutableKey::from_pem(TEST_KID.to_string(), &b64_pem(pem)).unwrap()
    }

    /// The JWKS the "IdP" publishes — the fixture key's public half, converted
    /// through the same chassis path a real IdP's key travels.
    pub(super) fn test_jwks() -> Vec<crate::oidc::JwkEntry> {
        let public =
            key::keys::ImmutablePublicKey::from_pem(TEST_KID.to_string(), &b64_pem(&test_public_pem()))
                .unwrap();
        let key_jwk = jwk::jwk::key_to_jwk(&public).unwrap();
        vec![serde_json::from_value(serde_json::to_value(&key_jwk).unwrap()).unwrap()]
    }

    /// Mint an id_token signed by the fixture key, as the IdP would.
    fn signed_id_token(iss: &str, aud: &str, exp: i64, nbf: Option<i64>) -> String {
        let mut t = token::Token::new();
        t.set_issuer(iss).unwrap();
        t.set_audience(aud).unwrap();
        t.set_subject("subject-opaque-id").unwrap();
        t.set_expiration(exp).unwrap();
        // A real IdP id_token carries no namespace claim, and `verify_id_token`
        // never looks at one. The chassis signer is the only signer available
        // to this fixture and refuses to mint without it, so it is set purely
        // to get a signed token out of `sign()`.
        t.set_namespace("/").unwrap();
        t.set_custom_field("email", json!("user@example.com")).unwrap();
        if let Some(nbf) = nbf {
            t.set_custom_field("nbf", json!(nbf)).unwrap();
        }
        t.sign(&signing_key()).unwrap();
        t.base64().unwrap().to_string()
    }

    fn verify(token: &str) -> Result<HashMap<String, serde_json::Value>, tonic::Status> {
        verify_id_token(token, &test_jwks(), &[], TEST_ISSUER, TEST_AUDIENCE)
    }

    /// The real login path must still work: a correctly-signed token from the
    /// configured issuer, for the configured client_id, verifies and yields its
    /// claims.
    #[test]
    fn correctly_signed_matching_token_is_accepted() {
        let tok = signed_id_token(TEST_ISSUER, TEST_AUDIENCE, now() + 3600, None);
        let claims = verify(&tok).expect("a genuine id_token must be accepted");
        assert_eq!(claims["email"], json!("user@example.com"));
        assert_eq!(claims["sub"], json!("subject-opaque-id"));

        // A trailing slash on the configured issuer is normalized, not a reject.
        let with_slash = signed_id_token(
            &format!("{TEST_ISSUER}/"),
            TEST_AUDIENCE,
            now() + 3600,
            None,
        );
        assert!(verify(&with_slash).is_ok());
    }

    /// A token whose payload was altered after signing must fail. This is the
    /// case the old code could not detect at all: the JWKS key was located by
    /// kid and dropped, and claims came from a bare base64 decode.
    #[test]
    fn tampered_payload_is_rejected() {
        let tok = signed_id_token(TEST_ISSUER, TEST_AUDIENCE, now() + 3600, None);
        let parts: Vec<&str> = tok.split('.').collect();

        let mut claims = parse_jwt_payload(&tok).unwrap();
        claims.insert("email".to_string(), json!("attacker@evil.example"));
        let forged_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        let forged = format!("{}.{}.{}", parts[0], forged_payload, parts[2]);

        let err = verify(&forged).expect_err("altered claims must not verify");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }

    /// An unsigned token (alg=none style: valid structure, empty signature) must
    /// be rejected, not read for its claims.
    #[test]
    fn unsigned_and_malformed_tokens_are_rejected() {
        let tok = signed_id_token(TEST_ISSUER, TEST_AUDIENCE, now() + 3600, None);
        let parts: Vec<&str> = tok.split('.').collect();

        let unsigned = format!("{}.{}.", parts[0], parts[1]);
        assert_eq!(
            verify(&unsigned).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );

        // Not a JWT at all.
        assert_eq!(
            verify("not-a-jwt").unwrap_err().code(),
            tonic::Code::Unauthenticated
        );

        // Signed by a key the JWKS does not contain — no kid match means we
        // cannot verify, and "cannot verify" is not "accept".
        let other_key = key::keys::generate_ec_p256_key().unwrap();
        let mut t = token::Token::new();
        t.set_issuer(TEST_ISSUER).unwrap();
        t.set_audience(TEST_AUDIENCE).unwrap();
        t.set_expiration(now() + 3600).unwrap();
        t.set_namespace("/").unwrap();
        t.sign(&other_key).unwrap();
        let foreign = t.base64().unwrap().to_string();
        assert_eq!(
            verify(&foreign).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }

    /// A perfectly-signed token from a DIFFERENT issuer must not be accepted for
    /// this provider. Nothing else in the callback flow binds the token to the
    /// provider whose code was exchanged.
    #[test]
    fn wrong_issuer_is_rejected() {
        let tok = signed_id_token(
            "https://other-idp.example.com/realms/schematic",
            TEST_AUDIENCE,
            now() + 3600,
            None,
        );
        let err = verify(&tok).expect_err("issuer mismatch must reject");
        assert!(
            err.message().contains("issuer mismatch"),
            "unexpected error: {}",
            err.message()
        );
    }

    /// Likewise for a token minted for a different client_id.
    #[test]
    fn wrong_audience_is_rejected() {
        let tok = signed_id_token(TEST_ISSUER, "some-other-client", now() + 3600, None);
        let err = verify(&tok).expect_err("audience mismatch must reject");
        assert!(
            err.message().contains("audience mismatch"),
            "unexpected error: {}",
            err.message()
        );
    }

    /// Expiry and not-before are enforced (the chassis allows 60s of clock skew,
    /// so these are well outside it).
    #[test]
    fn expired_and_not_yet_valid_tokens_are_rejected() {
        let expired = signed_id_token(TEST_ISSUER, TEST_AUDIENCE, now() - 3600, None);
        assert_eq!(
            verify(&expired).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );

        let not_yet = signed_id_token(
            TEST_ISSUER,
            TEST_AUDIENCE,
            now() + 7200,
            Some(now() + 3600),
        );
        assert_eq!(
            verify(&not_yet).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }

    /// The audience check must accept BOTH JWT shapes and reject everything
    /// else, including a missing claim.
    ///
    /// This binding is what stops a validly-signed token from one configured
    /// IdP being accepted for another provider_index. Before this work the
    /// callback verified nothing at all: the JWKS key was located by kid and
    /// then dropped on the floor (`let _matching_key`), and the subject handed
    /// to kernel's MintUserToken came from a bare base64 decode.
    #[test]
    fn audience_must_match_and_handles_both_jwt_shapes() {
        let string_aud: HashMap<String, serde_json::Value> =
            serde_json::from_value(json!({"aud": "schematic"})).unwrap();
        assert!(audience_matches(&string_aud, "schematic"));
        assert!(!audience_matches(&string_aud, "other-client"));

        // The spec allows an array; the typed payload models aud as a single
        // string, so an array must not silently fail open.
        let array_aud: HashMap<String, serde_json::Value> =
            serde_json::from_value(json!({"aud": ["other", "schematic"]})).unwrap();
        assert!(audience_matches(&array_aud, "schematic"));
        assert!(!audience_matches(&array_aud, "not-present"));

        // Absent or wrongly-typed audience is a rejection, never a pass.
        let no_aud: HashMap<String, serde_json::Value> =
            serde_json::from_value(json!({"sub": "someone"})).unwrap();
        assert!(!audience_matches(&no_aud, "schematic"));
        let numeric_aud: HashMap<String, serde_json::Value> =
            serde_json::from_value(json!({"aud": 42})).unwrap();
        assert!(!audience_matches(&numeric_aud, "schematic"));
    }

    /// A JWKS entry must round-trip back into a JWK the chassis can parse.
    ///
    /// JwkEntry lifts kid/kty/alg into typed fields and flattens the rest, so
    /// the object has to be reassembled before verification. If this drops a
    /// field the key fails to parse and the callback fails CLOSED — but it
    /// would fail closed for every login, so it is worth pinning.
    #[test]
    fn jwks_entry_round_trips_into_a_parsable_jwk() {
        let entry: crate::oidc::JwkEntry = serde_json::from_value(json!({
            "kid": "test-key-1",
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "n": "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM",
            "e": "AQAB"
        }))
        .unwrap();

        let value = entry.to_json_value();
        assert_eq!(value["kid"], "test-key-1");
        assert_eq!(value["kty"], "RSA");
        assert_eq!(value["alg"], "RS256");
        // The flattened remainder must survive too — without n/e there is no key.
        assert_eq!(value["e"], "AQAB");
        assert!(value["n"].as_str().is_some());
    }
}

#[cfg(test)]
mod live_idp_verification {
    use super::*;

    /// Runs a REAL id_token and the REAL JWKS from a live IdP through
    /// `verify_id_token` — the same function the callback calls — and proves a
    /// tampered copy is rejected.
    ///
    /// The fixture-key tests above prove the logic; this proves it against an
    /// actual IdP's RSA keys and claim shapes. Ignored by default because it
    /// needs a live IdP. Run with:
    ///   OIDC_TEST_TOKEN=$(cat idtok.txt) OIDC_TEST_JWKS=$(cat jwks.json) \
    ///   OIDC_TEST_ISS=<issuer> OIDC_TEST_AUD=<client_id> \
    ///   cargo test live_idp -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_idp_token_verifies_and_tampering_is_rejected() {
        let token_str = std::env::var("OIDC_TEST_TOKEN").expect("OIDC_TEST_TOKEN");
        let jwks_raw = std::env::var("OIDC_TEST_JWKS").expect("OIDC_TEST_JWKS");
        let issuer = std::env::var("OIDC_TEST_ISS").expect("OIDC_TEST_ISS");
        let audience = std::env::var("OIDC_TEST_AUD").expect("OIDC_TEST_AUD");
        let token_str = token_str.trim();

        let jwks: serde_json::Value = serde_json::from_str(&jwks_raw).unwrap();
        let keys: Vec<crate::oidc::JwkEntry> =
            serde_json::from_value(jwks["keys"].clone()).unwrap();

        let claims = verify_id_token(token_str, &keys, &[], &issuer, &audience)
            .expect("a genuine IdP id_token must be accepted");
        println!(
            "live IdP token accepted; sub={:?}",
            claims.get("sub").and_then(|v| v.as_str())
        );

        // Same signature, altered claims — the case the old code could not
        // detect at all, since it read claims from a bare base64 decode.
        use base64::Engine;
        let parts: Vec<&str> = token_str.split('.').collect();
        let mut evil_claims = claims.clone();
        evil_claims.insert(
            "sub".to_string(),
            serde_json::Value::String("attacker".to_string()),
        );
        let evil_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&evil_claims).unwrap());
        let forged = format!("{}.{}.{}", parts[0], evil_payload, parts[2]);
        verify_id_token(&forged, &keys, &[], &issuer, &audience)
            .expect_err("a token with altered claims MUST be rejected");

        // A live token is still bound to its provider: the real issuer's token
        // must not be accepted for a different configured provider.
        verify_id_token(token_str, &keys, &[], "https://other-idp.example.com", &audience)
            .expect_err("issuer binding must reject a token from another provider");
        verify_id_token(token_str, &keys, &[], &issuer, "some-other-client")
            .expect_err("audience binding must reject a token for another client_id");

        println!("live IdP: tampering, wrong issuer and wrong audience all rejected");
    }
}

#[cfg(test)]
mod idp_alg_selection_tests {
    //! Which algorithm an IdP's key verifies with (oauth#4). Microsoft's JWKS
    //! publishes RSA keys with no `alg`; the accepted set is then the provider's
    //! discovery `id_token_signing_alg_values_supported` within the key's family,
    //! and `none` and HMAC are never in it. Every case comes from the shared
    //! fixture tests/fixtures/jwt-alg-cases.json, so the cases cannot drift from
    //! the other ports that read it.
    use super::idp_token_verification_tests::now;
    use super::*;
    use base64::Engine;
    use hmac::Mac;
    use serde_json::{json, Value};

    const FIXTURE: &str = include_str!("../tests/fixtures/jwt-alg-cases.json");

    fn fixture() -> Value {
        serde_json::from_str(FIXTURE).unwrap()
    }

    /// The fixture's `keys`, generated once per run (oauth#26): the fixture
    /// carries no key material, only which key each JWKS entry and secret is.
    fn case_key(name: &str) -> &'static key::keys::ImmutableKey {
        static KEYS: std::sync::OnceLock<HashMap<&'static str, key::keys::ImmutableKey>> =
            std::sync::OnceLock::new();
        let keys = KEYS.get_or_init(|| {
            HashMap::from([
                ("rsa", key::keys::generate_rsa_4096_key().unwrap()),
                ("ec", key::keys::generate_ec_p256_key().unwrap()),
                ("okp", key::keys::generate_ed25519_key().unwrap()),
            ])
        });
        keys.get(name).unwrap_or_else(|| panic!("the fixture names no key {name:?}"))
    }

    /// The fixture's `hmac_secrets.<name>`: a key's public half in the form an
    /// attacker would lift from the IdP, as the HMAC key.
    fn hmac_secret(name: &str) -> Vec<u8> {
        let (which, form) = name.split_once('-').unwrap_or_else(|| panic!("unknown secret {name}"));
        let generated = case_key(which);
        match (form, generated.public_key()) {
            ("pem", _) => crate::test_keys::public_pem(generated).into_bytes(),
            ("der", _) => crate::test_keys::spki_der(generated),
            ("n", key::keys::PublicKey::Rsa(k)) => b64(k.n()).into_bytes(),
            _ => panic!("unknown secret {name}"),
        }
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// RSASSA-PKCS1-v1_5 with ring (blinded private-key operation), not the
    /// `rsa` crate, which RUSTSEC-2023-0071 leaves with no fixed release (oauth#9).
    fn rsa_sign(pem: &str, padding: &'static dyn ring::signature::RsaEncoding, input: &[u8]) -> Vec<u8> {
        let der = rustls_pemfile::pkcs8_private_keys(&mut pem.as_bytes()).next().unwrap().unwrap();
        let key = ring::signature::RsaKeyPair::from_pkcs8(der.secret_pkcs8_der()).unwrap();
        let mut sig = vec![0; key.public().modulus_len()];
        key.sign(padding, &ring::rand::SystemRandom::new(), input, &mut sig).unwrap();
        sig
    }

    fn hmac_sign<M: Mac + hmac::digest::KeyInit>(secret: &[u8], input: &[u8]) -> Vec<u8> {
        let mut mac = <M as Mac>::new_from_slice(secret).unwrap();
        mac.update(input);
        mac.finalize().into_bytes().to_vec()
    }

    /// The third JWT part for `how` (see the fixture's `sign`); None leaves the
    /// token with two parts.
    fn signature(fx: &Value, how: &str, input: &[u8]) -> Option<String> {
        let rsa = crate::test_keys::private_pem(case_key("rsa"));
        let chassis = |name: &str| case_key(name).sign(input).unwrap();
        let sig = match how {
            "absent" => return None,
            "empty" => Vec::new(),
            "RS256" => rsa_sign(rsa, &ring::signature::RSA_PKCS1_SHA256, input),
            "RS384" => rsa_sign(rsa, &ring::signature::RSA_PKCS1_SHA384, input),
            "RS512" => rsa_sign(rsa, &ring::signature::RSA_PKCS1_SHA512, input),
            "ES256" => chassis("ec"),
            "EdDSA" => chassis("okp"),
            hs => {
                let (alg, name) = hs.split_once(':').unwrap_or_else(|| panic!("unknown sign {hs}"));
                assert!(fx["hmac_secrets"][name].is_string(), "the fixture names no secret {name:?}");
                let secret = hmac_secret(name);
                match alg {
                    "HS256" => hmac_sign::<hmac::Hmac<sha2::Sha256>>(&secret, input),
                    "HS384" => hmac_sign::<hmac::Hmac<sha2::Sha384>>(&secret, input),
                    "HS512" => hmac_sign::<hmac::Hmac<sha2::Sha512>>(&secret, input),
                    other => panic!("unknown HMAC {other}"),
                }
            }
        };
        Some(b64(&sig))
    }

    /// The case's token: its header (plus the kid of the key under test),
    /// the fixture claims, signed as the case says.
    fn case_token(fx: &Value, case: &Value) -> String {
        let mut header = case["header"].as_object().unwrap().clone();
        header.insert("kid".to_string(), case["key"].clone());
        let claims = &fx["claims"];
        let payload = json!({
            "iss": claims["iss"], "aud": claims["aud"], "sub": claims["sub"], "exp": now() + 3600,
        });
        let input = format!(
            "{}.{}",
            b64(&serde_json::to_vec(&header).unwrap()),
            b64(&serde_json::to_vec(&payload).unwrap())
        );
        match signature(fx, case["sign"].as_str().unwrap(), input.as_bytes()) {
            Some(sig) => format!("{input}.{sig}"),
            None => input,
        }
    }

    /// The fixture's JWKS, each entry completed with the public half of the
    /// key it names.
    fn jwks(fx: &Value) -> Vec<crate::oidc::JwkEntry> {
        let entries = fx["jwks"].as_array().unwrap().iter().map(|entry| {
            let mut entry = entry.as_object().unwrap().clone();
            let name = entry.remove("key").unwrap();
            match case_key(name.as_str().unwrap()).public_key() {
                key::keys::PublicKey::Rsa(k) => {
                    entry.insert("n".to_string(), json!(b64(k.n())));
                    entry.insert("e".to_string(), json!(b64(k.e())));
                }
                key::keys::PublicKey::EcP256(k) | key::keys::PublicKey::EcP384(k) => {
                    entry.insert("x".to_string(), json!(b64(k.x())));
                    entry.insert("y".to_string(), json!(b64(k.y())));
                }
                key::keys::PublicKey::Ed25519(k) => {
                    entry.insert("x".to_string(), json!(b64(k.as_bytes())));
                }
            }
            serde_json::from_value::<crate::oidc::JwkEntry>(Value::Object(entry)).unwrap()
        });
        entries.collect()
    }

    fn discovery(case: &Value) -> Vec<String> {
        serde_json::from_value(case["discovery"].clone()).unwrap_or_default()
    }

    #[test]
    fn every_shared_alg_case_reaches_its_expected_outcome() {
        let fx = fixture();
        let jwks = jwks(&fx);
        let (iss, aud) = (fx["claims"]["iss"].as_str().unwrap(), fx["claims"]["aud"].as_str().unwrap());
        let mut wrong = Vec::new();
        let cases = fx["cases"].as_array().unwrap();
        for case in cases {
            let token = case_token(&fx, case);
            let got = verify_id_token(&token, &jwks, &discovery(case), iss, aud);
            let ok = match case["expect"].as_str().unwrap() {
                "accept" => got.is_ok(),
                "reject" => matches!(&got, Err(s) if s.code() == tonic::Code::Unauthenticated),
                other => panic!("unknown expect {other}"),
            };
            if !ok {
                wrong.push(format!("{}: expected {}, got {:?}", case["name"], case["expect"], got.map(|_| ())));
            }
        }
        assert!(wrong.is_empty(), "{} of {} cases wrong:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
    }

    /// The fixture holds the cases the issue names, so a trimmed fixture
    /// cannot pass vacuously.
    #[test]
    fn the_fixture_covers_the_issue_cases() {
        let fx = fixture();
        let cases = fx["cases"].as_array().unwrap();
        let expect = |name: &str| {
            cases
                .iter()
                .find(|c| c["name"] == name)
                .unwrap_or_else(|| panic!("fixture lacks {name:?}"))["expect"]
                .clone()
        };
        assert_eq!(expect("no-alg RSA key, discovery [RS256], RS256 token"), "accept");
        assert_eq!(expect("no-alg RSA key, discovery [RS384], RS256 token"), "reject");
        assert_eq!(expect("RS256-declared key, empty discovery, RS256 token"), "accept");
        assert_eq!(expect("alg none, empty signature, no-alg RSA key"), "reject");
        assert_eq!(expect("HS256 keyed with rsa-pem, no-alg RSA key"), "reject");
        let jwks = jwks(&fx);
        assert!(jwks.iter().any(|k| k.kid.as_deref() == Some("rsa-noalg") && k.alg.is_none()));
    }

    /// The alg the key ends up verifying with is the one from the accepted set,
    /// not whatever the token header claims: a provider listing several algs
    /// still cannot make one key verify as another family.
    #[test]
    fn the_accepted_set_comes_from_the_key_and_the_provider() {
        let fx = fixture();
        let key = |kid: &str| jwks(&fx).into_iter().find(|k| k.kid.as_deref() == Some(kid)).unwrap();
        let all: Vec<String> = ["none", "HS256", "RS256", "RS512", "PS256", "ES256", "ES384", "EdDSA"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(accepted_algs(&key("rsa-noalg"), &all), vec!["RS256", "RS512"]);
        assert_eq!(accepted_algs(&key("rsa-rs256"), &all), vec!["RS256"]);
        assert_eq!(accepted_algs(&key("rsa-rs256"), &[]), vec!["RS256"]);
        assert_eq!(accepted_algs(&key("ec-noalg"), &all), vec!["ES256"]);
        assert_eq!(accepted_algs(&key("okp-noalg"), &all), vec!["EdDSA"]);
        assert!(accepted_algs(&key("rsa-noalg"), &[]).is_empty());
    }
}

#[cfg(test)]
mod broker_kind_tests {
    use super::*;

    /// The request the OAuth callback hands to kernel must name the IdP broker
    /// kind. Kernel matches `broker_kind` against the resolved Delegate's
    /// `auth_broker_kinds` and refuses the mint on a mismatch, so leaving the
    /// field at its `Default` zero value refuses every real IdP login.
    #[test]
    fn the_mint_request_names_the_idp_broker_kind() {
        let req = idp_mint_request(
            "subject-opaque-id",
            wkt::Struct {
                fields: HashMap::new(),
            },
            "trace-1",
        );

        assert_eq!(
            AuthBrokerKind::try_from(req.broker_kind),
            Ok(AuthBrokerKind::Idp)
        );
        assert_eq!(
            AuthBrokerKind::Idp.as_str_name(),
            "AUTH_BROKER_KIND_IDP"
        );
        assert_ne!(req.broker_kind, AuthBrokerKind::Unspecified as i32);
    }
}

#[cfg(test)]
mod callback_url_allowlist_tests {
    use super::*;
    use oauth_model::types::services::oauth::oauth::ProviderConfig;

    const LEGIT: &str = "https://demo.34.29.52.40.nip.io/";

    /// A provider configured the way the mock cluster configures one: the single
    /// callback URL the webapp actually passes to Authorize.
    fn provider(allowed: &[&str]) -> ProviderConfig {
        ProviderConfig {
            enable: true,
            name: "drpepper".to_string(),
            issuer: "https://keycloak.example/realms/drpepper".to_string(),
            client_id: "schematic".to_string(),
            client_secret: "secret".to_string(),
            allowed_redirect_uri_prefixes: allowed.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn config(allowed: &[&str]) -> Config {
        Config {
            enable: true,
            providers: vec![provider(allowed)],
            ..Default::default()
        }
    }

    /// The real login path: the URL the webapp sends is the allowlisted one, so
    /// Authorize proceeds to build a redirect.
    #[test]
    fn allowlisted_callback_url_is_accepted() {
        assert!(check_callback_url(&config(&[LEGIT]), 0, LEGIT).is_ok());
    }

    /// A trailing-slash entry covers deeper paths under it — the webapp may
    /// grow a route without the operator re-listing every page.
    #[test]
    fn trailing_slash_entry_covers_paths_beneath_it() {
        assert!(callback_url_allowed(
            &[LEGIT.to_string()],
            "https://demo.34.29.52.40.nip.io/console/projects"
        ));
    }

    /// The attack from the audit: an attacker-controlled host would receive the
    /// authorization code. It must be refused with invalid_argument.
    #[test]
    fn attacker_supplied_callback_url_is_rejected() {
        let err = check_callback_url(&config(&[LEGIT]), 0, "https://evil.example.com/steal")
            .expect_err("an unlisted callback_url must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// A bare `starts_with` against an entry with no trailing slash would let a
    /// lookalike host or path through. It must not.
    #[test]
    fn prefix_lookalikes_do_not_satisfy_an_entry() {
        let allowed = vec!["https://legit.example.com/app".to_string()];
        assert!(callback_url_allowed(&allowed, "https://legit.example.com/app"));
        // Host continues past the entry.
        assert!(!callback_url_allowed(&allowed, "https://legit.example.com.evil.test/app"));
        // Path segment continues past the entry.
        assert!(!callback_url_allowed(&allowed, "https://legit.example.com/app-evil/cb"));
        // Same for a trailing-slash entry: the slash must be reached honestly.
        let allowed_slash = vec!["https://legit.example.com/app/".to_string()];
        assert!(!callback_url_allowed(&allowed_slash, "https://legit.example.com/app-evil/"));
    }

    /// Fail closed: a provider with no allowlist authorizes nothing, rather
    /// than falling back to "anything goes".
    #[test]
    fn empty_allowlist_rejects_everything() {
        let err = check_callback_url(&config(&[]), 0, LEGIT)
            .expect_err("an empty allowlist must authorize nothing");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// End-to-end over the same two steps `authorize` runs, in the same order,
    /// against a real `OidcClient`: the allowlisted URL clears the check and
    /// comes back embedded in the IDP redirect as `redirect_uri`, and the
    /// attacker's URL is refused by the check — so `build_authorize_url`, and
    /// with it the IDP, never sees it.
    ///
    /// The provider points at a dead port and carries an authorization_endpoint
    /// override, so discovery fails fast and the URL is built offline.
    #[tokio::test]
    async fn only_an_allowlisted_callback_url_reaches_build_authorize_url() {
        let mut p = provider(&[LEGIT]);
        p.issuer = "https://127.0.0.1:1".to_string();
        p.authorization_endpoint = "https://idp.test/auth".to_string();
        let cfg = Config {
            enable: true,
            providers: vec![p],
            ..Default::default()
        };
        let client = crate::oidc::OidcClient::new(&cfg.providers, &[], 3600, "")
            .await
            .expect("oidc client");

        check_callback_url(&cfg, 0, LEGIT).expect("the allowlisted URL must pass the check");
        let url = client
            .build_authorize_url(0, "state", "verifier", LEGIT, "", "", false)
            .await
            .expect("authorize URL");
        assert!(url.starts_with("https://idp.test/auth?"), "got {url}");
        assert!(
            url.contains(&serde_urlencoded::to_string([("redirect_uri", LEGIT)]).unwrap()),
            "got {url}"
        );

        let evil = "https://evil.example.com/steal";
        assert_eq!(
            check_callback_url(&cfg, 0, evil).unwrap_err().code(),
            tonic::Code::InvalidArgument,
            "the attacker URL must never get as far as build_authorize_url"
        );
    }

    /// A tenant slice's provider is offered after the fleet-wide one and is
    /// brokered the same way: its index clears the operator's tenant allowlist,
    /// and the IDP redirect carries the tenant's own client. The tenant cannot
    /// widen the allowlist: a URL only the fleet provider allows is refused.
    #[tokio::test]
    async fn a_tenant_provider_is_offered_and_brokered() {
        use crate::providers::TenantSlice;
        use oauth_model::types::services::oauth::oauth::{OAuthProvider, OAuthTenantConfig};

        let tenant_webapp = "https://console.example/login";
        let mut fleet = provider(&[LEGIT]);
        fleet.issuer = "https://127.0.0.1:1".to_string();
        fleet.authorization_endpoint = "https://idp.test/auth".to_string();
        let cfg = Config {
            enable: true,
            providers: vec![fleet],
            tenant_redirect_uri_prefixes: vec![tenant_webapp.to_string()],
            ..Default::default()
        };
        let slices = [TenantSlice {
            tenant: "/tenants/acme".to_string(),
            config: OAuthTenantConfig {
                providers: vec![OAuthProvider {
                    enable: true,
                    issuer_url: "https://127.0.0.1:2/realms/acme".to_string(),
                    client_id: "acme-client".to_string(),
                    client_secret: "acme-secret".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        }];
        let state = flow_state(&cfg, &slices, "").await.expect("flow state");

        let offered: Vec<(String, i32)> = provider_infos(&state.config.providers, &state.keys)
            .into_iter()
            .map(|p| (p.name, p.provider_index))
            .collect();
        assert_eq!(offered, [("drpepper".to_string(), 0), ("acme: 127.0.0.1".to_string(), 1)]);
        assert_eq!(state.fleet_providers, 1);

        check_callback_url(&state.config, 1, tenant_webapp).expect("the tenant allowlist covers it");
        assert_eq!(
            check_callback_url(&state.config, 1, LEGIT).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        assert!(check_callback_url(&state.config, 0, tenant_webapp).is_err());

        // The state names the provider by its owner and client, not its index.
        assert_eq!(state.keys[0].owner, crate::providers::ProviderOwner::Fleet);
        let acme = ProviderKey {
            owner: crate::providers::ProviderOwner::Tenant("/tenants/acme".to_string()),
            issuer: "https://127.0.0.1:2/realms/acme".to_string(),
            client_id: "acme-client".to_string(),
        };
        assert_eq!(state.keys[1], acme);
        let encoded = state.state_codec.encode(&state.keys[1], tenant_webapp, "verifier", None);
        let payload = state.state_codec.decode(&encoded).unwrap();
        assert_eq!(payload.provider, acme);
        assert_eq!(resolve_provider(&state.config, &state.keys, &payload.provider).unwrap(), 1);
        assert_eq!(
            state.oidc_client.expected_claims(1).unwrap(),
            ("https://127.0.0.1:2/realms/acme".to_string(), "acme-client".to_string())
        );
    }

    /// An out-of-range provider_index has no allowlist to check against, so it
    /// is refused before it can reach the OIDC client.
    #[test]
    fn unknown_provider_index_is_rejected() {
        let cfg = config(&[LEGIT]);
        assert_eq!(
            check_callback_url(&cfg, 1, LEGIT).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            check_callback_url(&cfg, -1, LEGIT).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
}

#[cfg(test)]
mod tenant_removal_tests {
    //! A tenant's providers live in its kernel slice only: deleting the tenant
    //! (kernel's DeleteTenant removes the slice) or editing the slice takes
    //! them out of everything on the next rebuild, and a sign-in in flight for
    //! one fails as a sign-in to start again.
    use super::*;
    use crate::providers::ProviderOwner;
    use oauth_model::types::generated::tenant_config::tenant_config::TenantConfig;
    use oauth_model::types::services::oauth::oauth::{OAuthProvider, OAuthTenantConfig};

    const WEBAPP: &str = "https://console.example/login";

    fn fleet_provider() -> ProviderConfig {
        ProviderConfig {
            enable: true,
            name: "fleet".to_string(),
            issuer: "https://127.0.0.1:1".to_string(),
            client_id: "fleet-client".to_string(),
            client_secret: "fleet-secret".to_string(),
            authorization_endpoint: "https://idp.test/auth".to_string(),
            allowed_redirect_uri_prefixes: vec![WEBAPP.to_string()],
            ..Default::default()
        }
    }

    fn config() -> Config {
        Config {
            enable: true,
            providers: vec![fleet_provider()],
            tenant_redirect_uri_prefixes: vec![WEBAPP.to_string()],
            nonce_expire_seconds: 300,
            ..Default::default()
        }
    }

    /// A tenant's IdP, named after it, with a client of its own.
    fn idp(tenant: &str, client_id: &str) -> OAuthProvider {
        OAuthProvider {
            enable: true,
            name: tenant.to_string(),
            issuer_url: format!("https://127.0.0.1:2/realms/{tenant}"),
            client_id: client_id.to_string(),
            client_secret: format!("{tenant}-secret"),
            ..Default::default()
        }
    }

    /// kernel's ConfigState.tenant_configs holding these tenants' slices.
    fn tenant_configs(tenants: &[(&str, Vec<OAuthProvider>)]) -> HashMap<String, TenantConfigEntry> {
        tenants
            .iter()
            .map(|(t, providers)| {
                let name = format!("/tenants/{t}");
                let entry = TenantConfigEntry {
                    tenant_name: name.clone(),
                    config: Some(TenantConfig {
                        oauth: Some(OAuthTenantConfig { providers: providers.clone(), ..Default::default() }),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                (name, entry)
            })
            .collect()
    }

    fn tenant_key(tenant: &str, client_id: &str) -> ProviderKey {
        ProviderKey {
            owner: ProviderOwner::Tenant(format!("/tenants/{tenant}")),
            issuer: format!("https://127.0.0.1:2/realms/{tenant}"),
            client_id: client_id.to_string(),
        }
    }

    /// A flow built from `config()` and these tenants' slices.
    async fn flow(tenants: &[(&str, Vec<OAuthProvider>)]) -> Flow {
        let flow = Flow::new();
        flow.set_tenant_configs(&tenant_configs(tenants));
        flow.apply_config(&config()).await.expect("flow state");
        flow
    }

    /// Kernel's watch delivering a new snapshot, as main.rs wires it.
    async fn deliver(flow: &Flow, tenants: &[(&str, Vec<OAuthProvider>)]) {
        flow.set_tenant_configs(&tenant_configs(tenants));
        flow.reload_tenants().await;
    }

    /// What ListProviders answers.
    async fn listed(flow: &Flow) -> Vec<(String, i32)> {
        let guard = flow.state.read().await;
        let s = guard.as_ref().unwrap();
        provider_infos(&s.config.providers, &s.keys)
            .into_iter()
            .map(|p| (p.name, p.provider_index))
            .collect()
    }

    fn listing(names: &[&str]) -> Vec<(String, i32)> {
        names.iter().enumerate().map(|(i, n)| (n.to_string(), i as i32)).collect()
    }

    /// Every lookup the flow state answers by index, for each index: the
    /// provider's issuer and client, whether its allowlist is checked, and
    /// whether the OIDC client still has it.
    fn lookups(state: &AuthState) -> Vec<(ProviderKey, String, bool, Option<(String, String)>)> {
        (0..state.config.providers.len() + 1)
            .filter_map(|i| {
                let key = state.keys.get(i)?.clone();
                let p = &state.config.providers[i];
                let checked = check_callback_url(&state.config, i as i32, WEBAPP).is_ok();
                Some((key, p.client_secret.clone(), checked, state.oidc_client.expected_claims(i as i32).ok()))
            })
            .collect()
    }

    #[tokio::test]
    async fn a_deleted_tenant_leaves_nothing_behind() {
        let acme = ("acme", vec![idp("acme", "acme-client"), idp("acme", "acme-cli")]);
        let beta = ("beta", vec![idp("beta", "beta-client")]);
        let flow = flow(&[acme.clone(), beta.clone()]).await;
        assert_eq!(listed(&flow).await, listing(&["fleet", "acme", "acme", "beta"]));

        // DeleteTenant removes acme's slice; the next snapshot lacks it.
        deliver(&flow, &[beta.clone()]).await;
        assert_eq!(listed(&flow).await, listing(&["fleet", "beta"]));
        {
            let guard = flow.state.read().await;
            let state = guard.as_ref().unwrap();
            assert_eq!(state.fleet_providers, 1);
            assert!(state.config.providers.iter().all(|p| !p.issuer.contains("acme")));
            let found = lookups(state);
            assert_eq!(found.len(), 2);
            assert_eq!(found[1].0, tenant_key("beta", "beta-client"));
            assert_eq!(found[1].1, "beta-secret");
            assert!(found[1].2);
            assert_eq!(
                found[1].3,
                Some(("https://127.0.0.1:2/realms/beta".to_string(), "beta-client".to_string()))
            );
            // The indexes acme's providers had resolve to nothing.
            for i in 2..4 {
                assert!(check_callback_url(&state.config, i, WEBAPP).is_err(), "{i}");
                assert!(state.oidc_client.expected_claims(i).is_err(), "{i}");
            }
        }

        // The last tenant deleted leaves the fleet-wide list as it was.
        deliver(&flow, &[]).await;
        assert_eq!(listed(&flow).await, listing(&["fleet"]));
        let guard = flow.state.read().await;
        let state = guard.as_ref().unwrap();
        assert_eq!(state.keys, [ProviderKey::new(ProviderOwner::Fleet, &fleet_provider())]);
        assert!(state.oidc_client.expected_claims(1).is_err());
    }

    #[tokio::test]
    async fn a_tenants_edit_replaces_its_providers() {
        let flow = flow(&[("acme", vec![idp("acme", "acme-client"), idp("acme", "acme-cli")])]).await;

        // acme drops one provider, moves the other to a new client and
        // rotates its secret.
        let mut moved = idp("acme", "acme-client-2");
        moved.client_secret = "rotated".to_string();
        deliver(&flow, &[("acme", vec![moved])]).await;

        assert_eq!(listed(&flow).await, listing(&["fleet", "acme"]));
        let guard = flow.state.read().await;
        let found = lookups(guard.as_ref().unwrap());
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].0, tenant_key("acme", "acme-client-2"));
        assert_eq!(found[1].1, "rotated");
        assert_eq!(
            found[1].3,
            Some(("https://127.0.0.1:2/realms/acme".to_string(), "acme-client-2".to_string()))
        );
        assert!(guard.as_ref().unwrap().oidc_client.expected_claims(2).is_err());
    }

    /// A Config that fails to build is not the one a tenant change is applied
    /// over: the tenant's deletion still takes its providers out.
    #[tokio::test]
    async fn a_broken_config_in_between_does_not_keep_a_deleted_tenant() {
        let flow = flow(&[("acme", vec![idp("acme", "acme-client")])]).await;
        let mut broken = config();
        broken.providers[0].ca_pem = "-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n".to_string();
        assert!(flow.apply_config(&broken).await.is_err());
        assert_eq!(listed(&flow).await, listing(&["fleet", "acme"]));

        deliver(&flow, &[]).await;
        assert_eq!(listed(&flow).await, listing(&["fleet"]));
    }

    /// A sign-in that started before its tenant was deleted (or its provider
    /// edited) fails as one to start again; it never goes on with the provider
    /// that took its index. Other sign-ins in flight are not disturbed.
    #[tokio::test]
    async fn an_in_flight_sign_in_across_a_deletion() {
        let acme = ("acme", vec![idp("acme", "acme-client")]);
        let beta = ("beta", vec![idp("beta", "beta-client")]);
        let flow = flow(&[acme.clone(), beta.clone()]).await;

        // Authorize, for the fleet provider, acme's (index 1) and beta's (2).
        let started: Vec<String> = {
            let guard = flow.state.read().await;
            let state = guard.as_ref().unwrap();
            (0..3).map(|i| state.state_codec.encode(&state.keys[i], WEBAPP, "v", None)).collect()
        };

        // acme is deleted before its IdP answers; beta now has index 1.
        deliver(&flow, &[beta.clone()]).await;
        let guard = flow.state.read().await;
        let state = guard.as_ref().unwrap();
        let resolved: Vec<Result<i32, tonic::Status>> = started
            .iter()
            .map(|st| {
                let payload = state.state_codec.decode(st).expect("the state outlives a tenant's deletion");
                resolve_provider(&state.config, &state.keys, &payload.provider)
            })
            .collect();
        assert_eq!(resolved[0].as_ref().unwrap(), &0);
        let gone = resolved[1].as_ref().unwrap_err();
        assert_eq!(gone.code(), tonic::Code::FailedPrecondition);
        assert!(gone.message().contains("this sign-in option no longer exists"), "{gone:?}");
        assert_eq!(resolved[2].as_ref().unwrap(), &1);

        // Apple's form_post path refuses it the same way.
        let req = FormPostCallbackRequest { code: "c".to_string(), state: started[1].clone(), ..Default::default() };
        assert_eq!(form_post_redirect(&state.state_codec, &state.config, &state.keys, &req), "/");
        drop(guard);

        // An edit that moves beta's provider to another client ends beta's
        // sign-in the same way; disabling the fleet one ends the fleet's.
        let mut cfg = config();
        cfg.providers[0].enable = false;
        flow.apply_config(&cfg).await.unwrap();
        deliver(&flow, &[("beta", vec![idp("beta", "beta-client-2")])]).await;
        let guard = flow.state.read().await;
        let state = guard.as_ref().unwrap();
        for st in [&started[0], &started[2]] {
            let payload = state.state_codec.decode(st).unwrap();
            let err = resolve_provider(&state.config, &state.keys, &payload.provider).unwrap_err();
            assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        }
    }

    /// The state key is the operator's: a tenant's slice changing leaves it
    /// as it was, and a tenant's own secret is not in it.
    #[tokio::test]
    async fn the_state_key_does_not_follow_tenant_secrets() {
        let flow = flow(&[("acme", vec![idp("acme", "acme-client")])]).await;
        let st = {
            let guard = flow.state.read().await;
            guard.as_ref().unwrap().state_codec.encode(&ProviderKey::new(ProviderOwner::Fleet, &fleet_provider()), WEBAPP, "v", None)
        };
        let operator_only = StateCodec::new(&[fleet_provider()], "", 300);
        assert!(operator_only.decode(&st).is_ok());

        // With no operator secret at all, the tenants' still key it.
        let mut bare = fleet_provider();
        bare.client_secret.clear();
        bare.enable = false;
        let cfg = Config { providers: vec![bare.clone()], ..config() };
        let slices = [crate::providers::TenantSlice {
            tenant: "/tenants/acme".to_string(),
            config: OAuthTenantConfig { providers: vec![idp("acme", "acme-client")], ..Default::default() },
        }];
        let state = flow_state(&cfg, &slices, "").await.unwrap();
        let st = state.state_codec.encode(&state.keys[1], WEBAPP, "v", None);
        assert!(StateCodec::new(&[bare], "", 300).decode(&st).is_err());
    }
}

#[cfg(test)]
mod pending_session_binding_tests {
    use super::*;

    /// A session this instance is holding open: `broker_cli_auth` may complete
    /// its nonce.
    #[tokio::test]
    async fn a_pending_session_id_is_accepted() {
        let pending = RwLock::new(HashMap::new());
        let (tx, _rx) = oneshot::channel::<String>();
        pending.write().await.insert("nonce-1".to_string(), tx);

        check_pending_session(&pending, "nonce-1")
            .await
            .expect("a pending session_id must be completable");
    }

    /// The attack from the audit: an authenticated user who learns someone
    /// else's session_id calls BrokerCliAuth with it. With no pending session
    /// of that name, the request is refused and CompleteNonce is never sent.
    #[tokio::test]
    async fn an_unknown_session_id_is_rejected() {
        let pending = RwLock::new(HashMap::new());
        let (tx, _rx) = oneshot::channel::<String>();
        pending.write().await.insert("victims-nonce".to_string(), tx);

        let err = check_pending_session(&pending, "guessed-nonce")
            .await
            .expect_err("a session_id with no pending session must be rejected");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    /// Fail closed: an instance holding no sessions completes nothing.
    #[tokio::test]
    async fn an_empty_pending_map_completes_nothing() {
        let pending = RwLock::new(HashMap::new());
        assert_eq!(
            check_pending_session(&pending, "nonce-1").await.unwrap_err().code(),
            tonic::Code::NotFound
        );
    }
}

/// AuthorizeRequest's annotations, as the generated server wrapper enforces
/// them: it runs `validate()` before `authorize` and answers InvalidArgument on
/// failure, so these requests never reach the handler.
#[cfg(test)]
mod authorize_request_validation_tests {
    use super::*;

    fn request(login_hint: &str) -> AuthorizeRequest {
        AuthorizeRequest {
            callback_url: "https://console.example/".to_string(),
            login_hint: login_hint.to_string(),
            ..Default::default()
        }
    }

    /// A login_hint that is not an email address is refused.
    #[test]
    fn a_non_email_login_hint_is_rejected() {
        let err = request("not-an-email").validate().expect_err("a non-email hint must be refused");
        assert!(err.contains("invalid email address"), "got {err}");
    }

    /// login_hint is optional: empty passes, as does a real address.
    #[test]
    fn an_empty_or_email_login_hint_is_accepted() {
        request("").validate().expect("no hint is valid");
        request("a+b@example.com").validate().expect("an email hint is valid");
    }
}

#[cfg(test)]
mod apple_signin_tests {
    //! Sign in with Apple against a fake Apple: discovery, token endpoint and
    //! JWKS served over real HTTP, so the authorize URL, the form_post callback,
    //! the client-secret exchange and the id_token verification all run for
    //! real. Only kernel's MintUserToken (it needs a cluster) is not called; the
    //! claims handed to it are checked.
    use super::idp_token_verification_tests::{b64_pem, now, signing_key, test_public_pem, TEST_KID};
    use super::*;
    use crate::apple::tests::{p8_verifier, test_p8_pem};
    use crate::providers::ProviderOwner;
    use oauth_model::types::services::oauth::oauth::AppleSignIn;
    use wkt::value::Kind;
    use serde_json::json;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const SERVICES_ID: &str = "com.example.console.signin";
    const TEAM_ID: &str = "TEAM123456";
    const KEY_ID: &str = "KEY1234567";
    const FORM_POST_URI: &str = "https://console.example/oauth/Auth/BrokerFormPostCallback";
    const SPA: &str = "https://console.example/";
    const APPLE_CODE: &str = "c0de.from.apple";
    const APPLE_SUB: &str = "001234.0123456789abcdef0123456789abcdef.1234";
    const RELAY_EMAIL: &str = "x7k2q9@privaterelay.appleid.com";
    const APPLE_ISSUER: &str = "https://appleid.apple.com";
    const FIRST_AUTH_USER: &str =
        r#"{"name":{"firstName":"Ada","lastName":"Lovelace"},"email":"x7k2q9@privaterelay.appleid.com"}"#;

    struct FakeApple {
        issuer: String,
        /// Every form POSTed to the token endpoint, in order.
        token_forms: Arc<Mutex<Vec<HashMap<String, String>>>>,
    }

    /// The JWKS Apple publishes at /auth/keys: the id_token key's public half.
    fn apple_jwks() -> serde_json::Value {
        let public =
            key::keys::ImmutablePublicKey::from_pem(TEST_KID.to_string(), &b64_pem(&test_public_pem()))
                .unwrap();
        json!({"keys": [jwk::jwk::key_to_jwk(&public).unwrap()]})
    }

    /// An id_token with Apple's claim shapes — `email_verified` and
    /// `is_private_email` are strings, the email a private relay — signed with
    /// the key the fake publishes.
    fn apple_id_token(iss: &str) -> String {
        let mut t = token::Token::new();
        t.set_issuer(iss).unwrap();
        t.set_audience(SERVICES_ID).unwrap();
        t.set_subject(APPLE_SUB).unwrap();
        t.set_issued_at(now()).unwrap();
        t.set_expiration(now() + 600).unwrap();
        // Only so the chassis signer will sign; see `signed_id_token`.
        t.set_namespace("/").unwrap();
        t.set_custom_field("email", json!(RELAY_EMAIL)).unwrap();
        t.set_custom_field("email_verified", json!("true")).unwrap();
        t.set_custom_field("is_private_email", json!("true")).unwrap();
        t.sign(&signing_key()).unwrap();
        t.base64().unwrap().to_string()
    }

    /// What Apple's token endpoint checks before it answers: a client secret
    /// signed by the registered key for this team and Services ID, and the code
    /// and redirect_uri of the authorization it issued.
    fn apple_accepts(form: &HashMap<String, String>) -> bool {
        let field = |k: &str| form.get(k).map(String::as_str).unwrap_or("");
        let secret = field("client_secret");
        let signed_by_p8 = token::Token::parse(secret)
            .map(|t| t.verify(&p8_verifier(KEY_ID)).is_ok())
            .unwrap_or(false);
        let Ok(claims) = parse_jwt_payload(secret) else {
            return false;
        };
        signed_by_p8
            && claims.get("iss") == Some(&json!(TEAM_ID))
            && claims.get("sub") == Some(&json!(SERVICES_ID))
            && claims.get("aud") == Some(&json!(APPLE_ISSUER))
            && field("client_id") == SERVICES_ID
            && field("grant_type") == "authorization_code"
            && field("code") == APPLE_CODE
            && field("redirect_uri") == FORM_POST_URI
    }

    /// Read one HTTP/1.1 request: (path, body).
    pub(super) async fn read_request(sock: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return (String::new(), String::new());
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
        let content_length = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
        (path, body)
    }

    async fn spawn_fake_apple() -> FakeApple {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let token_forms = Arc::new(Mutex::new(Vec::new()));

        let discovery = json!({
            "authorization_endpoint": format!("{issuer}/auth/authorize"),
            "token_endpoint": format!("{issuer}/auth/token"),
            "jwks_uri": format!("{issuer}/auth/keys"),
        })
        .to_string();
        let jwks = apple_jwks().to_string();
        let id_token = apple_id_token(&issuer);
        let forms = Arc::clone(&token_forms);

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (discovery, jwks, id_token, forms) =
                    (discovery.clone(), jwks.clone(), id_token.clone(), Arc::clone(&forms));
                tokio::spawn(async move {
                    let (path, body) = read_request(&mut sock).await;
                    let (status, resp) = match path.as_str() {
                        "/.well-known/openid-configuration" => ("200 OK", discovery),
                        "/auth/keys" => ("200 OK", jwks),
                        "/auth/token" => {
                            let form: HashMap<String, String> =
                                serde_urlencoded::from_str(&body).unwrap_or_default();
                            forms.lock().unwrap().push(form.clone());
                            if apple_accepts(&form) {
                                let resp = json!({
                                    "id_token": id_token,
                                    "access_token": "apple-access-token",
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                });
                                ("200 OK", resp.to_string())
                            } else {
                                ("400 Bad Request", json!({"error": "invalid_client"}).to_string())
                            }
                        }
                        _ => ("404 Not Found", "{}".to_string()),
                    };
                    let out = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        FakeApple { issuer, token_forms }
    }

    /// An Apple provider configured as the design says: Services ID as client_id,
    /// no client_secret, Apple's scope names.
    fn apple_provider(issuer: &str) -> ProviderConfig {
        ProviderConfig {
            enable: true,
            name: "apple".to_string(),
            issuer: issuer.to_string(),
            client_id: SERVICES_ID.to_string(),
            scopes: vec!["name".to_string(), "email".to_string()],
            allowed_redirect_uri_prefixes: vec![SPA.to_string()],
            apple: Some(AppleSignIn {
                team_id: TEAM_ID.to_string(),
                key_id: KEY_ID.to_string(),
                form_post_redirect_uri: FORM_POST_URI.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A plain OIDC provider beside the Apple one, for the cases that must not
    /// take the form_post path.
    fn plain_provider() -> ProviderConfig {
        ProviderConfig {
            enable: true,
            name: "google".to_string(),
            issuer: "https://127.0.0.1:1".to_string(),
            client_id: "google-client".to_string(),
            client_secret: "google-secret".to_string(),
            authorization_endpoint: "https://idp.test/auth".to_string(),
            allowed_redirect_uri_prefixes: vec![SPA.to_string()],
            ..Default::default()
        }
    }

    fn config(providers: Vec<ProviderConfig>) -> Config {
        Config {
            enable: true,
            providers,
            ..Default::default()
        }
    }

    /// The keys of a Config's providers, all fleet-wide.
    fn keys(cfg: &Config) -> Vec<ProviderKey> {
        cfg.providers.iter().map(|p| ProviderKey::new(ProviderOwner::Fleet, p)).collect()
    }

    fn query_of(url: &str) -> HashMap<String, String> {
        serde_urlencoded::from_str(url.split_once('?').map(|(_, q)| q).unwrap_or("")).unwrap()
    }

    fn string_claim<'a>(claims: &'a wkt::Struct, k: &str) -> Option<&'a str> {
        match claims.fields.get(k)?.kind.as_ref()? {
            Kind::StringValue(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn form(code: &str, state: &str, user: &str) -> FormPostCallbackRequest {
        FormPostCallbackRequest {
            code: code.to_string(),
            state: state.to_string(),
            id_token: "posted-id-token-is-never-used".to_string(),
            user: user.to_string(),
            ..Default::default()
        }
    }

    /// The whole browser flow, in the order the browser drives it.
    #[tokio::test]
    async fn sign_in_with_apple_end_to_end_against_a_fake_apple() {
        let apple = spawn_fake_apple().await;
        let cfg = config(vec![apple_provider(&apple.issuer)]);
        assert!(cfg.providers.iter().all(|p| crate::providers::credential_error(p, test_p8_pem()).is_none()), "apple + .p8 is complete");
        let client = OidcClient::new(&cfg.providers, &[], 3600, test_p8_pem())
            .await
            .expect("oidc client");
        let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);

        // 1. Authorize. Apple is sent the registered server callback and asked
        //    for form_post; the SPA URL travels only inside the state.
        check_callback_url(&cfg, 0, SPA).expect("SPA is allowlisted");
        let verifier = generate_code_verifier();
        let state = codec.encode(&keys(&cfg)[0], SPA, &verifier, None);
        let url = client
            .build_authorize_url(0, &state, &verifier, SPA, "", "", false)
            .await
            .expect("authorize URL from discovery");
        assert!(url.starts_with(&format!("{}/auth/authorize?", apple.issuer)), "got {url}");
        let q = query_of(&url);
        assert_eq!(q["response_mode"], "form_post");
        assert_eq!(q["redirect_uri"], FORM_POST_URI);
        assert_eq!(q["client_id"], SERVICES_ID);
        assert_eq!(q["scope"], "name email");
        assert_eq!(q["state"], state);

        // 2. Apple POSTs the form. The callback answers with the webapp's
        //    existing query-mode handoff, the name sealed into a fresh state.
        let redirect = form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, FIRST_AUTH_USER));
        assert!(redirect.starts_with(&format!("{SPA}?")), "got {redirect}");
        let q = query_of(&redirect);
        assert_eq!(q["code"], APPLE_CODE);
        assert_ne!(q["state"], state, "the state is re-sealed, not echoed");
        let payload = codec.decode(&q["state"]).expect("re-sealed state decodes");
        assert_eq!(payload.provider, keys(&cfg)[0]);
        assert_eq!(payload.callback_url, SPA);
        assert_eq!(payload.code_verifier, verifier);
        assert_eq!(payload.given_name.as_deref(), Some("Ada"));
        assert_eq!(payload.family_name.as_deref(), Some("Lovelace"));

        // 3. MintCallbackTokens' steps, as it runs them: the code exchange with
        //    a freshly minted client secret (the fake rejects anything else),
        //    then the id_token verified against Apple's JWKS and bound to the
        //    issuer and Services ID.
        let tokens = client
            .exchange_code(0, &q["code"], &payload.code_verifier, &payload.callback_url, None)
            .await
            .expect("the fake Apple accepts the minted client secret");
        let sent = apple.token_forms.lock().unwrap().last().cloned().unwrap();
        assert_eq!(sent["redirect_uri"], FORM_POST_URI);
        assert_eq!(sent["code_verifier"], verifier);
        let jwks = client.fetch_jwks(0).await.expect("Apple JWKS");
        let algs = client.id_token_signing_algs(0).await.unwrap();
        let (iss, aud) = client.expected_claims(0).unwrap();
        assert_eq!(aud, SERVICES_ID);
        let id_claims = verify_id_token(tokens.id_token.as_deref().unwrap(), &jwks, &algs, &iss, &aud)
            .expect("Apple's id_token verifies");

        // 4. The claims handed to kernel: forwarded the way Google's are, plus
        //    the first-authorization name.
        let mut claims = build_claims_struct(&id_claims).unwrap();
        add_first_authorization_name(&mut claims, &payload);
        assert_eq!(string_claim(&claims, "origin_iss"), Some(apple.issuer.as_str()));
        assert_eq!(string_claim(&claims, "origin_sub"), Some(APPLE_SUB));
        assert_eq!(string_claim(&claims, "email"), Some(RELAY_EMAIL));
        assert_eq!(string_claim(&claims, "email_verified"), Some("true"));
        assert_eq!(string_claim(&claims, "is_private_email"), Some("true"));
        assert_eq!(string_claim(&claims, "given_name"), Some("Ada"));
        assert_eq!(string_claim(&claims, "family_name"), Some("Lovelace"));
        assert_eq!(string_claim(&claims, "name"), Some("Ada Lovelace"));
    }

    /// The fake is not vacuous: a client secret signed with any key but the
    /// registered .p8 is refused, as Apple refuses it, and the exchange fails.
    #[tokio::test]
    async fn a_client_secret_from_the_wrong_key_is_refused() {
        let apple = spawn_fake_apple().await;
        let cfg = config(vec![apple_provider(&apple.issuer)]);
        let other = key::keys::generate_ec_p256_key().unwrap();
        let other_p8 = std::str::from_utf8(other.pem_bytes()).unwrap();
        let client = OidcClient::new(&cfg.providers, &[], 3600, other_p8).await.unwrap();

        let err = client
            .exchange_code(0, APPLE_CODE, "verifier", SPA, None)
            .await
            .expect_err("Apple must refuse a secret it cannot verify");
        assert_eq!(err.reason, "invalid_client", "got {err}");
        assert_eq!(apple.token_forms.lock().unwrap().len(), 1);
    }

    /// The literal Apple issuer, with Apple's string-typed booleans, verifies and
    /// forwards as origin_iss — what OPA's Apple arm will match on.
    #[test]
    fn apples_issuer_and_claim_shapes_verify_and_forward() {
        let jwks: Vec<crate::oidc::JwkEntry> =
            serde_json::from_value(apple_jwks()["keys"].clone()).unwrap();
        let claims = verify_id_token(&apple_id_token(APPLE_ISSUER), &jwks, &[], APPLE_ISSUER, SERVICES_ID)
            .expect("Apple's id_token verifies");
        let forwarded = build_claims_struct(&claims).unwrap();
        assert_eq!(string_claim(&forwarded, "origin_iss"), Some(APPLE_ISSUER));
        assert_eq!(string_claim(&forwarded, "email"), Some(RELAY_EMAIL));
        assert_eq!(string_claim(&forwarded, "is_private_email"), Some("true"));

        // Bound to the Services ID: a token for another client is refused.
        assert!(verify_id_token(&apple_id_token(APPLE_ISSUER), &jwks, &[], APPLE_ISSUER, "other.services.id").is_err());
    }

    /// GET-safe: a reload or bookmark (the gateway sends a GET as `{}`), a
    /// forged, expired or foreign state all land on "/", never on a URL taken
    /// from the request.
    #[test]
    fn an_unusable_state_redirects_to_root() {
        let cfg = config(vec![plain_provider(), apple_provider("https://appleid.apple.com")]);
        let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);

        assert_eq!(form_post_redirect(&codec, &cfg, &keys(&cfg), &FormPostCallbackRequest::default()), "/");
        assert_eq!(form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, "forged", "")), "/");

        let expired = StateCodec::new(&cfg.providers, test_p8_pem(), -1);
        let state = expired.encode(&keys(&cfg)[1], SPA, "v", None);
        assert_eq!(form_post_redirect(&expired, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, "")), "/");

        // A genuine state, but for the provider that does not use form_post.
        let state = codec.encode(&keys(&cfg)[0], SPA, "v", None);
        assert_eq!(form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, "")), "/");

        // A genuine state whose callback_url is no longer allowlisted.
        let state = codec.encode(&keys(&cfg)[1], "https://evil.example/", "v", None);
        assert_eq!(form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, "")), "/");
    }

    /// A cancelled sign-in posts `error` and no code: back to the webapp, with
    /// nothing for it to exchange.
    #[test]
    fn an_apple_error_returns_to_the_webapp_without_a_code() {
        let cfg = config(vec![apple_provider("https://appleid.apple.com")]);
        let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);
        let state = codec.encode(&keys(&cfg)[0], SPA, "v", None);
        let req = FormPostCallbackRequest {
            state,
            error: "user_cancelled_authorize".to_string(),
            ..Default::default()
        };
        assert_eq!(form_post_redirect(&codec, &cfg, &keys(&cfg), &req), SPA);
    }

    /// Apple sends `user` on the first authorization only. Without it, or with
    /// an unparsable one, the login still proceeds — just with no name.
    #[test]
    fn a_missing_or_bad_user_field_still_hands_off_the_code() {
        let cfg = config(vec![apple_provider("https://appleid.apple.com")]);
        let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);
        for user in ["", "not json"] {
            let state = codec.encode(&keys(&cfg)[0], SPA, "v", None);
            let q = query_of(&form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, user)));
            assert_eq!(q["code"], APPLE_CODE);
            let payload = codec.decode(&q["state"]).unwrap();
            assert_eq!((payload.given_name, payload.family_name), (None, None));
        }
    }

    /// Re-sealing keeps the original issue time, so a state that survives the
    /// callback expires when it would have anyway.
    #[test]
    fn the_resealed_state_keeps_its_original_age() {
        let cfg = config(vec![apple_provider("https://appleid.apple.com")]);
        let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);
        let state = codec.encode(&keys(&cfg)[0], SPA, "v", None);
        let mut aged = codec.decode(&state).unwrap();
        aged.created_at -= 200;
        let aged_state = codec.seal(&aged);

        let q = query_of(&form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &aged_state, "")));
        assert_eq!(codec.decode(&q["state"]).unwrap().created_at, aged.created_at);
    }

    /// A callback_url that already has a query gets the handoff appended to it.
    #[test]
    fn the_handoff_appends_to_an_existing_query() {
        let cfg = config(vec![apple_provider("https://appleid.apple.com")]);
        let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);
        let state = codec.encode(&keys(&cfg)[0], "https://console.example/?cli=1", "v", None);
        let redirect = form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, ""));
        assert!(redirect.starts_with("https://console.example/?cli=1&code="), "got {redirect}");
    }

    /// oauth#60: a callback_url with a fragment gets the handoff in its query,
    /// before the fragment, which is kept; with or without a query already.
    #[test]
    fn the_handoff_goes_before_a_fragment() {
        for (callback, prefix) in [
            ("https://console.example/callback#screen", "https://console.example/callback?code="),
            ("https://console.example/callback?cli=1#screen", "https://console.example/callback?cli=1&code="),
        ] {
            let mut cfg = config(vec![apple_provider("https://appleid.apple.com")]);
            cfg.providers[0].allowed_redirect_uri_prefixes = vec![callback.to_string()];
            let codec = StateCodec::new(&cfg.providers, test_p8_pem(), 300);
            let state = codec.encode(&keys(&cfg)[0], callback, "v", None);
            let redirect = form_post_redirect(&codec, &cfg, &keys(&cfg), &form(APPLE_CODE, &state, ""));
            assert!(redirect.starts_with(prefix), "got {redirect}");
            let (url, fragment) = redirect.split_once('#').expect("the fragment is kept");
            assert_eq!(fragment, "screen", "got {redirect}");
            let q = query_of(url);
            assert_eq!(q["code"], APPLE_CODE, "got {redirect}");
            assert!(codec.decode(&q["state"]).is_ok(), "got {redirect}");
        }
    }

    /// The name from the state never overrides a claim the id_token carries,
    /// and nothing is added when there is no name.
    #[test]
    fn the_first_authorization_name_fills_only_missing_claims() {
        let payload = StatePayload {
            provider: ProviderKey::new(ProviderOwner::Fleet, &apple_provider(APPLE_ISSUER)),
            callback_url: SPA.to_string(),
            code_verifier: "v".to_string(),
            created_at: 0,
            session_id: None,
            given_name: Some("Ada".to_string()),
            family_name: None,
            leg: Leg::default(),
        };
        let mut claims = build_claims_struct(&HashMap::from([(
            "given_name".to_string(),
            json!("FromIdToken"),
        )]))
        .unwrap();
        add_first_authorization_name(&mut claims, &payload);
        assert_eq!(string_claim(&claims, "given_name"), Some("FromIdToken"));
        assert_eq!(string_claim(&claims, "name"), Some("Ada"));
        assert!(!claims.fields.contains_key("family_name"));

        let mut empty = wkt::Struct { fields: HashMap::new() };
        add_first_authorization_name(
            &mut empty,
            &StatePayload { given_name: None, ..payload },
        );
        assert!(empty.fields.is_empty());
    }

    /// The authorize URL of a provider without `apple` is unchanged: its own
    /// callback as redirect_uri and no response_mode.
    #[tokio::test]
    async fn a_plain_provider_is_not_sent_form_post() {
        let cfg = config(vec![plain_provider()]);
        let client = OidcClient::new(&cfg.providers, &[], 3600, test_p8_pem()).await.unwrap();
        let url = client.build_authorize_url(0, "s", "v", SPA, "", "", false).await.unwrap();
        let q = query_of(&url);
        assert_eq!(q["redirect_uri"], SPA);
        assert!(!q.contains_key("response_mode"), "got {url}");
    }

    /// The sign-up kill switch: a config with `enable` off yields no flow state,
    /// so a running instance that had sign-in on drops it on the next delivery.
    #[tokio::test]
    async fn enable_off_drops_the_flow_state() {
        let no_file = secrets_dir("enable-off").join("secrets.yaml");
        let mut cfg = config(vec![plain_provider()]);
        assert!(auth_state(&cfg, &[], &no_file).await.unwrap().is_some());

        cfg.enable = false;
        assert!(auth_state(&cfg, &[], &no_file).await.unwrap().is_none());
    }

    /// A directory of the test's own for a secrets file.
    fn secrets_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("oauth-secrets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A secrets file holding `p8` as apple_signin_key_p8, as the uni-config
    /// renders it: YAML at SECRETS_PATH.
    fn write_secrets_file(dir: &Path, p8: &str) -> std::path::PathBuf {
        let path = dir.join("secrets.yaml");
        let block: String = p8.lines().map(|l| format!("  {l}\n")).collect();
        std::fs::write(&path, format!("apple_signin_key_p8: |\n{block}")).unwrap();
        path
    }

    fn p8_env(p8: &str) -> HashMap<String, String> {
        HashMap::from([("PROTO_SERVICES_OAUTH_SECRETS_APPLE_SIGNIN_KEY_P8".to_string(), p8.to_string())])
    }

    /// tacplus 2.8's chassis delivers a service's Secrets as a file: the .p8
    /// is read from it at startup and the Apple provider it completes is
    /// offered.
    #[tokio::test]
    async fn the_p8_loads_from_the_secrets_file_at_startup() {
        let dir = secrets_dir("startup");
        let path = write_secrets_file(&dir, test_p8_pem());

        let secrets = load_secrets(&path, &HashMap::new()).expect("read the secrets file");
        assert_eq!(secrets.apple_signin_key_p8.trim_end(), test_p8_pem().trim_end());

        let cfg = config(vec![apple_provider("https://appleid.apple.com")]);
        let state = auth_state(&cfg, &[], &path).await.unwrap().expect("enabled");
        let offered: Vec<i32> = provider_infos(&state.config.providers, &state.keys).iter().map(|p| p.provider_index).collect();
        assert_eq!(offered, [0], "the .p8 from the file completes the Apple provider");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file is the deployment's secrets wherever it exists, the pod env
    /// ignored.
    #[test]
    fn the_secrets_file_wins_over_the_pod_env() {
        let dir = secrets_dir("wins");
        let path = write_secrets_file(&dir, "from-the-file");
        let secrets = load_secrets(&path, &p8_env("from-the-env")).unwrap();
        assert_eq!(secrets.apple_signin_key_p8.trim_end(), "from-the-file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Until the operator mounts the file, the env it renders is read.
    #[test]
    fn without_the_secrets_file_the_pod_env_is_read() {
        let missing = secrets_dir("env").join("secrets.yaml");
        let secrets = load_secrets(&missing, &p8_env("from-the-env")).unwrap();
        assert_eq!(secrets.apple_signin_key_p8, "from-the-env");
        assert_eq!(load_secrets(&missing, &HashMap::new()).unwrap(), Secrets::default());
    }

    /// A secrets file that is there but cannot be read refuses the config,
    /// naming the path, rather than starting without the operator's secrets.
    #[tokio::test]
    async fn an_unreadable_secrets_file_is_an_error_naming_it() {
        let dir = secrets_dir("unreadable");
        let path = dir.join("secrets.yaml");
        std::fs::create_dir_all(&path).unwrap();
        let err = auth_state(&config(vec![plain_provider()]), &[], &path).await.err().expect("refused");
        assert!(err.to_string().contains(&*path.to_string_lossy()), "got {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A provider that could never authenticate to its token endpoint is named
    /// with what is missing, and disabled on its own: the config still loads
    /// and every other provider is offered.
    #[tokio::test]
    async fn providers_missing_their_credential_are_disabled_alone() {
        let apple = apple_provider("https://appleid.apple.com");
        let err = crate::providers::credential_error(&apple, "").unwrap();
        assert!(err.contains("apple_signin_key_p8"), "got {err}");

        let mut no_secret = plain_provider();
        no_secret.client_secret.clear();
        let err = crate::providers::credential_error(&no_secret, test_p8_pem()).unwrap();
        assert!(err.contains("client_secret"), "got {err}");

        let state = flow_state(&config(vec![no_secret, plain_provider(), apple]), &[], "")
            .await
            .expect("one provider missing its credential does not refuse the config");
        let offered: Vec<i32> = provider_infos(&state.config.providers, &state.keys).iter().map(|p| p.provider_index).collect();
        assert_eq!(offered, [1]);
        let codec = &state.state_codec;
        let st = codec.encode(&state.keys[1], SPA, "v", None);
        assert!(check_callback_url(&state.config, 1, SPA).is_ok());
        assert!(state.oidc_client.build_authorize_url(1, &st, "v", SPA, "", "", false).await.is_ok());
        assert!(state.oidc_client.build_authorize_url(0, &st, "v", SPA, "", "", false).await.is_err());
    }

    /// An Apple provider has no static client secret, so the .p8 is what makes
    /// the state key secret. Pods sharing the Secret agree; a different (or
    /// missing) .p8 cannot decode the state.
    #[test]
    fn the_p8_keys_the_state_cipher() {
        let providers = vec![apple_provider("https://appleid.apple.com")];
        let state = StateCodec::new(&providers, test_p8_pem(), 300).encode(&keys(&config(providers.clone()))[0], SPA, "v", None);

        assert!(StateCodec::new(&providers, test_p8_pem(), 300).decode(&state).is_ok());
        assert!(StateCodec::new(&providers, "", 300).decode(&state).is_err());
        assert!(StateCodec::new(&providers, "another p8", 300).decode(&state).is_err());
    }
}

#[cfg(test)]
mod entra_signin_tests {
    //! Microsoft Entra ID (multi-tenant) against a fake Entra: discovery, token
    //! endpoint and JWKS served over real HTTP under the `common` path, so
    //! the authorize URL, the code exchange and the id_token verification against
    //! the per-directory issuer template all run for real. Only kernel's
    //! MintUserToken (it needs a cluster) is not called; the claims handed to it
    //! are checked.
    use super::apple_signin_tests::read_request;
    use super::idp_token_verification_tests::{now, signing_key, test_jwks};
    use super::*;
    use crate::oidc::classify_token_error;
    use crate::providers::ProviderOwner;
    use crate::signin_email::LookupError;
    use oauth_model::types::services::oauth::oauth::ClientAuth;
    use wkt::value::Kind;
    use serde_json::json;
    use std::sync::Mutex;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const CLIENT_ID: &str = "0a1b2c3d-1111-2222-3333-444455556666";
    const CLIENT_SECRET: &str = "entra-client-secret";
    const SPA: &str = "https://console.example/";
    const ENTRA_CODE: &str = "0.AXo-code-from-entra";
    const ENTRA_SUB: &str = "AAAAAAAAAAAAAAAAAAAAAIkzqFVrSaSaFHy782bbtaQ";
    const TID: &str = "72f988bf-86f1-41af-91ab-2d7cd011db47";
    const OTHER_TID: &str = "aaaabbbb-0000-cccc-1111-dddd2222eeee";
    /// The personal Microsoft account tenant; a `common` login can carry it.
    const MSA_TID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
    const EMAIL: &str = "ada@contoso.example";
    const TEMPLATE: &str = "https://login.microsoftonline.com/{tid}/v2.0";

    fn issuer_for(tid: &str) -> String {
        TEMPLATE.replace("{tid}", tid)
    }

    struct FakeEntra {
        /// The fake's base URL; the provider's discovery issuer and template
        /// hang off it the way they hang off login.microsoftonline.com.
        base: String,
        /// Every form POSTed to the token endpoint, in order.
        token_forms: Arc<Mutex<Vec<HashMap<String, String>>>>,
    }

    /// An Entra v2.0 id_token: `iss` per directory, `tid`, a pairwise `sub`,
    /// plus `extra` claims. Signed with the key the fake publishes.
    fn entra_id_token(iss: &str, tid: Option<&str>, extra: &[(&str, serde_json::Value)]) -> String {
        let mut t = token::Token::new();
        t.set_issuer(iss).unwrap();
        t.set_audience(CLIENT_ID).unwrap();
        t.set_subject(ENTRA_SUB).unwrap();
        t.set_issued_at(now()).unwrap();
        t.set_expiration(now() + 3600).unwrap();
        // Only so the chassis signer will sign; see `signed_id_token`.
        t.set_namespace("/").unwrap();
        if let Some(tid) = tid {
            t.set_custom_field("tid", json!(tid)).unwrap();
        }
        t.set_custom_field("ver", json!("2.0")).unwrap();
        for (k, v) in extra {
            t.set_custom_field(*k, v.clone()).unwrap();
        }
        t.sign(&signing_key()).unwrap();
        t.base64().unwrap().to_string()
    }

    /// What Microsoft's token endpoint says about a stale secret. The body
    /// must never reach the person; the tests look for this code in messages.
    const AADSTS_BAD_SECRET: &str = "AADSTS7000215: Invalid client secret provided.";
    const AADSTS_BAD_CODE: &str = "AADSTS70008: The provided authorization code has expired.";
    const AADSTS_NO_FEDERATED_RECORD: &str =
        "AADSTS700213: No matching federated identity record found for presented assertion.";

    /// The client assertion the recording kernel mints, which the fake Entra's
    /// federated credential trusts.
    const ENTRA_ASSERTION: &str = "kernel-minted-client-assertion";

    /// What Entra's token endpoint checks before it answers, and the RFC 6749
    /// error it answers with: the app's client secret, or else a client
    /// assertion its federated credential trusts (`invalid_client`), then the
    /// code and redirect_uri of the authorization it issued (`invalid_grant`).
    fn entra_accepts(form: &HashMap<String, String>) -> Result<(), (&'static str, serde_json::Value)> {
        let field = |k: &str| form.get(k).map(String::as_str).unwrap_or("");
        if form.contains_key("client_assertion") {
            if field("client_id") != CLIENT_ID
                || form.contains_key("client_secret")
                || field("client_assertion_type") != "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
                || field("client_assertion") != ENTRA_ASSERTION
            {
                return Err((
                    "401 Unauthorized",
                    json!({"error": "invalid_client", "error_description": AADSTS_NO_FEDERATED_RECORD, "error_codes": [700213]}),
                ));
            }
        } else if field("client_id") != CLIENT_ID || field("client_secret") != CLIENT_SECRET {
            return Err((
                "401 Unauthorized",
                json!({"error": "invalid_client", "error_description": AADSTS_BAD_SECRET, "error_codes": [7000215]}),
            ));
        }
        if field("grant_type") != "authorization_code"
            || field("code") != ENTRA_CODE
            || field("redirect_uri") != SPA
            || field("code_verifier").is_empty()
        {
            return Err((
                "400 Bad Request",
                json!({"error": "invalid_grant", "error_description": AADSTS_BAD_CODE, "error_codes": [70008]}),
            ));
        }
        Ok(())
    }

    /// `id_token` builds the token the endpoint returns, given the fake's base URL.
    async fn spawn_fake_entra(id_token: impl FnOnce(&str) -> String) -> FakeEntra {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let token_forms = Arc::new(Mutex::new(Vec::new()));

        let discovery = json!({
            "issuer": format!("{base}/{{tenantid}}/v2.0"),
            "authorization_endpoint": format!("{base}/common/oauth2/v2.0/authorize"),
            "token_endpoint": format!("{base}/common/oauth2/v2.0/token"),
            "jwks_uri": format!("{base}/common/discovery/v2.0/keys"),
            "end_session_endpoint": format!("{base}/common/oauth2/v2.0/logout"),
            // Microsoft lists ["RS256"]; the fake signs with the P-256 fixture
            // key, so it lists ES256 as well. A non-string entry is dropped,
            // not a failed discovery.
            "id_token_signing_alg_values_supported": ["RS256", "ES256", 256],
        })
        .to_string();
        // Microsoft-shaped: the published keys carry no `alg` (oauth#4), so
        // every flow below verifies through the discovery list.
        let keys: Vec<_> = test_jwks()
            .iter()
            .map(|k| {
                let mut v = k.to_json_value();
                v.as_object_mut().unwrap().remove("alg");
                v
            })
            .collect();
        let jwks = json!({ "keys": keys }).to_string();
        let id_token = id_token(&base);
        let forms = Arc::clone(&token_forms);

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (discovery, jwks, id_token, forms) =
                    (discovery.clone(), jwks.clone(), id_token.clone(), Arc::clone(&forms));
                tokio::spawn(async move {
                    let (path, body) = read_request(&mut sock).await;
                    let (status, resp) = match path.as_str() {
                        // Any directory's discovery: a tenant's sign-in IdP is
                        // configured with its own directory's issuer.
                        p if p.ends_with("/v2.0/.well-known/openid-configuration") => ("200 OK", discovery),
                        "/common/discovery/v2.0/keys" => ("200 OK", jwks),
                        "/common/oauth2/v2.0/token" => {
                            let form: HashMap<String, String> =
                                serde_urlencoded::from_str(&body).unwrap_or_default();
                            forms.lock().unwrap().push(form.clone());
                            match entra_accepts(&form) {
                                Ok(()) => {
                                    let resp = json!({
                                        "id_token": id_token,
                                        "access_token": "entra-access-token",
                                        "token_type": "Bearer",
                                        "expires_in": 3600,
                                    });
                                    ("200 OK", resp.to_string())
                                }
                                Err((status, error)) => (status, error.to_string()),
                            }
                        }
                        _ => ("404 Not Found", "{}".to_string()),
                    };
                    let out = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        FakeEntra { base, token_forms }
    }

    /// An Entra provider configured as the design says: discovery and JWKS from
    /// the `common` endpoint, the per-directory issuer as a template,
    /// and `email` trusted only with `xms_edov`.
    fn entra_provider(base: &str) -> ProviderConfig {
        ProviderConfig {
            enable: true,
            name: "microsoft".to_string(),
            issuer: format!("{base}/common/v2.0"),
            issuer_template: format!("{base}/{{tid}}/v2.0"),
            email_verified_claim: "xms_edov".to_string(),
            client_id: CLIENT_ID.to_string(),
            client_secret: CLIENT_SECRET.to_string(),
            allowed_redirect_uri_prefixes: vec![SPA.to_string()],
            ..Default::default()
        }
    }

    fn config(providers: Vec<ProviderConfig>) -> Config {
        Config {
            enable: true,
            providers,
            ..Default::default()
        }
    }

    fn query_of(url: &str) -> HashMap<String, String> {
        serde_urlencoded::from_str(url.split_once('?').map(|(_, q)| q).unwrap_or("")).unwrap()
    }

    fn string_claim<'a>(claims: &'a wkt::Struct, k: &str) -> Option<&'a str> {
        match claims.fields.get(k)?.kind.as_ref()? {
            Kind::StringValue(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn verify(token: &str) -> Result<HashMap<String, serde_json::Value>, tonic::Status> {
        verify_id_token(token, &test_jwks(), &[], TEMPLATE, CLIENT_ID)
    }

    /// The whole browser flow, in the order the browser drives it.
    #[tokio::test]
    async fn entra_sign_in_end_to_end_against_a_fake_entra() {
        let entra = spawn_fake_entra(|base| {
            entra_id_token(
                &format!("{base}/{TID}/v2.0"),
                Some(TID),
                &[
                    ("email", json!(EMAIL)),
                    ("xms_edov", json!(true)),
                    ("preferred_username", json!(EMAIL)),
                    ("oid", json!("00000000-0000-0000-66f3-3332eca7ea81")),
                ],
            )
        })
        .await;
        let cfg = config(vec![entra_provider(&entra.base)]);
        assert!(crate::providers::credential_error(&cfg.providers[0], "").is_none(), "a client_secret is all Entra needs");
        let client = OidcClient::new(&cfg.providers, &[], 3600, "").await.expect("oidc client");
        let codec = StateCodec::new(&cfg.providers, "", 300);

        // 1. Authorize: a plain query-mode OIDC redirect to the common
        //    endpoint, with the SPA as redirect_uri.
        check_callback_url(&cfg, 0, SPA).expect("SPA is allowlisted");
        let verifier = generate_code_verifier();
        let state = codec.encode(&ProviderKey::new(ProviderOwner::Fleet, &cfg.providers[0]), SPA, &verifier, None);
        let url = client
            .build_authorize_url(0, &state, &verifier, SPA, "", "", false)
            .await
            .expect("authorize URL from discovery");
        assert!(
            url.starts_with(&format!("{}/common/oauth2/v2.0/authorize?", entra.base)),
            "got {url}"
        );
        let q = query_of(&url);
        assert_eq!(q["redirect_uri"], SPA);
        assert_eq!(q["client_id"], CLIENT_ID);
        assert_eq!(q["scope"], "openid profile email");
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(!q.contains_key("response_mode"), "got {url}");

        // 2. MintCallbackTokens' steps, as it runs them: the code exchange with
        //    the static client secret (the fake rejects anything else), the
        //    id_token verified against the common JWKS and bound to the
        //    per-directory issuer and the app's client id, then the email gate.
        let payload = codec.decode(&state).unwrap();
        let tokens = client
            .exchange_code(0, ENTRA_CODE, &payload.code_verifier, &payload.callback_url, None)
            .await
            .expect("the fake Entra accepts the client secret");
        let sent = entra.token_forms.lock().unwrap().last().cloned().unwrap();
        assert_eq!(sent["redirect_uri"], SPA);
        assert_eq!(sent["code_verifier"], verifier);
        let jwks = client.fetch_jwks(0).await.expect("Entra JWKS");
        let algs = client.id_token_signing_algs(0).await.unwrap();
        assert!(jwks.iter().all(|k| k.alg.is_none()), "Entra's keys declare no alg");
        assert_eq!(algs, ["RS256", "ES256"], "the discovery list, non-strings dropped");
        let (iss, aud) = client.expected_claims(0).unwrap();
        assert_eq!(iss, format!("{}/{{tid}}/v2.0", entra.base), "the template, not the discovery issuer");
        assert_eq!(aud, CLIENT_ID);
        let mut id_claims = verify_id_token(tokens.id_token.as_deref().unwrap(), &jwks, &algs, &iss, &aud)
            .expect("Entra's id_token verifies against the template");
        drop_unverified_email(&mut id_claims, &cfg.providers[0].email_verified_claim, &cfg.providers[0].issuer_template);

        // 3. The claims handed to kernel: forwarded the way Google's are, with
        //    the directory's own issuer as origin_iss.
        let claims = build_claims_struct(&id_claims).unwrap();
        let tenant_issuer = format!("{}/{TID}/v2.0", entra.base);
        assert_eq!(string_claim(&claims, "origin_iss"), Some(tenant_issuer.as_str()));
        assert_eq!(string_claim(&claims, "origin_sub"), Some(ENTRA_SUB));
        assert_eq!(string_claim(&claims, "tid"), Some(TID));
        assert_eq!(string_claim(&claims, "email"), Some(EMAIL));
    }

    /// login_hint is a hint only. Authorize relays whatever address the caller
    /// typed, but the person who signs in is whoever the IDP's id_token names:
    /// a hint naming someone else never reaches the claims handed to kernel.
    #[tokio::test]
    async fn a_login_hint_never_decides_who_signs_in() {
        const HINT: &str = "attacker@example.com";
        let entra = spawn_fake_entra(|base| {
            entra_id_token(
                &format!("{base}/{TID}/v2.0"),
                Some(TID),
                &[("email", json!(EMAIL)), ("xms_edov", json!(true))],
            )
        })
        .await;
        let cfg = config(vec![entra_provider(&entra.base)]);
        let client = OidcClient::new(&cfg.providers, &[], 3600, "").await.expect("oidc client");
        let codec = StateCodec::new(&cfg.providers, "", 300);

        // 1. Authorize's steps, as it runs them, with a login_hint naming
        //    someone other than who will sign in.
        let req = AuthorizeRequest {
            provider_index: 0,
            callback_url: SPA.to_string(),
            login_hint: HINT.to_string(),
            ..Default::default()
        };
        check_callback_url(&cfg, req.provider_index, &req.callback_url).expect("SPA is allowlisted");
        let verifier = generate_code_verifier();
        let state = codec.encode(&ProviderKey::new(ProviderOwner::Fleet, &cfg.providers[0]), &req.callback_url, &verifier, None);
        let url = client
            .build_authorize_url(req.provider_index, &state, &verifier, &req.callback_url, &req.nonce, &req.login_hint, false)
            .await
            .expect("authorize URL from discovery");
        assert_eq!(query_of(&url)["login_hint"], HINT);

        // 2. MintCallbackTokens' steps, as it runs them.
        let payload = codec.decode(&state).unwrap();
        let tokens = client
            .exchange_code(0, ENTRA_CODE, &payload.code_verifier, &payload.callback_url, None)
            .await
            .expect("the fake Entra accepts the client secret");
        let jwks = client.fetch_jwks(0).await.expect("Entra JWKS");
        let algs = client.id_token_signing_algs(0).await.unwrap();
        let (iss, aud) = client.expected_claims(0).unwrap();
        let mut id_claims = verify_id_token(tokens.id_token.as_deref().unwrap(), &jwks, &algs, &iss, &aud)
            .expect("Entra's id_token verifies");
        drop_unverified_email(&mut id_claims, &cfg.providers[0].email_verified_claim, &cfg.providers[0].issuer_template);

        // 3. The claims handed to kernel name the id_token's subject, and the
        //    hint appears nowhere in them.
        let claims = build_claims_struct(&id_claims).unwrap();
        assert_eq!(string_claim(&claims, "origin_sub"), Some(ENTRA_SUB));
        assert_eq!(string_claim(&claims, "email"), Some(EMAIL));
        for (k, v) in &claims.fields {
            assert_ne!(v.kind, Some(Kind::StringValue(HINT.to_string())), "claim {k} carries the hint");
        }
    }

    /// The fake is not vacuous: a wrong client secret is refused, as Entra
    /// refuses it, and the exchange fails.
    #[tokio::test]
    async fn a_wrong_client_secret_is_refused() {
        let entra = spawn_fake_entra(|base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(TID), &[])).await;
        let mut p = entra_provider(&entra.base);
        p.client_secret = "stale-secret".to_string();
        let client = OidcClient::new(&[p], &[], 3600, "").await.unwrap();

        let err = client
            .exchange_code(0, ENTRA_CODE, "verifier", SPA, None)
            .await
            .expect_err("Entra must refuse a wrong secret");
        assert_eq!(err.kind, ExchangeErrorKind::Misconfigured, "got {err}");
        assert_eq!(err.reason, "invalid_client");
        assert_eq!(entra.token_forms.lock().unwrap().len(), 1);
    }

    /// A provider refusing this service's client is a misconfiguration, not an
    /// internal error: FAILED_PRECONDITION, naming the provider and the reason
    /// class, never the secret or what the provider answered.
    #[tokio::test]
    async fn invalid_client_answers_failed_precondition_naming_the_provider() {
        let entra = spawn_fake_entra(|base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(TID), &[])).await;
        let mut p = entra_provider(&entra.base);
        p.client_secret = "stale-secret".to_string();
        let client = OidcClient::new(&[p], &[], 3600, "").await.unwrap();

        let err = client.exchange_code(0, ENTRA_CODE, "verifier", SPA, None).await.unwrap_err();
        let status = exchange_status(err);
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "got {status:?}");
        let msg = status.message();
        assert!(msg.contains("microsoft") && msg.contains("invalid_client"), "got {msg}");
        for leak in ["stale-secret", "AADSTS", "error_description", "401"] {
            assert!(!msg.contains(leak), "{leak} leaked into {msg}");
        }
    }

    /// A refused code (expired, already redeemed) is the person's to retry:
    /// UNAUTHENTICATED, naming the provider.
    #[tokio::test]
    async fn invalid_grant_answers_unauthenticated() {
        let entra = spawn_fake_entra(|base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(TID), &[])).await;
        let client = OidcClient::new(&[entra_provider(&entra.base)], &[], 3600, "").await.unwrap();

        let err = client.exchange_code(0, "an-expired-code", "verifier", SPA, None).await.unwrap_err();
        assert_eq!(err.kind, ExchangeErrorKind::Refused, "got {err}");
        let status = exchange_status(err);
        assert_eq!(status.code(), tonic::Code::Unauthenticated, "got {status:?}");
        let msg = status.message();
        assert!(msg.contains("microsoft") && msg.contains("invalid_grant"), "got {msg}");
        assert!(!msg.contains("AADSTS") && !msg.contains(CLIENT_SECRET), "got {msg}");
    }

    /// A token endpoint nobody answers on is UNAVAILABLE.
    #[tokio::test]
    async fn an_unreachable_token_endpoint_answers_unavailable() {
        let entra = spawn_fake_entra(|base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(TID), &[])).await;
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = format!("http://{}/token", closed.local_addr().unwrap());
        drop(closed);
        let mut p = entra_provider(&entra.base);
        p.token_endpoint = dead;
        let client = OidcClient::new(&[p], &[], 3600, "").await.unwrap();

        let err = client.exchange_code(0, ENTRA_CODE, "verifier", SPA, None).await.unwrap_err();
        assert_eq!(err.kind, ExchangeErrorKind::Unavailable, "got {err}");
        let status = exchange_status(err);
        assert_eq!(status.code(), tonic::Code::Unavailable, "got {status:?}");
        assert!(status.message().contains("microsoft"), "got {}", status.message());
    }

    /// A 5xx carrying no RFC 6749 error is the provider unwell, not refusing.
    #[test]
    fn a_provider_5xx_is_unavailable_and_an_unknown_4xx_a_misconfiguration() {
        use reqwest::StatusCode;
        assert_eq!(classify_token_error(StatusCode::BAD_GATEWAY, b"<html>").0, ExchangeErrorKind::Unavailable);
        assert_eq!(classify_token_error(StatusCode::TOO_MANY_REQUESTS, b"").0, ExchangeErrorKind::Unavailable);
        assert_eq!(classify_token_error(StatusCode::NOT_FOUND, b"{}").0, ExchangeErrorKind::Misconfigured);
        // An error the provider makes up is not echoed as the reason.
        let (kind, reason) = classify_token_error(StatusCode::BAD_REQUEST, br#"{"error":"<script>"}"#);
        assert_eq!((kind, reason), (ExchangeErrorKind::Misconfigured, "unrecognized refusal"));
    }

    /// Any directory's token verifies against the template, including a
    /// personal Microsoft account's; its own issuer is what gets checked.
    #[test]
    fn a_token_from_any_directory_verifies_against_its_own_issuer() {
        for tid in [TID, OTHER_TID, MSA_TID] {
            let claims = verify(&entra_id_token(&issuer_for(tid), Some(tid), &[]))
                .unwrap_or_else(|e| panic!("tid {tid}: {}", e.message()));
            assert_eq!(claims["iss"], json!(issuer_for(tid)));
        }
    }

    /// A token naming one directory in `iss` and another in `tid` is refused:
    /// the template is filled from `tid` and must reproduce `iss` exactly.
    #[test]
    fn an_issuer_that_does_not_match_its_tid_is_refused() {
        let err = verify(&entra_id_token(&issuer_for(OTHER_TID), Some(TID), &[]))
            .expect_err("iss and tid must name the same directory");
        assert!(err.message().contains("issuer mismatch"), "got {}", err.message());

        // The un-substituted template, or the discovery issuer, is not an issuer.
        for iss in [TEMPLATE, "https://login.microsoftonline.com/common/v2.0"] {
            assert!(verify(&entra_id_token(iss, Some(TID), &[])).is_err(), "iss {iss}");
        }
        // Another IDP's issuer is still refused.
        assert!(verify(&entra_id_token("https://accounts.google.com", Some(TID), &[])).is_err());
    }

    /// `tid` is spliced into a URL, so anything but a GUID is refused before
    /// substitution — even when `iss` was built to match the result.
    #[test]
    fn a_missing_or_non_guid_tid_is_refused() {
        for tid in ["organizations", "common", "../evil", "72f988bf86f141af91ab2d7cd011db47", ""] {
            let err = verify(&entra_id_token(&issuer_for(tid), Some(tid), &[]))
                .expect_err("a non-GUID tid must be refused");
            assert!(err.message().contains("tid"), "tid {tid:?}: {}", err.message());
        }
        let err = verify(&entra_id_token(&issuer_for(TID), None, &[])).expect_err("no tid");
        assert!(err.message().contains("tid"), "got {}", err.message());

        // A numeric tid is not a string GUID either.
        let err = verify(&entra_id_token(&issuer_for("42"), None, &[("tid", json!(42))]))
            .expect_err("numeric tid");
        assert!(err.message().contains("tid"), "got {}", err.message());
    }

    #[test]
    fn guid_shape() {
        assert!(is_guid(TID));
        assert!(is_guid("72F988BF-86F1-41AF-91AB-2D7CD011DB47"));
        for s in [
            "",
            "72f988bf86f141af91ab2d7cd011db47",
            "{72f988bf-86f1-41af-91ab-2d7cd011db47}",
            "72f988bf-86f1-41af-91ab-2d7cd011db4",
            "72f988bf-86f1-41af-91ab-2d7cd011db47a",
            "72f988bf-86f1-41af-91ab_2d7cd011db47",
            "g2f988bf-86f1-41af-91ab-2d7cd011db47",
            "72f988bf-86f1-41af-91ab-2d7cd011db/7",
        ] {
            assert!(!is_guid(s), "{s:?}");
        }
    }

    /// A work directory's `email` survives only with `xms_edov` exactly `true`.
    /// Absent, false or a string drops it; `preferred_username` is never
    /// promoted in its place.
    #[test]
    fn email_is_forwarded_only_when_xms_edov_is_true() {
        let with = |edov: Option<serde_json::Value>| {
            let mut claims: HashMap<String, serde_json::Value> = HashMap::from([
                ("iss".to_string(), json!(issuer_for(TID))),
                ("tid".to_string(), json!(TID)),
                ("email".to_string(), json!(EMAIL)),
                ("preferred_username".to_string(), json!(EMAIL)),
            ]);
            if let Some(v) = edov {
                claims.insert("xms_edov".to_string(), v);
            }
            drop_unverified_email(&mut claims, "xms_edov", TEMPLATE);
            claims
        };

        assert_eq!(with(Some(json!(true)))["email"], json!(EMAIL));
        for edov in [None, Some(json!(false)), Some(json!("true")), Some(json!(1))] {
            let claims = with(edov.clone());
            assert!(!claims.contains_key("email"), "xms_edov {edov:?} must drop email");
            assert_eq!(claims["preferred_username"], json!(EMAIL), "left as it was, not promoted");
            let forwarded = build_claims_struct(&claims).unwrap();
            assert_eq!(string_claim(&forwarded, "email"), None);
        }

        // A provider with no email_verified_claim (Google, Keycloak) is unchanged.
        let mut claims = HashMap::from([("email".to_string(), json!(EMAIL))]);
        drop_unverified_email(&mut claims, "", "");
        assert_eq!(claims["email"], json!(EMAIL));
    }

    /// A personal Microsoft account through the `common` provider: its
    /// id_token, issued under the MSA tenant, verifies against the template,
    /// and with no `xms_edov` keeps its `email`, which then carries its domain.
    #[tokio::test]
    async fn an_msa_sign_in_through_common_keeps_its_email() {
        let entra = spawn_fake_entra(|base| {
            entra_id_token(&format!("{base}/{MSA_TID}/v2.0"), Some(MSA_TID), &[("email", json!("pat@outlook.example"))])
        })
        .await;
        let cfg = config(vec![entra_provider(&entra.base)]);
        let client = OidcClient::new(&cfg.providers, &[], 3600, "").await.expect("oidc client");
        let tokens = client
            .exchange_code(0, ENTRA_CODE, "verifier", SPA, None)
            .await
            .expect("the fake Entra accepts the client secret");
        let jwks = client.fetch_jwks(0).await.expect("Entra JWKS");
        let algs = client.id_token_signing_algs(0).await.unwrap();
        let (iss, aud) = client.expected_claims(0).unwrap();
        let mut id_claims = verify_id_token(tokens.id_token.as_deref().unwrap(), &jwks, &algs, &iss, &aud)
            .expect("an MSA id_token verifies against the template");
        let provider = &cfg.providers[0];
        drop_unverified_email(&mut id_claims, &provider.email_verified_claim, &provider.issuer_template);

        let mut claims = build_claims_struct(&id_claims).unwrap();
        add_provider_issuer(&mut claims, provider);
        add_email_domain(&mut claims, &provider.email_verified_claim);
        let msa_issuer = format!("{}/{MSA_TID}/v2.0", entra.base);
        assert_eq!(string_claim(&claims, "origin_iss"), Some(msa_issuer.as_str()));
        assert_eq!(string_claim(&claims, "provider_iss"), Some(format!("{}/common/v2.0", entra.base).as_str()));
        assert_eq!(string_claim(&claims, "email"), Some("pat@outlook.example"));
        assert_eq!(string_claim(&claims, "email_domain"), Some("outlook.example"));
    }

    /// The email gate per account kind: a work directory needs `xms_edov`
    /// true; a personal account without `xms_edov` keeps `email`, and one with
    /// it present is held to it.
    #[test]
    fn an_msa_without_xms_edov_keeps_email_and_a_work_directory_does_not() {
        let has_email = |tid: &str, edov: Option<serde_json::Value>| {
            let extra: Vec<_> = [("email", json!("pat@example.com"))]
                .into_iter()
                .chain(edov.map(|v| ("xms_edov", v)))
                .collect();
            let claims = callback_claims(tid, &extra);
            let email = string_claim(&claims, "email").is_some();
            assert_eq!(email, string_claim(&claims, "email_domain") == Some("example.com"), "tid {tid}");
            email
        };
        assert!(!has_email(TID, None), "work, no xms_edov");
        assert!(!has_email(TID, Some(json!(false))), "work, xms_edov false");
        assert!(has_email(TID, Some(json!(true))), "work, xms_edov true");
        assert!(has_email(MSA_TID, None), "MSA, no xms_edov");
        assert!(!has_email(MSA_TID, Some(json!(false))), "MSA, xms_edov false");
        assert!(has_email(MSA_TID, Some(json!(true))), "MSA, xms_edov true");
    }

    /// A work directory cannot pass as a personal account: a token naming the
    /// MSA tenant in `tid` under its own `iss` fails verification, and the
    /// exemption reads the verified `iss`, so a forged `tid` alone changes
    /// nothing. Nor does the MSA issuer exempt a provider with no template.
    #[test]
    fn the_msa_exemption_keys_on_the_verified_issuer_not_tid() {
        let err = verify(&entra_id_token(&issuer_for(TID), Some(MSA_TID), &[("email", json!(EMAIL))]))
            .expect_err("a work issuer with the MSA tid must be refused");
        assert!(err.message().contains("issuer mismatch"), "got {}", err.message());

        let forged = || {
            HashMap::from([
                ("iss".to_string(), json!(issuer_for(TID))),
                ("tid".to_string(), json!(MSA_TID)),
                ("email".to_string(), json!(EMAIL)),
            ])
        };
        let mut claims = forged();
        drop_unverified_email(&mut claims, "xms_edov", TEMPLATE);
        assert!(!claims.contains_key("email"), "a forged tid must not exempt a work token");

        let mut claims = forged();
        claims.insert("iss".to_string(), json!(issuer_for(MSA_TID)));
        drop_unverified_email(&mut claims, "xms_edov", "");
        assert!(!claims.contains_key("email"), "no template, no exemption");
    }

    /// A login through the `common` provider: `origin_iss` is the
    /// directory's own issuer, `provider_iss` the configured one a tenant claim
    /// matcher names. An id_token's own `provider_iss` does not survive.
    #[test]
    fn a_common_login_carries_the_configured_issuer_as_provider_iss() {
        let provider = entra_provider("https://login.microsoftonline.com");
        let id_claims = verify(&entra_id_token(
            &issuer_for(TID),
            Some(TID),
            &[("provider_iss", json!("https://evil.example"))],
        ))
        .unwrap();

        let mut claims = build_claims_struct(&id_claims).unwrap();
        add_provider_issuer(&mut claims, &provider);

        assert_eq!(
            string_claim(&claims, "provider_iss"),
            Some("https://login.microsoftonline.com/common/v2.0")
        );
        assert_eq!(string_claim(&claims, "origin_iss"), Some(issuer_for(TID).as_str()));
        assert_eq!(string_claim(&claims, "tid"), Some(TID));
    }

    /// MintCallbackTokens' claim steps for directory `tid`'s Entra id_token with `extra`
    /// claims: verify, the email gate, the forwarded claims, then the
    /// synthesized `provider_iss` and `email_domain`.
    fn callback_claims(tid: &str, extra: &[(&str, serde_json::Value)]) -> wkt::Struct {
        let provider = entra_provider("https://login.microsoftonline.com");
        let mut id_claims = verify(&entra_id_token(&issuer_for(tid), Some(tid), extra)).unwrap();
        drop_unverified_email(&mut id_claims, &provider.email_verified_claim, &provider.issuer_template);
        let mut claims = build_claims_struct(&id_claims).unwrap();
        add_provider_issuer(&mut claims, &provider);
        add_email_domain(&mut claims, &provider.email_verified_claim);
        claims
    }

    /// A provider with no `email_verified_claim` (Google, Apple, Keycloak):
    /// `email_domain` needs the standard `email_verified`, bool or Apple's
    /// string, and is absent without it while `email` is still forwarded.
    #[test]
    fn without_a_verified_claim_the_domain_needs_standard_email_verified() {
        let with = |verified: Option<serde_json::Value>| {
            let mut claims = build_claims_struct(&HashMap::from_iter(
                [("email".to_string(), json!("pat@example.com"))]
                    .into_iter()
                    .chain(verified.map(|v| ("email_verified".to_string(), v))),
            ))
            .unwrap();
            add_email_domain(&mut claims, "");
            claims
        };
        assert_eq!(string_claim(&with(Some(json!(true))), "email_domain"), Some("example.com"));
        assert_eq!(string_claim(&with(Some(json!("true"))), "email_domain"), Some("example.com"));
        for unverified in [Some(json!(false)), Some(json!("false")), None] {
            let claims = with(unverified);
            assert!(!claims.fields.contains_key("email_domain"));
            assert_eq!(string_claim(&claims, "email"), Some("pat@example.com"));
        }
    }

    /// A verified email carries its lowercased domain as `email_domain`.
    #[test]
    fn a_verified_email_carries_its_lowercased_domain() {
        let claims = callback_claims(TID, &[("email", json!("Pat@Example.COM")), ("xms_edov", json!(true))]);
        assert_eq!(string_claim(&claims, "email_domain"), Some("example.com"));
    }

    /// An unverified email is dropped, and so no `email_domain` is set.
    #[test]
    fn an_unverified_email_carries_no_email_domain() {
        let claims = callback_claims(TID, &[("email", json!("pat@example.com")), ("xms_edov", json!(false))]);
        assert_eq!(string_claim(&claims, "email"), None);
        assert!(!claims.fields.contains_key("email_domain"));
    }

    /// An IdP's own `email_domain` never survives: the claim is the verified
    /// email's domain.
    #[test]
    fn an_idp_supplied_email_domain_is_replaced_by_the_verified_one() {
        let claims = callback_claims(TID, &[
            ("email", json!("pat@attacker.com")),
            ("xms_edov", json!(true)),
            ("email_domain", json!("victim.com")),
        ]);
        assert_eq!(string_claim(&claims, "email_domain"), Some("attacker.com"));
    }

    /// An IdP's own `email_domain` with an unverified email is removed, not
    /// forwarded.
    #[test]
    fn an_idp_supplied_email_domain_without_a_verified_email_is_absent() {
        let claims = callback_claims(TID, &[
            ("email", json!("pat@attacker.com")),
            ("email_domain", json!("victim.com")),
        ]);
        assert!(!claims.fields.contains_key("email_domain"));
    }

    /// The cached re-auth reads the login's claims back off the Schematic
    /// token kernel minted, so a claim-matched tenant (Google `hd` on
    /// `provider_iss`) resolves on that path too. Schematic's own claims are
    /// not handed back to OPA as if they came from the IdP: `tid` among them,
    /// kernel's tid of the token's tenant, not the Entra directory's, which
    /// arrives as `origin_tid` (kernel#79).
    #[test]
    fn the_reauth_path_forwards_the_login_claims_from_the_schematic_token() {
        let mut t = token::Token::new();
        t.set_issuer("kernel").unwrap();
        t.set_subject(ENTRA_SUB).unwrap();
        t.set_namespace("/tenants/contoso").unwrap();
        t.set_token_use("refresh").unwrap();
        t.set_azp("oauth").unwrap();
        t.set_entitlements(&["KERNEL_ANY"]).unwrap();
        t.set_tid("k7x2m9qa").unwrap();
        for (k, v) in [
            ("typ", json!("refresh")),
            ("origin_iss", json!(issuer_for(TID))),
            ("origin_sub", json!(ENTRA_SUB)),
            ("origin_tid", json!(TID)),
            ("provider_iss", json!("https://login.microsoftonline.com/common/v2.0")),
            ("hd", json!("contoso.example")),
            ("email", json!(EMAIL)),
            ("groups", json!(["admins"])),
        ] {
            t.set_custom_field(k, v).unwrap();
        }

        let claims = reauth_claims(&t, ENTRA_SUB);

        assert_eq!(string_claim(&claims, "sub"), Some(ENTRA_SUB));
        assert_eq!(
            string_claim(&claims, "provider_iss"),
            Some("https://login.microsoftonline.com/common/v2.0")
        );
        assert_eq!(string_claim(&claims, "origin_iss"), Some(issuer_for(TID).as_str()));
        assert_eq!(string_claim(&claims, "origin_sub"), Some(ENTRA_SUB));
        assert_eq!(string_claim(&claims, "origin_tid"), Some(TID));
        assert_eq!(string_claim(&claims, "hd"), Some("contoso.example"));
        assert_eq!(string_claim(&claims, "email"), Some(EMAIL));
        assert!(matches!(
            claims.fields["groups"].kind.as_ref(),
            Some(Kind::ListValue(l)) if l.values.len() == 1
        ));
        for schematic in ["iss", "namespace", "token_use", "azp", "entitlements", "typ", "tid"] {
            assert!(!claims.fields.contains_key(schematic), "{schematic} must not be forwarded");
        }
    }

    /// A provider without a template keeps its fixed issuer: the discovery
    /// issuer is what its tokens are bound to.
    #[tokio::test]
    async fn a_provider_without_a_template_is_bound_to_its_issuer() {
        let mut p = entra_provider("https://127.0.0.1:1");
        p.issuer_template.clear();
        p.authorization_endpoint = "https://idp.test/auth".to_string();
        let client = OidcClient::new(&[p], &[], 3600, "").await.unwrap();
        let (iss, _) = client.expected_claims(0).unwrap();
        assert_eq!(iss, "https://127.0.0.1:1/common/v2.0");
    }

    /// Kernel as the handler tests see it: it records every request that
    /// reaches it and mints a session only for a confirmed binding.
    #[derive(Default)]
    struct RecordingKernel {
        mints: Mutex<Vec<MintUserTokenRequest>>,
        /// Every binding view or confirmation request that reached kernel.
        bound: Mutex<Vec<MintBoundSignInRequest>>,
        /// Set to refuse every binding request with this status code.
        refuse_bound: Option<tonic::Code>,
        /// Each client assertion asked for: its audience and trace_id.
        assertions: Mutex<Vec<(String, String)>>,
        /// Set to refuse every client assertion with this code.
        refuse_assertions: Option<tonic::Code>,
        broker: Mutex<Vec<CliTokenBrokerRequest>>,
    }

    #[tonic::async_trait]
    impl Kernel for RecordingKernel {
        async fn mint_user_token(&self, req: &MintUserTokenRequest) -> Result<TokenMintResponse, tonic::Status> {
            self.mints.lock().unwrap().push(req.clone());
            Ok(TokenMintResponse::default())
        }

        async fn mint_bound_sign_in(&self, req: &MintBoundSignInRequest) -> Result<MintBoundSignInResponse, tonic::Status> {
            self.bound.lock().unwrap().push(req.clone());
            if let Some(code) = self.refuse_bound {
                return Err(tonic::Status::new(code, "unknown binding transaction"));
            }
            let issued_at = unix_now();
            let token = |base64: &str, lifetime: i64| oauth_model::types::sys::token::token::Token {
                base64: base64.to_string(),
                payload: HashMap::from([("exp".to_string(), (issued_at + lifetime).to_string())]),
                ..Default::default()
            };
            let mut resp = MintBoundSignInResponse {
                tenant_namespace: CONTOSO.to_string(),
                company_email: "ada@contoso.example".to_string(),
                tokens: req.confirm.then(|| TokenMintResponse {
                    access_token: Some(token("access", 3600)),
                    refresh_token: Some(token("refresh", 86400)),
                    ..Default::default()
                }),
                ..Default::default()
            };
            if !req.skip_personal {
                resp.personal_idp_id = "google".to_string();
                resp.personal_email = "ada@gmail.example".to_string();
                resp.personal_has_account = true;
            }
            Ok(resp)
        }

        async fn mint_client_assertion(&self, audience: &str, trace_id: &str) -> Result<String, tonic::Status> {
            self.assertions.lock().unwrap().push((audience.to_string(), trace_id.to_string()));
            match self.refuse_assertions {
                Some(code) => Err(tonic::Status::new(code, "audience not in the delegate's external_audiences")),
                None => Ok(ENTRA_ASSERTION.to_string()),
            }
        }

        async fn broker_send(&self, msg: &CliTokenBrokerRequest) -> Result<(), tonic::Status> {
            self.broker.lock().unwrap().push(msg.clone());
            Ok(())
        }
    }

    /// No DNS and no WebFinger: the callback looks up neither.
    struct NoLookups;

    #[tonic::async_trait]
    impl DnsResolver for NoLookups {
        async fn mx(&self, _domain: &str) -> Result<Vec<(u16, String)>, String> {
            Err("no lookups in this test".to_string())
        }
        async fn txt(&self, _name: &str) -> Result<Vec<String>, LookupError> {
            Err(LookupError::Failed("no lookups in this test".to_string()))
        }
    }

    #[tonic::async_trait]
    impl IssuerFinder for NoLookups {
        async fn issuer(&self, _domain: &str, _email: &str) -> Option<String> {
            None
        }
    }

    const TRACE_ID: &str = "trace-inbound-7f3a";

    /// Run MintCallbackTokens against the fake Entra for a login whose state
    /// carries `session_id`, the request carrying TRACE_ID, and answer what
    /// reached kernel.
    async fn run_callback(session_id: Option<&str>) -> RecordingKernel {
        let (kernel, result, _) = callback_with(RecordingKernel::default(), entra_provider, session_id).await;
        result.expect("the callback completes");
        kernel
    }

    /// An Entra provider that authenticates with a kernel-minted client
    /// assertion, no secret.
    fn federated_entra_provider(base: &str) -> ProviderConfig {
        ProviderConfig {
            client_secret: String::new(),
            client_auth: ClientAuth::Federated as i32,
            ..entra_provider(base)
        }
    }

    /// Run MintCallbackTokens against the fake Entra, with `provider` its
    /// provider 0, `kernel` as kernel and the request carrying TRACE_ID; answer
    /// what reached kernel, the callback's result and the forms the fake's
    /// token endpoint was sent. A disabled provider with a client secret keys
    /// the state, as Google's does in the fleet.
    async fn callback_with(
        kernel: RecordingKernel,
        provider: fn(&str) -> ProviderConfig,
        session_id: Option<&str>,
    ) -> (RecordingKernel, Result<CallbackResponse, tonic::Status>, Vec<HashMap<String, String>>) {
        let entra = spawn_fake_entra(|base| {
            entra_id_token(
                &format!("{base}/{TID}/v2.0"),
                Some(TID),
                &[("email", json!(EMAIL)), ("xms_edov", json!(true))],
            )
        })
        .await;
        let kernel = Arc::new(kernel);
        let auth = AuthImpl::with_kernel(
            Arc::clone(&kernel) as Arc<dyn Kernel>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoLookups),
            Arc::new(NoLookups),
        );
        let keying = ProviderConfig { enable: false, name: "google".to_string(), ..entra_provider("https://accounts.google.com") };
        auth.apply_config(&config(vec![provider(&entra.base), keying])).await.unwrap();
        let state = {
            let guard = auth.flow.state.read().await;
            let s = guard.as_ref().unwrap();
            s.state_codec.encode(&s.keys[0], SPA, &generate_code_verifier(), session_id)
        };

        let result = auth
            .mint_callback_tokens(
                None,
                CallbackRequest {
                    code: ENTRA_CODE.to_string(),
                    state,
                    trace_id: TRACE_ID.to_string(),
                    ..Default::default()
                },
            )
            .await;
        drop(auth);
        let forms = entra.token_forms.lock().unwrap().clone();
        (Arc::into_inner(kernel).unwrap(), result, forms)
    }

    /// Trace propagation (looper#51): a federated provider's client assertion,
    /// which the callback has kernel mint for its token exchange, is asked for
    /// with the callback's trace_id. It goes to the token endpoint in place of
    /// a secret, and Entra's federated credential accepts it.
    #[tokio::test]
    async fn the_callback_trace_id_arrives_on_mint_client_assertion() {
        let (kernel, result, forms) =
            callback_with(RecordingKernel::default(), federated_entra_provider, None).await;
        result.expect("the fake Entra trusts the kernel-minted assertion");
        assert_eq!(
            kernel.assertions.into_inner().unwrap(),
            [("api://AzureADTokenExchange".to_string(), TRACE_ID.to_string())]
        );
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0]["client_assertion"], ENTRA_ASSERTION);
        assert_eq!(forms[0]["client_assertion_type"], "urn:ietf:params:oauth:client-assertion-type:jwt-bearer");
        assert!(!forms[0].contains_key("client_secret"), "a federated provider sends no secret: {:?}", forms[0]);
        let mints = kernel.mints.into_inner().unwrap();
        assert_eq!(mints.len(), 1, "the sign-in completes");
        assert_eq!(mints[0].subject, ENTRA_SUB);
    }

    /// A provider with a secret has no assertion minted.
    #[tokio::test]
    async fn a_secret_provider_mints_no_client_assertion() {
        let kernel = run_callback(None).await;
        assert!(kernel.assertions.into_inner().unwrap().is_empty());
    }

    /// Kernel refusing the assertion (oauth's delegate does not list the
    /// audience) is the operator's to fix: FAILED_PRECONDITION, as a refused
    /// secret is, and nothing reaches Entra or MintUserToken.
    #[tokio::test]
    async fn a_refused_client_assertion_stops_the_sign_in() {
        let kernel = RecordingKernel { refuse_assertions: Some(tonic::Code::PermissionDenied), ..Default::default() };
        let (kernel, result, forms) = callback_with(kernel, federated_entra_provider, None).await;
        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status:?}");
        assert!(status.message().contains("client assertion not minted"), "{status:?}");
        assert!(forms.is_empty(), "nothing is sent to the token endpoint");
        assert!(kernel.mints.into_inner().unwrap().is_empty());
    }

    /// Entra not trusting the assertion (no federated credential matches its
    /// issuer, subject and audience) is invalid_client: FAILED_PRECONDITION.
    #[tokio::test]
    async fn an_untrusted_client_assertion_is_misconfigured() {
        let entra = spawn_fake_entra(|base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(TID), &[])).await;
        let client = OidcClient::new(&[federated_entra_provider(&entra.base)], &[], 3600, "").await.unwrap();
        let err = client.exchange_code(0, ENTRA_CODE, "verifier", SPA, Some("another-issuers-token")).await.unwrap_err();
        assert_eq!(err.kind, ExchangeErrorKind::Misconfigured, "got {err}");
        assert_eq!(err.reason, "invalid_client");
        assert_eq!(exchange_status(err).code(), tonic::Code::FailedPrecondition);
    }

    /// A federated provider never falls back to a secret: without its
    /// assertion nothing is sent.
    #[tokio::test]
    async fn a_federated_exchange_without_an_assertion_sends_nothing() {
        let entra = spawn_fake_entra(|base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(TID), &[])).await;
        let p = ProviderConfig { client_secret: CLIENT_SECRET.to_string(), ..federated_entra_provider(&entra.base) };
        let client = OidcClient::new(&[p], &[], 3600, "").await.unwrap();
        let err = client.exchange_code(0, ENTRA_CODE, "verifier", SPA, None).await.unwrap_err();
        assert_eq!(err.kind, ExchangeErrorKind::Internal, "got {err}");
        assert!(entra.token_forms.lock().unwrap().is_empty());
    }

    /// The assertion's audience: Entra's global one unless the provider
    /// names another (a sovereign cloud's); none for a secret provider.
    #[tokio::test]
    async fn the_client_assertion_audience_defaults_to_entras() {
        let base = "https://127.0.0.1:1";
        let other = ProviderConfig {
            client_assertion_audience: "api://AzureADTokenExchangeUSGov".to_string(),
            ..federated_entra_provider(base)
        };
        let client = OidcClient::new(&[federated_entra_provider(base), other, entra_provider(base)], &[], 3600, "")
            .await
            .unwrap();
        assert_eq!(client.client_assertion_audience(0).as_deref(), Some("api://AzureADTokenExchange"));
        assert_eq!(client.client_assertion_audience(1).as_deref(), Some("api://AzureADTokenExchangeUSGov"));
        assert_eq!(client.client_assertion_audience(2), None);
    }

    /// Federated providers alone leave no secret to key the sign-in state:
    /// the config is refused, not keyed with a constant.
    #[tokio::test]
    async fn federated_providers_alone_cannot_key_the_state() {
        let auth = AuthImpl::with_kernel(
            Arc::new(RecordingKernel::default()),
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoLookups),
            Arc::new(NoLookups),
        );
        let err = auth.apply_config(&config(vec![federated_entra_provider("https://127.0.0.1:1")])).await.unwrap_err();
        assert!(err.to_string().contains("no secret keys the sign-in state"), "{err}");
        assert!(auth.flow.state.read().await.is_none());
    }

    /// Trace propagation (looper#51): the MintUserToken request the callback
    /// sends kernel carries the callback's trace_id.
    #[tokio::test]
    async fn the_callback_trace_id_arrives_on_mint_user_token() {
        let kernel = run_callback(None).await;
        let mints = kernel.mints.into_inner().unwrap();
        assert_eq!(mints.len(), 1);
        assert_eq!(mints[0].trace_id, TRACE_ID);
        assert_eq!(mints[0].subject, ENTRA_SUB);
        assert!(kernel.broker.into_inner().unwrap().is_empty(), "a browser login completes no nonce");
    }

    /// Trace propagation (looper#51): a CLI login's CompleteNonce, sent on
    /// kernel's CliTokenBroker stream, carries the callback's trace_id, on the
    /// stream message and on the CompleteNonce inside it.
    #[tokio::test]
    async fn the_callback_trace_id_arrives_on_complete_nonce() {
        let kernel = run_callback(Some("nonce-1")).await;
        let mut sent = kernel.broker.into_inner().unwrap();
        assert_eq!(sent.len(), 1);
        let msg = sent.remove(0);
        assert_eq!(msg.trace_id, TRACE_ID);
        let Some(cli_token_broker_request::Msg::CompleteNonce(complete)) = msg.msg else {
            panic!("expected a CompleteNonce, got {:?}", msg.msg);
        };
        assert_eq!(complete.trace_id, TRACE_ID);
        assert_eq!(complete.nonce, "nonce-1");
        assert_eq!(complete.subject, ENTRA_SUB);
    }

    /// Trace propagation (looper#51): the CompleteNonce BrokerCliAuth sends for
    /// an already signed-in caller carries the request's trace_id, on the
    /// stream message and on the CompleteNonce inside it.
    #[tokio::test]
    async fn the_broker_cli_auth_trace_id_arrives_on_complete_nonce() {
        let kernel = Arc::new(RecordingKernel::default());
        let pending = Arc::new(RwLock::new(HashMap::new()));
        let (tx, _rx) = oneshot::channel::<String>();
        pending.write().await.insert("nonce-1".to_string(), tx);
        let auth = AuthImpl::with_kernel(
            Arc::clone(&kernel) as Arc<dyn Kernel>,
            pending,
            Arc::new(NoLookups),
            Arc::new(NoLookups),
        );
        let mut t = token::Token::new();
        t.set_issuer("kernel").unwrap();
        t.set_subject(ENTRA_SUB).unwrap();
        let caller = servicemanager::auth::Caller::new(t, "req-1".to_string());

        auth.broker_cli_auth(
            Some(&caller),
            CompleteCliAuthRequest {
                session_id: "nonce-1".to_string(),
                trace_id: TRACE_ID.to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("BrokerCliAuth completes a pending session");
        drop(auth);

        let mut sent = Arc::into_inner(kernel).unwrap().broker.into_inner().unwrap();
        assert_eq!(sent.len(), 1);
        let msg = sent.remove(0);
        assert_eq!(msg.trace_id, TRACE_ID);
        let Some(cli_token_broker_request::Msg::CompleteNonce(complete)) = msg.msg else {
            panic!("expected a CompleteNonce, got {:?}", msg.msg);
        };
        assert_eq!(complete.trace_id, TRACE_ID);
        assert_eq!(complete.nonce, "nonce-1");
        assert_eq!(complete.subject, ENTRA_SUB);
    }

    // ------------------------------------------------------------------
    // Sign-in design (#15): per-tenant OIDC IdPs, the Custom domain lookup,
    // the personal leg of the binding step and of linking.
    // ------------------------------------------------------------------

    use oauth_model::types::generated::tenant_config::tenant_config::TenantConfig;
    use oauth_model::types::services::oauth::oauth::OAuthTenantConfig;
    use oauth_model::types::sys::signin::signin::{Domain, DomainState, IdpProtocol};

    const TXN: &str = "txn-0123456789abcdef0123456789abcdef";
    const CONTOSO: &str = "/tenants/contoso";
    const OID: &str = "00000000-0000-0000-66f3-3332eca7ea81";

    /// Contoso's sign-in configuration: its own Entra directory (the fake's,
    /// TID) as its authorized IdP, keyed on `oid`, and `domains`.
    fn contoso_signin(base: &str, domains: Vec<Domain>) -> OAuthTenantConfig {
        OAuthTenantConfig {
            signin: Some(SigninTenant {
                idp: Some(OidcIdp {
                    protocol: IdpProtocol::Oidc as i32,
                    issuer: format!("{base}/{TID}/v2.0"),
                    client_id: CLIENT_ID.to_string(),
                    multi_tenant: true,
                    idp_tenant: TID.to_string(),
                    subject_claim: "oid".to_string(),
                    subject_non_reassignable: true,
                    ..Default::default()
                }),
                domains,
                dns_lapse_grace_seconds: 3600,
                ..Default::default()
            }),
            signin_idp_client_secret: CLIENT_SECRET.to_string(),
            ..Default::default()
        }
    }

    fn verified(name: &str) -> Domain {
        Domain { name: name.to_string(), state: DomainState::Verified as i32, ..Default::default() }
    }

    fn entries(slices: Vec<(&str, OAuthTenantConfig)>) -> HashMap<String, TenantConfigEntry> {
        slices
            .into_iter()
            .map(|(t, oauth)| {
                let entry = TenantConfigEntry {
                    tenant_name: t.to_string(),
                    config: Some(TenantConfig { oauth: Some(oauth), ..Default::default() }),
                    ..Default::default()
                };
                (t.to_string(), entry)
            })
            .collect()
    }

    /// An AuthImpl over the fake Entra, which answers with an id_token from
    /// directory TID with `tid` and `extra`: the fake as the fleet-wide
    /// provider 0, a disabled keying provider 1, then the tenant slices'.
    async fn harness(
        tid: &str,
        extra: Vec<(&'static str, serde_json::Value)>,
        slices: impl FnOnce(&str) -> Vec<(&'static str, OAuthTenantConfig)>,
    ) -> (FakeEntra, Arc<RecordingKernel>, AuthImpl) {
        harness_with(tid, extra, slices, Arc::new(NoLookups)).await
    }

    /// `harness`, its DNS and WebFinger answered by `lookups`.
    async fn harness_with<L: DnsResolver + IssuerFinder + 'static>(
        tid: &str,
        extra: Vec<(&'static str, serde_json::Value)>,
        slices: impl FnOnce(&str) -> Vec<(&'static str, OAuthTenantConfig)>,
        lookups: Arc<L>,
    ) -> (FakeEntra, Arc<RecordingKernel>, AuthImpl) {
        let tid = tid.to_string();
        let entra = spawn_fake_entra(move |base| entra_id_token(&format!("{base}/{TID}/v2.0"), Some(&tid), &extra)).await;
        let kernel = Arc::new(RecordingKernel::default());
        let auth = AuthImpl::with_kernel(
            Arc::clone(&kernel) as Arc<dyn Kernel>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::clone(&lookups) as Arc<dyn DnsResolver>,
            lookups,
        );
        auth.set_tenant_configs(&entries(slices(&entra.base)));
        let keying = ProviderConfig { enable: false, name: "google".to_string(), ..entra_provider("https://accounts.google.com") };
        let cfg = Config {
            tenant_redirect_uri_prefixes: vec![SPA.to_string()],
            nonce_expire_seconds: 300,
            ..config(vec![entra_provider(&entra.base), keying])
        };
        auth.apply_config(&cfg).await.unwrap();
        (entra, kernel, auth)
    }

    /// The index of the first provider `owner` holds.
    async fn index_of(auth: &AuthImpl, owner: &ProviderOwner) -> usize {
        let guard = auth.flow.state.read().await;
        guard.as_ref().unwrap().keys.iter().position(|k| &k.owner == owner).expect("the provider is offered")
    }

    /// MintCallbackTokens for a state sealed for provider `index` with `leg`,
    /// `created_at` seconds ago.
    async fn callback_for(auth: &AuthImpl, index: usize, leg: Leg, age: i64) -> Result<CallbackResponse, tonic::Status> {
        let state = {
            let guard = auth.flow.state.read().await;
            let s = guard.as_ref().unwrap();
            let sealed = s.state_codec.encode_leg(&s.keys[index], SPA, &generate_code_verifier(), None, leg);
            let mut payload = s.state_codec.decode(&sealed).unwrap();
            payload.created_at -= age;
            s.state_codec.seal(&payload)
        };
        auth.mint_callback_tokens(
            None,
            CallbackRequest { code: ENTRA_CODE.to_string(), state, trace_id: TRACE_ID.to_string(), ..Default::default() },
        )
        .await
    }

    fn binding_leg(nonce: &str) -> Leg {
        Leg { nonce: Some(nonce.to_string()), transaction_id: Some(TXN.to_string()), kind: SignInLeg::Binding as i32 }
    }

    /// Set up Contoso's fake IdP with the binding nonce and a fresh authentication time.
    async fn binding_harness() -> (FakeEntra, Arc<RecordingKernel>, AuthImpl) {
        let extra = vec![("oid", json!(OID)), ("nonce", json!("leg-nonce")), ("auth_time", json!(now()))];
        harness(TID, extra, |base| vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example")]))]).await
    }

    /// Run the callback that opens the test transaction through Contoso's IdP.
    async fn company_callback(auth: &AuthImpl) -> CallbackResponse {
        let index = index_of(auth, &ProviderOwner::TenantIdp(CONTOSO.to_string())).await;
        let leg = Leg { kind: SignInLeg::Unspecified as i32, ..binding_leg("leg-nonce") };
        callback_for(auth, index, leg, 0).await.unwrap()
    }

    /// Build a binding view request with the supplied receipts and the test trace ID.
    fn bound_request(company: &str, personal: &str) -> BoundSignInRequest {
        BoundSignInRequest {
            transaction_id: TXN.to_string(),
            company_receipt: company.to_string(),
            personal_receipt: personal.to_string(),
            trace_id: TRACE_ID.to_string(),
            ..Default::default()
        }
    }

    /// Check that the callback returns a receipt and company details with no session tokens.
    fn assert_pending(resp: &CallbackResponse) {
        resp.validate().unwrap();
        assert!(resp.binding_pending);
        assert!(!resp.binding_receipt.is_empty());
        assert_eq!(resp.transaction_id, TXN);
        assert_eq!(resp.callback_url, SPA);
        assert!(resp.refresh_token.is_empty() && resp.access_token.is_empty());
        assert_eq!((resp.access_token_expires_in, resp.refresh_token_expires_in), (0, 0));
        let view = resp.binding.as_ref().unwrap();
        assert_eq!(view.tenant_namespace, CONTOSO);
        assert_eq!(view.company_email, "ada@contoso.example");
    }

    /// Check that confirmation returns the callback URL and both tokens with their lifetimes.
    fn assert_signed_in(resp: &BoundSignInResponse) {
        resp.validate().unwrap();
        assert!(resp.signed_in);
        assert_eq!(resp.callback_url, SPA);
        assert_eq!(resp.refresh_token, "refresh");
        assert_eq!(resp.access_token, "access");
        assert!((1..=3600).contains(&resp.access_token_expires_in));
        assert_eq!(resp.refresh_token_expires_in - resp.access_token_expires_in, 86400 - 3600);
    }

    /// A session callback needs both tokens with positive lifetimes. A pending callback needs a receipt.
    #[test]
    fn callback_validation_requires_session_tokens_or_a_binding_receipt() {
        let session = CallbackResponse {
            callback_url: SPA.to_string(),
            refresh_token: "refresh".to_string(),
            access_token: "access".to_string(),
            access_token_expires_in: 3600,
            refresh_token_expires_in: 86400,
            ..Default::default()
        };
        session.validate().unwrap();
        for incomplete in [
            CallbackResponse { refresh_token: String::new(), ..session.clone() },
            CallbackResponse { access_token: String::new(), ..session.clone() },
            CallbackResponse { access_token_expires_in: 0, ..session.clone() },
            CallbackResponse { refresh_token_expires_in: 0, ..session.clone() },
            CallbackResponse { access_token_expires_in: -1, ..session.clone() },
            CallbackResponse { refresh_token_expires_in: -1, ..session },
        ] {
            assert!(incomplete.validate().is_err(), "{incomplete:?}");
        }
        let mut pending = CallbackResponse {
            binding_pending: true,
            binding_receipt: "receipt".to_string(),
            callback_url: SPA.to_string(),
            ..Default::default()
        };
        pending.validate().unwrap();
        pending.binding_receipt.clear();
        assert!(pending.validate().is_err());
    }

    /// Both receipts confirm one session. Each binding call carries the original transaction and trace ID.
    #[tokio::test]
    async fn a_company_and_personal_receipt_confirm_one_session_with_the_inbound_trace() {
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await;
        assert_pending(&company);
        let personal = callback_for(&auth, 0, binding_leg("leg-nonce"), 0).await.unwrap();
        assert_pending(&personal);
        let req = BoundSignInRequest { confirm: true, ..bound_request(&company.binding_receipt, &personal.binding_receipt) };
        let resp = auth.mint_bound_sign_in(None, req).await.unwrap();
        assert_signed_in(&resp);
        let view = resp.binding.unwrap();
        assert_eq!(view.tenant_namespace, CONTOSO);
        assert_eq!(view.company_email, "ada@contoso.example");
        assert_eq!(view.personal_idp_id, "google");
        assert_eq!(view.personal_email, "ada@gmail.example");
        assert!(view.personal_has_account);

        let bound = kernel.bound.lock().unwrap();
        assert_eq!(bound.iter().map(|r| r.confirm).collect::<Vec<_>>(), [false, false, true]);
        assert!(bound.iter().all(|r| r.trace_id == TRACE_ID && r.transaction_id == TXN && !r.skip_personal));
        assert!(kernel.broker.lock().unwrap().is_empty());
    }

    /// An explicit skip lets the company receipt confirm a session. The view has no personal identity.
    #[tokio::test]
    async fn skipping_the_personal_leg_mints_a_session_with_only_the_company_receipt() {
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await;
        let req = BoundSignInRequest { confirm: true, skip_personal: true, ..bound_request(&company.binding_receipt, "") };
        let resp = auth.mint_bound_sign_in(None, req).await.unwrap();
        assert_signed_in(&resp);
        let view = resp.binding.unwrap();
        assert!(view.personal_idp_id.is_empty() && view.personal_email.is_empty() && !view.personal_has_account);
        let bound = kernel.bound.lock().unwrap();
        assert_eq!(bound.len(), 2);
        assert!(bound[1].confirm && bound[1].skip_personal);
        assert_eq!(bound[1].trace_id, TRACE_ID);
    }

    /// Both callbacks and a binding view lookup leave the session tokens empty until confirmation.
    #[tokio::test]
    async fn both_legs_and_a_binding_view_mint_nothing_before_confirmation() {
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await;
        let personal = callback_for(&auth, 0, binding_leg("leg-nonce"), 0).await.unwrap();
        assert_pending(&company);
        assert_pending(&personal);
        let req = bound_request(&company.binding_receipt, &personal.binding_receipt);
        let resp = auth.mint_bound_sign_in(None, req).await.unwrap();
        resp.validate().unwrap();
        assert!(!resp.signed_in);
        assert!(resp.access_token.is_empty() && resp.refresh_token.is_empty());
        assert_eq!((resp.access_token_expires_in, resp.refresh_token_expires_in), (0, 0));
        assert_eq!(resp.callback_url, SPA);
        assert_eq!(resp.binding, personal.binding);
        let bound = kernel.bound.lock().unwrap();
        assert_eq!(bound.len(), 3);
        assert!(bound.iter().all(|r| !r.confirm && r.trace_id == TRACE_ID && r.transaction_id == TXN));
    }

    /// A receipt for another transaction or the wrong leg stops before kernel. OAuth state does too.
    #[tokio::test]
    async fn receipts_from_another_transaction_or_leg_and_oauth_state_are_refused_before_kernel() {
        use tonic::Code;
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await.binding_receipt;
        let personal = callback_for(&auth, 0, binding_leg("leg-nonce"), 0).await.unwrap().binding_receipt;
        let other_id = format!("{TXN}-other");
        let other_leg = Leg { transaction_id: Some(other_id.clone()), ..binding_leg("leg-nonce") };
        let other = callback_for(&auth, 0, other_leg, 0).await.unwrap().binding_receipt;
        let state = {
            let guard = auth.require_state().await.unwrap();
            let s = guard.as_ref().unwrap();
            s.state_codec.encode(&s.keys[0], SPA, "verifier", None)
        };
        let before = kernel.bound.lock().unwrap().clone();
        for (req, code) in [
            (BoundSignInRequest { transaction_id: other_id, ..bound_request(&company, "") }, Code::PermissionDenied),
            (bound_request(&company, &other), Code::PermissionDenied),
            (bound_request(&personal, ""), Code::PermissionDenied),
            (bound_request(&company, &company), Code::PermissionDenied),
            (bound_request(&state, ""), Code::Unauthenticated),
        ] {
            let err = auth.mint_bound_sign_in(None, req).await.unwrap_err();
            assert_eq!(err.code(), code);
            assert_eq!(*kernel.bound.lock().unwrap(), before);
        }
    }

    /// A malformed, expired, or wrong-key receipt on either leg returns UNAUTHENTICATED before kernel.
    #[tokio::test]
    async fn unopenable_and_expired_receipts_are_refused_before_kernel() {
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await.binding_receipt;
        let (other_entra, _, other_auth) = binding_harness().await;
        let provider = ProviderConfig { client_secret: "another-key".to_string(), ..entra_provider(&other_entra.base) };
        other_auth.apply_config(&Config {
            nonce_expire_seconds: 300,
            ..config(vec![provider])
        }).await.unwrap();
        let (expired, wrong_key) = {
            let guard = auth.require_state().await.unwrap();
            let codec = &guard.as_ref().unwrap().state_codec;
            let receipt = codec.open_receipt(&company).unwrap();
            let other = other_auth.require_state().await.unwrap();
            let wrong_key = other.as_ref().unwrap().state_codec.seal_receipt(&receipt);
            (codec.seal_receipt(&BindingReceipt { issued_at: now() - 601, ..receipt }), wrong_key)
        };
        let before = kernel.bound.lock().unwrap().clone();
        for sealed in ["garbage", &expired, &wrong_key] {
            for req in [bound_request(sealed, ""), bound_request(&company, sealed)] {
                let err = auth.mint_bound_sign_in(None, req).await.unwrap_err();
                assert_eq!(err.code(), tonic::Code::Unauthenticated);
                assert_eq!(err.message(), "this sign-in has expired or is not this browser's; sign in again");
                assert_eq!(*kernel.bound.lock().unwrap(), before);
            }
        }
    }

    /// The view lookup and the personal callback both pass through kernel's NOT_FOUND.
    #[tokio::test]
    async fn an_unknown_binding_keeps_kernels_not_found() {
        let (_entra, _, mut auth) = binding_harness().await;
        let company = company_callback(&auth).await;
        let kernel = Arc::new(RecordingKernel { refuse_bound: Some(tonic::Code::NotFound), ..Default::default() });
        auth.kernel = kernel.clone();
        let req = bound_request(&company.binding_receipt, "");
        let err = auth.mint_bound_sign_in(None, req).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let err = callback_for(&auth, 0, binding_leg("leg-nonce"), 0).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let bound = kernel.bound.lock().unwrap();
        assert_eq!(bound.len(), 2);
        assert!(bound.iter().all(|r| r.trace_id == TRACE_ID && r.transaction_id == TXN));
    }

    /// An early personal receipt or a missing or stale `auth_time` stops confirmation before kernel.
    #[tokio::test]
    async fn a_personal_receipt_must_be_fresh_and_issued_after_the_company_leg_opened() {
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await.binding_receipt;
        let before = kernel.bound.lock().unwrap().clone();
        let receipts = {
            let guard = auth.require_state().await.unwrap();
            let codec = &guard.as_ref().unwrap().state_codec;
            let r = codec.open_receipt(&company).unwrap();
            let opened = r.issued_at;
            [(opened, Some(opened - 3600)), (opened - 1, Some(opened)), (opened, None)].map(|(issued_at, auth_time)| {
                codec.seal_receipt(&BindingReceipt {
                    leg: ReceiptLeg::Personal,
                    transaction_id: TXN.to_string(),
                    issued_at,
                    auth_time,
                    callback_url: SPA.to_string(),
                })
            })
        };
        for personal in receipts {
            let req = BoundSignInRequest { confirm: true, ..bound_request(&company, &personal) };
            let err = auth.mint_bound_sign_in(None, req).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied);
            assert_eq!(*kernel.bound.lock().unwrap(), before);
        }
    }

    /// With only a company receipt, confirmation fails before kernel unless the caller skips the personal leg.
    #[tokio::test]
    async fn confirming_without_a_personal_receipt_or_skip_stops_before_kernel() {
        let (_entra, kernel, auth) = binding_harness().await;
        let company = company_callback(&auth).await;
        let before = kernel.bound.lock().unwrap().clone();
        let req = BoundSignInRequest { confirm: true, ..bound_request(&company.binding_receipt, "") };
        let err = auth.mint_bound_sign_in(None, req).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert_eq!(err.message(), "sign in with your personal account first, or choose to skip it");
        assert_eq!(*kernel.bound.lock().unwrap(), before);
    }

    /// Empty tokens on an ordinary fleet callback fail validation without opening a binding.
    #[tokio::test]
    async fn an_ordinary_fleet_sign_in_with_empty_tokens_is_never_binding_pending() {
        let (_entra, kernel, auth) = harness(TID, vec![], |_| vec![]).await;
        let resp = callback_for(&auth, 0, Leg::default(), 0).await.unwrap();
        assert!(!resp.binding_pending);
        assert!(resp.binding_receipt.is_empty() && resp.binding.is_none());
        assert!(resp.validate().is_err());
        assert!(kernel.bound.lock().unwrap().is_empty());
    }

    fn authorize_request(leg: SignInLeg) -> AuthorizeRequest {
        AuthorizeRequest {
            provider_index: 0,
            callback_url: SPA.to_string(),
            leg: leg as i32,
            transaction_id: TXN.to_string(),
            ..Default::default()
        }
    }

    /// The personal leg of the binding step and of linking asks the IdP for a
    /// fresh sign-in (prompt=login, max_age=0) with PKCE and a nonce oauth
    /// drew for the leg, and seals the nonce, the transaction and the leg into
    /// the state.
    #[tokio::test]
    async fn a_personal_leg_asks_for_a_fresh_sign_in_with_its_own_nonce() {
        let (_entra, _kernel, auth) = harness(TID, vec![], |_| vec![]).await;
        let mut nonces = Vec::new();
        for leg in [SignInLeg::Binding, SignInLeg::Link] {
            let url = auth.authorize(None, authorize_request(leg)).await.expect("a personal leg").redirect_url;
            let q = query_of(&url);
            assert_eq!(q["prompt"], "login", "{url}");
            assert_eq!(q["max_age"], "0", "{url}");
            assert_eq!(q["code_challenge_method"], "S256", "{url}");
            assert!(q["nonce"].len() >= 43, "{url}");
            let guard = auth.flow.state.read().await;
            let payload = guard.as_ref().unwrap().state_codec.decode(&q["state"]).unwrap();
            assert_eq!(payload.leg.nonce.as_deref(), Some(q["nonce"].as_str()));
            assert_eq!(payload.leg.transaction_id.as_deref(), Some(TXN));
            assert_eq!(payload.leg.kind, leg as i32);
            nonces.push(q["nonce"].clone());
        }
        assert_ne!(nonces[0], nonces[1], "a nonce per leg");

        // An ordinary sign-in asks for none of it.
        let url = auth.authorize(None, authorize_request(SignInLeg::Unspecified)).await.unwrap().redirect_url;
        let q = query_of(&url);
        assert!(!q.contains_key("prompt") && !q.contains_key("max_age") && !q.contains_key("nonce"), "{url}");
    }

    /// A personal leg needs a transaction, takes no caller nonce and no CLI
    /// session, and is made at a fleet-wide provider only.
    #[tokio::test]
    async fn a_personal_leg_is_refused_without_its_terms() {
        let (_entra, _kernel, auth) = harness(TID, vec![], |base| {
            let mut listed = contoso_signin(base, vec![]);
            listed.signin = None;
            listed.providers = vec![oauth_model::types::services::oauth::oauth::OAuthProvider {
                enable: true,
                issuer_url: "https://idp.contoso.example".to_string(),
                client_id: "contoso".to_string(),
                client_secret: "s".to_string(),
                ..Default::default()
            }];
            vec![(CONTOSO, listed)]
        })
        .await;
        let tenant_listed = index_of(&auth, &ProviderOwner::Tenant(CONTOSO.to_string())).await as i32;
        let cases = [
            ("no transaction", AuthorizeRequest { transaction_id: String::new(), ..authorize_request(SignInLeg::Binding) }),
            ("short transaction", AuthorizeRequest { transaction_id: "short".to_string(), ..authorize_request(SignInLeg::Link) }),
            ("transaction not URL-safe", AuthorizeRequest { transaction_id: format!("{TXN}/x?"), ..authorize_request(SignInLeg::Link) }),
            ("caller nonce", AuthorizeRequest { nonce: "mine".to_string(), ..authorize_request(SignInLeg::Binding) }),
            ("CLI session", AuthorizeRequest { session_id: "s".repeat(64), ..authorize_request(SignInLeg::Binding) }),
            ("tenant provider", AuthorizeRequest { provider_index: tenant_listed, ..authorize_request(SignInLeg::Binding) }),
            ("unknown leg", AuthorizeRequest { leg: 9, ..authorize_request(SignInLeg::Binding) }),
        ];
        for (why, req) in cases {
            let err = auth.authorize(None, req).await.expect_err(why);
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{why}: {err:?}");
        }
    }

    /// The personal leg's proof reaches kernel when its id_token carries the
    /// leg's nonce and a fresh auth_time: the leg and the transaction are
    /// stamped on the claims, auth_time passes through, and the transaction
    /// comes back to the webapp.
    #[tokio::test]
    async fn a_fresh_personal_leg_reaches_kernel_with_its_transaction() {
        let auth_time = now() - 5;
        let (_entra, kernel, auth) =
            harness(TID, vec![("nonce", json!("leg-nonce")), ("auth_time", json!(auth_time))], |_| vec![]).await;
        let resp = callback_for(&auth, 0, binding_leg("leg-nonce"), 0).await.expect("a fresh leg");
        assert_eq!(resp.transaction_id, TXN);
        let mints = kernel.mints.lock().unwrap().clone();
        assert_eq!(mints.len(), 1);
        let claims = mints[0].claims.as_ref().unwrap();
        assert_eq!(string_claim(claims, "signin_leg"), Some("binding"));
        assert_eq!(string_claim(claims, "signin_transaction_id"), Some(TXN));
        assert_eq!(string_claim(claims, "signin_tenant"), None, "a personal leg is no tenant's");
        assert!(
            matches!(claims.fields["auth_time"].kind, Some(Kind::NumberValue(t)) if t == auth_time as f64),
            "{:?}",
            claims.fields.get("auth_time")
        );
        assert_eq!(mints[0].trace_id, TRACE_ID);
    }

    /// A personal leg whose id_token is not fresh (auth_time before the leg
    /// began, or none), or does not carry the leg's nonce, mints nothing.
    #[tokio::test]
    async fn a_stale_or_replayed_personal_leg_is_refused() {
        let stale = now() - 3600;
        let cases: [(&str, Vec<(&'static str, serde_json::Value)>, i64); 4] = [
            ("an earlier sign-in", vec![("nonce", json!("leg-nonce")), ("auth_time", json!(stale))], 0),
            ("no auth_time", vec![("nonce", json!("leg-nonce"))], 0),
            ("another leg's nonce", vec![("nonce", json!("other-nonce")), ("auth_time", json!(now()))], 0),
            ("no nonce", vec![("auth_time", json!(now()))], 0),
        ];
        for (why, extra, age) in cases {
            let (_entra, kernel, auth) = harness(TID, extra, |_| vec![]).await;
            let err = callback_for(&auth, 0, binding_leg("leg-nonce"), age).await.expect_err(why);
            assert_eq!(err.code(), tonic::Code::Unauthenticated, "{why}: {err:?}");
            assert!(kernel.mints.lock().unwrap().is_empty(), "{why}");
        }
        // Within the clock skew is fresh.
        let (_entra, _kernel, auth) =
            harness(TID, vec![("nonce", json!("leg-nonce")), ("auth_time", json!(now() - 100))], |_| vec![]).await;
        callback_for(&auth, 0, binding_leg("leg-nonce"), 60).await.expect("auth_time within the skew of the state");
    }

    /// The claims kernel classifies an account by pass through unchanged:
    /// hd, tid, acct, idp, email_verified, xms_edov and auth_time. What an IdP
    /// sends under oauth's own sign-in claims is dropped.
    #[tokio::test]
    async fn the_classification_claims_pass_through_and_signin_claims_cannot_be_forged() {
        let auth_time = now() - 30;
        let extra = vec![
            ("hd", json!("contoso.example")),
            ("acct", json!(1)),
            ("idp", json!("https://sts.windows.net/aaaabbbb-0000-cccc-1111-dddd2222eeee/")),
            ("email_verified", json!(true)),
            ("xms_edov", json!(true)),
            ("auth_time", json!(auth_time)),
            ("signin_leg", json!("binding")),
            ("signin_transaction_id", json!("forged")),
            ("signin_tenant", json!(CONTOSO)),
        ];
        let (_entra, kernel, auth) = harness(TID, extra, |_| vec![]).await;
        let resp = callback_for(&auth, 0, Leg::default(), 0).await.expect("an ordinary sign-in");
        assert_eq!(resp.transaction_id, "");
        let mints = kernel.mints.lock().unwrap().clone();
        let claims = mints[0].claims.as_ref().unwrap();
        assert_eq!(string_claim(claims, "hd"), Some("contoso.example"));
        assert_eq!(string_claim(claims, "tid"), Some(TID));
        assert_eq!(string_claim(claims, "idp"), Some("https://sts.windows.net/aaaabbbb-0000-cccc-1111-dddd2222eeee/"));
        assert!(matches!(claims.fields["acct"].kind, Some(Kind::NumberValue(v)) if v == 1.0));
        assert!(matches!(claims.fields["email_verified"].kind, Some(Kind::BoolValue(true))));
        assert!(matches!(claims.fields["xms_edov"].kind, Some(Kind::BoolValue(true))));
        assert!(matches!(claims.fields["auth_time"].kind, Some(Kind::NumberValue(t)) if t == auth_time as f64));
        for k in ["signin_leg", "signin_transaction_id", "signin_tenant"] {
            assert!(!claims.fields.contains_key(k), "{k}");
        }
    }

    /// The Custom choice: a verified domain answers "continue" with the
    /// redirect to its tenant's IdP (PKCE, the leg's own nonce, no fresh
    /// prompt), anything else "not registered", and neither names the tenant.
    #[tokio::test]
    async fn a_registered_domain_continues_to_its_tenants_idp() {
        let (entra, _kernel, auth) = harness(TID, vec![], |base| {
            let mut pending = verified("pending.example");
            pending.state = DomainState::Pending as i32;
            vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example"), pending]))]
        })
        .await;
        let lookup = |domain: &str| AuthorizeSignInDomainRequest {
            domain: domain.to_string(),
            callback_url: SPA.to_string(),
            transaction_id: TXN.to_string(),
            ..Default::default()
        };

        let resp = auth.authorize_sign_in_domain(None, lookup("Contoso.Example")).await.unwrap();
        assert_eq!(resp.result, SignInDomainResult::Continue as i32);
        assert!(resp.redirect_url.starts_with(&format!("{}/common/oauth2/v2.0/authorize?", entra.base)), "{}", resp.redirect_url);
        assert!(!resp.redirect_url.contains("contoso"), "the tenant is never named: {}", resp.redirect_url);
        let q = query_of(&resp.redirect_url);
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(!q.contains_key("prompt"));
        let guard = auth.flow.state.read().await;
        let s = guard.as_ref().unwrap();
        let payload = s.state_codec.decode(&q["state"]).unwrap();
        assert_eq!(payload.provider.owner, ProviderOwner::TenantIdp(CONTOSO.to_string()));
        assert_eq!(payload.leg.nonce.as_deref(), Some(q["nonce"].as_str()));
        assert_eq!(payload.leg.transaction_id.as_deref(), Some(TXN));
        drop(guard);

        for domain in ["pending.example", "fabrikam.example", "eng.contoso.example"] {
            let resp = auth.authorize_sign_in_domain(None, lookup(domain)).await.unwrap();
            assert_eq!(resp.result, SignInDomainResult::NotRegistered as i32, "{domain}");
            assert!(resp.redirect_url.is_empty(), "{domain}");
        }
    }

    /// Any DNS or WebFinger lookup panics.
    struct PanicOnLookup;

    #[tonic::async_trait]
    impl DnsResolver for PanicOnLookup {
        async fn mx(&self, domain: &str) -> Result<Vec<(u16, String)>, String> {
            panic!("sign-in must not query DNS (MX {domain})")
        }
        async fn txt(&self, name: &str) -> Result<Vec<String>, LookupError> {
            panic!("sign-in must not query DNS (TXT {name})")
        }
    }

    #[tonic::async_trait]
    impl IssuerFinder for PanicOnLookup {
        async fn issuer(&self, domain: &str, _email: &str) -> Option<String> {
            panic!("sign-in must not ask WebFinger ({domain})")
        }
    }

    /// The Custom choice answers from the configured domains only: the
    /// `_tacplus.<domain>` record is read at registration and on the re-check,
    /// never at sign-in (oauth#66, oauth#15), so not even for a domain it does
    /// not know.
    #[tokio::test]
    async fn the_custom_choice_makes_no_dns_query() {
        let (_entra, _kernel, auth) = harness_with(
            TID,
            vec![],
            |base| vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example")]))],
            Arc::new(PanicOnLookup),
        )
        .await;
        let lookup = |domain: &str| AuthorizeSignInDomainRequest {
            domain: domain.to_string(),
            callback_url: SPA.to_string(),
            transaction_id: TXN.to_string(),
            ..Default::default()
        };
        let resp = auth.authorize_sign_in_domain(None, lookup("contoso.example")).await.unwrap();
        assert_eq!(resp.result, SignInDomainResult::Continue as i32);
        let resp = auth.authorize_sign_in_domain(None, lookup("fabrikam.example")).await.unwrap();
        assert_eq!(resp.result, SignInDomainResult::NotRegistered as i32);
    }

    /// A callback_url outside the tenant allowlist is refused the same way
    /// for a registered domain and an unregistered one.
    #[tokio::test]
    async fn a_lookup_with_a_foreign_callback_says_nothing_of_the_domain() {
        let (_entra, _kernel, auth) =
            harness(TID, vec![], |base| vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example")]))]).await;
        for domain in ["contoso.example", "fabrikam.example"] {
            let req = AuthorizeSignInDomainRequest {
                domain: domain.to_string(),
                callback_url: "https://evil.example/".to_string(),
                ..Default::default()
            };
            let err = auth.authorize_sign_in_domain(None, req).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{domain}");
            assert_eq!(err.message(), "callback_url is not permitted", "{domain}");
        }
    }

    /// The lookup is rate-limited per domain: its burst, then
    /// RESOURCE_EXHAUSTED, while another domain is still answered.
    #[tokio::test]
    async fn the_domain_lookup_is_rate_limited() {
        let (_entra, _kernel, auth) = harness(TID, vec![], |_| vec![]).await;
        let lookup = |domain: &str| AuthorizeSignInDomainRequest {
            domain: domain.to_string(),
            callback_url: SPA.to_string(),
            ..Default::default()
        };
        for _ in 0..5 {
            auth.authorize_sign_in_domain(None, lookup("fabrikam.example")).await.expect("within the burst");
        }
        let err = auth.authorize_sign_in_domain(None, lookup("FABRIKAM.example")).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        auth.authorize_sign_in_domain(None, lookup("contoso.example")).await.expect("another domain");
    }

    /// A tenant's sign-in IdP is reached only through its domain: never
    /// listed, and Authorize answers its index as an unknown one.
    #[tokio::test]
    async fn a_tenants_signin_idp_is_neither_listed_nor_authorizable() {
        let (_entra, _kernel, auth) =
            harness(TID, vec![], |base| vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example")]))]).await;
        let idp = index_of(&auth, &ProviderOwner::TenantIdp(CONTOSO.to_string())).await as i32;
        let listed = auth.list_providers(None).await.unwrap();
        assert!(listed.providers.iter().all(|p| p.provider_index != idp), "{listed:?}");
        let err = auth
            .authorize(None, AuthorizeRequest { provider_index: idp, callback_url: SPA.to_string(), ..Default::default() })
            .await
            .unwrap_err();
        assert_eq!(err.message(), format!("unknown provider index {idp}"));
    }

    /// A sign-in through a tenant's IdP mints for the tenant's subject claim
    /// (`oid`), carries the tenant, and needs the leg's nonce.
    #[tokio::test]
    async fn a_company_sign_in_mints_for_the_tenants_subject() {
        let extra = vec![("oid", json!(OID)), ("nonce", json!("company-nonce")), ("auth_time", json!(now()))];
        let (_entra, kernel, auth) =
            harness(TID, extra, |base| vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example")]))]).await;
        let idp = index_of(&auth, &ProviderOwner::TenantIdp(CONTOSO.to_string())).await;
        let leg = Leg { nonce: Some("company-nonce".to_string()), transaction_id: Some(TXN.to_string()), kind: 0 };
        let resp = callback_for(&auth, idp, leg, 0).await.expect("the authorized directory");
        assert_eq!(resp.transaction_id, TXN);
        let mints = kernel.mints.lock().unwrap().clone();
        assert_eq!(mints[0].subject, OID);
        let claims = mints[0].claims.as_ref().unwrap();
        assert_eq!(string_claim(claims, "sub"), Some(OID));
        assert_eq!(string_claim(claims, "signin_tenant"), Some(CONTOSO));
        assert_eq!(string_claim(claims, "signin_transaction_id"), Some(TXN));
        assert_eq!(string_claim(claims, "signin_leg"), None);
        assert_eq!(mints[0].trace_id, TRACE_ID);

        let other = Leg { nonce: Some("another".to_string()), ..Default::default() };
        let err = callback_for(&auth, idp, other, 0).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }

    /// A proof from another directory than the one the tenant authorized, or
    /// with an address-shaped subject, mints nothing.
    #[tokio::test]
    async fn a_company_sign_in_from_another_directory_or_an_address_subject_is_refused() {
        let cases: [(&str, &str, &str, tonic::Code); 2] = [
            ("another directory", OTHER_TID, OID, tonic::Code::PermissionDenied),
            ("an address-shaped subject", TID, "ada@contoso.example", tonic::Code::Unauthenticated),
        ];
        for (why, tid, oid, code) in cases {
            let (_entra, kernel, auth) = harness(tid, vec![("oid", json!(oid))], |base| {
                vec![(CONTOSO, contoso_signin(base, vec![verified("contoso.example")]))]
            })
            .await;
            let idp = index_of(&auth, &ProviderOwner::TenantIdp(CONTOSO.to_string())).await;
            let err = callback_for(&auth, idp, Leg::default(), 0).await.expect_err(why);
            assert_eq!(err.code(), code, "{why}: {err:?}");
            assert!(kernel.mints.lock().unwrap().is_empty(), "{why}");
        }
    }

    /// The most specific registered domain wins; two tenants registering the
    /// same name equally specifically is a conflict neither wins.
    #[tokio::test]
    async fn the_most_specific_domain_wins_and_a_tie_wins_nothing() {
        let (_entra, _kernel, auth) = harness(TID, vec![], |base| {
            let mut parent = verified("contoso.example");
            parent.include_subdomains = true;
            let mut eng = contoso_signin(base, vec![verified("eng.contoso.example")]);
            eng.signin.as_mut().unwrap().idp.as_mut().unwrap().idp_tenant = OTHER_TID.to_string();
            let mut twin = contoso_signin(base, vec![verified("twin.example")]);
            twin.signin.as_mut().unwrap().idp.as_mut().unwrap().idp_tenant = "0b1c2d3e-0000-4000-8000-000000000003".to_string();
            let mut parent_cfg = contoso_signin(base, vec![parent, verified("twin.example")]);
            parent_cfg.signin.as_mut().unwrap().idp.as_mut().unwrap().client_id = "parent-app".to_string();
            twin.signin.as_mut().unwrap().idp.as_mut().unwrap().client_id = "twin-app".to_string();
            eng.signin.as_mut().unwrap().idp.as_mut().unwrap().client_id = "eng-app".to_string();
            vec![("/tenants/a-parent", parent_cfg), ("/tenants/b-eng", eng), ("/tenants/c-twin", twin)]
        })
        .await;
        let guard = auth.flow.state.read().await;
        let s = guard.as_ref().unwrap();
        let owner = |typed: &str| signin_domain_provider(s, typed, now()).map(|i| s.keys[i as usize].owner.clone());
        assert_eq!(owner("eng.contoso.example"), Some(ProviderOwner::TenantIdp("/tenants/b-eng".to_string())));
        assert_eq!(owner("sales.contoso.example"), Some(ProviderOwner::TenantIdp("/tenants/a-parent".to_string())));
        assert_eq!(owner("twin.example"), None);
    }
}

#[cfg(test)]
mod kernel_mint_status_tests {
    //! What MintCallbackTokens answers when kernel's MintUserToken fails: a
    //! refusal the caller can act on keeps kernel's code and message (the
    //! gateway maps it to a 4xx); kernel unreachable stays UNAVAILABLE; the
    //! rest is INTERNAL.
    use super::*;

    const REASON: &str = "entitlements policy returned no namespace for this caller";

    #[test]
    fn a_refusal_keeps_kernels_code_and_message() {
        for code in [
            tonic::Code::PermissionDenied,
            tonic::Code::Unauthenticated,
            tonic::Code::FailedPrecondition,
            tonic::Code::InvalidArgument,
            tonic::Code::NotFound,
        ] {
            let status = kernel_mint_status("MintUserToken", tonic::Status::new(code, REASON));
            assert_eq!(status.code(), code, "got {status:?}");
            assert_eq!(status.message(), REASON, "got {status:?}");
        }
    }

    #[test]
    fn kernel_unavailable_stays_unavailable() {
        let status = kernel_mint_status("MintUserToken", tonic::Status::unavailable("connection refused"));
        assert_eq!(status.code(), tonic::Code::Unavailable, "got {status:?}");
        assert!(status.message().contains("connection refused"), "got {status:?}");
    }

    #[test]
    fn anything_else_is_internal() {
        for code in [
            tonic::Code::Internal,
            tonic::Code::Unknown,
            tonic::Code::DeadlineExceeded,
            tonic::Code::ResourceExhausted,
            tonic::Code::Unimplemented,
            tonic::Code::DataLoss,
        ] {
            let status = kernel_mint_status("MintUserToken", tonic::Status::new(code, "boom"));
            assert_eq!(status.code(), tonic::Code::Internal, "{code:?}: got {status:?}");
            assert!(status.message().contains("kernel token mint failed"), "got {status:?}");
        }
    }
}
