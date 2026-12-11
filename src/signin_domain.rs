//! A company's own IdP, read from the TXT record at `_tacplus.<domain>`
//! (oauth#66; roadmap decisions/own-idp-by-dns-txt-2026-12-08.md).
//!
//! A company that signs in with its own OIDC IdP (not Google or Microsoft)
//! publishes `v=TAC1;iss=<https issuer URL>` at `_tacplus.<domain>`. The record
//! names the IdP and proves the company controls the domain, in one step.
//! `lookup` reads it, checks the issuer, and fetches the issuer's discovery
//! document, which must name the same issuer.
//!
//! It is read when a domain is registered and on the periodic re-check, never at
//! sign-in: AuthorizeSignInDomain answers from the configured domains only
//! (oauth#15). What the callers do with the answer is theirs: a changed issuer
//! is reported and never followed on its own (the tenant's admin confirms it),
//! and a record the DNS says is gone (`Refusal::is_absent`) follows the lapse
//! rule, `dns_lapse_grace_seconds`; a failed lookup or fetch changes nothing.
//! A fetched document with unreadable JSON or unusable endpoints is refused.
//! DNS carries no secret: the client id and secret stay in the tenant's config.
//!
//! `signin_check` classifies the answer for kernel. Registration and the
//! periodic re-check do not call it yet.
// Nothing outside the tests calls the reader until part 2 (oauth#66) does.
#![cfg_attr(not(test), allow(dead_code))]

use std::time::Duration;

use hickory_resolver::TokioResolver;
use reqwest::Url;
use serde_json::Value;

use crate::signin_email::{public_https_client, read_capped, DnsResolver, LookupError, NonPublicAddress};

/// The name the record is published under, before the domain.
const RECORD_PREFIX: &str = "_tacplus.";

/// The record's version tag value.
const VERSION: &str = "TAC1";

/// Bounds on the discovery request: the whole exchange, and the body read. A
/// discovery document is a few KiB (Google's, Entra's, Okta's).
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_MAX_BODY: usize = 64 * 1024;

/// Host suffixes that never name a public host (RFC 6761, RFC 6762, RFC 8375,
/// and the private-use `.internal`). The discovery fetch refuses non-public
/// addresses anyway; these are refused before anything is asked.
const PRIVATE_SUFFIXES: [&str; 5] = [".localhost", ".local", ".internal", ".localdomain", ".home.arpa"];

/// What `_tacplus.<domain>` names: the IdP's issuer and the endpoints its
/// discovery document gives, what a provider config needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The record's `iss`, verbatim; the discovery document's `issuer` is equal.
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    pub end_session_endpoint: Option<String>,
    pub id_token_signing_algs: Vec<String>,
}

/// Why `lookup` names no IdP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not a plain DNS name; nothing was looked up.
    BadDomain,
    /// The DNS says there is no record: NXDOMAIN, NODATA, or no `v=TAC1` record
    /// among the name's TXT records. The one refusal the lapse rule counts.
    NoRecord,
    /// The DNS lookup failed (SERVFAIL, a timeout, the network). Says nothing
    /// about the record: it changes nothing, and is reported.
    LookupFailed(String),
    /// A `v=TAC1` record that does not follow the grammar.
    Malformed(String),
    /// Two or more `v=TAC1` records naming different issuers.
    Conflicting,
    /// The issuer is not an https URL.
    NotHttps,
    /// The issuer is an https URL an issuer cannot be.
    BadIssuer(&'static str),
    /// The issuer's host is not public, by its name or by its addresses.
    NonPublicHost,
    /// The discovery fetch failed. Like `LookupFailed`, it changes nothing.
    DiscoveryFailed(String),
    /// The issuer published a discovery document the reader cannot use.
    DiscoveryUnusable(String),
    /// The discovery document names another issuer than the record.
    IssuerMismatch { record: String, discovered: String },
}

