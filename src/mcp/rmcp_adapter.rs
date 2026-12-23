//! Single `rmcp` MCP protocol implementation shared by every DeskDive transport.
//!
//! Targets `rmcp = "3.5.1"` (locked 3.16.0) and keeps the donor adapter
//! structure from upstream agent-sh/computer-use-linux (`src/server.rs`):
//! - 384-408 `sanitize_unsigned_integer_formats`;
//! - 437-471 router-wide schema sanitization in `mcp_tool_router`;
//! - 4816-4873 `ServerHandler::get_info` / `call_tool` through `ToolRouter`.
//!
//! Every byte stream (stdio, `serve_rw` and daemon IPC) is bridged into one
//! `rmcp` `AsyncRwTransport<RoleServer, _, _>`. On top of rmcp this module
//! owns only the host-specific contracts:
//! - one active request plus at most [`MAX_ORDINARY_QUEUE`] pending ordinary
//!   requests; overflow is rejected at once with [`OVERLOAD_CODE`];
//! - out-of-band `session_stop` runs against the host owner lane and its reply
//!   stays behind every earlier reply on the wire;
//! - targeted `notifications/cancelled` notifies [`RequestCanceller`] and
//!   cancels only the named active or queued request with a minimal zero-image
//!   `-32001` frame, never calling `Host::stop`.
//!
//! rmcp's service loop removes a cancelled request id from its context pool
//! before the handler response can be delivered. `ArrivalTransport` therefore
//! intercepts `notifications/cancelled` in exact arrival order before they
//! reach `serve_inner`, and mirrors the single-writer reply order onto the
//! wire. Tool schemas and execution stay in `super::tools`.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use futures::future::BoxFuture;
use rmcp::{
    RoleServer, ServerHandler,
    handler::server::router::tool::{ToolRoute, ToolRouter},
    handler::server::tool::ToolCallContext,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CancelledNotificationParam, ClientNotification,
        ClientRequest, ContentBlock, CustomRequest, CustomResult, ErrorCode, ErrorData, GetExtensions, GetMeta,
        Implementation, InitializeRequestParams, InitializeResult, JsonRpcMessage, JsonRpcRequest, ListToolsResult,
        NotificationMetaObject, PaginatedRequestParams, ProtocolVersion, RequestId, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::{
        NotificationContext, RequestContext, RunningService, RxJsonRpcMessage, TxJsonRpcMessage, serve_directly,
    },
    transport::{Transport, async_rw::AsyncRwTransport},
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex as AsyncMutex, mpsc, watch},
};

use crate::{
    control::{GrantOwner, SessionState},
    host::Host,
    mcp::McpError,
    mcp::response::blocked,
    mcp::tools::{self, SentView},
};

const TOOL_NAMES: [&str; 6] = [
    "desktop_observe",
    "desktop_act",
    "overlay_annotate",
    "session_status",
    "session_resume",
    "session_stop",
];

const SERVER_INSTRUCTIONS: &str = "Kiki Dive desktop automation. Begin with desktop_observe, then submit actions through desktop_act using the observed envelope; session_stop releases held input and terminates automation immediately.";

/// Ordinary requests that may wait behind the active request.
pub(crate) const MAX_ORDINARY_QUEUE: usize = 32;
/// JSON-RPC error returned when the ordinary queue is full.
pub(crate) const OVERLOAD_CODE: i32 = -32003;
/// Fixed overload message shared with the model-free bridge scheduler.
pub(crate) const OVERLOAD_MESSAGE: &str =
    "Request queue full (32 pending); wait for in-flight work or send session_stop";

/// Hook for targeted MCP cancellation (`notifications/cancelled` carrying a
/// `requestId` and/or `command_id`/`commandId` inside `_meta`). Cancellation
/// never calls [`Host::stop`]; it notifies this hook and drops the named
/// active request or queued slot while siblings continue on a live host.
pub trait RequestCanceller: Send + Sync {
    /// `request_id` is the JSON-RPC request id named by the notification when
    /// present; `command_id` is the optional operation id used for idempotent
    /// cancellation even when the request already finished.
    fn cancel(&self, request_id: Option<&Value>, command_id: Option<&Value>);
}

/// Default targeted-cancellation hook used by existing entry points.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NoopCanceller;

impl RequestCanceller for NoopCanceller {
    fn cancel(&self, _request_id: Option<&Value>, _command_id: Option<&Value>) {}
}

#[derive(Debug)]
pub(crate) struct CancelEvent {
    request_id: Option<Value>,
    command_id: Option<Value>,
}

#[derive(Clone)]
pub(crate) enum CancelHook {
    Direct(Arc<dyn RequestCanceller>),
    Relay(mpsc::UnboundedSender<CancelEvent>),
}

impl CancelHook {
    pub(crate) fn noop() -> Self {
        Self::Direct(Arc::new(NoopCanceller))
    }

    fn cancel(&self, request_id: Option<&Value>, command_id: Option<&Value>) {
        match self {
            Self::Direct(canceller) => canceller.cancel(request_id, command_id),
            Self::Relay(sender) => {
                let event = CancelEvent {
                    request_id: request_id.cloned(),
                    command_id: command_id.cloned(),
                };
                if sender.send(event).is_err() {
                    tracing::debug!("cancellation hook listener is closed");
                }
            }
        }
    }
}

