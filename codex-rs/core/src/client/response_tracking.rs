//! Track dispatched attempts until the delivery task takes over

use super::CurrentClientSetup;
use super::ModelClient;
use super::OpenedModelResponse;
use super::RequestDiagnostics;
use super::ResponseDelivery;
use crate::api_cost::ApiCostRequest;
use codex_api::ResponsesApiRequest;
use codex_protocol::error::Result;
use http::StatusCode;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) struct ResponseTracking {
    pub(super) request: Option<ApiCostRequest>,
    opening: Option<ApiCostOpeningGuard>,
    pub(super) diagnostics: Option<RequestDiagnostics>,
}

impl ResponseTracking {
    pub(super) fn capture(
        client: &ModelClient,
        setup: &CurrentClientSetup,
        request: &ResponsesApiRequest,
        kind: Option<crate::responses_metadata::CodexResponsesRequestKind>,
        warmup: bool,
    ) -> Self {
        let mut tracking = Self::default();
        if !warmup {
            tracking.request = Some(ApiCostRequest::capture(
                !client.uses_codex_backend(setup.auth.as_ref()),
                &setup.api_provider.base_url,
                request,
                chrono::Utc::now().timestamp(),
                kind,
            ));
        }
        tracking
    }

    pub(super) fn observe_http(&self, transport: &mut codex_api::ReqwestTransport) {
        if let Some(request) = &self.request
            && let Ok(pending) = API_COST_OPENING.try_with(Arc::clone)
        {
            transport.observe_dispatch(Arc::new(HttpOpening {
                request: request.clone(),
                pending,
            }));
        }
    }

    pub(super) fn websocket_dispatch(&self) -> Option<oneshot::Sender<()>> {
        let request = self.request.as_ref()?;
        API_COST_OPENING
            .try_with(|pending| {
                let (tx, rx) = oneshot::channel();
                let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
                pending.start(request.clone());
                pending.upload = Some(rx);
                tx
            })
            .ok()
    }

    pub(super) fn delivery_started(&mut self) -> Dispatch {
        self.opening
            .take()
            .map(|mut guard| guard.disarm())
            .unwrap_or_default()
    }
}

#[derive(Default)]
pub(super) enum Dispatch {
    #[default]
    Direct,
    RedirectedGet,
    WebSocket(oneshot::Receiver<()>),
}

#[derive(Default)]
struct OpeningAttempts {
    current: Option<ApiCostRequest>,
    redirected_to_get: bool,
    upload: Option<oneshot::Receiver<()>>,
    unanswered: Vec<ApiCostRequest>,
}

impl OpeningAttempts {
    fn start(&mut self, request: ApiCostRequest) {
        self.redirected_to_get = false;
        if let Some(previous) = self.current.replace(request) {
            self.unanswered.push(previous);
        }
    }
}

// Encoding precedes authentication, and one encoding can lead to several POSTs.
// Only a rejection of the current attempt can rule out its charge. It says
// nothing about a previous POST that lost the connection.
struct HttpOpening {
    request: ApiCostRequest,
    pending: Arc<Mutex<OpeningAttempts>>,
}

impl std::fmt::Debug for HttpOpening {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpOpening")
    }
}

impl codex_http_client::RequestDispatch for HttpOpening {
    fn on_execute(&self, origin: &url::Origin) {
        let mut request = self.request.clone();
        request.restrict_http_origin(origin);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .start(request);
    }

    fn on_stream_origin(&self, origin: &url::Origin) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(current) = &mut pending.current {
            current.restrict_http_origin(origin);
        }
    }

    fn on_headers(&self, status: StatusCode, origin: &url::Origin) {
        // A 307 or 308 forwards the same request. Only manual redirects report
        // that hop here, before on_execute() arms the next POST. A redirect to
        // a GET may instead refer to a completed POST. Rejecting the GET
        // doesn't tell us whether the POST ran.
        if matches!(status.as_u16(), 301..=303) {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if !pending.redirected_to_get {
                if let Some(current) = &mut pending.current {
                    current.restrict_http_origin(origin);
                }
                pending.redirected_to_get = true;
            }
        } else if matches!(
            status.as_u16(),
            307 | 308 | 400 | 401 | 403 | 404 | 413 | 415 | 422 | 429
        ) {
            self.reject();
        }
    }

    fn on_not_sent(&self) {
        self.reject();
    }
}

