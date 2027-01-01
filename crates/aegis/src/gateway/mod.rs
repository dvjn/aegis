use crate::{
    api_keys::{
        API_KEY_HEADER, AuthenticatedKey, AuthenticationError, KeyStore, presented_credential,
    },
    config::{GuardrailsConfig, ProviderConfig},
    domain::{DomainError, MachineClient, OAuthService, is_access_token},
    origin::OriginPolicy,
    policies::{
        Decision, Pipeline, PolicyError, PolicyFailure, RequestContext, restore::StreamRestorer,
    },
    pricing::cost,
    providers::{Provider, extract_completion, requested_model},
    request_id::RequestId,
    settings::{SettingsStore, StoredProvider},
    telemetry::{CompletionRecord, RequestClient, SqliteSink, StartRecord, timestamp},
};

mod client_session;
#[cfg(test)]
mod client_session_tests;
#[cfg(test)]
mod cloud_tests;
mod http;
mod registry;
mod route;

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
pub use http::router;
use registry::Snapshot;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
const BLOCKING_POLICY_BYTES: usize = 256 * 1024;
const BYPASSED_METHODS: [Method; 3] = [Method::GET, Method::HEAD, Method::OPTIONS];
const POLICY_HEADER: HeaderName = HeaderName::from_static("x-aegis-policy");

// `ring` is deprecated for lacking post-quantum key exchange, not unsafe.
#[allow(deprecated)]
pub(crate) fn webpki_roots_tls_config() -> anyhow::Result<rustls::ClientConfig> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();

    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(config)
}

#[derive(Clone)]
pub struct Gateway {
    client: reqwest::Client,
    sink: SqliteSink,
    keys: KeyStore,
    machines: Option<Machines>,
    registry: registry::Registry,
    placeholder_key: [u8; 32],
    max_capture_bytes: usize,
}

/// Authenticates paired machines, whose tokens are bound to the server's origin.
#[derive(Clone)]
struct Machines {
    oauth: OAuthService,
    origin: OriginPolicy,
}

enum Caller {
    Key(AuthenticatedKey),
    Machine {
        client: MachineClient,
        launch_id: Option<String>,
    },
}

impl Caller {
    fn user_id(&self) -> &str {
        match self {
            Self::Key(key) => &key.user_id,
            Self::Machine { client, .. } => &client.user_id,
        }
    }

    fn client(&self) -> RequestClient<'_> {
        match self {
            Self::Key(key) => RequestClient::ApiKey {
                id: &key.id,
                version_id: &key.version_id,
            },
            Self::Machine { client, launch_id } => RequestClient::Machine {
                id: &client.id,
                launch_id: launch_id.as_deref(),
            },
        }
    }
}

/// Removes the launch header, which never reaches the upstream, and returns a usable value.
fn take_launch_id(headers: &mut HeaderMap) -> Option<String> {
    let value = headers.remove(aegis_wire::LAUNCH_ID_HEADER)?;
    value
        .to_str()
        .ok()
        .filter(|value| aegis_wire::is_launch_id(value))
        .map(str::to_owned)
}

impl Gateway {
    pub fn new(
        sink: SqliteSink,
        keys: KeyStore,
        guardrails: GuardrailsConfig,
        placeholder_key: [u8; 32],
        providers: Vec<ProviderConfig>,
        max_capture_bytes: usize,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .tls_backend_preconfigured(webpki_roots_tls_config()?)
            .build()?;
        let snapshot = Snapshot::new(
            providers
                .into_iter()
                .map(|config| StoredProvider {
                    owner: None,
                    config,
                })
                .collect(),
            guardrails,
            HashMap::new(),
        )?;
        Ok(Self {
            client,
            sink,
            keys,
            machines: None,
            registry: Arc::new(RwLock::new(Arc::new(snapshot))),
            placeholder_key,
            max_capture_bytes,
        })
    }

    /// Also accepts the access token of a paired machine where an API key goes.
    pub fn with_machines(mut self, oauth: OAuthService, origin: OriginPolicy) -> Self {
        self.machines = Some(Machines { oauth, origin });
        self
    }

