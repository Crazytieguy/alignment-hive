//! The gateway's HTTP front: the ingress gate, then each request down one
//! of two branches. The Claude branch forwards to Anthropic byte-exact,
//! credentials and all; the GPT branch rewrites the body for the matched
//! route, strips Claude credentials, and sends it to the `CLIProxyAPI`
//! upstream (or the built-in stub). Responses get the `WebSearch` tap, usage
//! rewriting and overflow translation (GPT only), and capture. `WebSearch`
//! sub-calls are answered in [`search`]. CONNECT requests (the HTTPS-proxy
//! front) are handled in [`connect`], which feeds intercepted requests back
//! through the same handler.

use std::convert::Infallible;
use std::future::{Future, IntoFuture as _};
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::Response;
use axum::{Router, routing::any};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde_json::json;
use tokio::net::TcpListener;

use crate::capture::{CaptureSink, RequestCapture, StreamingCapture, redact_headers};
use crate::config::{
    Config, ModelFamily, MuseMode, UpstreamMode, WebSearchMode, is_built_in_gpt_route,
};
use crate::headers;
use crate::overflow::OverflowRewrite;
use crate::routing::{RoutingDecision, ThreadRequest, decide, substitute_model};
use crate::service_tier::ServiceTier;
use crate::stub;
use crate::ultrafast::Verdict;
use crate::usage::{GptPolicies, SseUsageTransformer, estimate_input_tokens};
use crate::websearch;

mod connect;
#[cfg(test)]
mod gemini_tests;
#[cfg(test)]
mod keepalive_tests;
mod search;

pub use search::SearchStreams;

/// Maximum time SIGINT/SIGTERM may spend draining in-flight connections.
/// Leaves enough of the service manager's 60-second stop budget for managed
/// child teardown.
pub const SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(50);

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    client: reqwest::Client,
    capture: Option<CaptureSink>,
    cliproxy_upstream: CliproxyUpstream,
    /// `WebSearch` invocations observed in model responses, awaiting their
    /// side calls (origin-matched backend routing).
    pending_searches: Arc<websearch::PendingSearches>,
    /// In-flight vendor-native search streams, owned so shutdown can wait
    /// for them.
    search_streams: Arc<SearchStreams>,
    /// The logins seen undoing a model exclusion, or setting the Muse
    /// Contributor header, since startup ([`login_refusal`]).
    seen_overrides: Arc<crate::exclusions::Seen>,
    seen_headers: Arc<crate::muse::SeenHeaders>,
    /// The billing check Hydrogen requests wait on ([`send_to_child`]).
    gemini_billing: Arc<crate::gemini_billing::Gate>,
    /// The router-side auto-mode classifier, when `[auto-mode-classifier]`
    /// is enabled.
    auto_mode: Option<Arc<crate::auto_mode::Runtime>>,
}

/// Passive response tap: watches a forwarded `/v1/messages` response for
/// `WebSearch` `tool_use` blocks and records who asked, so the follow-up
/// sub-call can be routed to the matching backend.
struct SniffTap {
    pending: Arc<websearch::PendingSearches>,
    session_id: String,
    origin: websearch::Origin,
}

#[derive(Clone)]
enum CliproxyUpstream {
    Stub,
    External {
        base_url: String,
        credential: Option<headers::GptUpstreamCredential>,
    },
    Managed(crate::supervisor::ManagedHandle),
    /// Managed mode without a running supervisor (startup failed): Claude
    /// traffic is unaffected, GPT requests get an actionable error.
    ManagedUnavailable,
}

impl CliproxyUpstream {
    fn resolve(
        config: &Config,
        managed: Option<crate::supervisor::ManagedHandle>,
    ) -> anyhow::Result<Self> {
        let upstream = config.cliproxy_upstream();
        match upstream.mode {
            UpstreamMode::Stub => Ok(Self::Stub),
            UpstreamMode::External => Ok(Self::External {
                base_url: upstream
                    .base_url
                    .clone()
                    .expect("validated external upstream always has a base URL"),
                credential: upstream
                    .api_key
                    .as_deref()
                    .map(headers::GptUpstreamCredential::new)
                    .transpose()?
                    .map(|credential| credential.for_muse_mode(config.muse.mode())),
            }),
            // The handle's credential carries the mode from `Supervisor::start`.
            UpstreamMode::Managed => Ok(managed.map_or(Self::ManagedUnavailable, Self::Managed)),
        }
    }
}

/// How long an upstream HTTP/2 connection may go without a frame read from
/// it before the client pings it.
const H2_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// How long the client then waits for the ping's answer before it drops the
/// connection. Generous, as a large upload ahead of the ping on a slow link
/// delays its answer too.
const H2_PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The client every upstream request goes through.
///
/// Every Claude request shares one pooled HTTP/2 connection to
/// api.anthropic.com. Should that connection stop answering without
/// closing (a laptop waking on another network, a middlebox dropping the
/// flow), each later Claude request would be sent on it and hang: until the
/// OS gives up retransmitting, or, on a path that keeps TCP alive (a VPN or
/// a proxy), until the router restarts. With GPT as the main model, that is
/// only Claude Code's auto-mode classifier calls, so auto mode stops
/// allowing anything. The pings drop such a connection, and the next
/// request opens a fresh one.
fn upstream_client(
    ping_interval: std::time::Duration,
    ping_timeout: std::time::Duration,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        // Idle-read timeout: resets on every received chunk, so long SSE
        // streams are fine while a blackholed upstream still times out.
        .read_timeout(std::time::Duration::from_mins(10))
        .http2_keep_alive_interval(ping_interval)
        .http2_keep_alive_timeout(ping_timeout)
        // An idle connection is checked too: the request that would reuse
        // it after a wake should find it already gone.
        .http2_keep_alive_while_idle(true)
}

impl AppState {
    async fn new(
        mut config: Config,
        managed: Option<crate::supervisor::ManagedHandle>,
    ) -> anyhow::Result<Self> {
        config.prepare()?;
        let cliproxy_upstream = CliproxyUpstream::resolve(&config, managed)?;
        let capture = if config.capture.enabled {
            Some(
                CaptureSink::open(&config.capture.file, config.capture.max_response_body_bytes)
                    .await?,
            )
        } else {
            None
        };
        let mut client = upstream_client(H2_PING_INTERVAL, H2_PING_TIMEOUT);
        if proxies_through_self(&config) {
            // Launched from a shell that routes through this router: honoring
            // it would loop every Claude request back in.
            tracing::warn!("ignoring HTTPS_PROXY: it points at this router");
            client = client.no_proxy();
        }
        let client = client.build()?;
        let search_streams = Arc::new(SearchStreams::new());
        // What the child is about to load: an override or a header there may
        // outlive a fix made before the first request that relies on it.
        let seen_overrides = Arc::new(crate::exclusions::Seen::default());
        let seen_headers = Arc::new(crate::muse::SeenHeaders::default());
        if let Some(auth_dir) = &config.auth_dir {
            let mode = config.muse.mode();
            let logins = crate::logins::walk(auth_dir);
            let required = crate::exclusions::required(mode, config.gpt.auth);
            crate::exclusions::record(&seen_overrides, &logins, &required);
            crate::muse::record(&seen_headers, &logins, mode);
        }
        let auto_mode = crate::auto_mode::Runtime::new(&config, &client, capture.as_ref());
        Ok(Self {
            gemini_billing: crate::gemini_billing::Gate::new(&config.gemini),
            config: Arc::new(config),
            client,
            capture,
            auto_mode,
            cliproxy_upstream,
            pending_searches: Arc::new(websearch::PendingSearches::default()),
            search_streams,
            seen_overrides,
            seen_headers,
        })
    }

    /// Builds the response tap for a `/v1/messages` request when searches
    /// from `origin` are intercepted ([`Self::intercepts`]) and the request
    /// declares the client `WebSearch` tool (cheap byte prefilter; a false
    /// positive merely arms the passive tap).
    fn websearch_tap(&self, body: &[u8], origin: websearch::Origin) -> Option<SniffTap> {
        if !self.intercepts(&origin) || !websearch::declares_websearch_tool(body) {
            return None;
        }
        Some(SniffTap {
            pending: self.pending_searches.clone(),
            session_id: websearch::session_id(body)?,
            origin,
        })
    }

    /// Whether `WebSearch` calls from `origin` are intercepted: whenever
    /// `[web-search] mode` is not `off`, and always for a routed model whose
    /// family keeps its searches to itself: Grok, Muse and Gemini, whose
    /// searches go to their own vendor's. Those never
    /// reach another vendor: `off` governs only the other families.
    fn intercepts(&self, origin: &websearch::Origin) -> bool {
        self.config.web_search.mode != WebSearchMode::Off
            || matches!(origin, websearch::Origin::Gpt { routing_id }
                if self.config.route(routing_id)
                    .is_some_and(|route| websearch::own_search(route.family).is_some()))
    }

    /// The recorded origin of a `WebSearch` sub-call, if its session's
    /// `tool_use` was observed.
    fn origin_of(&self, body: &[u8], subcall: &websearch::Subcall) -> Option<websearch::Origin> {
        let session_id = websearch::session_id(body)?;
        self.pending_searches
            .consume(&websearch::PendingKey::for_subcall(session_id, subcall))
    }
}

/// Whether the environment's HTTPS proxy is this router's own port on a
/// loopback address.
fn proxies_through_self(config: &Config) -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter_map(|value| reqwest::Url::parse(&value).ok())
        .any(|url| {
            url.port_or_known_default() == Some(config.port)
                && url.host_str().is_some_and(|host| {
                    let host = host.trim_start_matches('[').trim_end_matches(']');
                    host.eq_ignore_ascii_case("localhost")
                        || host
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                })
        })
}

/// The unauthenticated introspection endpoint: exempt from the ingress gate
/// and matched by the handler. One constant so the two can never drift.
pub const HEALTH_PATH: &str = "/__model-router/health";

/// The tokened path prefix the ingress gate accepts.
fn ingress_prefix(token: &str) -> String {
    format!("/t/{token}")
}

