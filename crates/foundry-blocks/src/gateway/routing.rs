//! `RoutingAgentGateway` — dispatches an [`AgentRequest`] to a concrete agent
//! backend based on the request's per-request [`AgentProvider`] override,
//! falling back to a process-level default.
//!
//! This is the single [`AgentGateway`] the daemon clones into every task block.
//! Blocks stay provider-agnostic: they build an `AgentRequest` (optionally
//! carrying a `provider` pulled from the run's chain context) and call
//! `invoke`. The router is the *one* place that knows the full provider set, so
//! adding a backend is a one-line registration here plus a new gateway impl —
//! no block changes.
//!
//! Selection precedence: `request.provider` → router default → error if neither
//! resolves to a registered backend.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, anyhow};
use tokio::time::Instant;

use super::{AgentFailureMetadata, AgentGateway, AgentProvider, AgentRequest, AgentResponse};

/// How long an open breaker rejects requests for its provider.
///
/// A refused login costs about two seconds and no tokens, so trying again every
/// minute is cheap, and a renewed login is picked up without restarting
/// `foundryd`.
const BREAKER_COOLDOWN: Duration = Duration::from_secs(60);

/// A provider's terminal failure, and when to stop rejecting requests for it.
struct OpenBreaker {
    failure: AgentFailureMetadata,
    expires_at: Instant,
}

/// An [`AgentGateway`] that routes to one of several registered backends.
///
/// A terminal provider failure opens that provider's circuit breaker, which
/// rejects requests without an invocation for one minute. After that every
/// request is admitted, until another terminal failure opens it again.
pub struct RoutingAgentGateway {
    gateways: HashMap<AgentProvider, Arc<dyn AgentGateway>>,
    default: AgentProvider,
    breakers: Arc<RwLock<HashMap<AgentProvider, OpenBreaker>>>,
}

