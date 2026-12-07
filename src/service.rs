use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, RwLock};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tracing::{info, warn};

use oauth_model::s2sm::internal::grpc::servers::services::oauth::session::SessionHandler;
use oauth_model::s2sm::ServiceManager;
use oauth_model::types::sys::tokenrequest::TokenMintRequest;
use oauth_model::types::services::kernel::kernel::{
    CliTokenBrokerRequest, cli_token_broker_request, CliTokenBrokerRegisterNonce,
};
use oauth_model::s2sm::internal::grpc::clients::services::kernel::cli_token_broker::BrokerStreamBidiHandle;
use oauth_model::types::services::oauth::oauth::{
    session_request, session_response, SessionRequest, SessionResponse,
};

pub struct OauthImpl {
    sm: Arc<ServiceManager>,
    broker: BrokerStreamBidiHandle,
    pending: Arc<RwLock<HashMap<String, oneshot::Sender<String>>>>,
    session_timeout_secs: AtomicU64,
    refresh_lifetime_secs: AtomicI64,
    auto_refresh_before_secs: AtomicI64,
}

impl OauthImpl {
    pub fn new(
        sm: Arc<ServiceManager>,
        broker: BrokerStreamBidiHandle,
        pending: Arc<RwLock<HashMap<String, oneshot::Sender<String>>>>,
    ) -> Self {
        Self {
            sm,
            broker,
            pending,
            session_timeout_secs: AtomicU64::new(300),
            refresh_lifetime_secs: AtomicI64::new(604800),
            auto_refresh_before_secs: AtomicI64::new(3600),
        }
    }

    pub fn broker_handle(&self) -> &BrokerStreamBidiHandle {
        &self.broker
    }

    pub fn apply_session_config(&self, cfg: &oauth_model::types::services::oauth::oauth::Config) {
        let timeout = if cfg.session_timeout_seconds > 0 { cfg.session_timeout_seconds as u64 } else { 300 };
        let refresh = if cfg.refresh_token_lifetime_seconds > 0 { cfg.refresh_token_lifetime_seconds } else { 604800 };
        let auto_refresh = if cfg.auto_refresh_before_seconds > 0 { cfg.auto_refresh_before_seconds } else { 3600 };
        self.session_timeout_secs.store(timeout, Ordering::Relaxed);
        self.refresh_lifetime_secs.store(refresh, Ordering::Relaxed);
        self.auto_refresh_before_secs.store(auto_refresh, Ordering::Relaxed);
        info!(session_timeout = timeout, refresh_lifetime = refresh, auto_refresh_before = auto_refresh, "session config applied from kernel");
    }

    fn session_timeout(&self) -> u64 { self.session_timeout_secs.load(Ordering::Relaxed) }
    fn refresh_lifetime(&self) -> i64 { self.refresh_lifetime_secs.load(Ordering::Relaxed) }
    fn auto_refresh_before(&self) -> i64 { self.auto_refresh_before_secs.load(Ordering::Relaxed) }
}

async fn exchange_token(sm: &ServiceManager, input_token: &str, refresh_lifetime_secs: i64, trace_id: &str) -> Result<String, tonic::Status> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let request = TokenMintRequest {
        input_token: input_token.to_string(),
        exp: now + refresh_lifetime_secs,
        trace_id: trace_id.to_string(),
        ..Default::default()
    };
    let resp = sm.s2s().kernel().minter_client()
        .mint_token(request)
        .await
        .map_err(|e| {
            warn!(error = %e, "delegation token exchange failed");
            tonic::Status::internal(format!("token exchange failed: {e}"))
        })?;
    let mint_resp = resp.into_inner();
    mint_resp.refresh_token.as_ref().map(|t| &t.base64).filter(|b: &&String| !b.is_empty())
        .or_else(|| mint_resp.access_token.as_ref().map(|t| &t.base64).filter(|b: &&String| !b.is_empty()))
        .cloned()
        .ok_or_else(|| tonic::Status::internal("MintService returned empty token"))
}