/// Ticket attached to every inbound request as a request extension so the
/// handler claims the exact arrival order slot rmcp deserialized.
#[derive(Clone, Copy, Debug)]
struct TicketId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TicketKind {
    Ordinary,
    OutOfBandStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelReason {
    Targeted,
    Stop,
}

#[derive(Debug)]
struct TicketSlot {
    request_id: RequestId,
    kind: TicketKind,
    /// Rejected because the ordinary queue was full.
    overflow: bool,
    /// Active ordinary ticket captured when an out-of-band stop arrived.
    stop_target: Option<u64>,
    claimed: bool,
    done: bool,
    responded: bool,
    cancelled_before_execution: bool,
    cancel_reason: Option<CancelReason>,
}

#[derive(Debug, Default)]
struct GateState {
    next_ticket: u64,
    active: Option<u64>,
    queue: VecDeque<u64>,
    rejected: HashSet<u64>,
    tickets: HashMap<u64, TicketSlot>,
    response_tickets: HashMap<RequestId, VecDeque<u64>>,
    /// Pending reply placeholders in exact wire-write order.
    output_order: VecDeque<u64>,
}

/// Single-thread arbitration between wire arrival, handler execution and reply
/// writes. No lock is held across an await point.
struct Gate {
    state: Mutex<GateState>,
    notify: watch::Sender<u64>,
}

impl Gate {
    fn new() -> Self {
        let (notify, _) = watch::channel(0u64);
        Self {
            state: Mutex::new(GateState::default()),
            notify,
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_state<T>(&self, update: impl FnOnce(&mut GateState) -> T) -> T {
        let output = {
            let mut state = self.lock();
            update(&mut state)
        };
        self.notify.send_modify(|version| *version = version.wrapping_add(1));
        output
    }

    async fn wait_for(&self, predicate: impl Fn(&GateState) -> bool) {
        let mut receiver = self.notify.subscribe();
        loop {
            if predicate(&self.lock()) {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    /// Register one inbound request in exact arrival order and return its
    /// ticket. Out-of-band stops never enter the ordinary queue; ordinary
    /// requests overflow with `-32003` once 32 pending slots are occupied.
    fn arrive(&self, request_id: RequestId, out_of_band_stop: bool) -> u64 {
        self.with_state(|state| {
            let ticket = state.next_ticket;
            state.next_ticket = state.next_ticket.wrapping_add(1);
            state
                .response_tickets
                .entry(request_id.clone())
                .or_default()
                .push_back(ticket);
            let ordinary_slot = |kind, overflow, stop_target| TicketSlot {
                request_id: request_id.clone(),
                kind,
                overflow,
                stop_target,
                claimed: false,
                done: false,
                responded: false,
                cancelled_before_execution: false,
                cancel_reason: None,
            };
            if out_of_band_stop {
                let stop_target = state.active;
                state
                    .tickets
                    .insert(ticket, ordinary_slot(TicketKind::OutOfBandStop, false, stop_target));
                state.output_order.push_back(ticket);
                return ticket;
            }
            if state.active.is_none() {
                state
                    .tickets
                    .insert(ticket, ordinary_slot(TicketKind::Ordinary, false, None));
                state.active = Some(ticket);
                state.output_order.push_back(ticket);
                return ticket;
            }
            let pending = state
                .queue
                .iter()
                .filter(|&&queued| {
                    state
                        .tickets
                        .get(&queued)
                        .is_some_and(|slot| !slot.cancelled_before_execution)
                })
                .count();
            if pending >= MAX_ORDINARY_QUEUE {
                state
                    .tickets
                    .insert(ticket, ordinary_slot(TicketKind::Ordinary, true, None));
                state.rejected.insert(ticket);
                // An overflow reply is produced at ingest time in the old
                // single-thread scheduler: it jumps ahead of every still
                // pending ordinary reply, but stays behind earlier overflows.
                let insert_at = state
                    .output_order
                    .iter()
                    .position(|&queued| !state.tickets.get(&queued).is_some_and(|slot| slot.overflow))
                    .unwrap_or(state.output_order.len());
                state.output_order.insert(insert_at, ticket);
                return ticket;
            }
            state
                .tickets
                .insert(ticket, ordinary_slot(TicketKind::Ordinary, false, None));
            state.queue.push_back(ticket);
            state.output_order.push_back(ticket);
            ticket
        })
    }

    fn claim(&self, ticket: u64) {
        let mut state = self.lock();
        if let Some(slot) = state.tickets.get_mut(&ticket) {
            slot.claimed = true;
        }
    }

    fn take_response_ticket(&self, request_id: &RequestId) -> Option<u64> {
        let mut state = self.lock();
        let queue = state.response_tickets.get_mut(request_id)?;
        let ticket = queue.pop_front();
        if queue.is_empty() {
            state.response_tickets.remove(request_id);
        }
        ticket
    }

    async fn wait_output_turn(&self, ticket: u64) {
        self.wait_for(|state| match state.output_order.front() {
            Some(front) => *front == ticket,
            None => true,
        })
        .await;
    }

    fn finish_output(&self, ticket: u64) {
        self.with_state(|state| {
            let (claimed, done) = {
                let Some(slot) = state.tickets.get_mut(&ticket) else {
                    return;
                };
                slot.responded = true;
                (slot.claimed, slot.done)
            };
            if state.output_order.front() == Some(&ticket) {
                state.output_order.pop_front();
            } else if let Some(index) = state.output_order.iter().position(|queued| *queued == ticket) {
                state.output_order.remove(index);
            }
            // A request rejected by rmcp before any handler ran still has a
            // ticket; its error reply retires the slot so the queue advances.
            if !claimed && !done {
                Self::finish_ticket_locked(state, ticket);
            }
            let remove_slot = state
                .tickets
                .get(&ticket)
                .is_some_and(|slot| slot.done && slot.responded);
            if remove_slot {
                state.tickets.remove(&ticket);
            }
        });
    }

    fn cancel_request(&self, request_id: &RequestId) {
        self.with_state(|state| {
            if let Some(active) = state.active
                && let Some(slot) = state.tickets.get_mut(&active)
                && !slot.done
                && slot.cancel_reason.is_none()
                && slot.request_id == *request_id
            {
                slot.cancel_reason = Some(CancelReason::Targeted);
                return;
            }
            for ticket in state.queue.iter().copied() {
                let Some(slot) = state.tickets.get_mut(&ticket) else {
                    continue;
                };
                if slot.done
                    || slot.cancel_reason.is_some()
                    || slot.cancelled_before_execution
                    || slot.request_id != *request_id
                {
                    continue;
                }
                slot.cancel_reason = Some(CancelReason::Targeted);
                slot.cancelled_before_execution = true;
            }
        });
    }

    fn finish_ticket(&self, ticket: u64) {
        self.with_state(|state| Self::finish_ticket_locked(state, ticket));
    }

    fn finish_ticket_locked(state: &mut GateState, ticket: u64) {
        let Some(slot) = state.tickets.get_mut(&ticket) else {
            return;
        };
        if slot.done {
            return;
        }
        slot.done = true;
        let kind = slot.kind;
        state.rejected.remove(&ticket);
        if kind == TicketKind::Ordinary {
            if state.active == Some(ticket) {
                state.active = state.queue.pop_front();
            } else if let Some(index) = state.queue.iter().position(|queued| *queued == ticket) {
                state.queue.remove(index);
            }
        }
    }

    fn finish_stop(&self, ticket: u64, preempt: bool) {
        self.with_state(|state| {
            if preempt
                && let Some(target) = state.tickets.get(&ticket).and_then(|slot| slot.stop_target)
                && let Some(slot) = state.tickets.get_mut(&target)
                && !slot.done
                && slot.cancel_reason.is_none()
            {
                slot.cancel_reason = Some(CancelReason::Stop);
            }
            if let Some(slot) = state.tickets.get_mut(&ticket) {
                slot.done = true;
            }
        });
    }

    fn is_stop_ticket(&self, ticket: Option<u64>) -> bool {
        ticket.is_some_and(|ticket| {
            self.lock()
                .tickets
                .get(&ticket)
                .is_some_and(|slot| slot.kind == TicketKind::OutOfBandStop)
        })
    }

    fn cancel_reason(&self, ticket: u64) -> Option<CancelReason> {
        self.lock().tickets.get(&ticket).and_then(|slot| slot.cancel_reason)
    }

    fn was_cancelled_before_execution(&self, ticket: u64) -> bool {
        self.lock()
            .tickets
            .get(&ticket)
            .is_some_and(|slot| slot.cancelled_before_execution)
    }
}

struct Hub {
    host: Arc<dyn Host>,
    /// One successfully returned viewport per server instance.
    last: Arc<AsyncMutex<Option<SentView>>>,
    gate: Arc<Gate>,
    cancel_hook: CancelHook,
}

impl Hub {
    fn new(host: Arc<dyn Host>, cancel_hook: CancelHook) -> Self {
        Self {
            host,
            last: Arc::new(AsyncMutex::new(None)),
            gate: Arc::new(Gate::new()),
            cancel_hook,
        }
    }

    fn handle_cancelled(&self, request_id: Option<RequestId>, command_id: Option<Value>) {
        if request_id.is_none() && command_id.is_none() {
            // Untargeted notifications/cancelled never escalate to a host stop.
            tracing::debug!("ignoring untargeted notifications/cancelled");
            return;
        }
        let request_value = request_id.clone().map(RequestId::into_json_value);
        self.cancel_hook.cancel(request_value.as_ref(), command_id.as_ref());
        if let Some(request_id) = request_id {
            self.gate.cancel_request(&request_id);
        }
    }
}

/// rmcp server over the same owner-backed `Host` as every transport.
pub(crate) struct DeskdiveMcp {
    hub: Arc<Hub>,
}

impl DeskdiveMcp {
    #[cfg(test)]
    pub(crate) fn new(host: Arc<dyn Host>) -> Self {
        Self::with_hook(host, CancelHook::noop())
    }

    fn with_hook(host: Arc<dyn Host>, cancel_hook: CancelHook) -> Self {
        Self {
            hub: Arc::new(Hub::new(host, cancel_hook)),
        }
    }

    /// Tool router with donor-equivalent schema sanitization
    /// (upstream agent-sh/computer-use-linux `src/server.rs:437-471`).
    pub(crate) fn mcp_tool_router(&self) -> ToolRouter<Self> {
        let mut router = ToolRouter::<Self>::new();
        for name in TOOL_NAMES {
            let route = ToolRoute::new_dyn(tool_attr(name), move |context: ToolCallContext<'_, Self>| {
                let tool_name = context.name().to_owned();
                let arguments = context
                    .arguments
                    .clone()
                    .map(Value::Object)
                    .unwrap_or_else(|| json!({}));
                let service = context.service;
                let future: BoxFuture<'_, Result<CallToolResponse, ErrorData>> =
                    Box::pin(async move { call_tool_json(service, &tool_name, arguments).await });
                future
            });
            router.map.insert(Cow::Borrowed(name), route);
        }
        for route in router.map.values_mut() {
            let input_schema = Arc::make_mut(&mut route.attr.input_schema);
            for value in input_schema.values_mut() {
                tools::sanitize_unsigned_integer_formats(value);
            }
            if let Some(output_schema) = route.attr.output_schema.as_mut() {
                for value in Arc::make_mut(output_schema).values_mut() {
                    tools::sanitize_unsigned_integer_formats(value);
                }
            }
        }
        router
    }

    async fn run_ordinary_ticket<T>(
        &self,
        ticket: Option<u64>,
        run: impl Future<Output = Result<T, ErrorData>>,
    ) -> Result<T, ErrorData> {
        let Some(ticket) = ticket else {
            return run.await;
        };
        self.hub
            .gate
            .wait_for(|state| state.rejected.contains(&ticket) || state.active == Some(ticket))
            .await;
        let (rejected, cancel_reason, cancelled_before_execution) = {
            let state = self.hub.gate.lock();
            let slot = state.tickets.get(&ticket);
            (
                state.rejected.contains(&ticket),
                slot.and_then(|slot| slot.cancel_reason),
                slot.is_some_and(|slot| slot.cancelled_before_execution),
            )
        };
        if rejected {
            self.hub.gate.finish_ticket(ticket);
            return Err(overload_error());
        }
        let _turn = TurnGuard {
            gate: Arc::clone(&self.hub.gate),
            ticket,
        };
        if let Some(reason) = cancel_reason {
            return Err(self.cancelled_error(reason, cancelled_before_execution).await);
        }
        let mut run = Box::pin(run);
        let cancelled = self.hub.gate.wait_for(|state| {
            state
                .tickets
                .get(&ticket)
                .is_some_and(|slot| slot.cancel_reason.is_some())
        });
        tokio::pin!(cancelled);
        let outcome = tokio::select! {
            biased;
            result = &mut run => ActiveOutcome::Finished(result),
            _ = &mut cancelled => ActiveOutcome::Cancelled(
                self.hub.gate.cancel_reason(ticket).unwrap_or(CancelReason::Targeted),
                self.hub.gate.was_cancelled_before_execution(ticket),
            ),
        };
        drop(run);
        match outcome {
            ActiveOutcome::Finished(result) => result,
            ActiveOutcome::Cancelled(reason, before_execution) => {
                if reason == CancelReason::Targeted
                    && !before_execution
                    && let Err(error) = self.hub.host.cancel_command(Some(GrantOwner::Mcp), None).await
                {
                    tracing::warn!(%error, "targeted in-flight MCP command cancellation failed");
                }
                Err(self.cancelled_error(reason, before_execution).await)
            }
        }
    }

    async fn cancelled_error(&self, reason: CancelReason, before_execution: bool) -> ErrorData {
        match reason {
            CancelReason::Targeted => {
                let message = if before_execution {
                    "Request cancelled before execution"
                } else {
                    "Request cancelled"
                };
                error_data_from_json(json!({
                    "code": -32001,
                    "message": message,
                    "data": {"state": "cancelled"},
                }))
            }
            CancelReason::Stop => {
                let state = match self.hub.host.status().await {
                    Ok(status) => status.state,
                    Err(error) => {
                        tracing::warn!(%error, "status after out-of-band stop failed");
                        SessionState::Terminated
                    }
                };
                error_data_from_json(blocked(state))
            }
        }
    }
}

enum ActiveOutcome<T> {
    Finished(Result<T, ErrorData>),
    Cancelled(CancelReason, bool),
}

struct TurnGuard {
    gate: Arc<Gate>,
    ticket: u64,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.gate.finish_ticket(self.ticket);
    }
}

fn ticket_from_context(context: &RequestContext<RoleServer>) -> Option<u64> {
    context.extensions.get::<TicketId>().map(|ticket| ticket.0)
}

fn is_stop_blocked_state(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused | SessionState::Terminated | SessionState::Editing
    )
}

fn meta_command_id(meta: &NotificationMetaObject) -> Option<Value> {
    meta.get("command_id")
        .filter(|value| !value.is_null())
        .or_else(|| meta.get("commandId").filter(|value| !value.is_null()))
        .cloned()
}

fn notification_command_id(notification: &ClientNotification) -> Option<Value> {
    meta_command_id(notification.get_meta())
}

fn overload_error() -> ErrorData {
    ErrorData::new(ErrorCode(OVERLOAD_CODE), OVERLOAD_MESSAGE, None)
}

fn tool_attr(name: &'static str) -> Tool {
    let list = tools::tools();
    let definition = list
        .as_array()
        .and_then(|items| items.iter().find(|tool| tool["name"] == name));
    let Some(definition) = definition else {
        return Tool::new(name, "", Map::new());
    };
    let description = definition["description"].as_str().unwrap_or_default().to_owned();
    let schema = definition["inputSchema"].as_object().cloned().unwrap_or_default();
    Tool::new(name, description, schema)
}

async fn call_tool_json(service: &DeskdiveMcp, name: &str, arguments: Value) -> Result<CallToolResponse, ErrorData> {
    let request = json!({"name": name, "arguments": arguments});
    // `session_stop` (and the other stateless session tools) never consult the
    // per-connection viewport. Dispatch them without waiting on `last` so an
    // in-flight observe/act cannot delay an out-of-band stop.
    let response = if matches!(name, "desktop_observe" | "desktop_act" | "overlay_annotate") {
        let mut view = service.hub.last.lock().await;
        tools::call(&*service.hub.host, request, &mut view).await
    } else {
        let mut view = None;
        tools::call(&*service.hub.host, request, &mut view).await
    };
    match response {
        Ok(result) => Ok(call_tool_result(result)),
        Err(error) => Err(error_data_from_json(error)),
    }
}

/// Convert the shared JSON-RPC tool result into an rmcp `CallToolResult`:
/// structured payloads keep text + `structured_content`, observations keep
/// text + image blocks without `structured_content` for Codex CLI parity.
fn call_tool_result(value: Value) -> CallToolResponse {
    let mut content = Vec::new();
    if let Some(items) = value.get("content").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => content.push(ContentBlock::text(
                    item.get("text").and_then(Value::as_str).unwrap_or_default().to_owned(),
                )),
                Some("image") => content.push(ContentBlock::image(
                    item.get("data").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    item.get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/jpeg")
                        .to_owned(),
                )),
                _ => {}
            }
        }
    }
    let is_error = value.get("isError").and_then(Value::as_bool);
    let structured = value.get("structuredContent").cloned();
    let mut result = match structured {
        Some(structured) => CallToolResult::structured(structured),
        None => CallToolResult::success(content.clone()),
    };
    if !content.is_empty() {
        result.content = content;
    }
    result.is_error = is_error.or(result.is_error);
    result.into()
}