/// The full gateway base URL for a given bind address and ingress token —
/// the value Claude Code uses as `ANTHROPIC_BASE_URL`.
#[must_use]
pub fn tokened_base_url(address: &SocketAddr, token: &str) -> String {
    format!("http://{address}{}", ingress_prefix(token))
}

/// Serves using an already-bound loopback listener.
///
/// # Errors
/// Returns an error for non-loopback listeners, invalid configuration, or
/// server failures.
pub async fn serve_listener(
    listener: TcpListener,
    config: Config,
    managed: Option<crate::supervisor::ManagedHandle>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    serve_listener_with_drain(listener, config, managed, shutdown, SHUTDOWN_DRAIN_TIMEOUT).await
}

/// Serves with an explicit shutdown drain bound (primarily for tests).
///
/// # Errors
/// Returns an error for non-loopback listeners, invalid configuration, or
/// server failures.
pub async fn serve_listener_with_drain(
    listener: TcpListener,
    config: Config,
    managed: Option<crate::supervisor::ManagedHandle>,
    shutdown: impl Future<Output = ()> + Send + 'static,
    drain_timeout: std::time::Duration,
) -> anyhow::Result<()> {
    let address = listener.local_addr()?;
    anyhow::ensure!(
        address.ip().is_loopback(),
        "refusing non-loopback listener address {address}"
    );
    let (app, searches) = build(config, managed).await?;
    serve_app(listener, app, searches, shutdown, drain_timeout).await?;
    Ok(())
}

async fn serve_app(
    listener: TcpListener,
    app: Router,
    searches: Arc<SearchStreams>,
    shutdown: impl Future<Output = ()> + Send + 'static,
    drain_timeout: std::time::Duration,
) -> std::io::Result<()> {
    let (graceful_tx, graceful_rx) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = graceful_rx.await;
        })
        .into_future();
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result,
        () = shutdown => {
            // Admission closes first, before connections drain: a search
            // arriving mid-drain must fail visibly rather than open a stream
            // that nothing is left to finish.
            searches.close();
            let _ = graceful_tx.send(());
            let started = std::time::Instant::now();
            let result = if let Ok(result) = tokio::time::timeout(drain_timeout, &mut server).await {
                result
            } else {
                tracing::warn!(
                    timeout_seconds = drain_timeout.as_secs_f64(),
                    "shutdown drain expired; dropping in-flight connections"
                );
                Ok(())
            };
            // Search streams outlive their requests, so the already-admitted
            // ones are waited for here — with whatever budget the connection
            // drain left, and before the caller tears the managed child down
            // (see `SearchStreams`).
            searches
                .wait(drain_timeout.saturating_sub(started.elapsed()))
                .await;
            result
        }
    }
}

/// Builds the gateway service without binding a socket (stub/external only).
///
/// # Errors
/// Returns an error for invalid configuration, capture-file failures, or HTTP
/// client initialization failures.
pub async fn app(config: Config) -> anyhow::Result<Router> {
    Ok(build(config, None).await?.0)
}

/// The router plus the handle shutdown needs to wait for in-flight search
/// streams.
async fn build(
    config: Config,
    managed: Option<crate::supervisor::ManagedHandle>,
) -> anyhow::Result<(Router, Arc<SearchStreams>)> {
    let state = AppState::new(config, managed).await?;
    let searches = Arc::clone(&state.search_streams);
    Ok((
        Router::new().fallback(any(dispatch)).with_state(state),
        searches,
    ))
}

/// CONNECT and absolute-form requests go to the HTTPS-proxy front;
/// everything else is a gateway request.
async fn dispatch(State(state): State<AppState>, request: Request) -> Response {
    if request.method() == Method::CONNECT {
        return connect::connect(&state, request.into_parts().0).await;
    }
    if request.uri().scheme().is_some()
        && request.extensions().get::<connect::Intercepted>().is_none()
    {
        return connect::forward(&state, request).await;
    }
    handle(state, request).await
}

async fn handle(state: AppState, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();

    if !apply_ingress_gate(&state.config, &mut parts) {
        // Generic: no token material.
        return local_error_response(
            &state,
            StatusCode::NOT_FOUND,
            "not_found_error",
            "not found",
            None,
        )
        .await;
    }

    let body = match to_bytes(body, state.config.max_request_body_bytes).await {
        Ok(body) => body,
        Err(error) => {
            let over_limit = error.to_string().contains("length limit exceeded");
            tracing::warn!(%error, over_limit, "failed to read inbound request body");
            let (status, message) = if over_limit {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body exceeds max-request-body-bytes",
                )
            } else {
                (StatusCode::BAD_REQUEST, "failed to read request body")
            };
            return local_error_response(&state, status, "invalid_request_error", message, None)
                .await;
        }
    };

    if parts.method == Method::GET && parts.uri.path() == HEALTH_PATH {
        return health_response(&state);
    }

    let decision = decide(&state.config, &body);
    let capture = state.capture.as_ref().map(|_| RequestCapture {
        branch: if decision.route.is_some() {
            "gpt"
        } else {
            "claude"
        },
        family: decision.family_label().to_string(),
        model: decision.model.clone(),
        method: parts.method.to_string(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().map(ToOwned::to_owned),
        headers: redact_headers(&parts.headers),
        body: body.to_vec(),
    });

    tracing::info!(
        method = %parts.method,
        path = %parts.uri.path(),
        family = decision.family_label(),
        model = decision.model.as_deref().unwrap_or("<none>"),
        "routing request"
    );

    if parts.method == Method::POST
        && parts.uri.path() == "/v1/messages/count_tokens"
        && decision.route.is_some()
    {
        return local_error_response(
            &state,
            StatusCode::NOT_FOUND,
            "not_found_error",
            "token counting is not available for routed GPT models",
            capture,
        )
        .await;
    }

    if let Some(reason) = unserved_reason(&state.config, &decision) {
        return local_error_response(
            &state,
            StatusCode::NOT_FOUND,
            "not_found_error",
            &reason,
            capture,
        )
        .await;
    }

    let route = match plan_route(&state, decision.route).await {
        Ok(route) => route,
        Err(refusal) => return refusal_response(&state, &refusal, capture).await,
    };
    match route {
        None => claude_response(&state, &parts, body, &decision, capture).await,
        Some(route) => gpt_response(&state, &parts, body, &route, capture).await,
    }
}

/// Why a request names a model this router knows but doesn't serve, if it
/// does: answered here with the reason, not left to fail upstream.
/// - A route pinned to sub-providers with no selection is not in the child
///   config either, which would answer a generic 400.
/// - A built-in GPT model with no route would otherwise go to Anthropic,
///   prompt and all, only to be told the model doesn't exist: the
///   deprecated `[[models]]` block leaves it out, or it is a twin the
///   router doesn't serve (a retired model's that never shipped).
fn unserved_reason(config: &Config, decision: &RoutingDecision<'_>) -> Option<String> {
    if let Some(route) = decision.route {
        let wanted = route.unserved_min_window()?;
        return Some(format!(
            "{} is not served: it wants sub-providers serving at least {wanted} tokens and the \
             service's last lookup found none that qualify; lower min-context-window or run \
             `model-router verify-providers`, then `model-router service restart`",
            route.routing_id
        ));
    }
    let model = decision
        .model
        .as_deref()
        .filter(|model| is_built_in_gpt_route(model))?;
    Some(if config.legacy_models_block {
        format!(
            "{model} is not served: the config's deprecated [[models]] block replaces the \
             built-in routes and doesn't list it; move its entries into [[model-overrides]] \
             (one entry per routing-id, merged with any already there), check the config with \
             `model-router doctor`, then run `model-router service restart`"
        )
    } else {
        format!("{model} is not served: `model-router doctor` lists the routes that are")
    })
}

/// Why a request is not forwarded, as the client is told.
struct Refusal {
    /// Whether the same request may pass later with nothing changed.
    retryable: bool,
    message: String,
}

/// The client-facing answer to a refused request: a 400, or for a
/// retryable one a 502, which Claude Code retries.
async fn refusal_response(
    state: &AppState,
    refusal: &Refusal,
    capture: Option<RequestCapture>,
) -> Response {
    let (status, kind) = if refusal.retryable {
        (StatusCode::BAD_GATEWAY, "api_error")
    } else {
        (StatusCode::BAD_REQUEST, "invalid_request_error")
    };
    local_error_response(state, status, kind, &refusal.message, capture).await
}

/// A request for the child that got no response.
enum NotSent {
    /// Refused here: nothing went out.
    Refused(Refusal),
    Failed(reqwest::Error),
}

/// Sends `request` to the child at `target` with `body`, which asks for a
/// route's model. Every such request leaves through here, a turn's and a
/// search sub-call's alike, so that one for Gemini 4 Hydrogen passes the
/// billing gate ([`crate::gemini_billing::Gate`]) as it leaves, not when it
/// arrived: a sub-call may first wait minutes on another backend's search.
///
/// The other sends to the child ask for no route's model: Codex's search
/// and a vendor's own name theirs, the auto-mode classifier takes no Gemini
/// route, and Gemini's own search names its model in its path and asks the
/// gate itself (`search::grounding_search`).
async fn send_to_child(
    state: &AppState,
    target: &ForwardTarget,
    request: reqwest::RequestBuilder,
    body: Bytes,
) -> Result<reqwest::Response, NotSent> {
    if state.gemini_billing.gates(&body)
        && let Some(refusal) = free_tier_refusal(state, target).await
    {
        return Err(NotSent::Refused(refusal));
    }
    request.body(body).send().await.map_err(NotSent::Failed)
}

/// The refusal for a request to Gemini 4 Hydrogen, which Google would serve
/// on its free tier if the key's project has no billing, unless the user
/// consented to that: none once a probe found billing, which one asked here
/// through the same child does on the first such request.
async fn free_tier_refusal(state: &AppState, target: &ForwardTarget) -> Option<Refusal> {
    let gate = &state.gemini_billing;
    let probe =
        crate::gemini_billing::probe(&state.client, &target.base_url, target.credential.as_ref());
    let found = gate.admit(probe).await.err()?;
    let message = found.refusal();
    tracing::warn!(
        %message,
        "refused a Gemini request that Google might serve on its free tier"
    );
    Some(Refusal {
        retryable: found.may_pass_on_retry(),
        message,
    })
}

