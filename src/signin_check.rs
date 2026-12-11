//! One sign-in domain check for kernel's state transition (oauth#66).
//! The TXT record proves control of the company domain. Before reporting an
//! issuer, we also need proof that the company controls the IdP it named.
//! Kernel uses the check's start time to decide whether the result is stale.
#![cfg_attr(not(test), allow(dead_code))]

use crate::signin_domain::{self, DiscoveryFetcher, Record, Refusal};
use crate::signin_email::DnsResolver;

/// The results kernel's sign-in domain transition accepts.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckResult {
    /// The TXT record and provider proof both pass for `issuer`.
    Ok { issuer: String },
    /// DNS says there is no sign-in record. Kernel counts this toward the lapse.
    NoRecord,
    /// A sign-in record is present but refused. Kernel counts this toward the persistent-refusal threshold.
    Refused(String),
    /// The check learned nothing. Kernel updates only `checked_at`.
    Transient(String),
}

/// A domain check with the start time kernel uses to discard stale results.
#[derive(Debug, PartialEq, Eq)]
pub struct Check {
    pub domain: String,
    pub result: CheckResult,
    /// The time the check started, in Unix seconds.
    pub checked_at: i64,
}

/// The provider's answer about the company's control of the IdP named in the TXT record.
pub enum ProofOutcome {
    /// The provider confirmed control, so kernel can accept the issuer.
    Proven,
    /// The provider rejected the proof, which counts toward kernel's persistent-refusal threshold.
    Refused(String),
    /// The provider could not verify control this time, so kernel updates only `checked_at`.
    Unavailable(String),
}

/// Establishes control of the IdP. The form of proof is up to each provider.
#[tonic::async_trait]
pub trait ProviderProof: Send + Sync {
    async fn prove(&self, domain: &str, record: &Record) -> ProofOutcome;
}

/// Combines the record lookup and provider proof into the result kernel uses for its state transition.
pub fn classify(lookup: Result<&Record, &Refusal>, proof: Option<&ProofOutcome>) -> CheckResult {
    match lookup {
        Ok(record) => match proof {
            Some(ProofOutcome::Proven) => CheckResult::Ok { issuer: record.issuer.clone() },
            Some(ProofOutcome::Refused(why)) => CheckResult::Refused(why.clone()),
            Some(ProofOutcome::Unavailable(why)) => CheckResult::Transient(why.clone()),
            None => CheckResult::Transient("provider proof not run".into()),
        },
        Err(why) => match why {
            Refusal::NoRecord => CheckResult::NoRecord,
            Refusal::LookupFailed(_) | Refusal::DiscoveryFailed(_) => CheckResult::Transient(why.to_string()),
            Refusal::BadDomain
            | Refusal::Malformed(_)
            | Refusal::Conflicting
            | Refusal::NotHttps
            | Refusal::BadIssuer(_)
            | Refusal::NonPublicHost
            | Refusal::DiscoveryUnusable(_)
            | Refusal::IssuerMismatch { .. } => CheckResult::Refused(why.to_string()),
        },
    }
}