fn error_data_from_json(value: Value) -> ErrorData {
    let code = value
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
        .unwrap_or(ErrorCode::INTERNAL_ERROR.0);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("MCP error")
        .to_owned();
    let data = value.get("data").cloned();
    ErrorData::new(ErrorCode(code), message, data)
}

impl ServerHandler for DeskdiveMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("deskdive", env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        let ticket = ticket_from_context(&context);
        self.run_ordinary_ticket(ticket, async move {
            context.peer.set_peer_info(request.clone());
            self.negotiate_initialize(&request)
        })
        .await
    }

    async fn ping(&self, context: RequestContext<RoleServer>) -> Result<(), ErrorData> {
        let ticket = ticket_from_context(&context);
        self.run_ordinary_ticket(ticket, std::future::ready(Ok(()))).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let ticket = ticket_from_context(&context);
        let tools = self.mcp_tool_router().list_all();
        self.run_ordinary_ticket(
            ticket,
            std::future::ready(Ok(ListToolsResult {
                tools,
                ..Default::default()
            })),
        )
        .await
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.mcp_tool_router().get(name).cloned()
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        let ticket = ticket_from_context(&context);
        let method = request.method;
        let params = request.params;
        self.run_ordinary_ticket(ticket, async move {
            // Clients that omit parts of the full MCP initialize params (for
            // example only `protocolVersion`) fall through rmcp's untagged
            // request parsing to CustomRequest. Keep the legacy handshake
            // answer so those clients can still discover and call tools.
            if method == "initialize" {
                let version = match params
                    .as_ref()
                    .and_then(|params| params.get("protocolVersion"))
                    .and_then(Value::as_str)
                {
                    Some("2024-11-05") => ProtocolVersion::V_2024_11_05,
                    Some("2025-03-26") => ProtocolVersion::V_2025_03_26,
                    Some("2025-06-18") => ProtocolVersion::V_2025_06_18,
                    Some("2025-11-25") => ProtocolVersion::V_2025_11_25,
                    Some("2026-07-28") => ProtocolVersion::V_2026_07_28,
                    _ => ProtocolVersion::V_2025_11_25,
                };
                let result = self.get_info().with_protocol_version(version);
                serde_json::to_value(result)
                    .map(CustomResult)
                    .map_err(|error| ErrorData::new(ErrorCode::INTERNAL_ERROR, error.to_string(), None))
            } else {
                Err(ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "Method not found", None))
            }
        })
        .await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let ticket = ticket_from_context(&context);
        if let Some(ticket) = ticket {
            self.hub.gate.claim(ticket);
        }
        let name = request.name.to_string();
        if name == "session_stop" && self.hub.gate.is_stop_ticket(ticket) {
            let arguments = request
                .arguments
                .clone()
                .map(Value::Object)
                .unwrap_or_else(|| json!({}));
            let response = call_tool_json(self, "session_stop", arguments).await;
            let stopped = response.is_ok();
            if let Some(ticket) = ticket {
                self.hub.gate.finish_stop(ticket, stopped);
            }
            return response;
        }
        self.run_ordinary_ticket(ticket, async move {
            let router = self.mcp_tool_router();
            let call = ToolCallContext::new(self, request, context);
            router.call(call).await
        })
        .await
    }

    async fn on_cancelled(&self, notification: CancelledNotificationParam, context: NotificationContext<RoleServer>) {
        // Live sessions intercept the notification in ArrivalTransport before
        // rmcp drops the response; this override keeps direct ServerHandler
        // cancellation on the same hub path.
        let command_id = notification
            .meta
            .as_ref()
            .and_then(meta_command_id)
            .or_else(|| meta_command_id(&context.meta));
        self.hub.handle_cancelled(notification.request_id, command_id);
    }
}

