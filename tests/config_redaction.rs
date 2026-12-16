// Copyright (c) 2026 Jody Scott
// SPDX-License-Identifier: Apache-2.0

use oauth_model::types::services::oauth::{
    redact_cluster_o_auth_config, redact_config, redact_o_auth_tenant_config, AppleSignIn,
    ClaimMatcher, ClusterOAuthConfig, ClusterOAuthProvider, Config, OAuthProvider,
    OAuthTenantConfig, ProviderConfig,
};

#[test]
fn fleet_and_cluster_views_redact_provider_secrets() {
    let fleet = Config {
        providers: vec![
            ProviderConfig {
                client_id: "visible-id".into(),
                token_endpoint: "https://example.invalid/token".into(),
                client_secret: "fleet-sentinel".into(),
                ..Default::default()
            },
            ProviderConfig {
                apple: Some(AppleSignIn {
                    key_id: "visible-kid".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let view = redact_config(&fleet);
    assert_eq!(view.providers[0].client_secret, "REDACTED");
    assert!(view.providers[0].client_secret_redacted);
    assert_eq!(view.providers[0].client_id, "visible-id");
    assert_eq!(
        view.providers[0].token_endpoint,
        "https://example.invalid/token"
    );
    assert_eq!(
        view.providers[1].apple.as_ref().unwrap().key_id,
        "visible-kid"
    );
    assert!(view.providers[1].client_secret.is_empty());
    assert!(!view.providers[1].client_secret_redacted);
    assert_eq!(fleet.providers[0].client_secret, "fleet-sentinel");

    let cluster = ClusterOAuthConfig {
        providers: vec![ClusterOAuthProvider {
            client_secret: "cluster-sentinel".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let view = redact_cluster_o_auth_config(&cluster);
    assert_eq!(view.providers[0].client_secret, "REDACTED");
    assert!(view.providers[0].client_secret_redacted);
    assert_eq!(cluster.providers[0].client_secret, "cluster-sentinel");
}

#[test]
fn tenant_view_redacts_provider_and_signin_secrets_and_preserves_absence() {
    let tenant = OAuthTenantConfig {
        providers: vec![OAuthProvider {
            client_secret: "provider-sentinel".into(),
            ..Default::default()
        }],
        claim_matchers: vec![ClaimMatcher {
            claim_key: "department".into(),
            ..Default::default()
        }],
        signin_idp_client_secret: "signin-sentinel".into(),
        ..Default::default()
    };
    let view = redact_o_auth_tenant_config(&tenant);
    assert_eq!(view.providers[0].client_secret, "REDACTED");
    assert!(view.providers[0].client_secret_redacted);
    assert_eq!(view.signin_idp_client_secret, "REDACTED");
    assert!(view.signin_idp_client_secret_redacted);
    assert_eq!(view.claim_matchers[0].claim_key, "department");
    assert_eq!(tenant.signin_idp_client_secret, "signin-sentinel");

    let empty = OAuthTenantConfig::default();
    assert_eq!(redact_o_auth_tenant_config(&empty), empty);
}