/// The route to send a turn for `route` (none: Claude's) on, or its
/// refusal:
/// the logins may refuse it ([`login_refusal`]); an `-ultrafast` twin's
/// goes by the Codex plan ([`crate::ultrafast::decide`]), at priority
/// while the plan is unread, refused where it lacks the tier. The route
/// comes back with the cyber access program its requests select
/// ([`with_cyber_access`]).
async fn plan_route<'a>(
    state: &AppState,
    route: Option<&'a crate::config::ModelRoute>,
) -> Result<Option<std::borrow::Cow<'a, crate::config::ModelRoute>>, Refusal> {
    use std::borrow::Cow;
    let Some(route) = route else {
        return Ok(None);
    };
    if let Some(message) = login_refusal(state, Some(route)).await {
        return Err(Refusal {
            retryable: false,
            message,
        });
    }
    let Some(catalog) = state
        .config
        .codex_catalog
        .as_ref()
        .filter(|_| route.tier == ServiceTier::Ultrafast)
    else {
        return Ok(Some(with_cyber_access(state, Cow::Borrowed(route)).await));
    };
    let route = match crate::ultrafast::decide(catalog, route.split_upstream_model().0).await {
        Verdict::Forward => Cow::Borrowed(route),
        Verdict::Refuse => {
            let message = ultrafast_refusal(route);
            tracing::warn!(route = %route.routing_id, %message, "refused an Ultrafast turn");
            return Err(Refusal {
                retryable: false,
                message,
            });
        }
        Verdict::Priority => {
            tracing::warn!(
                route = %route.routing_id,
                "sent an Ultrafast turn at priority: the Codex plan cannot be read"
            );
            Cow::Owned(crate::config::ModelRoute {
                tier: ServiceTier::Priority,
                ..route.clone()
            })
        }
    };
    Ok(Some(with_cyber_access(state, route).await))
}

/// `route` with the cyber access program its requests select
/// ([`crate::cyber_access::select_for_request`]) in place of the one it names.
async fn with_cyber_access<'a>(
    state: &AppState,
    route: std::borrow::Cow<'a, crate::config::ModelRoute>,
) -> std::borrow::Cow<'a, crate::config::ModelRoute> {
    let program = crate::cyber_access::select_for_request(&state.config, &route).await;
    if program == route.cyber_access {
        return route;
    }
    let mut route = route.into_owned();
    route.cyber_access = program;
    std::borrow::Cow::Owned(route)
}

/// The client-facing text for an `-ultrafast` twin's turn the Codex plan
/// does not list the tier for.
fn ultrafast_refusal(twin: &crate::config::ModelRoute) -> String {
    use crate::config::{FAST, ULTRAFAST};
    let model = twin.split_upstream_model().0;
    let fast = FAST.id(ULTRAFAST
        .strip(&twin.routing_id)
        .expect("an Ultrafast route is a twin"));
    // Codex's speed page, 2026-11-17.
    let plans = match model {
        "gpt-6.2-sol" => "Pro $200, Pro $500",
        _ => "Pro $500",
    };
    format!(
        "model-router refused this request: your Codex plan doesn't have OpenAI's Ultrafast tier \
         for {model} ({plans} and some Enterprise and Edu plans do). {fast} runs on Codex's fast \
         tier instead."
    )
}

/// The client-facing refusal for a request to `route` that must not be
/// forwarded now, from one walk of the managed child's auth dir per request,
/// off the async workers: a login undoes (or once undid, see
/// [`crate::exclusions::Seen`]) a model exclusion the route relies on, or,
/// for a Muse route, the Muse gate refuses ([`crate::muse::refusal`] for the
/// configured mode, with the headers seen since startup). Without a managed
/// auth dir only the Muse gate applies: an external child's logins are its
/// own.
async fn login_refusal(
    state: &AppState,
    route: Option<&crate::config::ModelRoute>,
) -> Option<String> {
    let route = route?;
    let auth_dir = state.config.auth_dir.clone();
    let mode = state.config.muse.mode();
    let required = crate::exclusions::required(mode, state.config.gpt.auth);
    let relied_on = crate::exclusions::relied_on(&required, route);
    let muse = route.family == ModelFamily::Muse;
    if !muse && (relied_on.is_empty() || auth_dir.is_none()) {
        return None;
    }
    let seen_overrides = state.seen_overrides.clone();
    let seen_headers = state.seen_headers.clone();
    let refused = tokio::task::spawn_blocking(move || {
        let logins = auth_dir.as_deref().map(crate::logins::walk);
        if let Some(reason) = logins.as_ref().and_then(|logins| {
            crate::exclusions::refusal(&seen_overrides, logins, &required, &relied_on)
        }) {
            return Some(format!("model-router refused this request: {reason}"));
        }
        muse.then(|| crate::muse::refusal(logins.as_ref(), mode, &seen_headers))
            .flatten()
            .map(|reason| muse_message(mode, &reason))
    })
    .await
    .unwrap_or_else(|error| Some(format!("the login check failed ({error})")));
    if let Some(message) = &refused {
        tracing::warn!(route = %route.routing_id, %message, "refused a request over the logins");
    }
    refused
}

/// The client-facing text for a request the Muse gate refuses in `mode`.
fn muse_message(mode: MuseMode, reason: &str) -> String {
    if mode == MuseMode::Contributor {
        format!(
            "model-router refused this Muse request in Contributor mode ([muse] \
             contributor = true): {reason}"
        )
    } else {
        format!(
            "model-router refused this Muse request so that Meta never receives \
             Contributor-mode traffic: {reason}"
        )
    }
}

async fn claude_response(
    state: &AppState,
    parts: &axum::http::request::Parts,
    body: Bytes,
    decision: &RoutingDecision<'_>,
    capture: Option<RequestCapture>,
) -> Response {
    let is_messages_post = parts.method == Method::POST && parts.uri.path() == "/v1/messages";
    let mut tap = None;
    if is_messages_post {
        if let Some(subcall) = websearch::detect(&body) {
            // Only an intercepted origin was recorded (see `websearch_tap`);
            // the check keeps that explicit.
            if let Some(origin) = state.origin_of(&body, &subcall)
                && state.intercepts(&origin)
                && let websearch::Origin::Gpt { routing_id } = origin
            {
                return search::gpt_origin_on_claude_branch(
                    state,
                    parts,
                    body,
                    &routing_id,
                    &subcall,
                    capture,
                )
                .await;
            }
            // Claude origin or no observation: native passthrough below.
        } else if let Some(model) = decision.model.clone() {
            tap = state.websearch_tap(&body, websearch::Origin::Claude { model });
        }
    }
    forward_to_anthropic(state, parts, body, capture, tap).await
}

/// Forwards a Claude-branch request byte-exact, credentials and all.
async fn forward_to_anthropic(
    state: &AppState,
    parts: &axum::http::request::Parts,
    body: Bytes,
    capture: Option<RequestCapture>,
    tap: Option<SniffTap>,
) -> Response {
    forward(
        state,
        Upstream::Anthropic,
        &parts.method,
        &parts.uri,
        &parts.headers,
        body,
        None,
        capture,
        tap,
    )
    .await
}

/// The gateway hint Claude Code puts on its compaction requests (sent with
/// `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1` or the first-party base-URL flag).
const COMPACTION_HEADER: &str = "x-claude-code-compaction";

/// The DOM-level rewrites every GPT-branch turn gets, in one parse: the
/// tools the history adds or withdraws mid-conversation folded the way the
/// route's backend takes them ([`crate::tool_changes`]), the identity system
/// block ([`crate::identity`]), the service tier the route asks for
/// ([`crate::service_tier`]), the removal of tool-schema patterns the Codex
/// validator cannot compile ([`crate::tool_schema`]), and on a compaction
/// request a text-only reply. A message-thread `create` loses its `thread`
/// field. With the auto-mode classifier on, `safeguards` is removed too: the
/// router answers it, not the upstream.
///
/// Compaction is a one-turn fork that keeps the conversation's tools (for the
/// prompt cache) and asks for a text summary. A GPT subagent answers it by
/// calling its hand-back tool instead, which Claude Code reads as an empty
/// summary, so the compaction fails and the agent runs on to the hard limit.
/// `tool_choice: none` keeps the tools declared and forces text, on the
/// routes [`crate::config::forces_text_on_compaction`] names; an
/// openai-compat host gets the request as Claude Code sent it.
///
/// A backend that accepts only `auto` ([`ModelFamily::tool_choice_auto_only`])
/// gets any other choice dropped instead of a guaranteed 400, compaction
/// included: Muse wrote the summary as text in every live trial with its
/// tools kept, and keeping them keeps the conversation's cached prefix.
fn rewrite_gpt_body(
    body: &[u8],
    route: &crate::config::ModelRoute,
    compaction: bool,
    strip_safeguards: bool,
) -> anyhow::Result<Vec<u8>> {
    let mut document: serde_json::Value =
        serde_json::from_slice(body).map_err(|error| anyhow::anyhow!("invalid JSON: {error}"))?;
    // First: the compaction branch below reads whether `tools` is empty, and
    // the schema shim must reach the tools as the fold leaves them, in
    // `tools[]` or in the history.
    crate::tool_changes::apply(&mut document, route.family);
    if let Some(object) = document.as_object_mut() {
        // A thread `create` (anything else was refused in `gpt_response`):
        // only Anthropic keeps threads, so the field means nothing upstream.
        object.remove("thread");
        if strip_safeguards {
            object.remove("safeguards");
        }
    }
    crate::identity::inject_identity_into(
        &mut document,
        &route.display_name,
        route.family.maker(),
    )?;
    // After the identity block, which reads the attribution block's
    // subagent flag.
    if route.family == ModelFamily::Gemini {
        crate::identity::remove_attribution_blocks(&mut document);
    }
    crate::service_tier::apply(&mut document, route.tier);
    if let Some(limit) = route.max_output_tokens {
        lower_max_tokens(&mut document, limit);
    }
    if route.family.tool_choice_auto_only() {
        let forced = document.get("tool_choice").is_some_and(|choice| {
            choice.get("type").and_then(serde_json::Value::as_str) != Some("auto")
        });
        if forced && let Some(object) = document.as_object_mut() {
            object.remove("tool_choice");
            tracing::debug!("dropped a tool_choice the backend accepts only as auto");
        }
    } else if compaction
        && crate::config::forces_text_on_compaction(route)
        && document
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
    {
        document["tool_choice"] = serde_json::json!({"type": "none"});
    }
    if route.family.rejects_unanswered_reasoning() {
        let dropped = crate::reasoning_order::drop_unanswered_thinking(&mut document);
        if dropped > 0 {
            tracing::debug!(
                blocks = dropped,
                "dropped thinking that the history answers with no text or tool call"
            );
        }
    }
    if route.family.splits_messages_at_cache_marks() {
        let added = crate::cache_marks::split_at_cache_marks(&mut document);
        if added > 0 {
            tracing::debug!(
                messages = added,
                "ended user messages at their inner cache marks"
            );
        }
    }
    let affected = crate::tool_schema::drop_unportable_patterns(&mut document);
    if !affected.is_empty() {
        tracing::debug!(
            tools = ?affected,
            "dropped tool-schema patterns with Unicode property escapes"
        );
    }
    Ok(serde_json::to_vec(&document)?)
}

