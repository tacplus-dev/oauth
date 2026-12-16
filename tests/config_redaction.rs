// Copyright (c) 2026 Jody Scott
// SPDX-License-Identifier: Apache-2.0

use oauth_model::types::services::oauth::{
    redact_cluster_o_auth_config, redact_config, redact_o_auth_tenant_config, ClusterOAuthConfig,
    ClusterOAuthProvider, Config, OAuthProvider, OAuthTenantConfig, ProviderConfig,
};

#[test]
fn fleet_and_cluster_views_redact_provider_secrets() {
    let fleet = Config {
        providers: vec![ProviderConfig {
            client_id: "visible-id".into(),
            client_secret: "fleet-sentinel".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let view = redact_config(&fleet);
    assert_eq!(view.providers[0].client_secret, "REDACTED");
    assert!(view.providers[0].client_secret_redacted);
    assert_eq!(view.providers[0].client_id, "visible-id");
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
}

#[test]
fn tenant_view_redacts_provider_and_signin_secrets_and_preserves_absence() {
    let tenant = OAuthTenantConfig {
        providers: vec![OAuthProvider {
            client_secret: "provider-sentinel".into(),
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
    assert_eq!(tenant.signin_idp_client_secret, "signin-sentinel");

    let empty = OAuthTenantConfig::default();
    assert_eq!(redact_o_auth_tenant_config(&empty), empty);
}