impl RoutingAgentGateway {
    /// Create a router with the given backends and default provider.
    ///
    /// The `default` is used when a request carries no `provider` override (or
    /// carries one with no registered backend). It should itself be present in
    /// `gateways`; if it is not, requests that fall through to it fail with an
    /// "no agent gateway registered" error at invoke time.
    pub fn new(
        gateways: HashMap<AgentProvider, Arc<dyn AgentGateway>>,
        default: AgentProvider,
    ) -> Self {
        Self {
            gateways,
            default,
            breakers: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Resolve which provider a request should run on: its override if present,
    /// otherwise the router default.
    fn resolve(&self, request: &AgentRequest) -> AgentProvider {
        request.provider.unwrap_or(self.default)
    }

    /// The failure that blocks `provider` at `now`, dropping an expired breaker.
    fn breaker_for(&self, provider: AgentProvider, now: Instant) -> Option<AgentFailureMetadata> {
        // Recover rather than discard: a poisoned breaker map must never read
        // as "no breaker open", which would re-enable a circuit-broken
        // provider.
        let mut breakers = self.breakers.write().unwrap_or_else(|e| {
            tracing::warn!(
                "agent breaker lock poisoned; recovering guard to preserve open breakers"
            );
            e.into_inner()
        });
        let breaker = breakers.get(&provider)?;
        if now < breaker.expires_at {
            return Some(breaker.failure.clone());
        }
        breakers.remove(&provider);
        tracing::info!(provider = %provider, "agent provider circuit breaker expired; trying the provider again");
        None
    }

    fn open_breaker(&self, provider: AgentProvider, failure: &AgentFailureMetadata, now: Instant) {
        if !failure.is_terminal_provider_failure() {
            return;
        }
        // Recover rather than discard: a poisoned breaker map must still
        // record the breaker being opened, not silently drop the write.
        let mut breakers = self.breakers.write().unwrap_or_else(|e| {
            tracing::warn!("agent breaker lock poisoned; recovering guard to record breaker open");
            e.into_inner()
        });
        breakers.insert(
            provider,
            OpenBreaker {
                failure: failure.clone(),
                expires_at: now + BREAKER_COOLDOWN,
            },
        );
    }
}

impl AgentGateway for RoutingAgentGateway {
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentResponse>> + Send + 'a>> {
        self.run_turn(request, None)
    }
    fn assess<'a>(
        &'a self,
        request: &'a AgentRequest,
        conversation: &'a mut Option<String>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentResponse>> + Send + 'a>> {
        self.run_turn(request, Some(conversation))
    }
}

impl RoutingAgentGateway {
    fn run_turn<'a>(
        &'a self,
        request: &'a AgentRequest,
        conversation: Option<&'a mut Option<String>>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentResponse>> + Send + 'a>> {
        let requested = self.resolve(request);
        // Fall back to the default backend if the requested one isn't registered.
        let (provider, gateway) = if let Some(g) = self.gateways.get(&requested) {
            (requested, Some(Arc::clone(g)))
        } else if conversation.is_some() {
            return Box::pin(async move { Err(anyhow!("missing executive provider {requested}")) });
        } else {
            tracing::warn!(
                requested = %requested,
                default = %self.default,
                "requested agent provider not registered; falling back to default"
            );
            (self.default, self.gateways.get(&self.default).map(Arc::clone))
        };
        Box::pin(async move {
            match gateway {
                Some(gateway) => {
                    if let Some(open_failure) = self.breaker_for(provider, Instant::now()) {
                        tracing::warn!(
                            provider = %provider,
                            project = %request.project,
                            summary = %open_failure.stop_summary(),
                            "agent provider circuit breaker is open; skipping invocation"
                        );
                        let message = match open_failure.message.as_deref() {
                            Some(message) if !message.trim().is_empty() => {
                                format!("{message} (circuit breaker open for provider {provider})")
                            }
                            _ => format!(
                                "{} for provider {provider}; circuit breaker is open",
                                open_failure.summary_label()
                            ),
                        };
                        let failure = AgentFailureMetadata {
                            message: Some(message.clone()),
                            ..open_failure
                        };
                        return Ok(AgentResponse::failure_with_metadata(message, 1, failure));
                    }

                    tracing::debug!(provider = %provider, project = %request.project, "routing agent invocation");
                    let response = match conversation {
                        Some(handle) => gateway.assess(request, handle).await?,
                        None => gateway.invoke(request).await?,
                    };
                    if let Some(ref failure) = response.failure {
                        self.open_breaker(provider, failure, Instant::now());
                    }
                    Ok(response)
                }
                None => Err(anyhow!(
                    "no agent gateway registered for provider '{provider}' (and no default available)"
                )),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::fakes::FakeAgentGateway;
    use foundry_sdk::gateway::{
        AgentAccess, AgentFailureKind, AgentFailureMetadata, ModelTier, ReasoningEffort,
    };
    use std::path::PathBuf;

    fn request_with(provider: Option<AgentProvider>) -> AgentRequest {
        AgentRequest {
            prompt: "hi".to_string(),
            project: "demo".to_string(),
            working_dir: PathBuf::from("/tmp"),
            access: AgentAccess::Full,
            tier: ModelTier::Balanced,
            effort: ReasoningEffort::Medium,
            agent_file: None,
            provider,
            env: Vec::new(),
            timeout: Duration::from_secs(5),
            trace_id: None,
            requires_json: false,
        }
    }

    fn router_with_all() -> (RoutingAgentGateway, Arc<FakeAgentGateway>, Arc<FakeAgentGateway>) {
        let claude = FakeAgentGateway::success_with("from-claude");
        let codex = FakeAgentGateway::success_with("from-codex");
        let mut map: HashMap<AgentProvider, Arc<dyn AgentGateway>> = HashMap::new();
        map.insert(AgentProvider::Claude, claude.clone());
        map.insert(AgentProvider::Codex, codex.clone());
        (RoutingAgentGateway::new(map, AgentProvider::Claude), claude, codex)
    }

    #[tokio::test]
    async fn routes_to_default_when_no_override() {
        let (router, _claude, _cx) = router_with_all();
        let resp = router.invoke(&request_with(None)).await.unwrap();
        assert_eq!(resp.stdout, "from-claude");
    }

    #[tokio::test]
    async fn routes_to_requested_override() {
        let (router, _claude, _cx) = router_with_all();
        let resp = router.invoke(&request_with(Some(AgentProvider::Codex))).await.unwrap();
        assert_eq!(resp.stdout, "from-codex");

        let resp = router.invoke(&request_with(Some(AgentProvider::Claude))).await.unwrap();
        assert_eq!(resp.stdout, "from-claude");
    }

    #[tokio::test]
    async fn override_only_hits_the_selected_backend() {
        let (router, claude, codex) = router_with_all();
        let _ = router.invoke(&request_with(Some(AgentProvider::Codex))).await.unwrap();
        assert_eq!(claude.invocations().len(), 0);
        assert_eq!(codex.invocations().len(), 1);
    }

    #[tokio::test]
    async fn falls_back_to_default_when_requested_unregistered() {
        // Only claude registered; request codex → falls back to claude default.
        let claude = FakeAgentGateway::success_with("from-claude");
        let mut map: HashMap<AgentProvider, Arc<dyn AgentGateway>> = HashMap::new();
        map.insert(AgentProvider::Claude, claude.clone());
        let router = RoutingAgentGateway::new(map, AgentProvider::Claude);

        let resp = router.invoke(&request_with(Some(AgentProvider::Codex))).await.unwrap();
        assert_eq!(resp.stdout, "from-claude");
        assert_eq!(claude.invocations().len(), 1);
    }

    #[tokio::test]
    async fn errors_when_no_backend_and_default_missing() {
        let map: HashMap<AgentProvider, Arc<dyn AgentGateway>> = HashMap::new();
        let router = RoutingAgentGateway::new(map, AgentProvider::Claude);
        let result = router.invoke(&request_with(None)).await;
        assert!(result.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn routing_circuit_breaker_skips_subsequent_calls_after_terminal_failure() {
        let terminal_failure = AgentFailureMetadata::new(AgentProvider::Claude)
            .terminal(AgentFailureKind::AccountLimit)
            .with_api_error_status(429)
            .with_message(
                "You've hit your monthly spend limit - raise it at claude.ai/settings/usage",
            );
        let claude = FakeAgentGateway::sequence(vec![AgentResponse::failure_with_metadata(
            "monthly spend limit",
            1,
            terminal_failure,
        )]);
        let mut map: HashMap<AgentProvider, Arc<dyn AgentGateway>> = HashMap::new();
        map.insert(AgentProvider::Claude, claude.clone());
        let router = RoutingAgentGateway::new(map, AgentProvider::Claude);

        let first = router.invoke(&request_with(None)).await.unwrap();
        assert!(!first.success);
        assert_eq!(
            first.failure.as_ref().and_then(|failure| failure.failure_kind),
            Some(AgentFailureKind::AccountLimit)
        );

        let second = router.invoke(&request_with(None)).await.unwrap();
        assert!(!second.success);
        assert_eq!(claude.invocations().len(), 1, "second call should be skipped");
        assert_eq!(
            second.failure.as_ref().and_then(|failure| failure.failure_kind),
            Some(AgentFailureKind::AccountLimit)
        );
        assert!(
            second
                .failure
                .as_ref()
                .and_then(|failure| failure.message.as_deref())
                .is_some_and(|message| message.contains("circuit breaker open")),
            "breaker-open message should be explicit"
        );
    }

    fn login_expired(message: &str) -> AgentResponse {
        AgentResponse::terminal_failure(
            AgentProvider::Claude,
            AgentFailureKind::Authentication,
            message,
        )
    }

    fn router_over(claude: Arc<dyn AgentGateway>) -> RoutingAgentGateway {
        RoutingAgentGateway::new(
            HashMap::from([(AgentProvider::Claude, claude)]),
            AgentProvider::Claude,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_breaker_rejects_until_it_expires() {
        let claude = FakeAgentGateway::sequence(vec![
            login_expired("login expired"),
            AgentResponse::success("working"),
        ]);
        let router = router_over(claude.clone());
        let request = request_with(None);
        router.invoke(&request).await.unwrap();

        tokio::time::advance(Duration::from_secs(59)).await;
        let rejected = router.invoke(&request).await.unwrap();
        assert!(rejected.stderr.contains("circuit breaker open for provider claude"));
        assert_eq!(claude.invocations().len(), 1);

        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(router.invoke(&request).await.unwrap().stdout, "working");
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_that_is_still_bad_reopens_the_breaker_with_the_fresh_cause() {
        let claude = FakeAgentGateway::sequence(vec![
            login_expired("login expired"),
            login_expired("please run /login"),
        ]);
        let router = router_over(claude.clone());
        let request = request_with(None);
        router.invoke(&request).await.unwrap();

        tokio::time::advance(BREAKER_COOLDOWN).await;
        router.invoke(&request).await.unwrap();
        // The new cooldown is a full one.
        tokio::time::advance(Duration::from_secs(59)).await;
        let rejected = router.invoke(&request).await.unwrap();

        assert_eq!(rejected.stderr, "please run /login (circuit breaker open for provider claude)");
        assert_eq!(claude.invocations().len(), 2);
    }

    /// Succeeds after a session of ten minutes.
    struct SlowGateway;

    impl AgentGateway for SlowGateway {
        fn invoke<'a>(
            &'a self,
            _request: &'a AgentRequest,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentResponse>> + Send + 'a>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(600)).await;
                Ok(AgentResponse::success("done"))
            })
        }
    }

    /// The nightly fan-out can be the first use after a login is renewed. Its
    /// other projects must not be rejected while the first one works.
    #[tokio::test(start_paused = true)]
    async fn an_expired_breaker_admits_a_request_while_another_is_still_running() {
        let router = router_over(Arc::new(SlowGateway));
        let request = request_with(None);
        let failure = login_expired("login expired").failure.unwrap();
        router.open_breaker(AgentProvider::Claude, &failure, Instant::now());
        tokio::time::advance(BREAKER_COOLDOWN).await;

        let mut first = router.invoke(&request);
        let still_running = tokio::time::timeout(Duration::from_secs(1), &mut first).await;
        assert!(still_running.is_err());

        assert!(router.invoke(&request).await.unwrap().success);
        assert!(first.await.unwrap().success);
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_breaker_does_not_affect_another_provider() {
        let (router, claude, codex) = router_with_all();
        let failure = login_expired("login expired").failure.unwrap();
        router.open_breaker(AgentProvider::Claude, &failure, Instant::now());

        let rejected = router.invoke(&request_with(None)).await.unwrap();
        let served = router.invoke(&request_with(Some(AgentProvider::Codex))).await.unwrap();

        assert!(!rejected.success);
        assert_eq!(served.stdout, "from-codex");
        assert_eq!((claude.invocations().len(), codex.invocations().len()), (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn breaker_survives_poisoned_lock() {
        let (router, ..) = router_with_all();
        let failure = AgentFailureMetadata::new(AgentProvider::Claude)
            .terminal(AgentFailureKind::AccountLimit);
        router.open_breaker(AgentProvider::Claude, &failure, Instant::now());

        let breakers = Arc::clone(&router.breakers);
        let _ = std::thread::spawn(move || {
            let _guard = breakers.write().unwrap();
            panic!("intentional poison");
        })
        .join();

        let recovered = router.breaker_for(AgentProvider::Claude, Instant::now());
        assert_eq!(
            recovered.and_then(|f| f.failure_kind),
            Some(AgentFailureKind::AccountLimit),
            "breaker state must survive a poisoned lock, not read as unset"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn open_breaker_records_through_poisoned_lock() {
        let (router, ..) = router_with_all();

        let breakers = Arc::clone(&router.breakers);
        let _ = std::thread::spawn(move || {
            let _guard = breakers.write().unwrap();
            panic!("intentional poison");
        })
        .join();

        let failure = AgentFailureMetadata::new(AgentProvider::Claude)
            .terminal(AgentFailureKind::AccountLimit);
        router.open_breaker(AgentProvider::Claude, &failure, Instant::now());

        let recovered = router.breaker_for(AgentProvider::Claude, Instant::now());
        assert_eq!(
            recovered.and_then(|f| f.failure_kind),
            Some(AgentFailureKind::AccountLimit),
            "open_breaker must record through a poisoned lock, not silently no-op"
        );
    }

    #[tokio::test]
    async fn assessment_never_falls_back_to_another_account() {
        let claude = FakeAgentGateway::success_with("wrong account");
        let router = router_over(claude.clone());
        let request = request_with(Some(AgentProvider::Codex));
        assert!(router.assess(&request, &mut None).await.is_err());
        assert!(claude.invocations().is_empty());
    }

    struct FailedTurn(&'static str);
    impl crate::agent_stream::AgentStreamRunner for FailedTurn {
        fn run<'a>(
            &'a self,
            _: crate::agent_stream::StreamRun<'a>,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = Result<crate::agent_stream::AgentStreamOutcome>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                Ok(crate::agent_stream::AgentStreamOutcome {
                    exit_code: 1,
                    success: false,
                    stderr: self.0.into(),
                    lines: vec![],
                    bytes_written: 0,
                })
            })
        }
    }

    #[tokio::test]
    async fn missing_history_starts_fresh_but_a_login_failure_preserves_context() {
        use crate::gateway::{ClaudeAgentGateway, fakes::FakeShellGateway};
        let home = foundry_sdk::test_support::MemoryDir::new();
        let mut request = request_with(Some(AgentProvider::Claude));
        request.env.push(("FOUNDRY_AGENT_STAGE".into(), "executive".into()));
        for (error, keep) in [
            ("authentication failed", true),
            ("No conversation found with session ID", false),
        ] {
            let gateway = ClaudeAgentGateway::new_with_streaming(
                FakeShellGateway::success(),
                Arc::new(FailedTurn(error)),
                home.path().into(),
                tokio::sync::broadcast::channel(8).0,
            );
            let mut id = Some("23a9d102-cbad-4b2c-af0e-87135d365fab".into());
            request.access = AgentAccess::Full;
            assert!(gateway.assess(&request, &mut id).await.is_err());
            request.access = AgentAccess::ReadOnly;
            assert!(!gateway.assess(&request, &mut id).await.unwrap().success);
            assert_eq!(id.is_some(), keep);
        }
    }
}