/// Lowers a request's `max_tokens` to `limit`, the route's
/// [`crate::config::ProviderModel::max_output_tokens`]. A smaller, missing or
/// non-integer value is left for the host to judge.
fn lower_max_tokens(document: &mut serde_json::Value, limit: u64) {
    let Some(requested) = document
        .get("max_tokens")
        .and_then(serde_json::Value::as_u64)
    else {
        return;
    };
    if requested > limit {
        document["max_tokens"] = limit.into();
        tracing::debug!(requested, limit, "lowered max_tokens to the route's limit");
    }
}

async fn gpt_response(
    state: &AppState,
    parts: &axum::http::request::Parts,
    body: Bytes,
    route: &crate::config::ModelRoute,
    capture: Option<RequestCapture>,
) -> Response {
    if crate::routing::thread_request(&body) == ThreadRequest::Other {
        tracing::info!(
            route = %route.routing_id,
            "refused a message-thread continuation for a routed model"
        );
        return thread_refusal(state, capture).await;
    }
    // Grok carries reasoning effort in the model ID: the `output_config`
    // field Claude Code sends never reaches xAI (see
    // `routing::effort_qualified_model`).
    let upstream_model = crate::routing::effort_qualified_model(route, &body);
    let rewritten = match substitute_model(&body, &upstream_model) {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!(%error, "failed to rewrite routed model");
            return local_error_response(
                state,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "routed request has an invalid model field",
                capture,
            )
            .await;
        }
    };
    let compaction = parts.headers.contains_key(COMPACTION_HEADER);
    let strip_safeguards = state.auto_mode.is_some();
    let rewritten = match rewrite_gpt_body(&rewritten, route, compaction, strip_safeguards) {
        Ok(body) => Bytes::from(body),
        Err(error) => {
            tracing::warn!(%error, "failed to rewrite routed request body");
            return local_error_response(
                state,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "routed request has an unsupported system field shape",
                capture,
            )
            .await;
        }
    };
    let mut policies = gpt_policies(&rewritten, route);

    // Detected on the inbound body: the rewrite may drop a forced
    // `tool_choice` that detection keys on (see `rewrite_gpt_body`).
    if parts.method == Method::POST
        && parts.uri.path() == "/v1/messages"
        && let Some(subcall) = websearch::detect(&body)
    {
        return search::gpt_branch_subcall(
            state, parts, &body, rewritten, route, &subcall, policies, capture,
        )
        .await;
    }

    let tap = state.websearch_tap(
        &rewritten,
        websearch::Origin::Gpt {
            routing_id: route.routing_id.clone(),
        },
    );
    policies.auto_mode = auto_mode_plan(state, parts, &body).await;
    // Turns only, whose errors Claude Code shows the user; and only a model
    // with a provider entry, the one place the setting goes.
    policies.output_cap_hint = state
        .config
        .provider_model(&route.upstream_model)
        .map(|model| crate::output_cap::hint(&model.routing_id));
    forward_gpt(
        state,
        parts,
        rewritten,
        &route.upstream_model,
        route.tier,
        route.cyber_access,
        policies,
        capture,
        tap,
    )
    .await
}

/// What the auto-mode classifier does with this GPT-branch request's reply:
/// nothing while it is off; otherwise at least strip upstream verdicts, and
/// judge the reply when the request asks for it and the classifier's own
/// route can be served.
async fn auto_mode_plan(
    state: &AppState,
    parts: &axum::http::request::Parts,
    body: &[u8],
) -> Option<crate::auto_mode::ReplyMode> {
    let runtime = state.auto_mode.as_ref()?;
    let asks = parts.method == Method::POST
        && parts.uri.path() == "/v1/messages"
        && crate::routing::find_top_level_value_range(body, "safeguards").is_some();
    if !asks {
        return Some(crate::auto_mode::ReplyMode::StripOnly);
    }
    let upstream = gpt_forward_target(&state.cliproxy_upstream);
    let programs = runtime.programs(&state.config).await;
    let refusal = login_refusal(state, Some(runtime.judge_route())).await;
    let screen_refusal = login_refusal(state, runtime.screen_route()).await;
    Some(runtime.plan(
        &parts.headers,
        body,
        upstream,
        programs,
        refusal,
        screen_refusal,
    ))
}

/// The inbound headers a GPT-bound forward should carry: rewritten to the
/// shared-prefix prompt-cache identity of the forwarded body
/// ([`crate::prompt_cache`]), or `None` (use the originals) when no key
/// could be derived. Called by the two GPT egress paths — [`forward_gpt`]
/// and `search::legacy_websearch` — so every GPT-bound request is covered
/// structurally, and Anthropic-bound forwards never are.
fn cache_identity_headers(
    parts: &axum::http::request::Parts,
    forwarded_body: &Bytes,
) -> Option<HeaderMap> {
    let key = crate::prompt_cache::shared_prefix_key(forwarded_body)?;
    Some(headers::with_cache_identity(&parts.headers, &key))
}

/// Everything the GPT branch rewrites in this request's response.
///
/// The input estimate only ever reaches the client through the streamed
/// `message_start`, and counting it is the most expensive thing on this path
/// (a full tiktoken encode of the body, tools included), so a non-streaming
/// request skips it — the buffered web-search paths compute their own — and
/// the overflow translation, armed only for routes with a verified backend
/// dialect and a known real window, defers to the retained body instead
/// (see [`crate::overflow::Estimate`]).
fn gpt_policies(rewritten: &Bytes, route: &crate::config::ModelRoute) -> GptPolicies {
    let streaming = crate::routing::is_streaming(rewritten);
    let estimate = if streaming {
        estimate_input_tokens(rewritten)
    } else {
        0
    };
    let overflow = route
        .context_window
        .zip(crate::config::overflow_dialect(route))
        .map(|(window, dialect)| {
            let overflow_estimate = if streaming {
                crate::overflow::Estimate::Computed(estimate)
            } else {
                crate::overflow::Estimate::Deferred(rewritten.clone())
            };
            OverflowRewrite::new(window, overflow_estimate, dialect)
        });
    GptPolicies {
        estimate,
        scale: route.usage_scale,
        overflow,
        join_text: route.family.streams_text_in_pieces(),
        auto_mode: None,
        output_cap_hint: None,
    }
}

/// Sends an already-rewritten GPT-branch request to the configured cliproxy
/// upstream (or the stub / an actionable local error). `tier` is the
/// route's for its own turns, `Standard` for a side call: only Ultrafast
/// changes the headers ([`headers::GptUpstreamCredential::for_tier`]).
/// `cyber_access` is the program the request's route selects
/// ([`headers::GptUpstreamCredential::for_cyber_access`]).
#[allow(clippy::too_many_arguments)]
async fn forward_gpt(
    state: &AppState,
    parts: &axum::http::request::Parts,
    rewritten: Bytes,
    upstream_model: &str,
    tier: crate::service_tier::ServiceTier,
    cyber_access: Option<crate::cyber_access::CyberAccess>,
    policies: GptPolicies,
    capture: Option<RequestCapture>,
    tap: Option<SniffTap>,
) -> Response {
    let cache_headers = cache_identity_headers(parts, &rewritten);
    let inbound_headers = cache_headers.as_ref().unwrap_or(&parts.headers);
    match gpt_target(&state.cliproxy_upstream) {
        GptTarget::Forward(mut target) => {
            if let Some(program) = cyber_access {
                tracing::debug!(
                    model = upstream_model,
                    program = program.as_str(),
                    "this request selects a cyber access program"
                );
            }
            target.credential = target
                .credential
                .map(|credential| credential.for_tier(tier).for_cyber_access(cyber_access));
            forward(
                state,
                Upstream::Child(&target),
                &parts.method,
                &parts.uri,
                inbound_headers,
                rewritten,
                Some(policies),
                capture,
                tap,
            )
            .await
        }
        GptTarget::Stub => local_stub_response(state, upstream_model, &rewritten, capture).await,
        GptTarget::Unavailable(reason) => {
            local_error_response(state, StatusCode::BAD_GATEWAY, "api_error", reason, capture).await
        }
    }
}

/// Where a GPT-branch request (or the auto-mode classifier's side call) can
/// be forwarded.
#[derive(Clone)]
pub(crate) struct ForwardTarget {
    pub(crate) base_url: String,
    pub(crate) credential: Option<headers::GptUpstreamCredential>,
}

