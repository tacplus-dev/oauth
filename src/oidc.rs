use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tracing::{info, warn};

use oauth_model::types::services::oauth::oauth::{ClientAuth, ProviderConfig};

use crate::apple::AppleClientSecret;

/// RFC 7523 §2.2: the client authenticates with a JWT bearer assertion.
const JWT_BEARER_ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

/// The audience Microsoft Entra ID's global cloud requires of a federated
/// credential's assertion; a provider's `client_assertion_audience` when unset.
pub const ENTRA_ASSERTION_AUDIENCE: &str = "api://AzureADTokenExchange";

/// Subset of .well-known/openid-configuration that we need.
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct OidcConfig {
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    jwks_uri: Option<String>,
    end_session_endpoint: Option<String>,
    /// The algs the provider signs id_tokens with. A JWKS key that declares no
    /// `alg` (Microsoft's) verifies only with these; see `auth::accepted_algs`.
    /// Read leniently: a non-string entry is dropped, not a failed discovery.
    #[serde(default)]
    id_token_signing_alg_values_supported: Vec<serde_json::Value>,
}

/// Per-provider discovered endpoints and cached JWKS.
struct OidcProvider {
    config: RwLock<OidcConfig>,
    jwks: RwLock<CachedJwks>,
    provider_cfg: ProviderConfig,
    http_client: Client,
    /// Set for a provider with `apple`: its client secret is minted per token
    /// exchange instead of read from `client_secret`.
    apple_secret: Option<AppleClientSecret>,
}

impl OidcProvider {
    /// The redirect_uri the IDP is sent, on both the authorize and the token
    /// request. A form_post provider (Apple) answers at the server-side
    /// callback it was registered with; `callback_url` then only travels in the
    /// state, as the place that callback finally sends the browser.
    fn redirect_uri<'a>(&'a self, callback_url: &'a str) -> &'a str {
        match &self.provider_cfg.apple {
            Some(apple) => &apple.form_post_redirect_uri,
            None => callback_url,
        }
    }
}

#[derive(Default)]
struct CachedJwks {
    keys: Vec<JwkEntry>,
    last_fetch: Option<Instant>,
}

/// A single JWK entry from the IDP's JWKS endpoint.
#[allow(dead_code)]
#[derive(Debug, Clone, serde::Deserialize)]
pub struct JwkEntry {
    pub kid: Option<String>,
    pub kty: Option<String>,
    pub alg: Option<String>,
    /// We keep the raw JSON for signature verification.
    #[serde(flatten)]
    pub raw: HashMap<String, serde_json::Value>,
}

impl JwkEntry {
    /// Reassembles the original JWK JSON object.
    ///
    /// kid/kty/alg are lifted into typed fields and the rest is captured by the
    /// flattened `raw` map, so the object has to be put back together before it
    /// can be deserialized into the chassis Jwk for signature verification.
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        for (k, v) in &self.raw {
            obj.insert(k.clone(), v.clone());
        }
        if let Some(ref kid) = self.kid {
            obj.insert("kid".to_string(), serde_json::Value::String(kid.clone()));
        }
        if let Some(ref kty) = self.kty {
            obj.insert("kty".to_string(), serde_json::Value::String(kty.clone()));
        }
        if let Some(ref alg) = self.alg {
            obj.insert("alg".to_string(), serde_json::Value::String(alg.clone()));
        }
        serde_json::Value::Object(obj)
    }
}

/// Token response from the IDP's token endpoint.
#[allow(dead_code)]
#[derive(Debug, serde::Deserialize)]
pub struct TokenResponse {
    pub id_token: Option<String>,
    pub access_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_in: Option<i64>,
}

/// What a failed token exchange means for the person signing in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeErrorKind {
    /// The provider refused this service's own client: its credentials or
    /// registration (RFC 6749 §5.2 invalid_client, unauthorized_client, ...).
    /// No retry helps; an operator has to fix the provider config.
    Misconfigured,
    /// The provider refused the code: expired, already redeemed, or not
    /// issued for this redirect_uri and code_verifier (invalid_grant). Signing
    /// in again gets a fresh one.
    Refused,
    /// The provider could not be reached, or answered that it is unwell.
    Unavailable,
    /// Anything else: a fault on this side, or a success it cannot read.
    Internal,
}

/// A failed token exchange, classified.
///
/// `reason` is a fixed class (an RFC 6749 error code this service recognises,
/// or a word of its own), safe to show the person. `detail` carries what the
/// provider said and is for the log only: it can hold the response body.
#[derive(Debug)]
pub struct ExchangeError {
    pub kind: ExchangeErrorKind,
    pub provider: String,
    pub reason: &'static str,
    pub detail: String,
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} token exchange ({}): {}", self.provider, self.reason, self.detail)
    }
}