/// Looks up the record, requests proof if lookup succeeds, and returns the result with its start time for kernel.
pub async fn check(
    resolver: &dyn DnsResolver,
    fetcher: &dyn DiscoveryFetcher,
    proof: &dyn ProviderProof,
    domain: &str,
    checked_at: i64,
) -> Check {
    let lookup = signin_domain::lookup(resolver, fetcher, domain).await;
    let outcome = match &lookup {
        Ok(record) => Some(proof.prove(domain, record).await),
        Err(_) => None,
    };
    Check { domain: domain.to_string(), result: classify(lookup.as_ref(), outcome.as_ref()), checked_at }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signin_domain::tests::{doc, good, world, ISS, WELL_KNOWN};
    use crate::signin_domain::FetchError;
    use std::sync::Mutex;

    #[test]
    fn classifies_each_lookup_refusal() {
        use CheckResult::{NoRecord, Refused, Transient};

        // Each row names the result kind. Refused and Transient carry the
        // reader's explanation verbatim.
        let cases = [
            (Refusal::BadDomain, Refused as fn(String) -> CheckResult),
            (Refusal::NoRecord, |_| NoRecord),
            (Refusal::LookupFailed("SERVFAIL".into()), Transient),
            (Refusal::Malformed("no iss".into()), Refused),
            (Refusal::Conflicting, Refused),
            (Refusal::NotHttps, Refused),
            (Refusal::BadIssuer("userinfo"), Refused),
            (Refusal::NonPublicHost, Refused),
            (Refusal::DiscoveryFailed("timed out".into()), Transient),
            (Refusal::DiscoveryUnusable("missing endpoint".into()), Refused),
            (Refusal::IssuerMismatch { record: ISS.into(), discovered: "another issuer".into() }, Refused),
        ];
        for (refusal, expected) in cases {
            assert_eq!(classify(Err(&refusal), None), expected(refusal.to_string()), "{refusal:?}");
        }
    }

    #[test]
    fn classifies_each_proof_outcome_and_missing_proof() {
        let record = good();
        let cases = [
            (Some(ProofOutcome::Proven), CheckResult::Ok { issuer: ISS.into() }),
            (Some(ProofOutcome::Refused("consent denied".into())), CheckResult::Refused("consent denied".into())),
            (Some(ProofOutcome::Unavailable("timed out".into())), CheckResult::Transient("timed out".into())),
            (None, CheckResult::Transient("provider proof not run".into())),
        ];
        for (outcome, expected) in cases {
            assert_eq!(classify(Ok(&record), outcome.as_ref()), expected);
        }
    }

    /// One expected proof call, or none when lookup fails.
    struct FakeProof<'a> {
        domain: &'a str,
        outcome: Mutex<Option<ProofOutcome>>,
    }

    #[tonic::async_trait]
    impl ProviderProof for FakeProof<'_> {
        async fn prove(&self, domain: &str, record: &Record) -> ProofOutcome {
            assert_eq!(domain, self.domain);
            assert_eq!(record, &good());
            self.outcome.lock().unwrap().take().expect("unexpected provider proof call")
        }
    }

    const TXT: &str = "v=TAC1;iss=https://idp.example.com";

    async fn assert_check(
        domain: &str,
        txt: &str,
        document: Result<Vec<u8>, FetchError>,
        proof: Option<ProofOutcome>,
        expected: CheckResult,
    ) {
        let (resolver, fetcher) = world("example.com", &[txt], vec![(WELL_KNOWN, document)]);
        let proof = FakeProof { domain, outcome: Mutex::new(proof) };
        let checked_at = 1_797_033_600;
        assert_eq!(
            check(&resolver, &fetcher, &proof, domain, checked_at).await,
            Check { domain: domain.into(), result: expected, checked_at }
        );
        assert!(proof.outcome.lock().unwrap().is_none(), "expected a provider proof call");
    }

    #[tokio::test]
    async fn a_discovered_record_requires_provider_proof() {
        for (proof, expected) in [
            (ProofOutcome::Proven, CheckResult::Ok { issuer: ISS.into() }),
            (ProofOutcome::Refused("consent denied".into()), CheckResult::Refused("consent denied".into())),
            (ProofOutcome::Unavailable("timed out".into()), CheckResult::Transient("timed out".into())),
        ] {
            assert_check("Example.COM.", TXT, Ok(doc(ISS, |_| {})), Some(proof), expected).await;
        }
    }

    #[tokio::test]
    async fn a_missing_failed_or_malformed_txt_answer_skips_proof() {
        for (domain, txt, expected) in [
            ("absent.example", TXT, CheckResult::NoRecord),
            ("servfail.example", TXT, CheckResult::Transient(Refusal::LookupFailed("SERVFAIL".into()).to_string())),
            ("example.com", "v=TAC1", CheckResult::Refused(Refusal::Malformed("no iss".into()).to_string())),
        ] {
            assert_check(domain, txt, Ok(doc(ISS, |_| {})), None, expected).await;
        }
    }

    #[tokio::test]
    async fn a_failed_fetch_and_an_unusable_document_skip_proof() {
        let missing_jwks = doc(ISS, |d| { d.remove("jwks_uri"); });
        for (document, expected) in [
            (
                Err(FetchError::Failed("timed out".into())),
                CheckResult::Transient(Refusal::DiscoveryFailed("timed out".into()).to_string()),
            ),
            (
                Ok(missing_jwks),
                CheckResult::Refused(Refusal::DiscoveryUnusable("the document has no jwks_uri".into()).to_string()),
            ),
        ] {
            assert_check("example.com", TXT, document, None, expected).await;
        }
    }
}