impl ForwardTarget {
    /// The same target for a model request whose route selects `program`
    /// ([`headers::GptUpstreamCredential::for_cyber_access`]).
    pub(crate) fn selecting(&self, program: Option<crate::cyber_access::CyberAccess>) -> Self {
        Self {
            base_url: self.base_url.clone(),
            credential: self
                .credential
                .clone()
                .map(|credential| credential.for_cyber_access(program)),
        }
    }
}

enum GptTarget {
    Forward(ForwardTarget),
    Stub,
    /// No upstream to forward to, with the actionable reason.
    Unavailable(&'static str),
}

/// The one rule for what a GPT-branch request reaches through the cliproxy
/// upstream.
fn gpt_target(upstream: &CliproxyUpstream) -> GptTarget {
    match upstream {
        CliproxyUpstream::Stub => GptTarget::Stub,
        CliproxyUpstream::External {
            base_url,
            credential,
        } => GptTarget::Forward(ForwardTarget {
            base_url: base_url.clone(),
            credential: credential.clone(),
        }),
        CliproxyUpstream::ManagedUnavailable => GptTarget::Unavailable(
            "the cliproxy upstream supervisor failed to start; Claude traffic is unaffected — \
             run `model-router doctor` to diagnose",
        ),
        CliproxyUpstream::Managed(handle) if handle.is_ready() => {
            GptTarget::Forward(ForwardTarget {
                base_url: handle.base_url.clone(),
                credential: Some(handle.credential.clone()),
            })
        }
        CliproxyUpstream::Managed(_) => GptTarget::Unavailable(
            "the cliproxy upstream is not ready (starting up, unauthenticated, or crashed); \
             run `model-router doctor` to diagnose",
        ),
    }
}

/// The upstream GPT-branch side calls are made against, when one exists.
fn gpt_forward_target(upstream: &CliproxyUpstream) -> Option<ForwardTarget> {
    match gpt_target(upstream) {
        GptTarget::Forward(target) => Some(target),
        GptTarget::Stub | GptTarget::Unavailable(_) => None,
    }
}

/// A complete Anthropic message in the framing the client asked for: the SSE
/// event sequence for streaming requests, plain JSON otherwise.
pub(crate) fn frame_message(
    message: &serde_json::Value,
    streaming: bool,
) -> (HeaderMap, Vec<Bytes>) {
    if streaming {
        (sse_headers(), websearch::message_to_sse(message))
    } else {
        (json_headers(), vec![Bytes::from(message.to_string())])
    }
}

/// Headers for a locally produced JSON body.
fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    headers
}

/// Headers for a locally produced SSE stream.
fn sse_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    headers
}

/// Both the response sniffer and the overflow-error translator parse raw
/// response bytes, and the reqwest client does no decompression, so every
/// response the router reads must be identity-encoded. Explicitly `identity`,
/// not merely absent — an absent Accept-Encoding permits the server to pick
/// any coding. Loopback traffic; compression buys nothing here.
fn require_identity_encoding(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCEPT_ENCODING,
        axum::http::HeaderValue::from_static("identity"),
    );
}

async fn local_stub_response(
    state: &AppState,
    upstream_model: &str,
    request_body: &[u8],
    capture: Option<RequestCapture>,
) -> Response {
    let streaming = crate::routing::is_streaming(request_body);
    let (headers, chunks) = stub::response(upstream_model, streaming);
    local_response(state, StatusCode::OK, headers, chunks, capture).await
}

/// Ingress gate: with a token configured, only `/t/<token>/`-prefixed
/// requests are admitted, with the prefix stripped before routing. The bare
/// health endpoint stays reachable so `doctor` can tell a service that is
/// not running from one that rejects its token.
fn apply_ingress_gate(config: &Config, parts: &mut axum::http::request::Parts) -> bool {
    if parts.extensions.get::<connect::Intercepted>().is_some() {
        return true;
    }
    let Some(token) = &config.ingress_token else {
        return true;
    };
    let prefix = ingress_prefix(token);
    let path = parts.uri.path();
    if parts.method == Method::GET && path == HEALTH_PATH {
        return true;
    }
    let stripped = path.strip_prefix(&prefix).and_then(|rest| {
        if rest.is_empty() {
            Some("/".to_string())
        } else if rest.starts_with('/') {
            Some(rest.to_string())
        } else {
            None
        }
    });
    let Some(stripped) = stripped else {
        return false;
    };
    let rewritten = match parts.uri.query() {
        Some(query) => format!("{stripped}?{query}"),
        None => stripped,
    };
    let Ok(uri) = rewritten.parse::<Uri>() else {
        return false;
    };
    parts.uri = uri;
    true
}

/// Local liveness/version endpoint for the `SessionStart` hook and doctor.
fn health_response(state: &AppState) -> Response {
    let (upstream, healthy) = match &state.cliproxy_upstream {
        CliproxyUpstream::Stub => ("stub", true),
        CliproxyUpstream::External { .. } => ("external", true),
        CliproxyUpstream::ManagedUnavailable => ("unavailable", false),
        CliproxyUpstream::Managed(handle) if handle.is_ready() => ("ready", true),
        CliproxyUpstream::Managed(_) => ("not-ready", false),
    };
    let mut health = json!({
        "status": if healthy { "ok" } else { "degraded" },
        "version": env!("CARGO_PKG_VERSION"),
        "cliproxy-upstream": upstream,
        // What this process resolved at startup (null: undeclared).
        // Doctor compares it with a fresh read so a settings change the
        // running service has not picked up is visible rather than
        // silently mis-scaling.
        "declared-context-window": state.config.declared_context_window,
    });
    // Present only while on, as this process read the settings at startup,
    // so doctor can tell a service that has not picked a change up.
    if state.auto_mode.is_some() {
        health["auto-mode-classifier-settings"] = json!(crate::auto_mode::settings_digest(
            &state.config.auto_mode_classifier
        ));
    }
    let bytes = Bytes::from(health.to_string());
    build_response(StatusCode::OK, json_headers(), Body::from(bytes))
}

/// Where [`forward`] sends a request.
enum Upstream<'a> {
    /// The body and the client's credentials as they came.
    Anthropic,
    /// A body rewritten for a route, on the child's credential in place of
    /// the client's.
    Child(&'a ForwardTarget),
}

#[allow(clippy::too_many_arguments)]
async fn forward(
    state: &AppState,
    upstream: Upstream<'_>,
    method: &Method,
    uri: &Uri,
    inbound_headers: &HeaderMap,
    body: Bytes,
    policies: Option<GptPolicies>,
    mut capture: Option<RequestCapture>,
    tap: Option<SniffTap>,
) -> Response {
    let (upstream_base, child) = match upstream {
        Upstream::Anthropic => (state.config.anthropic_upstream_base.as_str(), None),
        Upstream::Child(target) => (target.base_url.as_str(), Some(target)),
    };
    let url = upstream_url(upstream_base, uri);
    let mut outgoing_headers = headers::request_headers(
        inbound_headers,
        child.is_some(),
        child.is_some(),
        child.and_then(|target| target.credential.as_ref()),
    );
    if tap.is_some() || policies.is_some() {
        require_identity_encoding(&mut outgoing_headers);
    }
    // A capture records what left the router.
    if let Some(request_capture) = &mut capture {
        request_capture.headers = redact_headers(&outgoing_headers);
    }
    let started = std::time::Instant::now();
    let request = state
        .client
        .request(method.clone(), url)
        .headers(outgoing_headers);
    let sent = match child {
        Some(target) => send_to_child(state, target, request, body).await,
        None => request.body(body).send().await.map_err(NotSent::Failed),
    };
    match sent {
        Ok(response) => upstream_response(state, response, capture, policies, tap).await,
        Err(NotSent::Refused(refusal)) => refusal_response(state, &refusal, capture).await,
        Err(NotSent::Failed(error)) => {
            // reqwest's own message names only the URL; whether the
            // connection was refused, reset or timed out is in its sources.
            tracing::warn!(
                error = format!("{:#}", anyhow::Error::from(error)),
                elapsed_ms = started.elapsed().as_millis(),
                "upstream request failed"
            );
            local_error_response(
                state,
                StatusCode::BAD_GATEWAY,
                "api_error",
                "upstream request failed",
                capture,
            )
            .await
        }
    }
}

async fn upstream_response(
    state: &AppState,
    response: reqwest::Response,
    capture: Option<RequestCapture>,
    mut policies: Option<GptPolicies>,
    tap: Option<SniffTap>,
) -> Response {
    let status = response.status();
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(';').next().is_some_and(|media_type| {
                media_type.trim().eq_ignore_ascii_case("text/event-stream")
            })
        });
    if status == StatusCode::BAD_REQUEST
        && !is_sse
        && let Some(policies) = policies
            .as_ref()
            .filter(|policies| policies.overflow.is_some() || policies.output_cap_hint.is_some())
    {
        return translated_error_response(state, status, response, policies, capture).await;
    }
    // Only a 200 carries a reply to judge (or upstream verdicts to strip).
    let auto_mode = policies
        .as_mut()
        .and_then(|policies| policies.auto_mode.take())
        .filter(|_| status == StatusCode::OK);
    if let Some(mode) = &auto_mode
        && !is_sse
    {
        return auto_mode_json_response(state, status, response, mode, capture).await;
    }
    let transform_usage = policies.is_some() && is_sse;
    let response_headers = headers::response_headers(response.headers(), transform_usage);
    let stream = response.bytes_stream();
    let stream: futures_util::stream::BoxStream<'static, Result<Bytes, reqwest::Error>> =
        if let Some(tap) = tap.filter(|_| status == StatusCode::OK && is_sse) {
            // Passive tee: parse each chunk and commit any completed
            // WebSearch observations BEFORE yielding it, so the client can
            // never issue the follow-up sub-call ahead of the pending entry.
            // Bytes are forwarded unchanged whether or not parsing succeeds.
            let mut sniffer = websearch::ToolUseSniffer::new();
            Box::pin(async_stream::stream! {
                let mut inner = Box::pin(stream);
                while let Some(item) = inner.next().await {
                    if let Ok(bytes) = &item {
                        for search in sniffer.push(bytes) {
                            tap.pending.insert(
                                websearch::PendingKey::for_sniffed(tap.session_id.clone(), &search),
                                tap.origin.clone(),
                            );
                        }
                    }
                    yield item;
                }
            })
        } else {
            Box::pin(stream)
        };

    let join_text = policies.as_ref().is_some_and(|policies| policies.join_text);
    let stream = if join_text && is_sse && status == StatusCode::OK {
        crate::text_blocks::stage(stream)
    } else {
        stream
    };

    let stream: futures_util::stream::BoxStream<'static, Result<Bytes, reqwest::Error>> =
        if let Some(policies) = policies.filter(|_| transform_usage) {
            Box::pin(async_stream::stream! {
            let mut stream = stream;
            let mut transformer = SseUsageTransformer::new(policies);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => {
                        for transformed in transformer.push(&bytes) {
                            yield Ok::<Bytes, reqwest::Error>(transformed);
                        }
                    }
                    Err(error) => {
                        if let Some(buffered) = transformer.finish() {
                            yield Ok(buffered);
                        }
                        yield Err(error);
                        return;
                    }
                }
            }
            if let Some(buffered) = transformer.finish() {
                yield Ok(buffered);
            }
            })
        } else {
            stream
        };
    // After the usage rewrite, before capture: the capture records what the
    // client received, verdicts included.
    let stream = match auto_mode {
        Some(mode) => crate::auto_mode::sse_stage(mode, stream),
        None => stream,
    };
    let body = streaming_response_body(state, status, &response_headers, capture, stream);
    build_response(status, response_headers, body)
}