    async fn authenticate(
        &self,
        headers: &mut HeaderMap,
        provider_id: &str,
    ) -> Result<Caller, AuthenticationError> {
        let launch_id = take_launch_id(headers);
        let token = headers
            .get(&API_KEY_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(presented_credential)
            .filter(|value| is_access_token(value))
            .map(str::to_owned);
        let (Some(token), Some(machines)) = (token, &self.machines) else {
            return self
                .keys
                .authenticate(headers, provider_id)
                .await
                .map(Caller::Key);
        };
        headers.remove(&API_KEY_HEADER);
        let issuer = machines
            .origin
            .effective_origin(headers)
            .map_err(|()| AuthenticationError::InvalidToken)?;
        match machines
            .oauth
            .authenticate_machine(&token, &issuer, provider_id)
            .await
        {
            Ok(client) => Ok(Caller::Machine { client, launch_id }),
            Err(DomainError::Forbidden) => Err(AuthenticationError::ProviderNotAllowed(
                provider_id.to_owned(),
            )),
            Err(DomainError::Internal(error)) => Err(AuthenticationError::Backend(error)),
            Err(DomainError::TemporarilyUnavailable) => Err(AuthenticationError::Backend(
                sea_orm::DbErr::Custom("database busy".into()),
            )),
            Err(_) => Err(AuthenticationError::InvalidToken),
        }
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        self.registry
            .read()
            .expect("provider registry poisoned")
            .clone()
    }

    /// Reloads providers and guardrails from the database. Requests already in
    /// flight keep the snapshot they started with. A stored row that no longer
    /// parses is an error and leaves the current snapshot in place.
    pub async fn reload(&self, store: &SettingsStore) -> anyhow::Result<()> {
        let snapshot = Arc::new(Snapshot::load(store).await?);
        *self.registry.write().expect("provider registry poisoned") = snapshot;
        Ok(())
    }

    /// Reloads on an interval so changes made by another process, such as
    /// `aegis provider add`, apply without a restart.
    pub fn spawn_refresh(
        &self,
        store: SettingsStore,
        every: Duration,
        cancellation: tokio_util::sync::CancellationToken,
    ) {
        let gateway = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    () = cancellation.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                if let Err(error) = gateway.reload(&store).await {
                    tracing::warn!(%error, "failed to refresh providers and guardrails");
                }
            }
        });
    }

    /// The provider IDs a user can grant: their own and the instance's.
    pub fn provider_ids(&self, user: &str) -> Vec<String> {
        self.snapshot()
            .visible(user)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// The type of each of `ids` that the user can reach, by ID.
    pub fn provider_types(&self, user: &str, ids: &[String]) -> BTreeMap<String, String> {
        let snapshot = self.snapshot();
        ids.iter()
            .filter_map(|id| Some((id.clone(), snapshot.type_name(user, id)?.to_owned())))
            .collect()
    }

    /// The region of each of `ids` that is a provider of `provider_type` the
    /// user can reach, if its endpoint names one: a Bedrock provider's AWS
    /// region or a Vertex provider's location.
    pub fn provider_regions(
        &self,
        user: &str,
        ids: &[String],
        provider_type: &str,
    ) -> BTreeMap<String, String> {
        let snapshot = self.snapshot();
        ids.iter()
            .filter(|id| snapshot.type_name(user, id) == Some(provider_type))
            .filter_map(|id| Some((id.clone(), snapshot.region(user, id)?.to_owned())))
            .collect()
    }

    pub async fn forward(&self, provider_id: &str, request: Request) -> Response {
        let snapshot = self.snapshot();
        if !snapshot.exists(provider_id) {
            return provider_not_found();
        }
        match self.try_forward(provider_id, &snapshot, request).await {
            Ok(response) => response,
            Err(error) => {
                tracing::error!(%error, %provider_id, "gateway request failed");
                (
                    StatusCode::BAD_GATEWAY,
                    axum::Json(json!({
                        "error": "gateway_error",
                        "message": "the upstream request could not be completed"
                    })),
                )
                    .into_response()
            }
        }
    }

    async fn try_forward(
        &self,
        provider_id: &str,
        snapshot: &Snapshot,
        request: Request,
    ) -> anyhow::Result<Response> {
        let started = std::time::Instant::now();
        let request_id = request
            .extensions()
            .get::<RequestId>()
            .map(RequestId::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let (mut parts, body) = request.into_parts();
        let authenticated = match self.authenticate(&mut parts.headers, provider_id).await {
            Ok(caller) => caller,
            Err(error) => return Ok(authentication_error(error)),
        };
        // Another user's provider with this ID is not this user's to reach.
        let Some(target) = snapshot.resolve(authenticated.user_id(), provider_id) else {
            return Ok(provider_not_found());
        };
        let policies = snapshot.pipeline(authenticated.user_id(), self.placeholder_key);
        let endpoint = parts
            .uri
            .path_and_query()
            .map(|v| v.as_str())
            .unwrap_or(parts.uri.path());
        let route_prefix = format!("/providers/{provider_id}");
        let upstream_path = endpoint.strip_prefix(&route_prefix).unwrap_or(endpoint);
        let route = target.route(upstream_path);
        // The bypass list: methods that carry no request body, such as model
        // listings, go through unmasked and unrecorded. They still require the
        // same authenticated grant. Every other request is masked, whether or
        // not its format is known, so a client cannot route prompts around the
        // guardrails through a path Aegis does not recognize.
        if BYPASSED_METHODS.contains(&parts.method) {
            let mut outbound = self.client.request(parts.method, route.url);
            for (name, value) in &parts.headers {
                if !is_hop_by_hop(name) && name != header::HOST && name != header::ACCEPT_ENCODING {
                    outbound = outbound.header(name, value);
                }
            }
            let response = outbound
                .body(reqwest::Body::wrap_stream(body.into_data_stream()))
                .send()
                .await?;
            let status = response.status();
            let headers = filtered_headers(response.headers());
            return Ok(
                (status, headers, Body::from_stream(response.bytes_stream())).into_response(),
            );
        }
        // Only a known model format is recorded, because only its usage can
        // be read.
        let provider = route.protocol;
        let body = to_bytes(body, MAX_REQUEST_BYTES).await?;
        let model = requested_model(&body).or(route.model);
        let context = RequestContext {
            body: body.clone(),
            content_encoding: parts
                .headers
                .get(header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        };
        let decision = match evaluate_policies(policies, context).await? {
            Ok(decision) => decision,
            Err(failure) => return Ok(policy_failure(failure)),
        };
        let transformed = decision.body.as_ptr() != body.as_ptr();
        let Decision {
            body,
            evaluations,
            restore,
        } = decision;
        let replacements = restore.replacements;
        if transformed {
            parts.headers.remove(header::CONTENT_ENCODING);
            parts.headers.remove(header::CONTENT_LENGTH);
        }
        let endpoint = parts
            .uri
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or(parts.uri.path());
        let upstream_url = route.url;
        let span = tracing::Span::current();
        span.record("user_id", tracing::field::display(authenticated.user_id()));
        span.record(
            "client_id",
            tracing::field::display(authenticated.client().id()),
        );
        if let RequestClient::ApiKey { id, .. } = authenticated.client() {
            span.record("key_id", tracing::field::display(id));
        }
        span.record("provider_id", tracing::field::display(provider_id));
        if let Some(model) = model.as_deref() {
            span.record("model", tracing::field::display(model));
        }
        let capture_id = match provider {
            Some(provider) => {
                let capture_id = self
                    .sink
                    .start(StartRecord {
                        request_id: &request_id,
                        client: authenticated.client(),
                        provider_id,
                        provider,
                        method: parts.method.as_str(),
                        endpoint,
                        requested_model: model.as_deref(),
                        price_scope: Some(&target.price_scope),
                        session_id: client_session::client_session_id(provider, &parts.headers),
                        request_body: &body,
                    })
                    .await?;
                self.sink
                    .record_evaluations(capture_id, &evaluations)
                    .await?;
                Some(capture_id)
            }
            None => None,
        };

        let mut outbound = self
            .client
            .request(parts.method.clone(), upstream_url)
            .body(body.clone());
        for (name, value) in &parts.headers {
            if !is_hop_by_hop(name) && name != header::HOST && name != header::ACCEPT_ENCODING {
                outbound = outbound.header(name, value);
            }
        }

        let upstream = match outbound.send().await {
            Ok(response) => response,
            Err(error) => {
                if let Some(capture_id) = capture_id {
                    self.sink.fail(capture_id, &error.to_string()).await;
                }
                return Err(error.into());
            }
        };
        let status = upstream.status();
        let mut response_headers = filtered_headers(upstream.headers());
        // Bedrock streams arrive as AWS event stream frames rather than SSE.
        let event_stream = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with(crate::eventstream::CONTENT_TYPE));
        let mut restorer = (!replacements.is_empty()).then(|| {
            let restorer = if provider == Some(Provider::Gemini) {
                StreamRestorer::gemini(replacements)
            } else {
                StreamRestorer::new(replacements)
            };
            if event_stream {
                ResponseRestorer::EventStream(crate::eventstream::Restorer::new(restorer))
            } else {
                ResponseRestorer::Sse(restorer)
            }
        });
        if restorer.is_some() {
            // Restoring a placeholder changes the body length, and the rewritten
            // body is streamed, so the final length is unknown here.
            response_headers.remove(header::CONTENT_LENGTH);
        }
        let sink = self.sink.clone();
        let price_scope = target.price_scope.clone();
        let max_capture_bytes = self.max_capture_bytes;
        let (sender, receiver) = mpsc::channel::<Result<Bytes, io::Error>>(16);

        let completion_span = span.clone();
        tokio::spawn(async move {
            let mut stream = upstream.bytes_stream();
            let mut capture = Vec::new();
            let mut response_bytes = 0usize;
            let mut truncated = false;
            let mut disconnected = false;
            let mut first_byte_at = None;
            let mut stream_error = None;

            loop {
                let item = tokio::select! {
                    biased;
                    () = sender.closed() => {
                        disconnected = true;
                        break;
                    }
                    item = stream.next() => item,
                };
                let Some(item) = item else {
                    break;
                };
                match item {
                    Ok(chunk) => {
                        if first_byte_at.is_none() {
                            first_byte_at = Some(timestamp());
                        }
                        let remaining = max_capture_bytes.saturating_sub(capture.len());
                        if remaining > 0 {
                            capture.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                        }
                        truncated |= chunk.len() > remaining;
                        let chunk = match &mut restorer {
                            Some(restorer) => Bytes::from(restorer.rewrite_chunk(&chunk)),
                            None => chunk,
                        };
                        response_bytes = response_bytes.saturating_add(chunk.len());
                        if sender.send(Ok(chunk)).await.is_err() {
                            disconnected = true;
                            break;
                        }
                    }
                    Err(error) => {
                        let message = error.to_string();
                        stream_error = Some(message.clone());
                        let _ = sender.send(Err(io::Error::other(message))).await;
                        break;
                    }
                }
            }

            if let Some(restorer) = &mut restorer {
                let tail = restorer.finish();
                if !tail.is_empty() && !disconnected && stream_error.is_none() {
                    response_bytes = response_bytes.saturating_add(tail.len());
                    if sender.send(Ok(Bytes::from(tail))).await.is_err() {
                        disconnected = true;
                    }
                }
            }

            drop(stream);
            drop(sender);

            let Some((provider, capture_id)) = provider.zip(capture_id) else {
                let _entered = completion_span.enter();
                tracing::info!(
                    target: crate::access_log::GATEWAY,
                    status = status.as_u16(),
                    latency_ms = started.elapsed().as_millis() as u64,
                    "request completed"
                );
                return;
            };
            let completion = extract_completion(provider, &capture);
            let usage = completion.usage;
            // Price what actually ran: an alias resolves to a dated or versioned
            // id, and only the response knows which one.
            let priced_model = completion.model.as_deref().or(model.as_deref());
            let cost = cost(Some(&price_scope), priced_model, &usage);
            for (field, value) in [
                ("input_tokens", usage.input_tokens),
                ("output_tokens", usage.output_tokens),
                ("cache_read_tokens", usage.cache_read_tokens),
                ("cache_write_tokens", usage.cache_write_tokens),
                ("reasoning_tokens", usage.reasoning_tokens),
            ] {
                if let Some(value) = value {
                    completion_span.record(field, value);
                }
            }
            let _entered = completion_span.enter();
            tracing::info!(
                target: crate::access_log::GATEWAY,
                status = status.as_u16(),
                latency_ms = started.elapsed().as_millis() as u64,
                "request completed"
            );
            drop(_entered);
            if let Err(error) = sink
                .complete(CompletionRecord {
                    id: capture_id,
                    status: status.as_u16(),
                    first_byte_at: first_byte_at.as_deref(),
                    response_body: &capture,
                    response_bytes,
                    response_truncated: truncated,
                    client_disconnected: disconnected,
                    usage: &usage,
                    // Some formats, such as Converse, never name the model
                    // that ran; the requested one stands in for it.
                    resolved_model: completion.model.as_deref().or(model.as_deref()),
                    cost,
                    error_message: stream_error.as_deref(),
                })
                .await
            {
                tracing::error!(%error, %capture_id, "failed to persist gateway completion");
            }
        });

        let mut response = Response::new(Body::from_stream(ReceiverStream::new(receiver)));
        *response.status_mut() = status;
        *response.headers_mut() = response_headers;
        response
            .extensions_mut()
            .insert(crate::access_log::DeferredCompletion);
        Ok(response)
    }
}

async fn evaluate_policies(
    policies: Pipeline,
    context: RequestContext,
) -> anyhow::Result<Result<Decision, PolicyFailure>> {
    if context.body.len() <= BLOCKING_POLICY_BYTES {
        return Ok(policies.evaluate(context));
    }
    Ok(tokio::task::spawn_blocking(move || policies.evaluate(context)).await?)
}

/// Restores masked values in a response, in whichever framing it arrives.
enum ResponseRestorer {
    Sse(StreamRestorer),
    EventStream(crate::eventstream::Restorer),
}

impl ResponseRestorer {
    fn rewrite_chunk(&mut self, chunk: &[u8]) -> Vec<u8> {
        match self {
            Self::Sse(restorer) => restorer.rewrite_chunk(chunk),
            Self::EventStream(restorer) => restorer.rewrite_chunk(chunk),
        }
    }

    fn finish(&mut self) -> Vec<u8> {
        match self {
            Self::Sse(restorer) => restorer.finish(),
            Self::EventStream(restorer) => restorer.finish(),
        }
    }
}

fn provider_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"error": "provider_not_found"})),
    )
        .into_response()
}