/// Claim `session_id` for this CLI session, first-wins.
///
/// The nonce is the only thing binding a CLI session to the token that
/// eventually arrives for it, so a second caller presenting a live
/// `session_id` must not be able to displace the first one's waiting sender
/// and receive its token. The check and the insert share one write lock: a
/// read-then-write pair would let two concurrent claims both observe an empty
/// slot. A sender whose receiver is gone belongs to a session that has ended:
/// nobody waits on it, so it is no claim and the id may be claimed again.
async fn claim_pending_session(
    pending: &RwLock<HashMap<String, oneshot::Sender<String>>>,
    session_id: &str,
    reply_tx: oneshot::Sender<String>,
) -> Result<(), tonic::Status> {
    let mut map = pending.write().await;
    if map.get(session_id).is_some_and(|live| !live.is_closed()) {
        warn!(session_id = %session_id, "session_id already claimed by a live CLI session, refusing");
        return Err(tonic::Status::already_exists(
            "session_id is already claimed by a live CLI session",
        ));
    }
    map.insert(session_id.to_string(), reply_tx);
    Ok(())
}

/// Drop `session_id`'s claim once its session has ended (oauth#59).
///
/// A session that times out, whose client goes away, or whose RegisterNonce
/// cannot be sent never sees a delivery or a broker error, the two paths that
/// otherwise remove its entry; left in place it would hold the id for the life
/// of the process. The caller drops its receiver first, so its own sender is
/// closed: only that is removed. A sender still waiting is a later claim of the
/// same id, after a delivery took this one, and stays.
async fn release_pending_session(
    pending: &RwLock<HashMap<String, oneshot::Sender<String>>>,
    session_id: &str,
) {
    let mut map = pending.write().await;
    if map.get(session_id).is_some_and(|sender| sender.is_closed()) {
        map.remove(session_id);
    }
}

/// Wait for the token of an unauthenticated session and hand it, or why there
/// is none, to the CLI's stream; then release the session's claim, however the
/// wait ended.
async fn await_session_token(
    pending: Arc<RwLock<HashMap<String, oneshot::Sender<String>>>>,
    session_id: String,
    mut reply_rx: oneshot::Receiver<String>,
    timeout: Duration,
    tx: mpsc::Sender<Result<SessionResponse, tonic::Status>>,
) {
    let outcome = tokio::select! {
        outcome = tokio::time::timeout(timeout, &mut reply_rx) => Some(outcome),
        _ = tx.closed() => None,
    };
    match outcome {
        Some(Ok(Ok(token))) if !token.is_empty() => {
            info!(session_id = %session_id, "token received from broker, delivering to CLI");
            let _ = tx.send(Ok(SessionResponse { msg: Some(session_response::Msg::Token(token)), ..Default::default() })).await;
        }
        Some(Ok(Ok(_))) => {
            warn!(session_id = %session_id, "broker returned empty token");
            let _ = tx.send(Ok(SessionResponse { msg: Some(session_response::Msg::Error("authentication failed".into())), ..Default::default() })).await;
        }
        Some(Ok(Err(_))) => {
            warn!(session_id = %session_id, "broker sender dropped");
            let _ = tx.send(Ok(SessionResponse { msg: Some(session_response::Msg::Error("session expired".into())), ..Default::default() })).await;
        }
        Some(Err(_)) => {
            warn!(session_id = %session_id, "session timed out waiting for authentication");
            let _ = tx.send(Ok(SessionResponse { msg: Some(session_response::Msg::Error("session timed out waiting for token".into())), ..Default::default() })).await;
        }
        None => info!(session_id = %session_id, "CLI disconnected before its token arrived"),
    }
    drop(reply_rx);
    release_pending_session(&pending, &session_id).await;
}