/// Classify a non-success answer from a token endpoint by the RFC 6749 §5.2
/// `error` it carries, falling back to the HTTP status.
pub(crate) fn classify_token_error(status: reqwest::StatusCode, body: &[u8]) -> (ExchangeErrorKind, &'static str) {
    #[derive(serde::Deserialize)]
    struct ErrorBody {
        error: String,
    }
    use ExchangeErrorKind::*;
    let code = serde_json::from_slice::<ErrorBody>(body).ok().map(|b| b.error);
    match code.as_deref() {
        Some("invalid_grant") => (Refused, "invalid_grant"),
        Some("invalid_client") => (Misconfigured, "invalid_client"),
        Some("unauthorized_client") => (Misconfigured, "unauthorized_client"),
        Some("unsupported_grant_type") => (Misconfigured, "unsupported_grant_type"),
        Some("invalid_scope") => (Misconfigured, "invalid_scope"),
        Some("invalid_request") => (Misconfigured, "invalid_request"),
        Some("temporarily_unavailable") => (Unavailable, "temporarily_unavailable"),
        Some("server_error") => (Unavailable, "server_error"),
        _ if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS => {
            (Unavailable, "provider error")
        }
        _ => (Misconfigured, "unrecognized refusal"),
    }
}

/// The HTTP client a provider's discovery, JWKS and token requests go through.
///
/// TLS certificate verification is ON for every IDP connection. It used
/// to be disabled here (danger_accept_invalid_certs) in BOTH branches,
/// on the claim that "rustls-webpki does not verify Ed25519 CA chains
/// correctly" -- which also made a configured ca_pem pointless. Anyone
/// able to intercept the IDP connection could then serve their own JWKS
/// and mint tokens this platform would trust: a full auth bypass.
///
/// The Ed25519 claim does not hold. rustls-webpki verifies an Ed25519
/// CA chain -- see the tests at the bottom of this file, which stand up
/// a real TLS server behind an Ed25519 root and check both that the
/// chain is accepted and that an untrusted cert is refused.
///
/// http1_only is a SEPARATE, non-security workaround and stays: mock
/// OIDC servers (Netty-based) don't advertise ALPN, and hyper/h2 fails
/// when ALPN negotiation returns None.
pub(crate) fn http_client(p: &ProviderConfig) -> Result<Client, String> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(10))
        // Stated rather than left to the feature defaults: the runtime
        // image has no /etc/ssl/certs, so the compiled-in Mozilla root
        // store is the only trust anchor set an IDP connection has.
        .tls_built_in_webpki_certs(true)
        .http1_only();
    if !p.ca_pem.is_empty() {
        info!(provider = %p.name, "using custom CA for OIDC HTTP client");
        let cert = reqwest::Certificate::from_pem(p.ca_pem.as_bytes())
            .map_err(|e| format!("parsing CA PEM for provider {}: {e}", p.name))?;
        builder = builder.add_root_certificate(cert);
    }
    builder
        .build()
        .map_err(|e| format!("creating HTTP client for provider {}: {e}", p.name))
}

/// OIDC client handles discovery, authorization URL construction, and token exchange.
pub struct OidcClient {
    providers: HashMap<i32, Arc<OidcProvider>>,
    refetch_interval: Duration,
    default_scopes: Vec<String>,
}

impl OidcClient {
    /// Create a new OidcClient and discover endpoints for all enabled providers.
    ///
    /// `apple_key_p8` is the PEM of the Sign in with Apple key
    /// (`Secrets.apple_signin_key_p8`), used by any provider that sets `apple`.
    pub async fn new(
        providers_cfg: &[ProviderConfig],
        default_scopes: &[String],
        refetch_interval_secs: i64,
        apple_key_p8: &str,
    ) -> Result<Self, String> {
        let scopes = if default_scopes.is_empty() {
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "email".to_string(),
            ]
        } else {
            default_scopes.to_vec()
        };

        let mut oc = OidcClient {
            providers: HashMap::new(),
            refetch_interval: Duration::from_secs(refetch_interval_secs as u64),
            default_scopes: scopes,
        };

        for (i, p) in providers_cfg.iter().enumerate() {
            if !p.enable {
                continue;
            }

            let http_client = http_client(p)?;

            let apple_secret = match &p.apple {
                Some(apple) => Some(
                    AppleClientSecret::new(apple, &p.client_id, apple_key_p8)
                        .map_err(|e| format!("provider {}: {e}", p.name))?,
                ),
                None => None,
            };

            let prov = Arc::new(OidcProvider {
                config: RwLock::new(OidcConfig::default()),
                jwks: RwLock::new(CachedJwks::default()),
                provider_cfg: p.clone(),
                http_client,
                apple_secret,
            });
            if let Err(e) = oc.discover(&prov).await {
                warn!(provider = %p.name, error = %e, "OIDC discovery failed");
                // Apply explicit endpoint overrides from config as fallback when
                // discovery fails (e.g. self-signed CA, network unreachable).
                let mut cfg = prov.config.write().await;
                if !p.authorization_endpoint.is_empty() {
                    cfg.authorization_endpoint = Some(p.authorization_endpoint.clone());
                }
                if !p.token_endpoint.is_empty() {
                    cfg.token_endpoint = Some(p.token_endpoint.clone());
                }
                if !p.end_session_endpoint.is_empty() {
                    cfg.end_session_endpoint = Some(p.end_session_endpoint.clone());
                }
            }
            oc.providers.insert(i as i32, prov);
        }