fn authentication_error(error: AuthenticationError) -> Response {
    let status = match error {
        AuthenticationError::ProviderNotAllowed(_) => StatusCode::FORBIDDEN,
        AuthenticationError::Missing
        | AuthenticationError::Invalid
        | AuthenticationError::InvalidToken => StatusCode::UNAUTHORIZED,
        AuthenticationError::Backend(ref backend) => {
            tracing::error!(error = %backend, "API key validation failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (
        status,
        axum::Json(json!({
            "error": if status == StatusCode::FORBIDDEN { "provider_not_allowed" } else { "authentication_failed" },
            "message": error.to_string()
        })),
    )
        .into_response()
}

fn policy_failure(failure: PolicyFailure) -> Response {
    let (status, code, message) = match &failure.error {
        PolicyError::InvalidRequest(message) => {
            tracing::warn!(error = %failure, "request policy rejected the request body");
            (StatusCode::BAD_REQUEST, "invalid_request", message.clone())
        }
        PolicyError::Internal(_) => {
            tracing::error!(error = %failure, "request policy failed; refusing to forward");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "policy_failure",
                "a request policy failed, so the request was not forwarded".to_owned(),
            )
        }
    };
    let mut response = (
        status,
        axum::Json(json!({
            "error": code,
            "policy": failure.policy,
            "message": message
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(POLICY_HEADER, HeaderValue::from_static("failed"));
    response
}

fn filtered_headers(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| !is_hop_by_hop(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Provider,
        route::{Base, ProviderTarget, Upstream},
    };

    fn target(base_url: &str) -> ProviderTarget {
        ProviderTarget {
            upstream: Upstream::Fixed {
                protocol: Provider::Codex,
                base: Base::parse(base_url).expect("valid base_url"),
            },
            price_scope: std::sync::Arc::from("openai"),
        }
    }

    trait UpstreamUrl {
        fn upstream_url(&self, path: &str) -> String;
    }

    impl UpstreamUrl for ProviderTarget {
        fn upstream_url(&self, path: &str) -> String {
            self.route(path).url
        }
    }

    #[test]
    fn endpoint_only_paths_go_under_the_configured_base_path() {
        let codex = target("https://chatgpt.com/backend-api/codex");

        assert_eq!(
            codex.upstream_url("/responses"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            codex.upstream_url("/responses?stream=true"),
            "https://chatgpt.com/backend-api/codex/responses?stream=true"
        );
    }

    #[test]
    fn paths_that_restate_the_base_path_are_not_doubled() {
        let codex = target("https://chatgpt.com/backend-api/codex");

        assert_eq!(
            codex.upstream_url("/backend-api/codex/responses"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            codex.upstream_url("/backend-api/codex"),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            codex.upstream_url("/backend-api/codex?stream=true"),
            "https://chatgpt.com/backend-api/codex?stream=true"
        );
    }

    #[test]
    fn a_partial_segment_match_is_not_treated_as_the_base_path() {
        let codex = target("https://chatgpt.com/backend-api/codex");

        assert_eq!(
            codex.upstream_url("/backend-api/codexes/responses"),
            "https://chatgpt.com/backend-api/codex/backend-api/codexes/responses"
        );
    }

    #[test]
    fn a_base_url_without_a_path_forwards_the_path_unchanged() {
        let anthropic = target("https://api.anthropic.com");

        assert_eq!(
            anthropic.upstream_url("/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn a_base_url_with_a_port_keeps_the_port() {
        let local = target("http://127.0.0.1:4000/backend-api/codex");

        assert_eq!(
            local.upstream_url("/responses"),
            "http://127.0.0.1:4000/backend-api/codex/responses"
        );
        assert_eq!(
            local.upstream_url("/backend-api/codex/responses"),
            "http://127.0.0.1:4000/backend-api/codex/responses"
        );
    }
}

#[cfg(test)]
mod guardrail_tests {
    use super::Gateway;
    use crate::{
        api_keys::{API_KEY_HEADER, KeyStore},
        compression::decode_body,
        config::{
            GuardrailConfig, GuardrailsConfig, GuardrailsMode, ProviderConfig, ProviderKind,
            RegexGuardrailConfig,
        },
        migration::Migrator,
        policies::{
            mask::{PLACEHOLDER_PREFIX, PLACEHOLDER_SUFFIX},
            sse::{Frame, FrameParser},
        },
        telemetry::SqliteSink,
    };
    use axum::{
        Router,
        body::{Body, Bytes, to_bytes},
        extract::{Request, State},
        http::{HeaderMap, StatusCode, header},
        response::Response,
        routing::post,
    };
    use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
    use sea_orm_migration::MigratorTrait;
    use serde_json::json;
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::net::TcpListener;
    use uuid::Uuid;

    const SECRET: &str = "sk-ant-api03-TESTONLYTESTONLYTESTONLYTESTONLYTEST0000";
    const PROVIDER_ID: &str = "claude";

    #[derive(Clone, Copy)]
    enum Reply {
        SplitStream,
        Json,
    }

    #[derive(Clone)]
    struct Upstream {
        received: Arc<Mutex<Vec<Bytes>>>,
        reply: Reply,
    }

    struct Harness {
        gateway: Gateway,
        database: DatabaseConnection,
        api_key: String,
        received: Arc<Mutex<Vec<Bytes>>>,
    }

    fn request_body() -> String {
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": format!("run export ANTHROPIC_API_KEY={SECRET}")}]
        })
        .to_string()
    }

    fn placeholder_in(text: &str) -> Option<&str> {
        let start = text.find(PLACEHOLDER_PREFIX)?;
        let end = start + text[start..].find(PLACEHOLDER_SUFFIX)? + PLACEHOLDER_SUFFIX.len();
        text.get(start..end)
    }

    fn text_delta(text: &str) -> String {
        format!(
            "event: content_block_delta\ndata: {}\n\n",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": text}
            })
        )
    }

    async fn respond(State(upstream): State<Upstream>, body: Bytes) -> Response {
        upstream.received.lock().unwrap().push(body.clone());
        let text = String::from_utf8_lossy(&body);
        let echoed = placeholder_in(&text).unwrap_or(SECRET).to_owned();
        match upstream.reply {
            Reply::SplitStream => {
                let (head, tail) = echoed.split_at(echoed.len() / 2);
                let stream = format!(
                    "{}{}{}event: content_block_stop\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
                    text_delta("token "),
                    text_delta(head),
                    text_delta(tail),
                    json!({"type": "content_block_stop", "index": 0}),
                    json!({"type": "message_stop"}),
                );
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(stream))
                    .unwrap()
            }
            Reply::Json => Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "id": "msg_0123",
                        "type": "message",
                        "content": [{"type": "text", "text": format!("token {echoed}")}],
                        "usage": {"input_tokens": 3, "output_tokens": 2}
                    })
                    .to_string(),
                ))
                .unwrap(),
        }
    }

    async fn serve_upstream(reply: Reply) -> (String, Arc<Mutex<Vec<Bytes>>>) {
        let received = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new()
            .route("/v1/messages", post(respond))
            .with_state(Upstream {
                received: received.clone(),
                reply,
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{address}"), received)
    }

    async fn harness(mode: GuardrailsMode, reply: Reply) -> Harness {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        Migrator::up(&database, None).await.unwrap();
        let user = Uuid::now_v7();
        database.execute_unprepared(&format!("INSERT INTO users(id,email_normalized,email_display,role,status,auth_version,created_at,updated_at) VALUES('{user}','user@example.com','user@example.com','user','active',0,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')")).await.unwrap();
        let keys = KeyStore::new(database.clone());
        let (_, api_key) = keys
            .create(user, "guardrails", &[PROVIDER_ID.into()])
            .await
            .unwrap();
        let (base_url, received) = serve_upstream(reply).await;
        let guardrails = GuardrailsConfig {
            enabled: true,
            mode,
            secrets: GuardrailConfig {
                enabled: true,
                detectors: None,
            },
            regex: RegexGuardrailConfig::default(),
        };
        let gateway = Gateway::new(
            SqliteSink::new(database.clone()),
            keys,
            guardrails,
            [7; 32],
            vec![ProviderConfig {
                id: PROVIDER_ID.into(),
                kind: ProviderKind::ClaudeSubscription { base_url },
            }],
            1024 * 1024,
        )
        .unwrap();
        Harness {
            gateway,
            database,
            api_key,
            received,
        }
    }

    impl Harness {
        async fn send(&self) -> (StatusCode, HeaderMap, String) {
            let request = Request::post(format!("/providers/{PROVIDER_ID}/v1/messages"))
                .header(API_KEY_HEADER, &self.api_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(request_body()))
                .unwrap();
            let response = self.gateway.forward(PROVIDER_ID, request).await;
            let (parts, body) = response.into_parts();
            let body = to_bytes(body, 1024 * 1024).await.unwrap();
            self.wait_for_completion().await;
            (
                parts.status,
                parts.headers,
                String::from_utf8(body.to_vec()).unwrap(),
            )
        }

        async fn wait_for_completion(&self) {
            for _ in 0..200 {
                let completed: i64 = self
                    .database
                    .query_one_raw(Statement::from_string(
                        DbBackend::Sqlite,
                        "SELECT COUNT(*) completed FROM gateway_requests WHERE completed_at IS NOT NULL",
                    ))
                    .await
                    .unwrap()
                    .unwrap()
                    .try_get("", "completed")
                    .unwrap();
                if completed == 1 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the capture never completed");
        }

        fn upstream_body(&self) -> String {
            let received = self.received.lock().unwrap();
            let [body] = received.as_slice() else {
                panic!("the upstream should see exactly one request");
            };
            String::from_utf8(body.to_vec()).unwrap()
        }

        async fn stored_bodies(&self) -> Vec<String> {
            self.decoded_blobs("SELECT body FROM gateway_payload_blobs")
                .await
        }

        async fn stored_response(&self) -> String {
            let bodies = self
                .decoded_blobs(
                    "SELECT blobs.body FROM gateway_payload_blobs blobs JOIN gateway_payloads payloads ON payloads.response_body_id = blobs.id",
                )
                .await;
            let [body] = bodies.as_slice() else {
                panic!("exactly one response body should be stored");
            };
            body.clone()
        }

        async fn decoded_blobs(&self, sql: &str) -> Vec<String> {
            self.database
                .query_all_raw(Statement::from_string(DbBackend::Sqlite, sql))
                .await
                .unwrap()
                .into_iter()
                .map(|row| {
                    let body: Vec<u8> = row.try_get("", "body").unwrap();
                    String::from_utf8(decode_body(&body).into_owned()).unwrap()
                })
                .collect()
        }

        async fn evaluation(&self) -> (String, i64) {
            let row = self
                .database
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT outcome, match_count FROM policy_evaluations WHERE policy = 'secrets'",
                ))
                .await
                .unwrap()
                .expect("the secrets guardrail records one evaluation");
            (
                row.try_get("", "outcome").unwrap(),
                row.try_get("", "match_count").unwrap(),
            )
        }
    }

    fn assert_masked_everywhere_but_the_client(harness: &Harness, stored: &[String]) {
        let upstream = harness.upstream_body();
        let placeholder = placeholder_in(&upstream).expect("the upstream sees a placeholder");
        assert!(placeholder.starts_with("AEGIS_MASKED_ANTHROPIC_API_KEY_"));
        assert_eq!(
            placeholder.len(),
            "AEGIS_MASKED_ANTHROPIC_API_KEY_".len() + 22 + 4
        );
        assert!(!upstream.contains(SECRET));
        assert!(!stored.is_empty());
        for body in stored {
            assert!(
                !body.contains(SECRET),
                "stored body leaks the secret: {body}"
            );
        }
    }

    #[tokio::test]
    async fn a_split_stream_is_restored_for_the_client_and_stored_with_the_placeholder() {
        let harness = harness(GuardrailsMode::Mask, Reply::SplitStream).await;

        let (status, _headers, client_body) = harness.send().await;

        assert_eq!(status, StatusCode::OK);
        assert!(client_body.contains(SECRET), "{client_body}");
        assert!(!client_body.contains(PLACEHOLDER_PREFIX), "{client_body}");
        assert!(
            client_body.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
        );

        let stored = harness.stored_bodies().await;
        assert_masked_everywhere_but_the_client(&harness, &stored);
        let response = harness.stored_response().await;
        let upstream = harness.upstream_body();
        let placeholder = placeholder_in(&upstream).unwrap();
        assert_eq!(delta_text(&response), format!("token {placeholder}"));
        assert_eq!(delta_text(&client_body), format!("token {SECRET}"));
        assert_eq!(harness.evaluation().await, ("transform".to_owned(), 1));
    }

    fn delta_text(stream: &str) -> String {
        let mut parser = FrameParser::default();
        let frames = parser.push(stream.as_bytes());
        assert!(
            parser.finish().is_empty(),
            "stream ends on a frame boundary"
        );
        frames
            .iter()
            .filter_map(Frame::data)
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(&data).ok())
            .filter_map(|data| data["delta"]["text"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn a_json_reply_is_restored_for_the_client_and_stored_with_the_placeholder() {
        let harness = harness(GuardrailsMode::Mask, Reply::Json).await;

        let (status, _headers, client_body) = harness.send().await;

        assert_eq!(status, StatusCode::OK);
        let document: serde_json::Value = serde_json::from_str(&client_body).unwrap();
        assert_eq!(
            document["content"][0]["text"].as_str().unwrap(),
            format!("token {SECRET}")
        );

        let stored = harness.stored_bodies().await;
        assert_masked_everywhere_but_the_client(&harness, &stored);
        let response = harness.stored_response().await;
        let upstream = harness.upstream_body();
        assert!(response.contains(placeholder_in(&upstream).unwrap()));
        assert!(response.contains(r#""output_tokens":2"#));
    }

    #[tokio::test]
    async fn observe_mode_forwards_the_body_unchanged_and_records_the_match() {
        let harness = harness(GuardrailsMode::Observe, Reply::Json).await;

        let (status, _headers, client_body) = harness.send().await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(harness.upstream_body(), request_body());
        assert!(client_body.contains(SECRET));
        assert_eq!(harness.evaluation().await, ("allow".to_owned(), 1));
    }
}