async fn recv_session_id<S>(inbound: &mut S) -> Result<(String, String, bool), tonic::Status>
where
    S: tokio_stream::Stream<Item = Result<SessionRequest, tonic::Status>> + Unpin,
{
    let first = inbound.next().await
        .ok_or_else(|| tonic::Status::invalid_argument("empty stream"))?
        .map_err(|e| tonic::Status::invalid_argument(format!("bad first message: {e}")))?;
    let trace_id = first.trace_id.clone();
    match first.msg {
        Some(session_request::Msg::SessionId(id)) => Ok((id, trace_id, first.offline_access)),
        _ => Err(tonic::Status::invalid_argument("first message must contain session_id")),
    }
}

/// The RegisterNonce an unauthenticated session sends to kernel's broker. The
/// session's request causes it, so it carries the session's trace_id, outer and
/// inner.
fn register_nonce_request(session_id: &str, trace_id: &str, offline_access: bool) -> CliTokenBrokerRequest {
    CliTokenBrokerRequest {
        msg: Some(cli_token_broker_request::Msg::RegisterNonce(
            CliTokenBrokerRegisterNonce {
                nonce: session_id.to_string(),
                offline_access,
                trace_id: trace_id.to_string(),
                ..Default::default()
            },
        )),
        trace_id: trace_id.to_string(),
        ..Default::default()
    }
}

#[tonic::async_trait]
impl SessionHandler for OauthImpl {
    async fn broker_session(
        &self,
        _caller: Option<&servicemanager::auth::Caller>,
        request: tonic::Request<Pin<Box<dyn tokio_stream::Stream<Item = Result<SessionRequest, tonic::Status>> + Send>>>,
    ) -> Result<tonic::Response<Pin<Box<dyn tokio_stream::Stream<Item = Result<SessionResponse, tonic::Status>> + Send>>>, tonic::Status> {
        let bearer_owned = servicemanager::auth::extract_bearer_token(&request).ok().map(|s| s.to_string());
        let mut inbound = request.into_inner();
        let (session_id, trace_id, offline_access) = recv_session_id(&mut inbound).await?;

        if let Some(bearer_str) = bearer_owned {
            // Authenticated session (daemon mode) — proactive refresh
            let jwk_cache = self.sm.jwk_cache().await;
            let verified = servicemanager::auth::verify_token(&bearer_str, &jwk_cache)
                .map_err(|e| tonic::Status::unauthenticated(format!("invalid token: {e}")))?;
            info!(session_id = %session_id, "authenticated session opened (daemon mode)");
            let (tx, rx) = mpsc::channel(4);
            let sm = Arc::clone(&self.sm);
            let refresh_lifetime = self.refresh_lifetime();
            let auto_refresh_before = self.auto_refresh_before();
            let mut current_token = bearer_str;
            tokio::spawn(async move {
                let mut exp = verified.expiration().unwrap_or(0);
                loop {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
                    let sleep_secs = (exp - now - auto_refresh_before).max(1) as u64;
                    tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
                    // trace: unrelated: periodic daemon refresh on a timer for the stream's lifetime, not caused by any one request
                    match exchange_token(&sm, &current_token, refresh_lifetime, "").await {
                        Ok(new_token) => {
                            info!(session_id = %session_id, "daemon: refreshed token");
                            if let Ok(parsed) = token::Token::parse(&new_token) { exp = parsed.expiration().unwrap_or(0); }
                            if tx.send(Ok(SessionResponse { msg: Some(session_response::Msg::Token(new_token.clone())), ..Default::default() })).await.is_err() {
                                info!(session_id = %session_id, "daemon: client disconnected");
                                break;
                            }
                            current_token = new_token;
                        }
                        Err(e) => {
                            warn!(session_id = %session_id, error = %e, "daemon: token refresh failed");
                            let _ = tx.send(Ok(SessionResponse { msg: Some(session_response::Msg::Error(format!("refresh failed: {e}"))), ..Default::default() })).await;
                            break;
                        }
                    }
                }
            });
            Ok(tonic::Response::new(Box::pin(ReceiverStream::new(rx))))
        } else {
            // Unauthenticated session — register nonce with kernel broker, wait for token
            info!(session_id = %session_id, "unauthenticated session opened, registering nonce with broker");

            let (reply_tx, reply_rx) = oneshot::channel();
            claim_pending_session(&self.pending, &session_id, reply_tx).await?;

            if let Err(e) = self.broker.send(register_nonce_request(&session_id, &trace_id, offline_access)).await {
                drop(reply_rx);
                release_pending_session(&self.pending, &session_id).await;
                return Err(e.into());
            }

            let (tx, rx) = mpsc::channel(4);
            let timeout = Duration::from_secs(self.session_timeout());
            tokio::spawn(await_session_token(Arc::clone(&self.pending), session_id, reply_rx, timeout, tx));
            Ok(tonic::Response::new(Box::pin(ReceiverStream::new(rx))))
        }
    }
}