        Ok(oc)
    }

    /// Fetch .well-known/openid-configuration for a provider.
    async fn discover(&self, prov: &OidcProvider) -> Result<(), String> {
        let issuer = prov.provider_cfg.issuer.trim_end_matches('/');
        let well_known = format!("{issuer}/.well-known/openid-configuration");

        let resp = prov
            .http_client
            .get(&well_known)
            .send()
            .await
            .map_err(|e| format!("fetch: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("unexpected status {}", resp.status()));
        }

        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("read body: {e}"))?;

        let mut cfg: OidcConfig =
            serde_json::from_slice(&body).map_err(|e| format!("parse config: {e}"))?;

        // Allow provider config overrides
        if !prov.provider_cfg.authorization_endpoint.is_empty() {
            cfg.authorization_endpoint = Some(prov.provider_cfg.authorization_endpoint.clone());
        }
        if !prov.provider_cfg.token_endpoint.is_empty() {
            cfg.token_endpoint = Some(prov.provider_cfg.token_endpoint.clone());
        }
        if !prov.provider_cfg.end_session_endpoint.is_empty() {
            cfg.end_session_endpoint = Some(prov.provider_cfg.end_session_endpoint.clone());
        }

        let auth_ep = cfg
            .authorization_endpoint
            .as_deref()
            .unwrap_or("(none)")
            .to_string();
        *prov.config.write().await = cfg;

        info!(
            provider = %prov.provider_cfg.name,
            auth_endpoint = %auth_ep,
            "OIDC discovery complete"
        );

        Ok(())
    }

    /// Read one discovered endpoint, rediscovering lazily if it is not there.
    ///
    /// Discovery runs once, in `new()`, and a failure there used to be permanent:
    /// the endpoint stayed `None` and every Authorize answered 500 until somebody
    /// restarted oauth by hand. That is a startup race against the IDP — oauth
    /// comes up first, Keycloak is not serving `.well-known` yet — and it recurs
    /// on every later IDP restart too, so on a cluster where things get restarted
    /// routinely it is a trap rather than a one-off.
    ///
    /// `fetch_jwks` already retried discovery for exactly this reason; the JWKS
    /// URI was simply the only endpoint that did. Every endpoint accessor now
    /// goes through here instead, so a provider that was undiscoverable at init
    /// recovers on the next request that needs it.
    async fn endpoint(
        &self,
        prov: &OidcProvider,
        name: &str,
        pick: fn(&OidcConfig) -> Option<String>,
    ) -> Result<String, String> {
        if let Some(v) = pick(&*prov.config.read().await) {
            return Ok(v);
        }
        self.discover(prov).await.map_err(|e| {
            format!(
                "no {name} for provider {} (discovery retry: {e})",
                prov.provider_cfg.name
            )
        })?;
        pick(&*prov.config.read().await).ok_or_else(|| {
            format!(
                "no {name} for provider {} after discovery retry",
                prov.provider_cfg.name
            )
        })
    }

    /// Build the IDP authorization redirect URL with PKCE (S256).
    ///
    /// `nonce` is the caller-supplied OIDC nonce. An empty `nonce` sends no
    /// `nonce` param at all rather than an empty one — IDPs differ on what an
    /// empty value means, and only a device-possession login needs one.
    ///
    /// `login_hint` is an email address the IDP pre-fills on its sign-in page
    /// (Keycloak's username/password form fills its username field from it).
    /// It is a hint only: who signs in is decided by the id_token, never by
    /// this. An empty `login_hint` sends no `login_hint` param at all.
    ///
    /// `fresh` asks the IDP for a fresh sign-in (`prompt=login`, `max_age=0`):
    /// the personal leg of the binding step and of linking, which must never
    /// ride on a session the browser already holds at the IDP.
    #[allow(clippy::too_many_arguments)]
    pub async fn build_authorize_url(
        &self,
        provider_index: i32,
        state: &str,
        code_verifier: &str,
        redirect_uri: &str,
        nonce: &str,
        login_hint: &str,
        fresh: bool,
    ) -> Result<String, String> {
        let prov = self
            .providers
            .get(&provider_index)
            .ok_or_else(|| format!("unknown provider index {provider_index}"))?;

        let auth_endpoint = self
            .endpoint(prov, "authorization endpoint", |c| {
                c.authorization_endpoint.clone()
            })
            .await?;

        let scopes = if prov.provider_cfg.scopes.is_empty() {
            &self.default_scopes
        } else {
            &prov.provider_cfg.scopes
        };

        // PKCE code_challenge = BASE64URL(SHA256(code_verifier))
        let hash = Sha256::digest(code_verifier.as_bytes());
        let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash);

        let scope = scopes.join(" ");
        let mut params = vec![
            ("response_type", "code"),
            ("client_id", &prov.provider_cfg.client_id),
            ("redirect_uri", prov.redirect_uri(redirect_uri)),
            ("scope", &scope),
            ("state", state),
            ("code_challenge", &code_challenge),
            ("code_challenge_method", "S256"),
        ];
        if !nonce.is_empty() {
            params.push(("nonce", nonce));
        }
        if !login_hint.is_empty() {
            params.push(("login_hint", login_hint));
        }
        if fresh {
            params.push(("prompt", "login"));
            params.push(("max_age", "0"));
        }
        // Apple requires form_post whenever name or email is requested, and
        // answers it at the server-side callback named by redirect_uri.
        if prov.provider_cfg.apple.is_some() {
            params.push(("response_mode", "form_post"));
        }

        let query = serde_urlencoded::to_string(params)
            .map_err(|e| format!("encoding params: {e}"))?;

        Ok(with_query(&auth_endpoint, &query))
    }

    /// The `aud` of the client assertion a CLIENT_AUTH_FEDERATED provider
    /// presents, or None for a provider that authenticates with a secret (or an
    /// unknown index). The caller has kernel mint the assertion for it and
    /// passes it to `exchange_code`.
    pub fn client_assertion_audience(&self, provider_index: i32) -> Option<String> {
        let p = &self.providers.get(&provider_index)?.provider_cfg;
        if p.client_auth != ClientAuth::Federated as i32 {
            return None;
        }
        Some(if p.client_assertion_audience.is_empty() {
            ENTRA_ASSERTION_AUDIENCE.to_string()
        } else {
            p.client_assertion_audience.clone()
        })
    }

    /// Exchange an authorization code for IDP tokens.
    ///
    /// `client_assertion` is the kernel-minted assertion of a federated
    /// provider (see `client_assertion_audience`), sent in place of a client
    /// secret; it is ignored for any other provider.
    pub async fn exchange_code(
        &self,
        provider_index: i32,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
        client_assertion: Option<&str>,
    ) -> Result<TokenResponse, ExchangeError> {
        let prov = self.providers.get(&provider_index).ok_or_else(|| ExchangeError {
            kind: ExchangeErrorKind::Internal,
            provider: format!("provider {provider_index}"),
            reason: "unknown provider",
            detail: format!("unknown provider index {provider_index}"),
        })?;
        let fail = |kind, reason, detail| ExchangeError {
            kind,
            provider: prov.provider_cfg.name.clone(),
            reason,
            detail,
        };

        let token_endpoint = self
            .endpoint(prov, "token endpoint", |c| c.token_endpoint.clone())
            .await
            .map_err(|e| fail(ExchangeErrorKind::Unavailable, "discovery failed", e))?;

        let client_secret: String;
        let mut params = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", prov.redirect_uri(redirect_uri)),
            ("client_id", &prov.provider_cfg.client_id),
            ("code_verifier", code_verifier),
        ];
        if prov.provider_cfg.client_auth == ClientAuth::Federated as i32 {
            let assertion = client_assertion.filter(|a| !a.is_empty()).ok_or_else(|| {
                fail(ExchangeErrorKind::Internal, "no client assertion", "federated provider without its client assertion".to_string())
            })?;
            params.push(("client_assertion_type", JWT_BEARER_ASSERTION_TYPE));
            params.push(("client_assertion", assertion));
        } else {
            client_secret = match &prov.apple_secret {
                Some(apple) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    apple
                        .mint(now)
                        .map_err(|e| fail(ExchangeErrorKind::Misconfigured, "client secret not minted", e))?
                }
                None => prov.provider_cfg.client_secret.clone(),
            };
            params.push(("client_secret", &client_secret));
        }

        let resp = prov
            .http_client
            .post(&token_endpoint)
            .form(&params)
            .send()
            .await
            .map_err(|e| fail(ExchangeErrorKind::Unavailable, "unreachable", format!("token exchange: {e}")))?;

        let status = resp.status();
        let body = resp
            .bytes()
            .await
            .map_err(|e| fail(ExchangeErrorKind::Unavailable, "unreachable", format!("read body: {e}")))?;

        if !status.is_success() {
            let (kind, reason) = classify_token_error(status, &body);
            return Err(fail(
                kind,
                reason,
                format!("token endpoint returned {}: {}", status, String::from_utf8_lossy(&body)),
            ));
        }

        serde_json::from_slice(&body).map_err(|e| {
            fail(ExchangeErrorKind::Internal, "unreadable response", format!("parse token response: {e}"))
        })
    }

    /// The (issuer, client_id) an id_token from this provider must carry.
    ///
    /// Verification lives in auth.rs but the provider config is private here,
    /// so the two values the token must be BOUND to are exposed deliberately
    /// and narrowly. Without binding, a validly-signed token from one
    /// configured provider is accepted for another — the signature check alone
    /// does not catch that.
    ///
    /// For a provider with `issuer_template` the issuer is that template, still
    /// holding "{tid}"; `verify_id_token` fills it from the verified token.
    pub fn expected_claims(&self, provider_index: i32) -> Result<(String, String), String> {
        let prov = self
            .providers
            .get(&provider_index)
            .ok_or_else(|| format!("unknown provider index {provider_index}"))?;
        let issuer = if prov.provider_cfg.issuer_template.is_empty() {
            &prov.provider_cfg.issuer
        } else {
            &prov.provider_cfg.issuer_template
        };
        Ok((
            issuer.trim_end_matches('/').to_string(),
            prov.provider_cfg.client_id.clone(),
        ))
    }

    /// The provider's discovery `id_token_signing_alg_values_supported`.
    ///
    /// Call it after `fetch_jwks`, which rediscovers when discovery has not
    /// yet succeeded. Empty when the provider lists none: a JWKS key without
    /// `alg` then verifies nothing (fail closed).
    pub async fn id_token_signing_algs(&self, provider_index: i32) -> Result<Vec<String>, String> {
        let prov = self
            .providers
            .get(&provider_index)
            .ok_or_else(|| format!("unknown provider index {provider_index}"))?;
        let cfg = prov.config.read().await;
        Ok(cfg
            .id_token_signing_alg_values_supported
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect())
    }

    /// Fetch the IDP's JWKS. Results are cached for refetch_interval.
    pub async fn fetch_jwks(&self, provider_index: i32) -> Result<Vec<JwkEntry>, String> {
        let prov = self
            .providers
            .get(&provider_index)
            .ok_or_else(|| format!("unknown provider index {provider_index}"))?;

        // Check cache
        {
            let cache = prov.jwks.read().await;
            if let Some(last) = cache.last_fetch {
                if last.elapsed() < self.refetch_interval && !cache.keys.is_empty() {
                    return Ok(cache.keys.clone());
                }
            }
        }

        let jwks_uri = self
            .endpoint(prov, "JWKS URI", |c| c.jwks_uri.clone())
            .await?;

        let resp = prov
            .http_client
            .get(&jwks_uri)
            .send()
            .await
            .map_err(|e| format!("fetch JWKS: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("JWKS endpoint returned {}", resp.status()));
        }

        let body = resp.bytes().await.map_err(|e| format!("read body: {e}"))?;

        #[derive(serde::Deserialize)]
        struct JwksResponse {
            keys: Vec<JwkEntry>,
        }

        let jwks: JwksResponse =
            serde_json::from_slice(&body).map_err(|e| format!("parse JWKS: {e}"))?;

        // Update cache
        let keys = jwks.keys;
        {
            let mut cache = prov.jwks.write().await;
            cache.keys = keys.clone();
            cache.last_fetch = Some(Instant::now());
        }

        Ok(keys)
    }

    /// Return the IDP's end-session URL for a provider, or empty string.
    pub async fn end_session_endpoint(&self, provider_index: i32) -> String {
        if let Some(prov) = self.providers.get(&provider_index) {
            let cfg = prov.config.read().await;
            cfg.end_session_endpoint
                .as_deref()
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        }
    }
}