/// Upper bound on a buffered error body. The captured errors it rewrites are
/// ~160 bytes; anything past this bound is not one of them and streams
/// through untouched.
const ERROR_BUFFER_LIMIT: usize = 64 * 1024;

/// A non-streaming 400 on a route with an error translation armed: buffer
/// the (small) body, rewrite it when it is the backend's context-overflow
/// error (see [`crate::overflow`]) or append the hint to an output-cap
/// refusal (see [`crate::output_cap`]), and pass everything else through
/// unchanged.
async fn translated_error_response(
    state: &AppState,
    status: StatusCode,
    response: reqwest::Response,
    policies: &GptPolicies,
    capture: Option<RequestCapture>,
) -> Response {
    let upstream_headers = response.headers().clone();
    let body = match buffer_bounded(response, ERROR_BUFFER_LIMIT).await {
        Ok(body) => body,
        Err(unbuffered) => {
            return pass_through(
                state,
                status,
                &upstream_headers,
                capture,
                unbuffered.into_stream(),
            );
        }
    };
    let rewritten = if let Some(translated) = policies
        .overflow
        .as_ref()
        .and_then(|overflow| overflow.rewrite_body(&body))
    {
        tracing::info!("translated a context-overflow error to the canonical Anthropic form");
        Some(translated)
    } else if let Some(hinted) = policies
        .output_cap_hint
        .as_ref()
        .and_then(|hint| crate::output_cap::with_hint(&body, hint))
    {
        tracing::info!("the host refused the output cap; added the max-output-tokens hint");
        Some(hinted)
    } else {
        None
    };
    buffered_reply(state, status, &upstream_headers, body, rewritten, capture).await
}

/// Upper bound on a buffered non-streaming reply the auto-mode classifier
/// judges. A larger reply it judges is answered with a retryable error; one
/// it only strips passes through, cut short should it carry an upstream
/// `safeguard_results`.
const AUTO_MODE_BUFFER_LIMIT: usize = 16 * 1024 * 1024;

/// A non-streaming 200 with the auto-mode classifier on: buffered, judged
/// (or stripped), and sent with the verdicts at the top level.
async fn auto_mode_json_response(
    state: &AppState,
    status: StatusCode,
    response: reqwest::Response,
    mode: &crate::auto_mode::ReplyMode,
    capture: Option<RequestCapture>,
) -> Response {
    let upstream_headers = response.headers().clone();
    let body = match buffer_bounded(response, AUTO_MODE_BUFFER_LIMIT).await {
        Ok(body) => body,
        // Raw bytes would reach the client unjudged: a retryable error
        // instead.
        Err(unbuffered) if matches!(mode, crate::auto_mode::ReplyMode::Judge(_)) => {
            if let Unbuffered::Failed(_, error) = &unbuffered {
                tracing::debug!(%error, "upstream reply cut off while buffered");
            }
            tracing::warn!(
                "auto-mode classifier: a non-streaming reply could not be buffered whole; \
                 answering a retryable error"
            );
            return local_error_response(
                state,
                StatusCode::BAD_GATEWAY,
                "api_error",
                "model-router: the auto-mode classifier could not read this reply; retry the \
                 request",
                capture,
            )
            .await;
        }
        Err(unbuffered) => {
            let stream = crate::auto_mode::guard_raw(unbuffered.into_stream());
            return pass_through(state, status, &upstream_headers, capture, stream);
        }
    };
    let rewritten = crate::auto_mode::json_reply(mode, &body)
        .await
        .map(Bytes::from);
    buffered_reply(state, status, &upstream_headers, body, rewritten, capture).await
}

/// Sends a buffered reply: `rewritten` when there is one, with headers that
/// drop the upstream's now-stale `Content-Length` (the axum layer restates
/// it), else the body as it came with the upstream's headers.
async fn buffered_reply(
    state: &AppState,
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: Vec<u8>,
    rewritten: Option<Bytes>,
    capture: Option<RequestCapture>,
) -> Response {
    let changed = rewritten.is_some();
    let body = rewritten.unwrap_or_else(|| Bytes::from(body));
    let response_headers = headers::response_headers(upstream_headers, changed);
    local_response(state, status, response_headers, vec![body], capture).await
}

/// A body [`buffer_bounded`] could not read whole, with the chunks it read.
enum Unbuffered {
    /// It outgrew the limit; the rest of it follows on the stream.
    TooLarge(
        Vec<Bytes>,
        BoxStream<'static, Result<Bytes, reqwest::Error>>,
    ),
    /// The read failed.
    Failed(Vec<Bytes>, reqwest::Error),
}

impl Unbuffered {
    /// The body as pass-through streaming would have sent it: the prefix,
    /// then the rest or the failure.
    fn into_stream(self) -> BoxStream<'static, Result<Bytes, reqwest::Error>> {
        match self {
            Self::TooLarge(read, rest) => futures_util::stream::iter(read.into_iter().map(Ok))
                .chain(rest)
                .boxed(),
            Self::Failed(read, error) => {
                futures_util::stream::iter(read.into_iter().map(Ok).chain([Err(error)])).boxed()
            }
        }
    }
}

/// Reads a whole response body of at most `limit` bytes.
async fn buffer_bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Unbuffered> {
    let mut stream = response.bytes_stream().boxed();
    let mut read: Vec<Bytes> = Vec::new();
    let mut total = 0usize;
    loop {
        match stream.next().await {
            Some(Ok(bytes)) => {
                total = total.saturating_add(bytes.len());
                read.push(bytes);
                if total > limit {
                    return Err(Unbuffered::TooLarge(read, stream));
                }
            }
            Some(Err(error)) => return Err(Unbuffered::Failed(read, error)),
            None => return Ok(read.concat()),
        }
    }
}

/// Streams a body that could not be buffered, under the upstream's headers.
fn pass_through(
    state: &AppState,
    status: StatusCode,
    upstream_headers: &HeaderMap,
    capture: Option<RequestCapture>,
    stream: BoxStream<'static, Result<Bytes, reqwest::Error>>,
) -> Response {
    let response_headers = headers::response_headers(upstream_headers, false);
    let body = streaming_response_body(state, status, &response_headers, capture, stream);
    build_response(status, response_headers, body)
}

fn streaming_response_body<S>(
    state: &AppState,
    status: StatusCode,
    response_headers: &HeaderMap,
    capture: Option<RequestCapture>,
    stream: S,
) -> Body
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    if let (Some(sink), Some(request_capture)) = (state.capture.clone(), capture) {
        let mut capture = StreamingCapture::new(
            sink,
            request_capture,
            status.as_u16(),
            response_headers.clone(),
        );
        let capture_stream = async_stream::stream! {
            let mut stream = Box::pin(stream);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => {
                        capture.push(&bytes);
                        yield Ok::<Bytes, reqwest::Error>(bytes);
                    }
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                }
            }
            if let Err(error) = capture.finish().await {
                tracing::error!(%error, "failed to append capture record");
            }
        };
        Body::from_stream(capture_stream)
    } else {
        Body::from_stream(stream)
    }
}

async fn local_error_response(
    state: &AppState,
    status: StatusCode,
    error_type: &str,
    message: &str,
    capture: Option<RequestCapture>,
) -> Response {
    let bytes = Bytes::from(
        json!({"type":"error","error":{"type":error_type,"message":message}}).to_string(),
    );
    local_response(state, status, json_headers(), vec![bytes], capture).await
}

/// The answer to a routed request that continues one of Claude Code's
/// message threads (the `message-threads` beta). A continuation carries only
/// the messages after a reply the Anthropic server stored, and leaves out the
/// tools; a routed backend stores nothing, so forwarding it would silently
/// drop the conversation. Claude Code reads this error code as "threads are
/// unsupported here": it resends the turn in full and sends that agent's
/// later requests to this model without a thread. A refused
/// `continue_no_save` (side queries such as prompt suggestions) instead stops
/// those no-save continuations for the whole session, Claude models included;
/// they then send the full history, as before threads. The message must not
/// name the beta header: Claude Code reads a 400 that does as "the beta is
/// rejected" and stops threading every model.
async fn thread_refusal(state: &AppState, capture: Option<RequestCapture>) -> Response {
    let bytes = Bytes::from(
        json!({"type": "error", "error": {
            "type": "invalid_request_error",
            "message": "model-router: message threads aren't supported for routed models; \
                        resend the full conversation without `thread`",
            "details": {"error_code": "thread_unsupported_request"},
        }})
        .to_string(),
    );
    local_response(
        state,
        StatusCode::BAD_REQUEST,
        json_headers(),
        vec![bytes],
        capture,
    )
    .await
}

