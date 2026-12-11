mod apple;
mod auth;
mod nonce;
mod oidc;
mod providers;
mod service;
mod signin_check;
mod signin_domain;
mod signin_email;
#[cfg(test)]
mod test_keys;

use std::sync::Arc;

use oauth_model::s2sm::handler::Handler;
use oauth_model::s2sm::internal::grpc::servers::services::oauth::auth::AuthHandler;
use oauth_model::s2sm::internal::grpc::servers::services::oauth::session::SessionHandler;
use oauth_model::s2sm::ServiceManager;
use oauth_model::types::services::oauth::oauth::Config as OauthConfig;
use oauth_model::types::services::kernel::kernel::{
    CliTokenBrokerRequest, CliTokenBrokerResponse,
    cli_token_broker_request, cli_token_broker_response,
    CliTokenBrokerRegister,
};

use crate::auth::AuthImpl;
use crate::service::OauthImpl;

struct OauthHandler {
    oauth_impl: Arc<OauthImpl>,
    auth_impl: Arc<AuthImpl>,
}

#[tonic::async_trait]
impl Handler for OauthHandler {
    fn session_grpc_impl(&self) -> Arc<dyn SessionHandler> {
        Arc::clone(&self.oauth_impl) as Arc<dyn SessionHandler>
    }

    fn auth_grpc_impl(&self) -> Arc<dyn AuthHandler> {
        Arc::clone(&self.auth_impl) as Arc<dyn AuthHandler>
    }

    async fn session_config(
        &self,
        cfg: &OauthConfig,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.oauth_impl.apply_session_config(cfg);
        Ok(())
    }

    async fn auth_config(
        &self,
        cfg: &OauthConfig,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.auth_impl.apply_config(cfg).await
    }

    async fn shutdown(&self) {
        tracing::info!("oauth shutting down");
    }
}

#[tokio::main]
async fn main() {
    // The chassis logger, installed through its reload layer.
    //
    // NOT `tracing_subscriber::fmt()`: `tracing` allows exactly ONE global
    // subscriber per process, so a service that builds its own wins permanently
    // and the chassis's config-driven install can only fail. That is what
    // happened here — the failure was discarded by grpcconfig's loader, and the
    // redacting layer was linked into this binary and never received a line.
    // Runtime proof at the time: this service emitted the default console format
    // with ANSI escapes, while the java services emitted chassis JSON.
    //
    // install_bootstrap redacts from the first line and leaves the layer
    // swappable, so load_config can still apply the typed logger config. The
    // per-crate `<svc>=info` directive is dropped: the level now comes from the
    // typed logger config, which is the point of routing through the chassis.
    if let Err(e) = logger::install_bootstrap() {
        eprintln!("FATAL: could not install the redacting logger: {e}");
        std::process::exit(1);
    }

    if let Err(e) = run().await {
        tracing::error!(error = %e, "oauth failed");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("starting oauth");

    
    let sm = Arc::new(ServiceManager::new().await?);
    

    // Open the managed bidi stream to kernel's CliTokenBroker.
    // on_connect sends Register on each (re)connect.
    // on_message routes token deliveries to pending CLI sessions.
    let instance_id = sm.instance_id().to_string();
    let pending: Arc<tokio::sync::RwLock<std::collections::HashMap<String, tokio::sync::oneshot::Sender<String>>>> =
        Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

    let pending_for_callback = Arc::clone(&pending);
    
    
    tracing::info!("initializing CLI token broker stream");
    let broker_handle = sm.s2s().kernel().cli_token_broker_client().broker_stream(
        move |tx| {
            let id = instance_id.clone();
            async move {
                tracing::info!(
                    instance_id = %id,
                    instance_id_len = id.len(),
                    "registering CLI token broker stream"
                );
                let req = CliTokenBrokerRequest {
                    msg: Some(cli_token_broker_request::Msg::Register(
                        CliTokenBrokerRegister { instance_id: id.clone(), ..Default::default() },
                    )),
                    ..Default::default()
                };
                match tx.send(req).await {
                    Ok(()) => tracing::info!(
                        instance_id = %id,
                        "queued CLI token broker registration"
                    ),
                    Err(e) => tracing::error!(
                        error = %e,
                        instance_id = %id,
                        instance_id_len = id.len(),
                        "failed to queue CLI token broker registration"
                    ),
                }
            }
        },
        Arc::new(move |resp: CliTokenBrokerResponse| {
            let pending = Arc::clone(&pending_for_callback);
            match resp.msg {
                Some(cli_token_broker_response::Msg::TokenDelivery(delivery)) => {
                    let nonce = delivery.nonce;
                    let token = delivery.refresh_token;
                    tokio::spawn(async move {
                        let mut map = pending.write().await;
                        if let Some(sender) = map.remove(&nonce) {
                            let _ = sender.send(token);
                        }
                    });
                }
                Some(cli_token_broker_response::Msg::Error(err)) => {
                    let nonce = err.nonce;
                    tokio::spawn(async move {
                        let mut map = pending.write().await;
                        if let Some(sender) = map.remove(&nonce) {
                            let _ = sender.send(String::new());
                        }
                    });
                }
                _ => {}
            }
        }),
    );

    let oauth_impl = Arc::new(OauthImpl::new(Arc::clone(&sm), broker_handle, Arc::clone(&pending)));
    // ClassifySignInEmail's TXT, MX and WebFinger A/AAAA lookups go through the
    // pod's resolv.conf.
    let dns_resolver = hickory_resolver::TokioResolver::builder_tokio()?.build()?;
    let issuer_finder = Arc::new(signin_email::WebFinger::new(dns_resolver.clone())?);
    let auth_impl = Arc::new(AuthImpl::new(
        Arc::clone(&sm),
        oauth_impl.broker_handle(),
        Arc::clone(&pending),
        Arc::new(dns_resolver),
        issuer_finder,
    ));
    // Note: broker_handle was moved into OauthImpl. AuthImpl borrows it via broker_handle().

    // Each tenant's IdPs live in its own oauth config slice, which kernel
    // stores in ConfigState.tenant_configs: every snapshot rebuilds the
    // provider list. The cache is read once too, for a snapshot that arrived
    // before the callback was registered; the first Config delivery builds
    // with it.
    let config_state = sm.state_clients().services().config_state();
    let auth_for_tenants = Arc::clone(&auth_impl);
    config_state.on_tenant_configs_change(Arc::new(move |entries| {
        auth_for_tenants.set_tenant_configs(entries);
        let auth = Arc::clone(&auth_for_tenants);
        tokio::spawn(async move { auth.reload_tenants().await });
    }));
    auth_impl.set_tenant_configs(&config_state.get_tenant_configs_map());

    let handler: Arc<dyn Handler> = Arc::new(OauthHandler {
        oauth_impl,
        auth_impl,
    });

    sm.run(handler).await
}