/// `url` with `query` added to its query component, before any fragment.
///
/// A callback like `https://app.example/cb#screen` gets
/// `https://app.example/cb?code=...#screen`, not parameters inside the
/// fragment (oauth#60). An IDP endpoint that already carries a query, which
/// OIDC Core §3.1.2.1 allows for the authorization endpoint, gets its
/// parameters after an '&', not a second '?'. RFC 3986: the fragment starts at
/// the first '#', and a query before it at the first '?'. The rest of the URL
/// is kept byte for byte, so a callback stays the URL the allowlist approved.
pub(crate) fn with_query(url: &str, query: &str) -> String {
    let (base, fragment) = match url.split_once('#') {
        Some((base, fragment)) => (base, Some(fragment)),
        None => (url, None),
    };
    let separator = if base.contains('?') { '&' } else { '?' };
    match fragment {
        Some(fragment) => format!("{base}{separator}{query}#{fragment}"),
        None => format!("{base}{separator}{query}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::net::{Ipv4Addr, SocketAddr};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use x509::x509::{X509CertRequest, X509ExtKeyUsage, X509KeyUsage};
    use x509::{ImmutableCert, ImmutableCertChain};

    /// Throwaway TLS certificates and keys, as PEM, issued once per run with the
    /// chassis signer (oauth#26), so no private key is committed.
    struct TlsFixtures {
        /// An **Ed25519** root CA. It exists to test the specific claim the
        /// removed `danger_accept_invalid_certs` workaround was justified by:
        /// that rustls-webpki cannot verify an Ed25519 CA chain. It can.
        ca: String,
        /// An ECDSA P-256 leaf for `localhost`, issued by the Ed25519 CA: the
        /// shape the live IDP presents (Let's Encrypt issues ECDSA leaves under
        /// its Ed25519 `YE1` intermediate).
        leaf_crt: String,
        leaf_key: String,
        /// A self-signed P-256 leaf for the same name, chaining to nothing. It
        /// plays the interceptor that verification must refuse.
        rogue_crt: String,
        rogue_key: String,
    }

    fn tls() -> &'static TlsFixtures {
        static TLS: std::sync::OnceLock<TlsFixtures> = std::sync::OnceLock::new();
        TLS.get_or_init(|| {
            use crate::test_keys::{private_pem, public_key};
            use key::keys::{generate_ec_p256_key, generate_ed25519_key};

            const CA_NAME: &str = "oauth-test-ed25519-ca";
            let exp = (std::time::SystemTime::now() + Duration::from_secs(24 * 3600))
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let pem = |cert: &ImmutableCert| String::from_utf8(cert.pem_bytes().to_vec()).unwrap();

            // The chassis self_sign never marks a cert as a CA, so the root
            // takes two steps: a self-signed bootstrap cert, which then issues
            // the CA cert over the same key and name.
            let ca_key = generate_ed25519_key().unwrap();
            let bootstrap = ImmutableCertChain::for_self_signing(ca_key.clone())
                .self_sign(CA_NAME, exp, X509KeyUsage::CertSign, &[])
                .unwrap();
            let ca = ImmutableCertChain::new(vec![bootstrap], Some(ca_key.clone()))
                .unwrap()
                .sign(&X509CertRequest {
                    public_key: Some(public_key(&ca_key)),
                    exp,
                    key_usage: X509KeyUsage::CertSign,
                    issuer: CA_NAME.to_string(),
                    is_ca: true,
                    path_len_constraint: -1,
                    ..Default::default()
                })
                .unwrap();
            let ca_pem = pem(&ca);

            let leaf_key = generate_ec_p256_key().unwrap();
            let leaf = ImmutableCertChain::new(vec![ca], Some(ca_key))
                .unwrap()
                .sign(&X509CertRequest {
                    public_key: Some(public_key(&leaf_key)),
                    exp,
                    key_usage: X509KeyUsage::DigitalSignature,
                    ext_key_usage: vec![X509ExtKeyUsage::ServerAuth],
                    issuer: "localhost".to_string(),
                    dns_names: vec!["localhost".to_string()],
                    ..Default::default()
                })
                .unwrap();

            let rogue_key = generate_ec_p256_key().unwrap();
            let rogue = ImmutableCertChain::for_self_signing(rogue_key.clone())
                .self_sign("localhost", exp, X509KeyUsage::DigitalSignature, &[X509ExtKeyUsage::ServerAuth])
                .unwrap();

            TlsFixtures {
                ca: ca_pem,
                leaf_crt: pem(&leaf),
                leaf_key: private_pem(&leaf_key).to_string(),
                rogue_crt: pem(&rogue),
                rogue_key: private_pem(&rogue_key).to_string(),
            }
        })
    }

    /// Stand up a throwaway HTTPS listener serving an OIDC discovery document.
    ///
    /// `chain_pem` is what the server presents; the tests vary it to play either
    /// the legitimate IDP (leaf under the Ed25519 test CA) or an interceptor
    /// (self-signed cert the client has no reason to trust).
    async fn spawn_idp(chain_pem: &str, key_pem: &str) -> u16 {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let certs = rustls_pemfile::certs(&mut BufReader::new(chain_pem.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .expect("parse server chain");
        let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_bytes()))
            .expect("parse server key")
            .expect("server key present");

        let cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("server config");
        let acceptor = TlsAcceptor::from(Arc::new(cfg));

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("local addr").port();

        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // A failed handshake is the expected outcome in the negative
                    // tests, so it is dropped rather than treated as an error.
                    let Ok(mut tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let body = r#"{"authorization_endpoint":"https://idp.test/auth","token_endpoint":"https://idp.test/token","jwks_uri":"https://idp.test/jwks"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        port
    }

    fn provider(port: u16, ca_pem: &str) -> ProviderConfig {
        ProviderConfig {
            enable: true,
            name: "test".to_string(),
            issuer: format!("https://localhost:{port}"),
            client_id: "test-client".to_string(),
            ca_pem: ca_pem.to_string(),
            ..Default::default()
        }
    }

    /// Drive the client all the way to a discovered endpoint.
    ///
    /// `OidcClient::new` deliberately swallows a discovery failure and falls back
    /// to configured endpoint overrides, so it is not the observable. No overrides
    /// are set here, so `build_authorize_url` re-runs discovery and surfaces the
    /// real result.
    async fn discover_via_client(p: ProviderConfig) -> Result<String, String> {
        let oc = OidcClient::new(&[p], &[], 3600, "").await?;
        oc.build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "", "", false)
            .await
    }

    /// reqwest's Display only prints the outermost error, so the TLS cause has to
    /// be pulled out of the source chain to be asserted on.
    fn error_chain(e: &dyn std::error::Error) -> String {
        let mut out = e.to_string();
        let mut src = e.source();
        while let Some(s) = src {
            out.push_str(&format!(" <- {s}"));
            src = s.source();
        }
        out
    }

    /// A caller-supplied nonce reaches the IDP's authorization endpoint. Without
    /// it the IDP has no reason to put a `nonce` claim in the id_token, so
    /// kernel's `origin_nonce` device-link check has nothing to compare.
    #[tokio::test]
    async fn a_supplied_nonce_is_sent_to_the_idp() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let oc = OidcClient::new(&[provider(port, &tls().ca)], &[], 3600, "")
            .await
            .expect("client");
        let url = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "device-key-thumbprint", "", false)
            .await
            .expect("authorize URL");
        assert!(
            url.contains("nonce=device-key-thumbprint"),
            "the supplied nonce must be in the query: {url}"
        );
    }

    /// Every login that is not proving device possession supplies no nonce, and
    /// must send no `nonce` param at all — not an empty one.
    #[tokio::test]
    async fn no_nonce_param_is_sent_when_none_is_supplied() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let oc = OidcClient::new(&[provider(port, &tls().ca)], &[], 3600, "")
            .await
            .expect("client");
        let url = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "", "", false)
            .await
            .expect("authorize URL");
        assert!(!url.contains("nonce="), "no nonce param may appear: {url}");
    }

    /// A fresh leg asks the IDP to authenticate the person again: prompt=login
    /// and max_age=0. Any other sign-in sends neither.
    #[tokio::test]
    async fn a_fresh_leg_sends_prompt_login_and_max_age_zero() {
        let port = spawn_idp(ED25519_LEAF_CRT, ED25519_LEAF_KEY).await;
        let oc = OidcClient::new(&[provider(port, ED25519_CA)], &[], 3600, "")
            .await
            .expect("client");
        let fresh = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "leg-nonce", "", true)
            .await
            .expect("authorize URL");
        let query: std::collections::HashMap<String, String> =
            serde_urlencoded::from_str(fresh.split_once('?').unwrap().1).unwrap();
        assert_eq!(query.get("prompt").map(String::as_str), Some("login"), "{fresh}");
        assert_eq!(query.get("max_age").map(String::as_str), Some("0"), "{fresh}");
        assert_eq!(query.get("nonce").map(String::as_str), Some("leg-nonce"), "{fresh}");
        assert_eq!(query.get("code_challenge_method").map(String::as_str), Some("S256"), "{fresh}");

        let plain = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "", "", false)
            .await
            .expect("authorize URL");
        assert!(!plain.contains("prompt=") && !plain.contains("max_age="), "{plain}");
    }

    /// The email the person already typed in our app reaches the IDP as
    /// `login_hint`, so its sign-in page does not ask for it again.
    #[tokio::test]
    async fn a_supplied_login_hint_is_sent_to_the_idp() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let oc = OidcClient::new(&[provider(port, &tls().ca)], &[], 3600, "")
            .await
            .expect("client");
        let url = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "", "ada@example.com", false)
            .await
            .expect("authorize URL");
        assert!(
            url.contains("login_hint=ada%40example.com"),
            "the supplied login_hint must be in the query: {url}"
        );
    }

    /// No email typed means no `login_hint` param at all — not an empty one.
    #[tokio::test]
    async fn no_login_hint_param_is_sent_when_none_is_supplied() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let oc = OidcClient::new(&[provider(port, &tls().ca)], &[], 3600, "")
            .await
            .expect("client");
        let url = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "", "", false)
            .await
            .expect("authorize URL");
        assert!(!url.contains("login_hint="), "no login_hint param may appear: {url}");
    }

    /// `+` and `@` are percent-encoded, so the IDP reads back the address as
    /// typed rather than `a b@example.com`.
    #[tokio::test]
    async fn a_login_hint_is_url_encoded() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let oc = OidcClient::new(&[provider(port, &tls().ca)], &[], 3600, "")
            .await
            .expect("client");
        let url = oc
            .build_authorize_url(0, "state", "verifier", "https://rp.test/cb", "", "a+b@example.com", false)
            .await
            .expect("authorize URL");
        assert!(
            url.contains("login_hint=a%2Bb%40example.com"),
            "the login_hint must be percent-encoded: {url}"
        );
    }

    /// The workaround this file used to carry claimed rustls-webpki cannot verify
    /// an Ed25519 CA chain. It can: this is a real TLS handshake against a real
    /// leaf issued by a real Ed25519 root, with verification fully enabled.
    #[tokio::test]
    async fn ed25519_ca_chain_verifies() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let url = discover_via_client(provider(port, &tls().ca))
            .await
            .expect("Ed25519 CA chain must verify");
        assert!(url.starts_with("https://idp.test/auth?"), "got {url}");
    }

    /// An authorization endpoint without a query gets the parameters after a
    /// '?'.
    #[tokio::test]
    async fn an_authorization_endpoint_without_a_query_gets_a_question_mark() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let mut p = provider(port, &tls().ca);
        p.authorization_endpoint = "https://idp.test/tenant/auth".to_string();
        let url = discover_via_client(p).await.expect("authorize URL");
        assert!(url.starts_with("https://idp.test/tenant/auth?response_type=code&"), "got {url}");
        assert_eq!(url.matches('?').count(), 1, "got {url}");
    }

    /// OIDC Core §3.1.2.1 lets the authorization endpoint carry a query: the
    /// parameters join it with '&', and the IDP still reads its own parameter.
    #[tokio::test]
    async fn an_authorization_endpoint_with_a_query_gets_an_ampersand() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        let mut p = provider(port, &tls().ca);
        p.authorization_endpoint = "https://idp.test/auth?p=B2C_1_signin".to_string();
        let url = discover_via_client(p).await.expect("authorize URL");
        assert!(url.starts_with("https://idp.test/auth?p=B2C_1_signin&response_type=code&"), "got {url}");
        assert_eq!(url.matches('?').count(), 1, "got {url}");
        let (_, query) = url.split_once('?').unwrap();
        let q: HashMap<String, String> = serde_urlencoded::from_str(query).expect("one query");
        assert_eq!(q["p"], "B2C_1_signin", "got {url}");
        assert_eq!(q["state"], "state", "got {url}");
    }

    /// The spec forbids a fragment on the endpoint, but a discovery document
    /// or a config may carry one: the parameters go before it, not inside it.
    #[tokio::test]
    async fn an_authorization_endpoint_with_a_fragment_gets_the_query_before_it() {
        let port = spawn_idp(&tls().leaf_crt, &tls().leaf_key).await;
        for (endpoint, prefix) in [
            ("https://idp.test/auth#x", "https://idp.test/auth?response_type=code&"),
            ("https://idp.test/auth?p=1#x", "https://idp.test/auth?p=1&response_type=code&"),
        ] {
            let mut p = provider(port, &tls().ca);
            p.authorization_endpoint = endpoint.to_string();
            let url = discover_via_client(p).await.expect("authorize URL");
            assert!(url.starts_with(prefix), "got {url}");
            let (_, fragment) = url.split_once('#').expect("the fragment is kept");
            assert_eq!(fragment, "x", "got {url}");
        }
    }

    /// The MITM case: an interceptor answers on the IDP's address with a cert the
    /// configured CA did not issue. The handshake must fail.
    #[tokio::test]
    async fn untrusted_cert_rejected_when_ca_configured() {
        let port = spawn_idp(&tls().rogue_crt, &tls().rogue_key).await;
        let err = discover_via_client(provider(port, &tls().ca))
            .await
            .expect_err("untrusted cert must not be accepted");
        assert!(err.contains("discovery retry"), "got {err}");
    }

    /// Same, with no ca_pem configured: the system trust store must not accept a
    /// self-signed IDP cert either.
    #[tokio::test]
    async fn untrusted_cert_rejected_with_system_roots() {
        let port = spawn_idp(&tls().rogue_crt, &tls().rogue_key).await;
        let err = discover_via_client(provider(port, ""))
            .await
            .expect_err("untrusted cert must not be accepted");
        assert!(err.contains("discovery retry"), "got {err}");
    }

    /// Names the actual rejection reason, which the OidcClient error string cannot
    /// carry (reqwest's Display drops the cause chain). Guards against the request
    /// failing for some unrelated reason and the tests above passing vacuously.
    #[tokio::test]
    async fn rejection_reason_is_certificate_verification() {
        let port = spawn_idp(&tls().rogue_crt, &tls().rogue_key).await;
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .http1_only()
            .build()
            .unwrap();
        let err = client
            .get(format!("https://localhost:{port}/.well-known/openid-configuration"))
            .send()
            .await
            .expect_err("must fail");
        let chain = error_chain(&err);
        assert!(
            chain.contains("UnknownIssuer") || chain.contains("certificate"),
            "expected a certificate failure, got: {chain}"
        );
    }

    /// Paired live control against the real IDP, opt-in because it needs the
    /// cluster. Run with OAUTH_TEST_LIVE_ISSUER=https://<keycloak>/realms/<realm>.
    #[tokio::test]
    async fn live_idp_verifies() {
        let Ok(issuer) = std::env::var("OAUTH_TEST_LIVE_ISSUER") else {
            eprintln!("skipped: OAUTH_TEST_LIVE_ISSUER not set");
            return;
        };
        let p = ProviderConfig {
            enable: true,
            name: "live".to_string(),
            issuer,
            client_id: "schematic".to_string(),
            ..Default::default()
        };
        let issuer = p.issuer.clone();
        let url = discover_via_client(p)
            .await
            .expect("live IDP chain must verify");
        assert!(url.contains("code_challenge_method=S256"), "got {url}");

        // Same fetch with the OS trust store switched off, which is what the
        // runtime image actually is: it ships no /etc/ssl/certs. If this fails,
        // verification works on a developer box and breaks in the cluster.
        let container_like = Client::builder()
            .timeout(Duration::from_secs(10))
            .tls_built_in_webpki_certs(true)
            .tls_built_in_native_certs(false)
            .http1_only()
            .build()
            .unwrap();
        let resp = container_like
            .get(format!("{issuer}/.well-known/openid-configuration"))
            .send()
            .await
            .expect("live IDP must verify against the compiled-in root store alone");
        assert!(resp.status().is_success(), "got {}", resp.status());
    }
}
