//! Socket Transport Implementation.
//!
//! Communicates via TCP connection using the binary frame wire protocol
//! (SPEC §3): envelopes are carried as `DATA_JSON` frames.
//! Key difference from StdioTransport: each inbound request spawns independent task for concurrent handling.
//!
//! All outbound frames (requests, events, responses) go through the single
//! ordered egress queue (see `super::egress`): one drain task owns the write
//! half and writes frames FIFO in submission order.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use super::XacppTransport;
use crate::session::egress::{self, Egress, PendingSlot};
use crate::session::handler::RequestHandler;
use crate::transfer::{TransferActivityHandlers, TransferWiring};
use crate::wire::error::XacppError;
use crate::wire::frame::{Frame, FrameDecoder, FrameType};
use crate::wire::message::{XacppEnvelope, XacppRequest, XacppResponse};

type BoxedWriter = Pin<Box<dyn AsyncWrite + Send>>;
type BoxedReader = Pin<Box<dyn AsyncBufRead + Send>>;

/// Shared state: accessed via Arc between socket tasks and inflight handler tasks.
struct SharedState {
    request_handler: RwLock<Option<RequestHandler>>,
    pending: egress::PendingMap,
    connected: Arc<AtomicBool>,
    /// Envelope processing task, aborted and awaited on disconnect.
    envelope_processor_handle: Mutex<Option<JoinHandle<()>>>,
    /// Frame decoding and dispatch task, aborted and awaited on disconnect.
    frame_dispatcher_handle: Mutex<Option<JoinHandle<()>>>,
    /// inflight handler tasks, all aborted on disconnect.
    inflight: Mutex<JoinSet<()>>,
}

/// Socket Transport Implementation.
pub struct SocketTransport {
    /// Write half parked before connect (server mode: split at construction).
    parked_writer: Mutex<Option<BoxedWriter>>,
    reader: Mutex<Option<BoxedReader>>,
    /// Ordered egress entry (present after connect). Plain std lock: the
    /// narrow wiring methods (`write_control_frame` / `write_data_frame`)
    /// are sync signatures, and the critical section is a clone.
    egress: tokio::sync::Mutex<Option<Egress>>,
    /// Connection-close broadcast (see `XacppTransport::closed`).
    closed_tx: watch::Sender<bool>,
    shared: Arc<SharedState>,
    next_id: Arc<AtomicU64>,
    /// Remote address for client mode, used during connect.
    addr: Option<String>,
    /// Inbound transfer hooks (registered by the wired transfer session
    /// through `TransferWiring::on_transfer_activity`; `None` = unwired —
    /// non-envelope frames are debug-ignored). Shared with the frame dispatcher
    /// so a late registration routes inbound frames immediately.
    transfer_hooks: Arc<tokio::sync::RwLock<Option<TransferActivityHandlers>>>,
    /// Connection operation mutex, ensures connect / disconnect do not execute concurrently.
    connect_lock: Mutex<()>,
}

impl SocketTransport {
    /// Create client Transport, initiates TCP connection to specified address on connect.
    pub fn connect_to(addr: String) -> Self {
        Self::new_impl(None, Some(addr))
    }

    /// Create server Transport, using already accepted TcpStream.
    ///
    /// On connect, directly uses this stream without initiating TCP connection.
    pub fn new(stream: TcpStream) -> Self {
        let (read_half, write_half) = tokio::io::split(stream);
        let parked = (
            Box::pin(write_half) as BoxedWriter,
            Box::pin(tokio::io::BufReader::new(read_half)) as BoxedReader,
        );
        Self::new_impl(Some(parked), None)
    }

    fn new_impl(parked: Option<(BoxedWriter, BoxedReader)>, addr: Option<String>) -> Self {
        let (parked_writer, reader) = match parked {
            Some((w, r)) => (Some(w), Some(r)),
            None => (None, None),
        };
        let (closed_tx, _) = watch::channel(false);
        Self {
            parked_writer: Mutex::new(parked_writer),
            reader: Mutex::new(reader),
            egress: tokio::sync::Mutex::new(None),
            closed_tx,
            shared: Arc::new(SharedState {
                request_handler: RwLock::new(None),
                pending: Arc::new(Mutex::new(HashMap::new())),
                connected: Arc::new(AtomicBool::new(false)),
                envelope_processor_handle: Mutex::new(None),
                frame_dispatcher_handle: Mutex::new(None),
                inflight: Mutex::new(JoinSet::new()),
            }),
            next_id: Arc::new(AtomicU64::new(1)),
            addr,
            transfer_hooks: Arc::new(tokio::sync::RwLock::new(None)),
            connect_lock: Mutex::new(()),
        }
    }