async fn local_response(
    state: &AppState,
    status: StatusCode,
    response_headers: HeaderMap,
    chunks: Vec<Bytes>,
    capture: Option<RequestCapture>,
) -> Response {
    if let (Some(sink), Some(request_capture)) = (&state.capture, capture) {
        let mut body = sink.response_body_capture();
        for chunk in &chunks {
            body.push(chunk);
        }
        if let Err(error) = sink
            .append_captured(request_capture, status.as_u16(), &response_headers, body)
            .await
        {
            tracing::error!(%error, "failed to append capture record");
        }
    }
    let stream = futures_util::stream::iter(chunks.into_iter().map(Ok::<Bytes, Infallible>));
    build_response(status, response_headers, Body::from_stream(stream))
}

fn build_response(status: StatusCode, headers: HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn upstream_url(base: &str, uri: &Uri) -> String {
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| uri.path(), axum::http::uri::PathAndQuery::as_str);
    format!("{}{path_and_query}", base.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CaptureConfig, ModelRoute, UpstreamConfig, UpstreamMode};

    #[test]
    fn an_unserved_gpt_model_is_named_with_why() {
        let reason = |source: &str, model: &str| {
            let config = crate::config::parse_and_prepare(source);
            let body = format!(r#"{{"model":"{model}"}}"#);
            unserved_reason(&config, &decide(&config, body.as_bytes()))
        };
        // Served, a Claude model, and a non-GPT built-in are not this
        // function's business.
        assert_eq!(reason("", "gpt-6.3-astra"), None);
        assert_eq!(reason("", "claude-opus-5-5"), None);
        assert_eq!(reason("", "grok-4.7"), None);
        // A twin of a retired model that never shipped one.
        let never = reason("", "gpt-5.6-sol-fast").unwrap();
        assert!(never.contains("model-router doctor"), "{never}");
        let legacy = "[[models]]\nrouting-id = \"gpt-6.2-sol\"\nupstream-model = \"gpt-6.2-sol\"\ndisplay-name = \"GPT-6.2 Sol\"\n";
        let missing = reason(legacy, "gpt-6.3-astra").unwrap();
        assert!(missing.contains("[[model-overrides]]"), "{missing}");
        assert_eq!(reason(legacy, "gpt-6.2-sol"), None);
        // With overrides beside the block, a plain rename would leave two
        // entries for one routing-id, which the config refuses to load: the
        // answer says to merge, and to check before restarting.
        let mixed = format!(
            "{legacy}[[model-overrides]]\nrouting-id = \"gpt-6.2-sol\"\ndisplay-name = \"Sol\"\n"
        );
        let missing = reason(&mixed, "gpt-6.3-astra").unwrap();
        assert!(missing.contains("one entry per routing-id"), "{missing}");
        assert!(missing.contains("`model-router doctor`, then"), "{missing}");
    }
    use tower::ServiceExt;

    async fn held_stream(State(started): State<Arc<tokio::sync::Notify>>) -> Body {
        started.notify_one();
        Body::from_stream(futures_util::stream::pending::<Result<Bytes, Infallible>>())
    }

    #[tokio::test]
    async fn managed_mode_without_supervisor_serves_degraded() {
        // Managed mode with no supervisor handle must still build the app
        // (Claude traffic keeps flowing); health reports the degraded state.
        let app = app(Config::default()).await.unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/__model-router/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(health["status"], "degraded");
        assert_eq!(health["cliproxy-upstream"], "unavailable");
        // Present even when undeclared, so doctor can tell an undeclared
        // service from one too old to report it.
        assert_eq!(
            health.get("declared-context-window"),
            Some(&serde_json::Value::Null)
        );
    }

    #[tokio::test]
    async fn shutdown_drain_drops_a_held_connection_at_the_bound() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let app = Router::new()
            .route("/held", axum::routing::get(held_stream))
            .with_state(started.clone());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_app(
            listener,
            app,
            Arc::new(SearchStreams::new()),
            async move {
                let _ = shutdown_rx.await;
            },
            std::time::Duration::from_millis(50),
        ));
        let request = tokio::spawn(reqwest::get(format!("http://{address}/held")));
        started.notified().await;
        let response = request.await.unwrap().unwrap();

        shutdown_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_millis(500), server)
            .await
            .expect("held connection blocked serve past the drain bound")
            .unwrap()
            .unwrap();
        drop(response);
    }

    #[tokio::test]
    async fn capture_truncates_at_limit_without_truncating_client_stream() {
        const CAPTURE_LIMIT: usize = 64;
        let directory = tempfile::tempdir().unwrap();
        let capture_file = directory.path().join("capture.jsonl");
        let config = Config {
            upstreams: std::collections::BTreeMap::from([(
                "cliproxy".to_string(),
                UpstreamConfig {
                    mode: UpstreamMode::Stub,
                    ..UpstreamConfig::default()
                },
            )]),
            models: vec![ModelRoute {
                routing_id: "claude-gpt-test".to_string(),
                upstream: "cliproxy".to_string(),
                upstream_model: "gpt-test".to_string(),
                display_name: "GPT Test".to_string(),
                ..Default::default()
            }],
            capture: CaptureConfig {
                enabled: true,
                file: capture_file.clone(),
                max_response_body_bytes: CAPTURE_LIMIT,
            },
            ..Config::default()
        };
        let app = app(config).await.unwrap();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"model":"claude-gpt-test","stream":true,"messages":[]}"#,
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let client_body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(client_body.len() > CAPTURE_LIMIT);
        assert!(String::from_utf8_lossy(&client_body).contains("event: message_stop"));

        let jsonl = tokio::fs::read_to_string(capture_file).await.unwrap();
        let record: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(record["response_body_truncated"], true);
        assert_eq!(record["response_body_captured_bytes"], CAPTURE_LIMIT);
        assert_eq!(record["response_body_received_bytes"], client_body.len());
        assert_eq!(
            record["response_body"].as_str().unwrap().len(),
            CAPTURE_LIMIT
        );
    }

    type Seen = Arc<std::sync::Mutex<Vec<(HeaderMap, serde_json::Value)>>>;

    /// Sends a turn of each of `models` (each asking for the Ultrafast tier
    /// itself, header and body) through a router on `config` to a fake
    /// managed child: each turn's status and body, and what the child saw.
    async fn ultrafast_turns(
        config: Config,
        models: &[&str],
    ) -> (
        Vec<(StatusCode, String)>,
        Vec<(HeaderMap, serde_json::Value)>,
    ) {
        use crate::service_tier::ULTRAFAST_RELAY_HEADER;
        let seen: Seen = Arc::default();
        let child = {
            let seen = seen.clone();
            let app = Router::new().fallback(any(move |request: Request| {
                let seen = seen.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(body, usize::MAX).await.unwrap();
                    seen.lock()
                        .unwrap()
                        .push((parts.headers, serde_json::from_slice(&body).unwrap()));
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"id":"m","type":"message","role":"assistant","model":"m",
                            "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn",
                            "usage":{"input_tokens":1,"output_tokens":1}}"#,
                    )
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("http://{address}")
        };
        let handle = crate::supervisor::ManagedHandle::ready_for_tests(child);
        let (app, _) = build(config, Some(handle)).await.unwrap();
        let mut answers = Vec::new();
        for model in models {
            let body = serde_json::json!({
                "model": model, "max_tokens": 16, "service_tier": "ultrafast",
                "messages": [{"role": "user", "content": "hello"}],
            });
            let request = Request::post("/v1/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .header(ULTRAFAST_RELAY_HEADER, "ultrafast")
                .header(crate::cyber_access::RELAY_HEADER, "daybreak_red")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            answers.push((status, String::from_utf8_lossy(&body).into_owned()));
        }
        let seen = seen.lock().unwrap().clone();
        (answers, seen)
    }

    fn relayed(seen: &[(HeaderMap, serde_json::Value)]) -> Vec<(Option<&str>, Option<&str>)> {
        use crate::service_tier::ULTRAFAST_RELAY_HEADER;
        seen.iter()
            .map(|(headers, body)| {
                (
                    headers
                        .get(ULTRAFAST_RELAY_HEADER)
                        .map(|value| value.to_str().unwrap()),
                    body.get("service_tier").and_then(|tier| tier.as_str()),
                )
            })
            .collect()
    }

    /// An `-ultrafast` twin's turn reaches the managed child with the relay
    /// header and no tier in the body; no other route's does, whatever the
    /// client sent. With no catalog to ask, every twin turn goes out.
    #[tokio::test]
    async fn only_an_ultrafast_twin_turn_carries_the_relay() {
        let models = [
            "gpt-6.2-sol-ultrafast",
            "gpt-6.2-astra-ultrafast",
            "gpt-6.2-sol",
            "gpt-6.2-sol-fast",
        ];
        let (answers, seen) = ultrafast_turns(Config::default(), &models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            relayed(&seen),
            [
                (Some("ultrafast"), None),
                (Some("ultrafast"), None),
                (None, None),
                (None, Some("priority")),
            ]
        );
        assert_eq!(seen[0].1["model"], "gpt-6.2-sol");
        assert_eq!(seen[1].1["model"], "gpt-6.2-astra");
    }

    fn cyber_relayed(seen: &[(HeaderMap, serde_json::Value)]) -> Vec<Option<&str>> {
        seen.iter()
            .map(|(headers, _)| {
                let mut values = headers.get_all(crate::cyber_access::RELAY_HEADER).iter();
                let value = values.next().map(|value| value.to_str().unwrap());
                assert!(values.next().is_none(), "one relay at most");
                value
            })
            .collect()
    }

    /// A route that names a cyber access program sends its turns, and its
    /// twins', to the managed child with the relay; no other route's turn
    /// carries one, whatever the client sent.
    #[tokio::test]
    async fn a_route_with_cyber_access_carries_its_relay() {
        let config = crate::config::parse_and_prepare(
            "[[model-overrides]]\nrouting-id = \"gpt-6-luna\"\ncyber-access = \"daybreak_blue\"\n\
             [[model-overrides]]\nrouting-id = \"gpt-6.2-sol\"\ncyber-access = \"standard\"\n",
        );
        let models = [
            "gpt-6-luna",
            "gpt-6-luna-fast",
            "gpt-6.2-sol",
            "gpt-6.2-sol-ultrafast",
            "gpt-6-sol",
        ];
        let (answers, seen) = ultrafast_turns(config, &models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            cyber_relayed(&seen),
            [
                Some("daybreak_blue"),
                Some("daybreak_blue"),
                Some("standard"),
                Some("standard"),
                None,
            ]
        );
        // The program rides beside the tiers, not in their place.
        assert_eq!(
            relayed(&seen),
            [
                (None, None),
                (None, Some("priority")),
                (None, None),
                (Some("ultrafast"), None),
                (None, None),
            ]
        );
    }

    /// With `[gpt] daybreak` on, a turn selects the Daybreak program the
    /// Codex plan lists for its model, a route's own program first; a
    /// model the plan lists none for, and every turn while the plan cannot
    /// be read, goes out without one. Off, every turn selects `standard`,
    /// read or not.
    #[tokio::test]
    async fn a_daybreak_turn_goes_by_the_plan() {
        use crate::cyber_access::CyberAccess::{DaybreakBlue, DaybreakRed, Standard};
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::state::Dirs::under(root.path());
        std::fs::create_dir_all(dirs.auth_dir()).unwrap();
        std::fs::write(
            dirs.auth_dir().join("codex-a.json"),
            r#"{"type": "codex", "access_token": "t", "account_id": "acct"}"#,
        )
        .unwrap();
        let with_catalog = |source: &str| {
            let mut config = crate::config::parse_and_prepare(source);
            // Nothing listens there: a read fails at once.
            let catalog = crate::codex_catalog::Catalog::with_url(
                dirs.auth_dir(),
                &dirs,
                "http://127.0.0.1:9/backend-api/codex/models",
            )
            .unwrap();
            config.codex_catalog = Some(Arc::new(catalog));
            config
        };
        let on = "[gpt]\ndaybreak = true\n\
                  [[model-overrides]]\nrouting-id = \"gpt-6.1-sol\"\n\
                  cyber-access = \"standard\"\n";
        let models = [
            "gpt-6-sol",
            "gpt-6-luna-fast",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
        ];

        let (answers, seen) = ultrafast_turns(with_catalog(on), &models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            cyber_relayed(&seen),
            [None, None, None, Some("standard"), None],
            "unread"
        );

        crate::codex_catalog::record_cyber(
            &dirs,
            &dirs.auth_dir(),
            &[
                ("gpt-6-sol", &[Standard, DaybreakBlue]),
                ("gpt-6-luna", &[Standard, DaybreakBlue]),
                ("gpt-6.2-sol", &[Standard, DaybreakRed]),
                ("gpt-6.1-sol", &[Standard, DaybreakBlue]),
                ("gpt-6.1-terra", &[Standard]),
            ],
        );
        let (answers, seen) = ultrafast_turns(with_catalog(on), &models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            cyber_relayed(&seen),
            [
                Some("daybreak_blue"),
                Some("daybreak_blue"),
                Some("daybreak_red"),
                Some("standard"),
                None,
            ]
        );

        // Off: standard on every route, whatever the plan lists, and with
        // no plan at all (an API key).
        let off = "[gpt]\ndaybreak = false\n";
        let (_, seen) = ultrafast_turns(with_catalog(off), &models).await;
        assert_eq!(cyber_relayed(&seen), [Some("standard"); 5]);
        std::fs::remove_file(crate::codex_catalog::cache_file(&dirs)).unwrap();
        let (_, seen) = ultrafast_turns(with_catalog(off), &models).await;
        assert_eq!(cyber_relayed(&seen), [Some("standard"); 5], "unread");
        let api_key = format!("{off}auth = \"api-key\"\n");
        let (_, seen) = ultrafast_turns(crate::config::parse_and_prepare(&api_key), &models).await;
        assert_eq!(cyber_relayed(&seen), [Some("standard"); 5], "no plan");
        crate::codex_catalog::record_cyber(
            &dirs,
            &dirs.auth_dir(),
            &[("gpt-6-sol", &[Standard, DaybreakBlue])],
        );

        // Unset: the plan's programs select nothing.
        let (_, seen) = ultrafast_turns(with_catalog(""), &models).await;
        assert_eq!(cyber_relayed(&seen), [None; 5]);
    }

    /// An API key's Daybreak turns go by its own catalog, and its Ultrafast
    /// twins go out whatever that lists.
    #[tokio::test]
    async fn an_api_key_s_daybreak_turn_goes_by_its_own_catalog() {
        use crate::cyber_access::CyberAccess::{DaybreakBlue, Standard};
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::state::Dirs::under(root.path());
        std::fs::create_dir_all(&dirs.state_dir).unwrap();
        let with_key = || {
            let mut config =
                crate::config::parse_and_prepare("[gpt]\nauth = \"api-key\"\ndaybreak = true\n");
            config.gpt.api_key = Some("sk-test".to_owned());
            let catalog = crate::codex_catalog::Catalog::with_url(
                crate::codex_catalog::Source::of(&config, &dirs).unwrap(),
                &dirs,
                "http://127.0.0.1:9/backend-api/codex/models",
            )
            .unwrap();
            config.codex_catalog = Some(Arc::new(catalog));
            config
        };
        let key_models = ["gpt-6-sol", "gpt-6.2-sol-ultrafast", "gpt-6.1-terra"];
        let (answers, seen) = ultrafast_turns(with_key(), &key_models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(cyber_relayed(&seen), [None; 3], "the key's is unread");
        crate::codex_catalog::record_cyber_for_key(
            &dirs,
            &with_key(),
            &[
                ("gpt-6-sol", &[Standard, DaybreakBlue]),
                ("gpt-6.2-sol", &[Standard, DaybreakBlue]),
            ],
        );
        let (answers, seen) = ultrafast_turns(with_key(), &key_models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            cyber_relayed(&seen),
            [Some("daybreak_blue"), Some("daybreak_blue"), None]
        );
        assert_eq!(
            relayed(&seen)[1],
            (Some("ultrafast"), None),
            "the twin's turn is not held to the catalog's tiers"
        );
    }

    /// A subscription's twin turns go by the Codex plan: refused where it
    /// does not list the tier, at priority while it is unread.
    #[tokio::test]
    async fn a_subscription_twin_turn_goes_by_the_plan() {
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::state::Dirs::under(root.path());
        std::fs::create_dir_all(dirs.auth_dir()).unwrap();
        std::fs::write(
            dirs.auth_dir().join("codex-a.json"),
            r#"{"type": "codex", "access_token": "t", "account_id": "acct"}"#,
        )
        .unwrap();
        let with_catalog = || {
            let mut config = Config::default();
            // Nothing listens there: a read fails at once.
            let catalog = crate::codex_catalog::Catalog::with_url(
                dirs.auth_dir(),
                &dirs,
                "http://127.0.0.1:9/backend-api/codex/models",
            )
            .unwrap();
            config.codex_catalog = Some(Arc::new(catalog));
            config
        };
        let models = ["gpt-6.2-sol-ultrafast", "gpt-6.2-astra-ultrafast"];

        let (answers, seen) = ultrafast_turns(with_catalog(), &models).await;
        assert!(answers.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            relayed(&seen),
            [(None, Some("priority")), (None, Some("priority"))],
            "unread"
        );

        crate::codex_catalog::record(&dirs, &dirs.auth_dir(), &["gpt-6.2-astra"]);
        let (answers, seen) = ultrafast_turns(with_catalog(), &models).await;
        assert_eq!(answers[0].0, StatusCode::BAD_REQUEST);
        assert!(
            answers[0].1.contains(
                "doesn't have OpenAI's Ultrafast tier for gpt-6.2-sol (Pro $200, Pro $500 and some \
                 Enterprise and Edu plans do). gpt-6.2-sol-fast runs"
            ),
            "{}",
            answers[0].1
        );
        assert_eq!(answers[1].0, StatusCode::OK);
        assert_eq!(relayed(&seen), [(Some("ultrafast"), None)]);
    }

    /// On a provider model's turn through the managed child, a host's
    /// refusal of the output cap ends with where to set `max-output-tokens`
    /// on that model, named by its routing ID; a GPT turn's same 400 passes
    /// through unchanged.
    #[tokio::test]
    async fn an_output_cap_refusal_names_the_provider_model() {
        const REFUSAL: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Invalid max_tokens value, the valid range of max_tokens is [1, 4096]"}}"#;
        let child = {
            let app = Router::new().fallback(any(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/json")],
                    REFUSAL,
                )
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("http://{address}")
        };
        let config: Config = toml::from_str(
            r#"
                [[openai-providers]]
                name = "deepseek"
                base-url = "https://api.deepseek.com/v1"
                [[openai-providers.models]]
                name = "deepseek-chat"
                routing-id = "deepseek-v4"
                display-name = "DeepSeek V4"
            "#,
        )
        .unwrap();
        let handle = crate::supervisor::ManagedHandle::ready_for_tests(child);
        let (app, _) = build(config, Some(handle)).await.unwrap();
        let mut messages = Vec::new();
        for model in ["deepseek-v4", "gpt-6.2-sol"] {
            let body = serde_json::json!({
                "model": model, "max_tokens": 32000, "stream": true,
                "messages": [{"role": "user", "content": "hello"}],
            });
            let request = Request::post("/v1/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{model}");
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap();
            messages.push(envelope["error"]["message"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            messages,
            [
                format!(
                    "Invalid max_tokens value, the valid range of max_tokens is [1, 4096] ({})",
                    crate::output_cap::hint("deepseek-v4")
                ),
                "Invalid max_tokens value, the valid range of max_tokens is [1, 4096]".to_owned(),
            ]
        );
    }
}