impl Refusal {
    /// Whether the DNS said that the domain names no IdP: the one refusal the
    /// lapse rule counts at once. A failed lookup or fetch is not, and neither
    /// is a record that is there but refused: that counts only once persistent
    /// (Jody, oauth#66 2026-12-10; `signin_check` classifies it for kernel).
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::NoRecord)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadDomain => f.write_str("not a plain domain name"),
            Self::NoRecord => write!(f, "no {RECORD_PREFIX}<domain> v={VERSION} record"),
            Self::LookupFailed(e) => write!(f, "the DNS lookup failed: {e}"),
            Self::Malformed(why) => write!(f, "the v={VERSION} record is malformed: {why}"),
            Self::Conflicting => write!(f, "more than one v={VERSION} record, naming different issuers"),
            Self::NotHttps => f.write_str("the issuer is not an https URL"),
            Self::BadIssuer(why) => write!(f, "the issuer URL has {why}"),
            Self::NonPublicHost => f.write_str("the issuer's host is not public"),
            Self::DiscoveryFailed(e) => write!(f, "the issuer's discovery failed: {e}"),
            Self::DiscoveryUnusable(why) => write!(f, "the issuer's discovery document is unusable: {why}"),
            Self::IssuerMismatch { record, discovered } => {
                write!(f, "the discovery document names issuer {discovered:?}, the record {record:?}")
            }
        }
    }
}

/// Why a discovery fetch has no body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The host resolves to a non-public address; nothing was sent.
    NonPublicAddress,
    /// Anything else: the connection, TLS, a status, the size or the time.
    Failed(String),
}

/// DiscoveryFetcher GETs an issuer's discovery document.
///
/// A trait so the tests can answer from a table; the service uses
/// `PublicDiscovery`.
#[tonic::async_trait]
pub trait DiscoveryFetcher: Send + Sync {
    /// The body of an https GET of `url`, or why not.
    async fn get(&self, url: &Url) -> Result<Vec<u8>, FetchError>;
}

/// PublicDiscovery fetches with WebFinger's guards (`public_https_client`): the
/// issuer is whatever the domain's DNS says, so a request from inside the
/// cluster to a host someone outside chose. https only, public addresses only,
/// no proxy, no redirects, the time and the body bounded.
pub struct PublicDiscovery {
    client: reqwest::Client,
}

impl PublicDiscovery {
    pub fn new(resolver: TokioResolver) -> reqwest::Result<Self> {
        Ok(Self { client: public_https_client(resolver, DISCOVERY_TIMEOUT)? })
    }
}

#[tonic::async_trait]
impl DiscoveryFetcher for PublicDiscovery {
    async fn get(&self, url: &Url) -> Result<Vec<u8>, FetchError> {
        // trace: unrelated: registration and the re-check are not a request's
        // work, and the issuer is a host outside the fleet.
        let resp = self.client.get(url.clone()).send().await.map_err(|e| {
            if refused_as_non_public(&e) {
                FetchError::NonPublicAddress
            } else {
                FetchError::Failed(e.to_string())
            }
        })?;
        if !resp.status().is_success() {
            return Err(FetchError::Failed(format!("status {}", resp.status())));
        }
        read_capped(resp, DISCOVERY_MAX_BODY).await.map_err(FetchError::Failed)
    }
}

/// Whether PublicOnly refused the request's host, anywhere in its causes.
fn refused_as_non_public(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(e);
    while let Some(err) = cause {
        if err.is::<NonPublicAddress>() {
            return true;
        }
        cause = err.source();
    }
    false
}

/// The IdP `_tacplus.<domain>` names, or why not. One TXT query, then (for a
/// record that passes) one discovery fetch.
pub async fn lookup(resolver: &dyn DnsResolver, fetcher: &dyn DiscoveryFetcher, domain: &str) -> Result<Record, Refusal> {
    let domain = domain.strip_suffix('.').unwrap_or(domain).to_ascii_lowercase();
    if !is_plain_domain(&domain) {
        return Err(Refusal::BadDomain);
    }
    let records = match resolver.txt(&format!("{RECORD_PREFIX}{domain}")).await {
        Ok(records) => records,
        Err(LookupError::NoRecords) => return Err(Refusal::NoRecord),
        Err(LookupError::Failed(e)) => return Err(Refusal::LookupFailed(e)),
    };
    let iss = tac1_iss(&records)?;
    let url = check_issuer(&iss)?;
    discover(fetcher, &iss, &url).await
}

/// Whether `domain` is a plain DNS name: ASCII letters, digits and hyphens in
/// labels of 1 to 63 bytes, at least two labels, 253 bytes at most. An IP
/// literal is not one (its last label is all digits).
fn is_plain_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            (1..=63).contains(&l.len())
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
        && !labels.last().is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
}