impl HttpOpening {
    fn reject(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if !pending.redirected_to_get {
            pending.current = None;
        }
    }
}

tokio::task_local! {
    static API_COST_OPENING: Arc<Mutex<OpeningAttempts>>;
}

struct ApiCostOpeningGuard {
    meter: codex_api::ResponseMeter,
    request: Arc<Mutex<OpeningAttempts>>,
    session: Arc<crate::session::session::Session>,
    turn: Arc<crate::session::turn_context::TurnContext>,
    runtime: tokio::runtime::Handle,
}

impl ApiCostOpeningGuard {
    fn disarm(&mut self) -> Dispatch {
        let mut pending = self.request.lock().unwrap_or_else(PoisonError::into_inner);
        pending.current = None;
        match pending.upload.take() {
            Some(upload) => Dispatch::WebSocket(upload),
            None if pending.redirected_to_get => Dispatch::RedirectedGet,
            None => Dispatch::Direct,
        }
    }

    fn settle(&mut self, include_current: bool) -> Option<tokio::task::JoinHandle<()>> {
        let mut pending = self.request.lock().unwrap_or_else(PoisonError::into_inner);
        let current = include_current.then(|| pending.current.take()).flatten();
        let upload = current.as_ref().and_then(|_| pending.upload.take());
        if pending.unanswered.is_empty() && current.is_none() {
            return None;
        }
        let requests = std::mem::take(&mut pending.unanswered);
        drop(pending);
        let session = Arc::clone(&self.session);
        let meter = self.meter.clone();
        let turn = Arc::clone(&self.turn);
        // The caller may be cancelled while the record is being persisted. Its spawned
        // settlement must retain ownership until the existing ledger has accepted it.
        Some(self.runtime.spawn(async move {
            let delivery = ResponseDelivery::new(
                &mut None,
                Some((session, turn)),
                /*wait_for_output*/ false,
            );
            for request in requests {
                let tracking_id = format!("unreported-api-{}", uuid::Uuid::new_v4());
                delivery
                    .record_missing_api_usage(&request, &tracking_id)
                    .await;
            }
            if current.is_some() {
                let mut delivery = delivery.with_api_cost(current);
                delivery.track_dispatch(upload.map(Dispatch::WebSocket).unwrap_or_default(), meter);
                delivery.settle_missing_api_usage().await;
            }
        }))
    }
}

impl Drop for ApiCostOpeningGuard {
    fn drop(&mut self) {
        drop(self.settle(/*include_current*/ true));
    }
}

pub(crate) async fn track_api_cost_opening(
    session: &Arc<crate::session::session::Session>,
    turn: &Arc<crate::session::turn_context::TurnContext>,
    send: impl Future<Output = Result<OpenedModelResponse>>,
) -> Result<OpenedModelResponse> {
    let mut opening = ApiCostOpeningGuard {
        meter: Default::default(),
        request: Arc::default(),
        session: Arc::clone(session),
        turn: Arc::clone(turn),
        runtime: tokio::runtime::Handle::current(),
    };
    match API_COST_OPENING
        .scope(Arc::clone(&opening.request), send)
        .await
    {
        Ok(mut opened) => {
            // Delivery and cancellation must price the same attempt. The
            // transport can change the origin after request preparation.
            if let Some(request) = &mut opened.tracking.request
                && let Some(current) = &opening
                    .request
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .current
            {
                request.restrict_to_dispatched_endpoint(current);
            }
            opening.meter = opened.stream.meter.clone();
            if let Some(settlement) = opening.settle(/*include_current*/ false) {
                let _ = settlement.await;
            }
            // Retain the owner even if cancellation drops the opened response before delivery
            opened.tracking.opening = Some(opening);
            Ok(opened)
        }
        Err(error) => {
            if let Some(settlement) = opening.settle(/*include_current*/ true) {
                let _ = settlement.await;
            }
            Err(error)
        }
    }
}