struct ArrivalTransport<R: AsyncRead, W: AsyncWrite> {
    inner: AsyncRwTransport<RoleServer, R, W>,
    hub: Arc<Hub>,
    /// A request taken from `inner` whose stop classification is awaiting the
    /// host. `serve_inner` polls `receive()` inside `select!` and may cancel
    /// it mid-await; keeping the request here makes classification resumable
    /// instead of dropping the stop on the floor.
    pending_request: Option<JsonRpcRequest<ClientRequest>>,
}

impl<R, W> Transport<RoleServer> for ArrivalTransport<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let ticket = match &item {
            JsonRpcMessage::Response(response) => self.hub.gate.take_response_ticket(&response.id),
            JsonRpcMessage::Error(error) => error.id.as_ref().and_then(|id| self.hub.gate.take_response_ticket(id)),
            _ => None,
        };
        let inner_send = self.inner.send(item);
        let gate = Arc::clone(&self.hub.gate);
        async move {
            let Some(ticket) = ticket else {
                return inner_send.await;
            };
            gate.wait_output_turn(ticket).await;
            let result = inner_send.await;
            gate.finish_output(ticket);
            result
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleServer>>> + Send {
        async move {
            loop {
                if self.pending_request.is_some() {
                    let stop_name = self.pending_request.as_ref().is_some_and(|request| {
                        matches!(
                            &request.request,
                            ClientRequest::CallToolRequest(call)
                                if call.params.name.as_ref() == "session_stop"
                        )
                    });
                    let out_of_band_stop = if stop_name {
                        match self.hub.host.status().await {
                            Ok(status) => !is_stop_blocked_state(status.state),
                            Err(error) => {
                                tracing::warn!(%error, "status before session_stop classification failed");
                                true
                            }
                        }
                    } else {
                        false
                    };
                    let mut request = self.pending_request.take().expect("pending request checked above");
                    let ticket = self.hub.gate.arrive(request.id.clone(), out_of_band_stop);
                    request.request.extensions_mut().insert(TicketId(ticket));
                    return Some(JsonRpcMessage::Request(request));
                }
                let message: RxJsonRpcMessage<RoleServer> = self.inner.receive().await?;
                match message {
                    JsonRpcMessage::Notification(notification) => {
                        let cancelled = match &notification.notification {
                            ClientNotification::CancelledNotification(cancelled) => Some((
                                cancelled.params.request_id.clone(),
                                notification_command_id(&notification.notification),
                            )),
                            _ => None,
                        };
                        if let Some((request_id, command_id)) = cancelled {
                            self.hub.handle_cancelled(request_id, command_id);
                            continue;
                        }
                        return Some(JsonRpcMessage::Notification(notification));
                    }
                    JsonRpcMessage::Request(request) => {
                        self.pending_request = Some(request);
                    }
                    other => return Some(other),
                }
            }
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

fn start_server<R, W>(service: DeskdiveMcp, read: R, write: W) -> RunningService<RoleServer, DeskdiveMcp>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let transport = ArrivalTransport {
        inner: AsyncRwTransport::<RoleServer, R, W>::new_server(read, write),
        hub: Arc::clone(&service.hub),
        pending_request: None,
    };
    serve_directly::<RoleServer, _, _, _, _>(service, transport, None)
}

/// Serve any byte stream through rmcp's `async_rw` transport. The bridge here
/// moves raw bytes only; all framing, JSON-RPC parsing and dispatch belong to
/// rmcp.
pub(crate) async fn serve_bridged<R, W>(
    host: Arc<dyn Host>,
    cancel_hook: CancelHook,
    mut reader: R,
    mut writer: W,
) -> Result<(), McpError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (mut from_rmcp, mut to_rmcp) = tokio::io::split(client_end);
    let (server_read, server_write) = tokio::io::split(server_end);
    let service = DeskdiveMcp::with_hook(host, cancel_hook);
    let running = start_server(service, server_read, server_write);

    let inbound = async move {
        let mut buffer = [0u8; 8 * 1024];
        loop {
            let read = reader.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            to_rmcp.write_all(&buffer[..read]).await?;
        }
        let _ = to_rmcp.shutdown().await;
        Ok::<(), McpError>(())
    };
    let outbound = async move {
        let mut buffer = [0u8; 8 * 1024];
        loop {
            let read = from_rmcp.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            writer.write_all(&buffer[..read]).await?;
        }
        writer.flush().await?;
        let _ = writer.shutdown().await;
        Ok::<(), McpError>(())
    };
    let wait = async move {
        running
            .waiting()
            .await
            .map_err(|error| McpError::Io(std::io::Error::other(error.to_string())))
    };

    tokio::try_join!(inbound, outbound, wait)?;
    Ok(())
}

/// Run the rmcp bridge while relaying cancellation events to the borrowed
/// [`RequestCanceller`]. Events are drained ahead of bridge polling so the
/// hook observes every notification before any later reply reaches the wire.
pub(crate) async fn serve_bridged_with_canceller<R, W>(
    host: Arc<dyn Host>,
    reader: R,
    writer: W,
    canceller: &dyn RequestCanceller,
) -> Result<(), McpError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (sender, mut receiver) = mpsc::unbounded_channel::<CancelEvent>();
    let serve = serve_bridged(host, CancelHook::Relay(sender), reader, writer);
    tokio::pin!(serve);
    let mut relay_open = true;
    loop {
        tokio::select! {
            biased;
            event = receiver.recv(), if relay_open => {
                match event {
                    Some(event) => canceller.cancel(event.request_id.as_ref(), event.command_id.as_ref()),
                    None => relay_open = false,
                }
            }
            result = &mut serve => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use futures::future::BoxFuture;
    use rmcp::service::RunningService;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};

    use super::*;
    use crate::{
        control::{
            ControlStatus, Envelope, ExecutionEpoch, GrantOwner, SessionResetOutcome, SessionResetReason, SessionState,
            Update,
        },
        desktop::{CaptureRequest, Rect},
        host::{Assessment, ExecutionReceipt, HostError, HostObservation, SubmissionOutcome},
    };

    struct TestHost {
        state: Mutex<SessionState>,
        stop_calls: AtomicUsize,
    }

    impl TestHost {
        fn new(initial: SessionState) -> Self {
            Self {
                state: Mutex::new(initial),
                stop_calls: AtomicUsize::new(0),
            }
        }

        fn state(&self) -> SessionState {
            *self.state.lock().expect("host state lock")
        }
    }

    impl Host for TestHost {
        fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
            Box::pin(async move {
                Ok(ControlStatus {
                    state: self.state(),
                    session_id: "test-session".into(),
                    generation_id: 1,
                    scene_revision: 0,
                    observation_id: None,
                    next_seq: 1,
                    review_id: None,
                    execution_epoch: ExecutionEpoch(1),
                    grant_owner: None,
                })
            })
        }

        fn observe(
            &self,
            _request: CaptureRequest,
            _roi: Option<Rect>,
        ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
            Box::pin(async move { Err(HostError::Blocked(self.state())) })
        }

        fn submit(
            &self,
            _owner: Option<GrantOwner>,
            _envelope: Envelope,
            _update: Update,
        ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
            Box::pin(async move {
                let state = self.state();
                if matches!(
                    state,
                    SessionState::Paused | SessionState::Terminated | SessionState::Editing | SessionState::Reviewing
                ) {
                    return Err(HostError::Blocked(state));
                }
                Ok(SubmissionOutcome::Applied {
                    receipt: ExecutionReceipt {
                        observation_id: 1,
                        queued_ms: 0,
                        grounding_ms: None,
                        execution_ms: 1,
                    },
                    verification: Assessment::NotRequested,
                })
            })
        }

        fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async move {
                *self.state.lock().expect("host state lock") = SessionState::Paused;
                Ok(())
            })
        }

        fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async move {
                *self.state.lock().expect("host state lock") = SessionState::Ready;
                Ok(())
            })
        }

        fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async move {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
                *self.state.lock().expect("host state lock") = SessionState::Terminated;
                Ok(())
            })
        }

        fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
            Box::pin(async move {
                Ok(SessionResetOutcome::Reset {
                    session_id: "test-session".into(),
                    reason: SessionResetReason::UserRequested,
                })
            })
        }
    }

    type ClientLines = Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>;

    fn start_rmcp(
        service: DeskdiveMcp,
    ) -> (
        ClientLines,
        WriteHalf<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<Result<(), McpError>>,
    ) {
        let (client, server) = tokio::io::duplex(256 * 1024);
        let (server_reader, server_writer) = tokio::io::split(server);
        let task = tokio::spawn(async move {
            let running: RunningService<RoleServer, DeskdiveMcp> = start_server(service, server_reader, server_writer);
            running
                .waiting()
                .await
                .map(|_| ())
                .map_err(|error| McpError::Io(std::io::Error::other(error.to_string())))
        });
        let (client_reader, client_writer) = tokio::io::split(client);
        (BufReader::new(client_reader).lines(), client_writer, task)
    }

    async fn write_frame(writer: &mut WriteHalf<tokio::io::DuplexStream>, value: &Value) {
        let mut encoded = serde_json::to_string(value).expect("encode request");
        encoded.push('\n');
        writer.write_all(encoded.as_bytes()).await.expect("write request");
        writer.flush().await.expect("flush request");
    }

    async fn read_frame(lines: &mut ClientLines) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .expect("reply must arrive within 1s")
            .expect("stdout read")
            .expect("stdout closed before expected reply");
        serde_json::from_str(&line).expect("stdout must contain only JSON-RPC")
    }

    async fn request(writer: &mut WriteHalf<tokio::io::DuplexStream>, lines: &mut ClientLines, value: Value) -> Value {
        write_frame(writer, &value).await;
        read_frame(lines).await
    }

    fn assert_no_unsigned_format(value: &Value) {
        match value {
            Value::Object(object) => {
                if let Some(format) = object.get("format").and_then(Value::as_str) {
                    assert!(
                        !matches!(format, "uint" | "uint8" | "uint16" | "uint32" | "uint64" | "usize"),
                        "unsigned integer format leaked into schema: {value}"
                    );
                }
                for nested in object.values() {
                    assert_no_unsigned_format(nested);
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_no_unsigned_format(item);
                }
            }
            _ => {}
        }
    }

    async fn shutdown(
        lines: ClientLines,
        writer: WriteHalf<tokio::io::DuplexStream>,
        task: tokio::task::JoinHandle<Result<(), McpError>>,
    ) {
        drop(lines);
        drop(writer);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("server must finish after stdin closes")
            .expect("server task")
            .expect("server result");
    }

    #[tokio::test]
    async fn lists_all_six_sanitized_tools_and_dispatches_session_tools() {
        let host = Arc::new(TestHost::new(SessionState::Ready));
        let (mut lines, mut writer, task) = start_rmcp(DeskdiveMcp::new(host.clone()));

        let listed = request(
            &mut writer,
            &mut lines,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        )
        .await;
        let tools = listed["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list result: {listed}"));
        let mut names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
        names.sort_unstable();
        let mut expected = TOOL_NAMES.to_vec();
        expected.sort_unstable();
        assert_eq!(names, expected);
        for tool in tools {
            assert!(tool["inputSchema"].is_object(), "missing input schema: {tool}");
            assert!(
                tool["description"].as_str().is_some_and(|text| !text.is_empty()),
                "missing description: {tool}"
            );
        }
        assert_no_unsigned_format(&listed);

        let status = request(
            &mut writer,
            &mut lines,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_status","arguments":{}}}),
        )
        .await;
        assert_eq!(status["result"]["isError"], json!(false), "{status}");
        assert_eq!(
            status["result"]["structuredContent"]["state"],
            json!("ready"),
            "{status}"
        );

        let stop = request(
            &mut writer,
            &mut lines,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_stop","arguments":{}}}),
        )
        .await;
        assert_eq!(stop["result"]["isError"], json!(false), "{stop}");
        assert_eq!(
            stop["result"]["structuredContent"]["state"],
            json!("terminated"),
            "{stop}"
        );
        assert_eq!(host.stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(host.state(), SessionState::Terminated);

        shutdown(lines, writer, task).await;
    }

    #[tokio::test]
    async fn session_stop_is_not_blocked_by_the_in_flight_viewport_lock() {
        let host = Arc::new(TestHost::new(SessionState::Ready));
        let service = DeskdiveMcp::new(host.clone());
        let last = Arc::clone(&service.hub.last);
        let (mut lines, mut writer, task) = start_rmcp(service);

        // Simulate an in-flight viewport operation holding the per-connection viewport.
        let guard = last.lock_owned().await;

        // The viewport request waits behind the viewport lock.
        write_frame(
            &mut writer,
            &json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"desktop_observe","arguments":{}}}),
        )
        .await;
        let early = tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await;
        assert!(
            early.is_err(),
            "desktop_observe must wait for the per-connection viewport lock"
        );

        // Out-of-band session_stop never waits on the viewport lock and preempts
        // the active viewport tool with a zero-image blocked error. The active
        // blocked reply stays ahead of the stop reply, which is ordered last.
        write_frame(
            &mut writer,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_stop","arguments":{}}}),
        )
        .await;
        let preempted = read_frame(&mut lines).await;
        assert_eq!(preempted["id"], json!(10), "{preempted}");
        assert_eq!(preempted["error"]["data"]["state"], json!("terminated"), "{preempted}");
        assert!(
            preempted.get("result").is_none(),
            "blocked observe returned a result: {preempted}"
        );
        assert!(
            !preempted.to_string().contains("\"image\""),
            "blocked observe leaked an image: {preempted}"
        );

        let stop = read_frame(&mut lines).await;
        assert_eq!(stop["id"], json!(3), "{stop}");
        assert_eq!(
            stop["result"]["structuredContent"]["state"],
            json!("terminated"),
            "{stop}"
        );
        assert_eq!(host.stop_calls.load(Ordering::SeqCst), 1);

        // Stateless session tools never consult the viewport lock.
        let status = request(
            &mut writer,
            &mut lines,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"session_status","arguments":{}}}),
        )
        .await;
        assert_eq!(status["id"], json!(4), "{status}");
        assert_eq!(
            status["result"]["structuredContent"]["state"],
            json!("terminated"),
            "{status}"
        );

        // A later viewport call waits for the held viewport lock, then reports
        // the stopped host instead of capturing an image.
        write_frame(
            &mut writer,
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"desktop_observe","arguments":{}}}),
        )
        .await;
        let held = tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await;
        assert!(held.is_err(), "desktop_observe must still wait for the viewport lock");

        drop(guard);
        let observe = read_frame(&mut lines).await;
        assert_eq!(observe["id"], json!(5), "{observe}");
        assert_eq!(observe["error"]["data"]["state"], json!("terminated"), "{observe}");
        assert!(
            observe.get("result").is_none(),
            "blocked observe returned a result: {observe}"
        );
        assert!(
            !observe.to_string().contains("\"image\""),
            "blocked observe leaked an image: {observe}"
        );

        shutdown(lines, writer, task).await;
    }

    #[tokio::test]
    async fn partial_initialize_params_still_complete_the_handshake() {
        let host = Arc::new(TestHost::new(SessionState::Ready));
        let (mut lines, mut writer, task) = start_rmcp(DeskdiveMcp::new(host));

        let initialized = request(
            &mut writer,
            &mut lines,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
        )
        .await;
        assert_eq!(initialized["id"], json!(1), "{initialized}");
        assert_eq!(
            initialized["result"]["serverInfo"]["name"],
            json!("deskdive"),
            "{initialized}"
        );
        assert_eq!(
            initialized["result"]["protocolVersion"],
            json!("2025-11-25"),
            "{initialized}"
        );
        assert!(
            initialized["result"]["capabilities"]["tools"].is_object(),
            "{initialized}"
        );

        let status = request(
            &mut writer,
            &mut lines,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_status","arguments":{}}}),
        )
        .await;
        assert_eq!(
            status["result"]["structuredContent"]["state"],
            json!("ready"),
            "{status}"
        );

        shutdown(lines, writer, task).await;
    }
}