/// The issuer the `v=TAC1` records among `records` (a TXT answer, each record's
/// character-strings concatenated) name, verbatim.
///
/// The grammar, after `openid_iss`'s `v=OID1` (src/signin_email.rs):
/// - `record = tag *(";" tag)`, `tag = name "=" value`; whitespace around a tag,
///   its name and its value is ignored, and so are empty tags (a trailing `;`).
/// - Tag names are case-insensitive, and so is the `v` value.
/// - A record whose first tag is not `v=TAC1` is not one of ours and is ignored:
///   another TXT record at the name, or a later version.
/// - A TAC1 record has exactly one non-empty `iss`; a tag without `=` or a tag
///   name twice is malformed. Other tags are ignored: `v` is the version gate,
///   and a tag whose meaning must be understood comes with a new version.
///
/// None of ours is `NoRecord`. Any TAC1 record malformed is `Malformed`, even
/// next to a good one. Several naming the same issuer (byte-equal) are one:
/// the meaning is plain, and refusing would lapse a domain for a duplicate.
/// Several naming different issuers are `Conflicting`.
fn tac1_iss(records: &[String]) -> Result<String, Refusal> {
    let mut found: Option<String> = None;
    for record in records {
        let Some(iss) = parse_tac1(record)? else { continue };
        match &found {
            Some(seen) if *seen != iss => return Err(Refusal::Conflicting),
            _ => found = Some(iss),
        }
    }
    found.ok_or(Refusal::NoRecord)
}

/// One record's `iss`: None when it is not a TAC1 record.
fn parse_tac1(record: &str) -> Result<Option<String>, Refusal> {
    let mut tags = record.split(';').map(str::trim).filter(|t| !t.is_empty());
    let Some((name, value)) = tags.next().and_then(|t| t.split_once('=')) else {
        return Ok(None);
    };
    if !name.trim().eq_ignore_ascii_case("v") || !value.trim().eq_ignore_ascii_case(VERSION) {
        return Ok(None);
    }
    let mut seen = vec!["v".to_string()];
    let mut iss = None;
    for tag in tags {
        let (name, value) = tag.split_once('=').ok_or_else(|| Refusal::Malformed(format!("tag {tag:?} has no '='")))?;
        let name = name.trim().to_ascii_lowercase();
        if seen.contains(&name) {
            return Err(Refusal::Malformed(format!("tag {name:?} appears twice")));
        }
        if name == "iss" {
            iss = Some(value.trim().to_string());
        }
        seen.push(name);
    }
    match iss {
        Some(iss) if !iss.is_empty() => Ok(Some(iss)),
        Some(_) => Err(Refusal::Malformed("iss is empty".to_string())),
        None => Err(Refusal::Malformed("no iss".to_string())),
    }
}

/// The issuer as a URL, when it can be one: https, a public DNS name for its
/// host, and no userinfo, query or fragment (an issuer has neither query nor
/// fragment, OIDC Core 1.0 section 2).
fn check_issuer(iss: &str) -> Result<Url, Refusal> {
    let url = Url::parse(iss).map_err(|e| Refusal::Malformed(format!("iss is not a URL: {e}")))?;
    if url.scheme() != "https" {
        return Err(Refusal::NotHttps);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Refusal::BadIssuer("userinfo"));
    }
    if url.fragment().is_some() {
        return Err(Refusal::BadIssuer("a fragment"));
    }
    if url.query().is_some() {
        return Err(Refusal::BadIssuer("a query"));
    }
    // `domain` is None for an IP literal host.
    let host = match (url.domain(), url.host_str()) {
        (Some(host), _) => host,
        (None, Some(_)) => return Err(Refusal::BadIssuer("an IP address for its host, not a DNS name")),
        (None, None) => return Err(Refusal::Malformed("iss has no host".to_string())),
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    if !host.contains('.') || host == "localhost" || PRIVATE_SUFFIXES.iter().any(|s| host.ends_with(s)) {
        return Err(Refusal::NonPublicHost);
    }
    Ok(url)
}