#[cfg(test)]
mod pending_session_tests {
    use super::*;

    fn pending_map() -> RwLock<HashMap<String, oneshot::Sender<String>>> {
        RwLock::new(HashMap::new())
    }

    /// The ordinary case: a fresh session_id claims its slot.
    #[tokio::test]
    async fn a_fresh_session_id_is_registered() {
        let pending = pending_map();
        let (tx, _rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", tx)
            .await
            .expect("a fresh session_id must be accepted");
        assert!(pending.read().await.contains_key("nonce-1"));
    }

    /// The attack from the audit: a second CLI session presenting a live
    /// session_id must be refused, and — the part that matters — must not
    /// displace the first session's sender, or kernel's token delivery would
    /// arrive at the attacker's stream instead of the victim's.
    #[tokio::test]
    async fn a_second_session_cannot_claim_a_live_session_id() {
        let pending = pending_map();
        let (first_tx, first_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", first_tx).await.unwrap();

        let (second_tx, mut second_rx) = oneshot::channel();
        let err = claim_pending_session(&pending, "nonce-1", second_tx)
            .await
            .expect_err("a live session_id must not be re-claimable");
        assert_eq!(err.code(), tonic::Code::AlreadyExists);

        // The registered sender is still the first session's: delivering the
        // token reaches the original CLI, and the second caller's receiver is
        // dead because its sender was dropped with the rejected claim.
        let sender = pending.write().await.remove("nonce-1").expect("first sender still registered");
        sender.send("the-token".to_string()).unwrap();
        assert_eq!(first_rx.await.unwrap(), "the-token");
        assert!(second_rx.try_recv().is_err());
    }

    fn shared_pending_map() -> Arc<RwLock<HashMap<String, oneshot::Sender<String>>>> {
        Arc::new(pending_map())
    }

    fn message(resp: SessionResponse) -> session_response::Msg {
        resp.msg.expect("a session response carries a message")
    }

    /// oauth#59: a session that times out gives up its claim, so the map does
    /// not keep it and the CLI's retry with the same session_id is accepted.
    #[tokio::test]
    async fn a_timed_out_session_releases_its_claim() {
        let pending = shared_pending_map();
        let (reply_tx, reply_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", reply_tx).await.unwrap();

        let (tx, mut rx) = mpsc::channel(4);
        await_session_token(Arc::clone(&pending), "nonce-1".into(), reply_rx, Duration::from_millis(20), tx).await;

        assert_eq!(
            message(rx.recv().await.unwrap().unwrap()),
            session_response::Msg::Error("session timed out waiting for token".into())
        );
        assert!(pending.read().await.is_empty(), "a timed-out session must leave no entry");
        let (retry_tx, _retry_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", retry_tx)
            .await
            .expect("a retry after a timeout must be accepted");
    }

    /// A CLI that disconnects while it waits ends its session there and then:
    /// its claim goes without waiting out the timeout.
    #[tokio::test]
    async fn a_disconnected_session_releases_its_claim() {
        let pending = shared_pending_map();
        let (reply_tx, reply_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", reply_tx).await.unwrap();

        let (tx, rx) = mpsc::channel(4);
        drop(rx);
        tokio::time::timeout(
            Duration::from_secs(5),
            await_session_token(Arc::clone(&pending), "nonce-1".into(), reply_rx, Duration::from_secs(3600), tx),
        )
        .await
        .expect("a disconnected session must not wait out its timeout");
        assert!(pending.read().await.is_empty());
    }

    /// A RegisterNonce that cannot be sent ends the session before it waits:
    /// the handler drops its receiver and releases, and the id is free again.
    #[tokio::test]
    async fn a_session_whose_register_fails_releases_its_claim() {
        let pending = pending_map();
        let (reply_tx, reply_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", reply_tx).await.unwrap();

        drop(reply_rx);
        release_pending_session(&pending, "nonce-1").await;
        assert!(pending.read().await.is_empty());
    }

    /// A sender nobody waits on any more is no live claim: even left in the
    /// map, it does not refuse a retry, and the retry's sender replaces it.
    #[tokio::test]
    async fn an_ended_session_does_not_hold_its_session_id() {
        let pending = pending_map();
        let (dead_tx, dead_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", dead_tx).await.unwrap();
        drop(dead_rx);

        let (retry_tx, retry_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", retry_tx)
            .await
            .expect("an ended session's id must be claimable again");
        pending.write().await.remove("nonce-1").unwrap().send("the-token".into()).unwrap();
        assert_eq!(retry_rx.await.unwrap(), "the-token");
    }

    /// While a session waits, a second claim of its id is still refused, and
    /// the delivery reaches the first session, which leaves no entry behind.
    #[tokio::test]
    async fn a_waiting_session_keeps_its_claim_until_delivery() {
        let pending = shared_pending_map();
        let (reply_tx, reply_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", reply_tx).await.unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let waiting = tokio::spawn(await_session_token(
            Arc::clone(&pending), "nonce-1".into(), reply_rx, Duration::from_secs(3600), tx,
        ));

        let (second_tx, _second_rx) = oneshot::channel();
        assert_eq!(
            claim_pending_session(&pending, "nonce-1", second_tx).await.unwrap_err().code(),
            tonic::Code::AlreadyExists
        );

        // The broker's delivery, as main.rs makes it: remove, then send.
        pending.write().await.remove("nonce-1").unwrap().send("the-token".into()).unwrap();
        waiting.await.unwrap();
        assert_eq!(message(rx.recv().await.unwrap().unwrap()), session_response::Msg::Token("the-token".into()));
        assert!(pending.read().await.is_empty());
    }

    /// Releasing removes only the session's own, ended claim: a later session
    /// that claimed the same id after a delivery keeps its entry.
    #[tokio::test]
    async fn release_keeps_a_later_live_claim() {
        let pending = pending_map();
        let (first_tx, first_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", first_tx).await.unwrap();
        pending.write().await.remove("nonce-1").unwrap().send("t".into()).unwrap();
        drop(first_rx);

        let (later_tx, _later_rx) = oneshot::channel();
        claim_pending_session(&pending, "nonce-1", later_tx).await.unwrap();
        release_pending_session(&pending, "nonce-1").await;
        assert!(pending.read().await.contains_key("nonce-1"), "a live claim must survive another session's release");
    }
}

#[cfg(test)]
mod register_nonce_tests {
    use super::*;

    /// The trace_id of the session's first message arrives on the RegisterNonce
    /// the session causes, on the outer request and on the inner message.
    #[test]
    fn register_nonce_carries_the_inbound_trace_id() {
        let req = register_nonce_request("the-nonce", "the-trace", true);
        assert_eq!(req.trace_id, "the-trace");
        match req.msg {
            Some(cli_token_broker_request::Msg::RegisterNonce(inner)) => {
                assert_eq!(inner.trace_id, "the-trace");
                assert_eq!(inner.nonce, "the-nonce");
                assert!(inner.offline_access);
            }
            other => panic!("expected RegisterNonce, got {other:?}"),
        }
    }
}