    fn next_id(&self) -> String {
        format!("r{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Serialize an envelope into a complete binary wire frame: envelope JSON
    /// wrapped as a single-frame `DATA_JSON` transaction
    /// ([`super::encode_data_json_frame`]).
    fn serialize_envelope(msg: &XacppEnvelope) -> Result<Vec<u8>, XacppError> {
        let json = serde_json::to_vec(msg).map_err(|e| XacppError::Internal(e.to_string()))?;
        super::encode_data_json_frame(&json)
    }

    /// Clone the ordered egress entry (`Err(NotConnected)` before connect).
    async fn egress(&self) -> Result<Egress, XacppError> {
        self.egress
            .lock()
            .await
            .clone()
            .ok_or(XacppError::NotConnected)
    }

    /// Envelope processor: decode DATA_JSON payloads and route requests and responses.
    async fn envelope_processor_task(
        mut frame_rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
        egress: Egress,
        shared: Arc<SharedState>,
    ) {
        while let Some(result) = frame_rx.recv().await {
            let data = match result {
                Ok(d) => d,
                Err(_) => break,
            };

            let envelope = match serde_json::from_slice::<XacppEnvelope>(&data) {
                Ok(msg) => msg,
                // Only reachable for a `DATA_JSON` frame whose payload is not
                // a valid envelope (garbage bytes never get this far — the
                // frame decoder's magic scan drops them). Peer-side bug: skip.
                Err(e) => {
                    let text = String::from_utf8_lossy(&data);
                    log::warn!(
                        "envelope processor: failed to parse envelope ({} bytes): {e}\n  raw: {text}",
                        data.len()
                    );
                    continue;
                }
            };

            match envelope {
                XacppEnvelope::Request {
                    id,
                    session_id,
                    payload,
                } => {
                    let sid_for_response = session_id.clone();
                    // Release read lock immediately after cloning Arc
                    let handler = shared.request_handler.read().await.clone();
                    if let Some(h) = handler {
                        let egress = egress.clone();
                        let mut inflight = shared.inflight.lock().await;
                        inflight.spawn(async move {
                            let handler_result = h(session_id, payload).await;
                            let response_payload = match handler_result {
                                Ok(payload) => payload,
                                Err(e) => {
                                    log::error!("handler: error for request {id}: {e}");
                                    XacppResponse::Error {
                                        code: e.code().to_owned(),
                                        message: e.to_string(),
                                    }
                                }
                            };
                            let response = XacppEnvelope::Response {
                                id,
                                session_id: sid_for_response,
                                payload: response_payload,
                            };
                            match Self::serialize_envelope(&response) {
                                Ok(frame) => {
                                    if let Err(e) = egress.send_acked(frame).await {
                                        log::warn!("handler: failed to send response: {e}");
                                    }
                                }
                                Err(e) => {
                                    log::warn!("handler: failed to serialize response: {e}");
                                }
                            }
                        });
                    } else {
                        // No handler, return error response
                        let response = XacppEnvelope::Response {
                            id,
                            session_id: sid_for_response,
                            payload: XacppResponse::Error {
                                code: "no_handler".into(),
                                message: "no handler registered".into(),
                            },
                        };
                        match Self::serialize_envelope(&response) {
                            Ok(frame) => {
                                if let Err(e) = egress.send_acked(frame).await {
                                    log::warn!(
                                        "envelope processor: failed to send no_handler response: {e}"
                                    );
                                }
                            }
                            Err(e) => {
                                log::warn!("reader: failed to serialize no_handler response: {e}");
                            }
                        }
                    }
                }
                XacppEnvelope::Response { id, payload, .. } => {
                    let mut pending_guard = shared.pending.lock().await;
                    match pending_guard.remove(&id) {
                        Some(PendingSlot::Respond(sender)) => {
                            let _ = sender.send(payload);
                        }
                        // Fire-and-forget ack: silently consumed.
                        Some(PendingSlot::Drop) => {}
                        None => {
                            log::warn!(
                                "envelope processor: received response for unknown request {id}"
                            );
                        }
                    }
                }
            }
        }

        // Cleanup on exit: connection dead — fail fast subsequent sends,
        // drop pending waiters, shut the egress down.
        log::info!("envelope processor: task exited, cleaning up");
        shared.connected.store(false, Ordering::Release);
        shared.pending.lock().await.clear();
        egress.close();
    }
}

#[async_trait]
impl XacppTransport for SocketTransport {
    async fn connect(&self) -> Result<(), XacppError> {
        let _guard = self.connect_lock.lock().await;

        if self.shared.connected.load(Ordering::Acquire) {
            return Err(XacppError::AlreadyConnected);
        }

        // Get reader + writer: client mode establishes TCP first;
        // server mode uses the halves parked at construction.
        let (writer, mut reader) = if let Some(ref addr) = self.addr {
            let stream = TcpStream::connect(addr)
                .await
                .map_err(|e| XacppError::Internal(format!("connect to {addr}: {e}")))?;
            let (read_half, write_half) = tokio::io::split(stream);
            (
                Box::pin(write_half) as BoxedWriter,
                Box::pin(tokio::io::BufReader::new(read_half)) as BoxedReader,
            )
        } else {
            let w = self
                .parked_writer
                .lock()
                .await
                .take()
                .ok_or(XacppError::AlreadyConnected)?;
            let r = self
                .reader
                .lock()
                .await
                .take()
                .ok_or(XacppError::AlreadyConnected)?;
            (w, r)
        };

        // Ordered egress: drain task owns the write half.
        let (egress, _egress_handle) = egress::spawn_egress(
            writer,
            Arc::clone(&self.shared.connected),
            Arc::clone(&self.shared.pending),
            self.closed_tx.clone(),
        );
        *self.egress.lock().await = Some(egress.clone());

        let (frame_tx, frame_rx) = tokio::sync::mpsc::channel(256);
        // Binary wire: chunk-read the stream into the frame decoder.
        // `DATA_JSON` payloads forward to the envelope processor (envelope
        // channel). Every other frame routes into the registered transfer
        // hooks (control dispatch + `DATA_BINARY` reassembly). The hooks
        // are re-read per frame so a late registration (responder side,
        // after connect) routes immediately.
        let reader_hooks = Arc::clone(&self.transfer_hooks);
        let frame_dispatcher_handle = tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let mut buf = [0u8; 8192];
            // SPEC §5 disconnect discipline: when the frame dispatcher observes the
            // connection's death (EOF / read error / fatal decode), it
            // detaches the transfer hooks BEFORE exiting — the earliest
            // point this end can know the connection is gone. Frames that
            // keep arriving afterwards (a dead connection's egress may
            // flush for a while) find no mount and are dropped, never
            // routed into session state; the RESUME handshake on the
            // next wire-up is their only lawful re-entry.
            async fn detach_hooks(
                hooks: &Arc<tokio::sync::RwLock<Option<TransferActivityHandlers>>>,
            ) {
                *hooks.write().await = None;
            }
            'read: loop {
                match reader.read(&mut buf).await {
                    Ok(0) => {
                        detach_hooks(&reader_hooks).await;
                        break;
                    } // EOF
                    Ok(n) => {
                        let frames = match decoder.feed(&buf[..n]) {
                            Ok(frames) => frames,
                            // Fatal (version mismatch / CRC / size limits,
                            // SPEC §7): decoder state is drained — surface as
                            // a connection error and tear down.
                            Err(e) => {
                                log::error!("frame dispatcher: fatal frame decode error: {e}");
                                let io_err =
                                    std::io::Error::new(std::io::ErrorKind::InvalidData, e);
                                let _ = frame_tx.send(Err(io_err)).await;
                                detach_hooks(&reader_hooks).await;
                                break;
                            }
                        };
                        for frame in frames {
                            match frame.frame_type {
                                FrameType::DataJson => {
                                    // SPEC §5: any inbound frame refreshes the
                                    // peer-activity clock. Envelope frames never
                                    // reach the transfer dispatch point, so the
                                    // frame dispatcher refreshes here — an envelope-only
                                    // connection must not look like a silent
                                    // peer to the clock.
                                    let hooks = reader_hooks.read().await.clone();
                                    if let Some(hooks) = hooks {
                                        (hooks.on_activity)().await;
                                    }
                                    if frame_tx.send(Ok(frame.payload)).await.is_err() {
                                        break 'read;
                                    }
                                }
                                other => {
                                    let hooks = reader_hooks.read().await.clone();
                                    if let Some(hooks) = hooks {
                                        (hooks.on_frame)(frame).await;
                                    } else {
                                        log::debug!(
                                            "frame dispatcher: ignoring non-DATA_JSON frame (type {other:?}) — no transfer session wired"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = frame_tx.send(Err(e)).await;
                        detach_hooks(&reader_hooks).await;
                        break;
                    }
                }
            }
        });

        let shared = Arc::clone(&self.shared);
        let envelope_processor_handle = tokio::spawn(async move {
            Self::envelope_processor_task(frame_rx, egress, shared).await;
        });

        self.shared.connected.store(true, Ordering::Release);
        *self.shared.frame_dispatcher_handle.lock().await = Some(frame_dispatcher_handle);
        *self.shared.envelope_processor_handle.lock().await = Some(envelope_processor_handle);

        log::debug!("connect: socket transport connected");
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), XacppError> {
        let _guard = self.connect_lock.lock().await;

        // SPEC §5 disconnect discipline: the transfer mount detaches from
        // the dead transport immediately — frames still queued in this
        // connection's egress may keep arriving at the peer's reader, and
        // anything the peer flushes back over the dead link finds no hooks
        // here and is dropped, never routed into session state.
        *self.transfer_hooks.write().await = None;

        // Stop accepting new outbound traffic, then shut the egress down
        // (queued frames flush FIFO before the writer closes).
        self.shared.connected.store(false, Ordering::Release);
        if let Some(egress) = self.egress.lock().await.take() {
            egress.close();
        }

        // Take and cancel both tasks before awaiting either one, so lock
        // scheduling cannot delay the frame dispatcher's cancellation.
        let envelope_processor_handle = self.shared.envelope_processor_handle.lock().await.take();
        let frame_dispatcher_handle = self.shared.frame_dispatcher_handle.lock().await.take();
        if let Some(handle) = &envelope_processor_handle {
            handle.abort();
        }
        if let Some(handle) = &frame_dispatcher_handle {
            handle.abort();
        }

        // Dropping the envelope processor's frame receiver does not wake a
        // frame dispatcher blocked in `read()`: cancellation above is explicit.
        let frame_dispatcher_result = match frame_dispatcher_handle {
            Some(handle) => Some(handle.await),
            None => None,
        };
        let envelope_processor_result = match envelope_processor_handle {
            Some(handle) => Some(handle.await),
            None => None,
        };

        // Abort all inflight handler tasks
        {
            let mut inflight = self.shared.inflight.lock().await;
            inflight.abort_all();
            while inflight.join_next().await.is_some() {}
        }

        self.shared.pending.lock().await.clear();

        for (task, result) in [
            ("envelope processor", envelope_processor_result),
            ("frame dispatcher", frame_dispatcher_result),
        ] {
            if let Some(Err(error)) = result
                && !error.is_cancelled()
            {
                return Err(XacppError::Internal(format!(
                    "disconnect: {task} task failed: {error}"
                )));
            }
        }

        log::debug!("disconnect: socket transport disconnected");
        Ok(())
    }

    async fn send(
        &self,
        session_id: Option<&str>,
        payload: XacppRequest,
    ) -> Result<XacppResponse, XacppError> {
        let id = self.next_id();
        let envelope = XacppEnvelope::Request {
            id: id.clone(),
            session_id: session_id.map(String::from),
            payload,
        };
        let frame = Self::serialize_envelope(&envelope)?;

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.shared.pending.lock().await;
            pending.insert(id.clone(), PendingSlot::Respond(tx));
        }

        let egress = self.egress().await?;
        if let Err(e) = egress.send_acked(frame).await {
            self.shared.pending.lock().await.remove(&id);
            return Err(e);
        }

        match rx.await {
            Ok(response_payload) => Ok(response_payload),
            Err(_) => {
                log::warn!("send: oneshot cancelled for request {id}, peer likely disconnected");
                Err(XacppError::Closed)
            }
        }
    }

    async fn send_faf(
        &self,
        session_id: Option<&str>,
        payload: XacppRequest,
    ) -> Result<(), XacppError> {
        let id = self.next_id();
        let envelope = XacppEnvelope::Request {
            id: id.clone(),
            session_id: session_id.map(String::from),
            payload,
        };
        let frame = Self::serialize_envelope(&envelope)?;

        // Drop slot: the peer's ack is silently consumed on arrival.
        self.shared
            .pending
            .lock()
            .await
            .insert(id.clone(), PendingSlot::Drop);

        let egress = self.egress().await?;
        if let Err(e) = egress.send_faf(frame) {
            self.shared.pending.lock().await.remove(&id);
            return Err(e);
        }
        Ok(())
    }

    fn on_request(&self, handler: RequestHandler) -> Result<(), XacppError> {
        if self.shared.connected.load(Ordering::Acquire) {
            return Err(XacppError::AlreadyConnected);
        }
        let mut guard = self.shared.request_handler.try_write().map_err(|_| {
            XacppError::InvalidState(
                "on_request: request handler lock contention before connect".into(),
            )
        })?;
        *guard = Some(handler);
        Ok(())
    }

    fn closed(&self) -> watch::Receiver<bool> {
        self.closed_tx.subscribe()
    }
}

#[async_trait::async_trait]
impl TransferWiring for SocketTransport {
    async fn write_control_frame(&self, bytes: Vec<u8>) -> Result<(), XacppError> {
        let egress = self.egress().await?;
        egress.send_control(bytes)
    }

    async fn write_data_frame(&self, frame: Frame) -> Result<(), XacppError> {
        let egress = self.egress().await?;
        let wire = frame
            .encode()
            .map_err(|e| XacppError::Internal(e.to_string()))?;
        egress.send_faf(wire)
    }

    async fn on_transfer_activity(&self, handlers: Option<TransferActivityHandlers>) {
        *self.transfer_hooks.write().await = handlers;
    }
}