/// A discovery document, as far as the reader needs.
fn discovered(doc: &serde_json::Map<String, Value>, iss: &str) -> Result<Record, Refusal> {
    let issuer = doc.get("issuer").and_then(Value::as_str).unwrap_or_default();
    // OIDC Discovery 1.0 section 4.3: exactly the issuer the document was
    // fetched for, no normalization.
    if issuer != iss {
        return Err(Refusal::IssuerMismatch { record: iss.to_string(), discovered: issuer.to_string() });
    }
    let endpoint = |key: &str| -> Result<Option<String>, Refusal> {
        let Some(value) = doc.get(key) else { return Ok(None) };
        let https = value.as_str().filter(|v| Url::parse(v).is_ok_and(|u| u.scheme() == "https"));
        https.map(|v| Some(v.to_string())).ok_or_else(|| Refusal::DiscoveryUnusable(format!("{key} is not an https URL")))
    };
    let required =
        |key: &str| endpoint(key)?.ok_or_else(|| Refusal::DiscoveryUnusable(format!("the document has no {key}")));
    Ok(Record {
        issuer: issuer.to_string(),
        authorization_endpoint: required("authorization_endpoint")?,
        token_endpoint: required("token_endpoint")?,
        jwks_uri: required("jwks_uri")?,
        end_session_endpoint: endpoint("end_session_endpoint")?,
        // Read leniently, as src/oidc.rs does: a non-string entry is dropped.
        id_token_signing_algs: doc
            .get("id_token_signing_alg_values_supported")
            .and_then(Value::as_array)
            .map(|algs| algs.iter().filter_map(|a| a.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
    })
}

/// Fetch `iss`'s discovery document (OIDC Discovery 1.0 section 4.1: the
/// issuer, one trailing `/` dropped, then `/.well-known/openid-configuration`)
/// and read it.
async fn discover(fetcher: &dyn DiscoveryFetcher, iss: &str, url: &Url) -> Result<Record, Refusal> {
    let mut well_known = url.clone();
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    well_known.set_path(&format!("{path}/.well-known/openid-configuration"));
    let body = fetcher.get(&well_known).await.map_err(|e| match e {
        FetchError::NonPublicAddress => Refusal::NonPublicHost,
        FetchError::Failed(e) => Refusal::DiscoveryFailed(e),
    })?;
    let doc: Value =
        serde_json::from_slice(&body).map_err(|e| Refusal::DiscoveryUnusable(format!("the document is not JSON: {e}")))?;
    let doc = doc.as_object().ok_or_else(|| Refusal::DiscoveryUnusable("the document is not an object".to_string()))?;
    discovered(doc, iss)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Answers TXT from a table, recording the names asked. A name not in it
    /// is NXDOMAIN; `_tacplus.servfail.example` fails.
    #[derive(Default)]
    pub(crate) struct FakeResolver {
        txt: HashMap<String, Vec<String>>,
        asked: Mutex<Vec<String>>,
    }

    #[tonic::async_trait]
    impl DnsResolver for FakeResolver {
        async fn mx(&self, domain: &str) -> Result<Vec<(u16, String)>, String> {
            panic!("the reader asks no MX ({domain})")
        }

        async fn txt(&self, name: &str) -> Result<Vec<String>, LookupError> {
            self.asked.lock().unwrap().push(name.to_string());
            if name == "_tacplus.servfail.example" {
                return Err(LookupError::Failed("SERVFAIL".to_string()));
            }
            self.txt.get(name).cloned().ok_or(LookupError::NoRecords)
        }
    }

    /// Answers discovery from a table by URL, recording the URLs asked. A URL
    /// not in it fails.
    #[derive(Default)]
    pub(crate) struct FakeFetcher {
        docs: HashMap<String, Result<Vec<u8>, FetchError>>,
        asked: Mutex<Vec<String>>,
    }

    #[tonic::async_trait]
    impl DiscoveryFetcher for FakeFetcher {
        async fn get(&self, url: &Url) -> Result<Vec<u8>, FetchError> {
            self.asked.lock().unwrap().push(url.to_string());
            self.docs.get(url.as_str()).cloned().unwrap_or_else(|| Err(FetchError::Failed("connection refused".to_string())))
        }
    }

    pub(crate) const ISS: &str = "https://idp.example.com";
    pub(crate) const WELL_KNOWN: &str = "https://idp.example.com/.well-known/openid-configuration";

    /// A discovery document for `issuer`, with `edit` applied.
    pub(crate) fn doc(issuer: &str, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Vec<u8> {
        let mut d = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": "https://idp.example.com/authorize",
            "token_endpoint": "https://idp.example.com/token",
            "jwks_uri": "https://keys.idp.example.com/jwks",
            "id_token_signing_alg_values_supported": ["RS256", 7, "ES256"],
        });
        edit(d.as_object_mut().unwrap());
        serde_json::to_vec(&d).unwrap()
    }

    /// `domain`'s TXT records, and the fetcher serving `docs`.
    pub(crate) fn world(domain: &str, records: &[&str], docs: Vec<(&str, Result<Vec<u8>, FetchError>)>) -> (FakeResolver, FakeFetcher) {
        let resolver = FakeResolver {
            txt: HashMap::from([(format!("_tacplus.{domain}"), records.iter().map(|r| r.to_string()).collect())]),
            ..Default::default()
        };
        let fetcher =
            FakeFetcher { docs: docs.into_iter().map(|(u, d)| (u.to_string(), d)).collect(), ..Default::default() };
        (resolver, fetcher)
    }

    /// `lookup` of `example.com` publishing `records`, its issuer serving a
    /// good document at WELL_KNOWN.
    async fn read(records: &[&str]) -> Result<Record, Refusal> {
        let (resolver, fetcher) = world("example.com", records, vec![(WELL_KNOWN, Ok(doc(ISS, |_| {})))]);
        lookup(&resolver, &fetcher, "example.com").await
    }

    pub(crate) fn good() -> Record {
        Record {
            issuer: ISS.to_string(),
            authorization_endpoint: "https://idp.example.com/authorize".to_string(),
            token_endpoint: "https://idp.example.com/token".to_string(),
            jwks_uri: "https://keys.idp.example.com/jwks".to_string(),
            end_session_endpoint: None,
            id_token_signing_algs: vec!["RS256".to_string(), "ES256".to_string()],
        }
    }

    #[tokio::test]
    async fn a_good_record_answers_the_issuer_and_its_endpoints() {
        let (resolver, fetcher) = world("example.com", &["v=TAC1;iss=https://idp.example.com"], vec![(WELL_KNOWN, Ok(doc(ISS, |_| {})))]);
        assert_eq!(lookup(&resolver, &fetcher, "Example.COM.").await, Ok(good()));
        assert_eq!(*resolver.asked.lock().unwrap(), ["_tacplus.example.com"], "one query, the domain lowercased");
        assert_eq!(*fetcher.asked.lock().unwrap(), [WELL_KNOWN]);
    }

    #[tokio::test]
    async fn an_issuer_with_a_path_is_discovered_under_its_path() {
        let iss = "https://idp.example.com/tenant/";
        let url = "https://idp.example.com/tenant/.well-known/openid-configuration";
        let (resolver, fetcher) = world("example.com", &["v=TAC1;iss=https://idp.example.com/tenant/"], vec![(url, Ok(doc(iss, |_| {})))]);
        let record = lookup(&resolver, &fetcher, "example.com").await.unwrap();
        assert_eq!(record.issuer, iss);
        assert_eq!(*fetcher.asked.lock().unwrap(), [url]);
    }

    #[tokio::test]
    async fn the_end_session_endpoint_is_kept_when_the_document_has_one() {
        let (resolver, fetcher) = world(
            "example.com",
            &["v=TAC1;iss=https://idp.example.com"],
            vec![(WELL_KNOWN, Ok(doc(ISS, |d| { d.insert("end_session_endpoint".into(), "https://idp.example.com/logout".into()); })))],
        );
        let record = lookup(&resolver, &fetcher, "example.com").await.unwrap();
        assert_eq!(record.end_session_endpoint.as_deref(), Some("https://idp.example.com/logout"));
    }

    #[tokio::test]
    async fn no_record_is_absent() {
        let (resolver, fetcher) = world("other.example", &[], vec![]);
        let refusal = lookup(&resolver, &fetcher, "example.com").await.unwrap_err();
        assert_eq!(refusal, Refusal::NoRecord);
        assert!(refusal.is_absent());
        assert!(fetcher.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_other_txt_records_or_none_at_all_is_absent() {
        assert_eq!(read(&[]).await, Err(Refusal::NoRecord), "NODATA");
        assert_eq!(read(&["google-site-verification=abc123"]).await, Err(Refusal::NoRecord));
        assert_eq!(read(&["v=spf1 -all", "v=TAC2;iss=https://idp.example.com"]).await, Err(Refusal::NoRecord));
        // `v` not first: not a TAC1 record.
        assert_eq!(read(&["iss=https://idp.example.com;v=TAC1"]).await, Err(Refusal::NoRecord));
    }

    #[tokio::test]
    async fn a_lookup_failure_is_reported_not_absent_and_fetches_nothing() {
        let (resolver, fetcher) = world("servfail.example", &[], vec![]);
        let refusal = lookup(&resolver, &fetcher, "servfail.example").await.unwrap_err();
        assert_eq!(refusal, Refusal::LookupFailed("SERVFAIL".to_string()));
        assert!(!refusal.is_absent());
        assert!(fetcher.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_malformed_record_is_refused() {
        for record in [
            "v=TAC1",
            "v=TAC1;iss=",
            "v=TAC1;iss= ;",
            "v=TAC1;iss=https://idp.example.com;iss=https://idp.example.com",
            "v=TAC1;ISS=https://idp.example.com;iss=https://idp.example.com",
            "v=TAC1;v=TAC1;iss=https://idp.example.com",
            "v=TAC1;iss=https://idp.example.com;comment",
            "v=TAC1;iss=idp.example.com",
            "v=TAC1;iss=not a url",
        ] {
            assert!(matches!(read(&[record]).await, Err(Refusal::Malformed(_))), "{record}");
        }
    }

    #[tokio::test]
    async fn a_malformed_record_next_to_a_good_one_is_refused() {
        let refusal = read(&["v=TAC1;iss=https://idp.example.com", "v=TAC1"]).await;
        assert!(matches!(refusal, Err(Refusal::Malformed(_))), "{refusal:?}");
    }

    #[tokio::test]
    async fn two_records_naming_different_issuers_conflict() {
        let refusal = read(&["v=TAC1;iss=https://idp.example.com", "v=TAC1;iss=https://other.example.com"]).await;
        assert_eq!(refusal, Err(Refusal::Conflicting));
        // Byte-equal only: a trailing slash is another issuer.
        let refusal = read(&["v=TAC1;iss=https://idp.example.com", "v=TAC1;iss=https://idp.example.com/"]).await;
        assert_eq!(refusal, Err(Refusal::Conflicting));
    }

    #[tokio::test]
    async fn two_records_naming_the_same_issuer_are_one() {
        let records = ["v=TAC1;iss=https://idp.example.com", "v=tac1; iss = https://idp.example.com"];
        assert_eq!(read(&records).await, Ok(good()));
    }

    #[tokio::test]
    async fn tags_tolerate_case_whitespace_empty_and_unknown_tags() {
        assert_eq!(read(&[" V=tac1 ; ISS= https://idp.example.com ;"]).await, Ok(good()));
        assert_eq!(read(&["v=TAC1;;note=hello;iss=https://idp.example.com"]).await, Ok(good()));
    }

    #[tokio::test]
    async fn a_non_https_issuer_is_refused() {
        assert_eq!(read(&["v=TAC1;iss=http://idp.example.com"]).await, Err(Refusal::NotHttps));
        assert_eq!(read(&["v=TAC1;iss=ftp://idp.example.com"]).await, Err(Refusal::NotHttps));
    }

    #[tokio::test]
    async fn an_issuer_with_userinfo_a_query_a_fragment_or_an_ip_is_refused() {
        for (iss, why) in [
            ("https://user@idp.example.com", "userinfo"),
            ("https://user:pw@idp.example.com", "userinfo"),
            ("https://idp.example.com#frag", "a fragment"),
            ("https://idp.example.com?tenant=1", "a query"),
            ("https://203.0.113.7", "an IP address for its host, not a DNS name"),
            ("https://[2001:4860::1]", "an IP address for its host, not a DNS name"),
        ] {
            assert_eq!(read(&[&format!("v=TAC1;iss={iss}")]).await, Err(Refusal::BadIssuer(why)), "{iss}");
        }
    }

    #[tokio::test]
    async fn a_non_public_issuer_host_is_refused_before_any_fetch() {
        for iss in ["https://localhost", "https://idp.localhost", "https://idp.internal", "https://idp", "https://nas.home.arpa", "https://printer.local."] {
            let (resolver, fetcher) = world("example.com", &[&format!("v=TAC1;iss={iss}")], vec![]);
            assert_eq!(lookup(&resolver, &fetcher, "example.com").await, Err(Refusal::NonPublicHost), "{iss}");
            assert!(fetcher.asked.lock().unwrap().is_empty(), "{iss}");
        }
    }

    #[tokio::test]
    async fn an_issuer_resolving_to_a_non_public_address_is_refused() {
        let (resolver, fetcher) = world("example.com", &["v=TAC1;iss=https://idp.example.com"], vec![(WELL_KNOWN, Err(FetchError::NonPublicAddress))]);
        assert_eq!(lookup(&resolver, &fetcher, "example.com").await, Err(Refusal::NonPublicHost));
    }

    #[tokio::test]
    async fn a_discovery_document_naming_another_issuer_is_refused() {
        for discovered in ["https://idp.example.com/", "https://IDP.example.com", "https://evil.example.com", ""] {
            let (resolver, fetcher) = world("example.com", &["v=TAC1;iss=https://idp.example.com"], vec![(WELL_KNOWN, Ok(doc(discovered, |_| {})))]);
            assert_eq!(
                lookup(&resolver, &fetcher, "example.com").await,
                Err(Refusal::IssuerMismatch { record: ISS.to_string(), discovered: discovered.to_string() }),
                "{discovered}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_discovery_fetch_is_reported() {
        let (resolver, fetcher) = world(
            "example.com",
            &["v=TAC1;iss=https://idp.example.com"],
            vec![(WELL_KNOWN, Err(FetchError::Failed("timed out".into())))],
        );
        let refusal = lookup(&resolver, &fetcher, "example.com").await.unwrap_err();
        assert_eq!(refusal, Refusal::DiscoveryFailed("timed out".into()));
        assert!(!refusal.is_absent());
    }

    #[tokio::test]
    async fn an_unusable_discovery_document_is_refused() {
        let cases = [
            b"<html>".to_vec(),
            b"[]".to_vec(),
            doc(ISS, |d| { d.remove("jwks_uri"); }),
            doc(ISS, |d| { d.insert("token_endpoint".into(), "http://idp.example.com/token".into()); }),
            doc(ISS, |d| { d.insert("authorization_endpoint".into(), 7.into()); }),
            doc(ISS, |d| { d.insert("end_session_endpoint".into(), "http://idp.example.com/logout".into()); }),
        ];
        for (i, body) in cases.into_iter().enumerate() {
            let (resolver, fetcher) = world("example.com", &["v=TAC1;iss=https://idp.example.com"], vec![(WELL_KNOWN, Ok(body))]);
            let refusal = lookup(&resolver, &fetcher, "example.com").await.unwrap_err();
            assert!(matches!(refusal, Refusal::DiscoveryUnusable(_)), "case {i}: {refusal:?}");
            assert!(!refusal.is_absent(), "case {i}");
        }
    }

    #[tokio::test]
    async fn a_name_that_is_not_a_plain_domain_is_never_looked_up() {
        for domain in ["", "com", "203.0.113.7", "a b.example", "_tacplus.example.com", "-x.example", "evil.example/x", "ex%61mple.com"] {
            let (resolver, fetcher) = world("example.com", &[], vec![]);
            assert_eq!(lookup(&resolver, &fetcher, domain).await, Err(Refusal::BadDomain), "{domain:?}");
            assert!(resolver.asked.lock().unwrap().is_empty(), "{domain:?}");
        }
    }

    /// The real fetcher's guard: a loopback host is refused by its address
    /// before anything is sent, and the refusal is told from a failure.
    #[tokio::test]
    async fn the_real_fetcher_refuses_a_loopback_host() {
        let resolver = TokioResolver::builder_tokio().unwrap().build().unwrap();
        let fetcher = PublicDiscovery::new(resolver).unwrap();
        let url = Url::parse("https://localhost:9/.well-known/openid-configuration").unwrap();
        assert_eq!(fetcher.get(&url).await, Err(FetchError::NonPublicAddress));
    }
}
