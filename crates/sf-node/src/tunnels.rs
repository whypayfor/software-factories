//! Byte tunnels relayed between the node link and guest streams.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::{BufMut, Bytes, BytesMut};
use sf_core::ids::ComputerId;
use sf_proto::{
    guest::{GuestRequest, TerminalSize},
    node::{NodeMessage, TunnelTarget},
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    guest::{GuestConnections, GuestStream, GuestStreamHandle, StreamEvent},
    link::LinkOutgoing,
};

const TUNNEL_ID_LEN: usize = 8;
pub(crate) const TUNNEL_WINDOW_BYTES: u64 = 1024 * 1024;
const ACK_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct Tunnels {
    guests: Arc<GuestConnections>,
    outgoing: mpsc::Sender<LinkOutgoing>,
    state: Arc<Mutex<TunnelState>>,
    acks_supported: Arc<AtomicBool>,
    legacy_control_plane: Arc<AtomicBool>,
}

impl Tunnels {
    pub(crate) fn new(guests: Arc<GuestConnections>, outgoing: mpsc::Sender<LinkOutgoing>) -> Self {
        Self {
            guests,
            outgoing,
            state: Arc::new(Mutex::new(TunnelState {
                tunnels: HashMap::new(),
            })),
            acks_supported: Arc::new(AtomicBool::new(false)),
            legacy_control_plane: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn ack(&self, tunnel_id: u64, acked_bytes: u64) {
        self.acks_supported.store(true, Ordering::Release);
        self.legacy_control_plane.store(false, Ordering::Release);
        let gate = {
            let state = self.state.lock().expect("tunnel state mutex poisoned");
            state
                .tunnels
                .get(&tunnel_id)
                .map(|entry| Arc::clone(&entry.gate))
        };
        if let Some(gate) = gate {
            gate.ack(acked_bytes);
        }
    }

    pub(crate) async fn open(&self, tunnel_id: u64, computer_id: ComputerId, target: TunnelTarget) {
        match target {
            TunnelTarget::Terminal { argv, cols, rows } => {
                let stream = self
                    .guests
                    .exec(computer_id, argv, None, Some(TerminalSize { cols, rows }))
                    .await;
                match stream {
                    Ok(stream) => self.spawn(tunnel_id, TunnelKind::Terminal, stream),
                    Err(error) => {
                        self.send_closed(tunnel_id, Some(error.to_string())).await;
                    }
                }
            }
            TunnelTarget::Exec { argv, cwd } => {
                let stream = self.guests.exec(computer_id, argv, cwd, None).await;
                match stream {
                    Ok(stream) => self.spawn(tunnel_id, TunnelKind::Exec, stream),
                    Err(error) => {
                        self.send_closed(tunnel_id, Some(error.to_string())).await;
                    }
                }
            }
            TunnelTarget::Port { port } => {
                let stream = self.guests.tcp_connect(computer_id, port).await;
                match stream {
                    Ok(stream) => self.spawn(tunnel_id, TunnelKind::Port, stream),
                    Err(error) => {
                        self.send_closed(tunnel_id, Some(error.to_string())).await;
                    }
                }
            }
            TunnelTarget::Files => {
                let stream = self.guests.files(computer_id).await;
                match stream {
                    Ok(stream) => self.spawn(tunnel_id, TunnelKind::Files, stream),
                    Err(error) => {
                        self.send_closed(tunnel_id, Some(error.to_string())).await;
                    }
                }
            }
        }
    }

    pub(crate) async fn binary(&self, frame: &[u8]) {
        let Some((id_bytes, payload)) = frame.split_at_checked(TUNNEL_ID_LEN) else {
            tracing::warn!(len = frame.len(), "ignoring short tunnel frame");
            return;
        };
        let mut id = [0u8; TUNNEL_ID_LEN];
        id.copy_from_slice(id_bytes);
        let tunnel_id = u64::from_be_bytes(id);
        let handle = {
            let state = self.state.lock().expect("tunnel state mutex poisoned");
            state
                .tunnels
                .get(&tunnel_id)
                .map(|entry| entry.handle.clone())
        };
        let Some(handle) = handle else {
            return;
        };
        if let Err(error) = handle.send_data(Bytes::copy_from_slice(payload)).await {
            tracing::warn!(tunnel_id, error = %error, "failed to send tunnel data to guest");
        }
    }

    pub(crate) async fn resize(&self, tunnel_id: u64, cols: u16, rows: u16) {
        let handle = {
            let state = self.state.lock().expect("tunnel state mutex poisoned");
            state
                .tunnels
                .get(&tunnel_id)
                .map(|entry| entry.handle.clone())
        };
        let Some(handle) = handle else {
            return;
        };
        let request = GuestRequest::Resize {
            stream_id: handle.stream_id(),
            size: TerminalSize { cols, rows },
        };
        if let Err(error) = handle.send_request(request).await {
            tracing::warn!(tunnel_id, error = %error, "failed to resize tunnel terminal");
        }
    }

    pub(crate) async fn close(&self, tunnel_id: u64) {
        let entry = {
            let mut state = self.state.lock().expect("tunnel state mutex poisoned");
            state.tunnels.remove(&tunnel_id)
        };
        let Some(entry) = entry else {
            return;
        };
        entry.cancel.cancel();
        close_guest_stream(tunnel_id, &entry).await;
    }

    pub(crate) async fn close_all(&self) {
        let entries: Vec<(u64, TunnelEntry)> = {
            let mut state = self.state.lock().expect("tunnel state mutex poisoned");
            state.tunnels.drain().collect()
        };
        for (tunnel_id, entry) in entries {
            entry.cancel.cancel();
            close_guest_stream(tunnel_id, &entry).await;
        }
    }

    fn spawn(&self, tunnel_id: u64, kind: TunnelKind, stream: GuestStream) {
        let handle = stream.handle();
        let cancel = CancellationToken::new();
        let gate = Arc::new(FlowGate::new(
            Arc::clone(&self.acks_supported),
            Arc::clone(&self.legacy_control_plane),
        ));
        let entry = TunnelEntry {
            kind,
            handle,
            cancel: cancel.clone(),
            gate: Arc::clone(&gate),
        };
        let replaced = {
            let mut state = self.state.lock().expect("tunnel state mutex poisoned");
            state.tunnels.insert(tunnel_id, entry)
        };
        if let Some(replaced) = replaced {
            replaced.cancel.cancel();
        }
        let state = Arc::clone(&self.state);
        let outgoing = self.outgoing.clone();
        tokio::spawn(async move {
            pump_tunnel(tunnel_id, kind, stream, cancel, state, outgoing, gate).await;
        });
    }

    async fn send_closed(&self, tunnel_id: u64, error: Option<String>) {
        let _ = self
            .outgoing
            .send(LinkOutgoing::Message(NodeMessage::TunnelClosed {
                tunnel_id,
                error,
            }))
            .await;
    }
}

struct TunnelState {
    tunnels: HashMap<u64, TunnelEntry>,
}

struct TunnelEntry {
    kind: TunnelKind,
    handle: GuestStreamHandle,
    cancel: CancellationToken,
    gate: Arc<FlowGate>,
}

struct FlowGate {
    acked: AtomicU64,
    notify: Notify,
    acks_supported: Arc<AtomicBool>,
    legacy_control_plane: Arc<AtomicBool>,
}

impl FlowGate {
    fn new(acks_supported: Arc<AtomicBool>, legacy_control_plane: Arc<AtomicBool>) -> Self {
        Self {
            acked: AtomicU64::new(0),
            notify: Notify::new(),
            acks_supported,
            legacy_control_plane,
        }
    }

    fn ack(&self, acked_bytes: u64) {
        self.acked.fetch_max(acked_bytes, Ordering::AcqRel);
        self.notify.notify_one();
    }

    async fn wait_for_window(&self, sent: u64, cancel: &CancellationToken) -> bool {
        loop {
            if sent.saturating_sub(self.acked.load(Ordering::Acquire)) < TUNNEL_WINDOW_BYTES {
                return true;
            }
            if self.acks_supported.load(Ordering::Acquire) {
                tokio::select! {
                    _ = cancel.cancelled() => return false,
                    _ = self.notify.notified() => {}
                }
            } else if self.legacy_control_plane.load(Ordering::Acquire) {
                return true;
            } else {
                tokio::select! {
                    _ = cancel.cancelled() => return false,
                    _ = self.notify.notified() => {}
                    _ = tokio::time::sleep(ACK_FALLBACK_TIMEOUT) => {
                        if !self.acks_supported.load(Ordering::Acquire) {
                            self.legacy_control_plane.store(true, Ordering::Release);
                            return true;
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TunnelKind {
    Terminal,
    Exec,
    Port,
    Files,
}

async fn close_guest_stream(tunnel_id: u64, entry: &TunnelEntry) {
    match entry.kind {
        TunnelKind::Exec | TunnelKind::Terminal => {
            let request = GuestRequest::Signal {
                stream_id: entry.handle.stream_id(),
                signal: 9,
            };
            if let Err(error) = entry.handle.send_request(request).await {
                tracing::warn!(tunnel_id, error = %error, "failed to signal tunnel process");
            }
        }
        TunnelKind::Port => {
            if let Err(error) = entry.handle.send_data(Bytes::new()).await {
                tracing::warn!(tunnel_id, error = %error, "failed to close tunnel port stream");
            }
        }
        TunnelKind::Files => {
            let request = GuestRequest::CloseStream {
                stream_id: entry.handle.stream_id(),
            };
            if let Err(error) = entry.handle.send_request(request).await {
                tracing::warn!(tunnel_id, error = %error, "failed to close file session stream");
            }
        }
    }
    entry.handle.forget();
}

async fn pump_tunnel(
    tunnel_id: u64,
    kind: TunnelKind,
    mut stream: GuestStream,
    cancel: CancellationToken,
    state: Arc<Mutex<TunnelState>>,
    outgoing: mpsc::Sender<LinkOutgoing>,
    gate: Arc<FlowGate>,
) {
    let mut sent: u64 = 0;
    loop {
        if !gate.wait_for_window(sent, &cancel).await {
            break;
        }
        let event = tokio::select! {
            _ = cancel.cancelled() => break,
            event = stream.recv() => event,
        };
        match event {
            Some(StreamEvent::Data(data)) => {
                if matches!(kind, TunnelKind::Port | TunnelKind::Files) && data.is_empty() {
                    remove_tunnel(&state, tunnel_id);
                    stream.forget();
                    let _ = send_outgoing(
                        &outgoing,
                        &cancel,
                        LinkOutgoing::Message(NodeMessage::TunnelClosed {
                            tunnel_id,
                            error: None,
                        }),
                    )
                    .await;
                    break;
                }
                let len = data.len() as u64;
                let frame = encode_binary(tunnel_id, data);
                if !send_outgoing(&outgoing, &cancel, LinkOutgoing::Binary(frame)).await {
                    break;
                }
                sent = sent.saturating_add(len);
            }
            Some(StreamEvent::Exited { code }) => {
                remove_tunnel(&state, tunnel_id);
                stream.forget();
                let _ = send_outgoing(
                    &outgoing,
                    &cancel,
                    LinkOutgoing::Message(NodeMessage::TunnelExited { tunnel_id, code }),
                )
                .await;
                let _ = send_outgoing(
                    &outgoing,
                    &cancel,
                    LinkOutgoing::Message(NodeMessage::TunnelClosed {
                        tunnel_id,
                        error: None,
                    }),
                )
                .await;
                break;
            }
            Some(StreamEvent::Error(message)) => {
                remove_tunnel(&state, tunnel_id);
                stream.forget();
                let _ = send_outgoing(
                    &outgoing,
                    &cancel,
                    LinkOutgoing::Message(NodeMessage::TunnelClosed {
                        tunnel_id,
                        error: Some(message),
                    }),
                )
                .await;
                break;
            }
            None => {
                if cancel.is_cancelled() {
                    break;
                }
                remove_tunnel(&state, tunnel_id);
                stream.forget();
                let _ = send_outgoing(
                    &outgoing,
                    &cancel,
                    LinkOutgoing::Message(NodeMessage::TunnelClosed {
                        tunnel_id,
                        error: Some("guest link closed".to_owned()),
                    }),
                )
                .await;
                break;
            }
        }
    }
}

fn remove_tunnel(state: &Mutex<TunnelState>, tunnel_id: u64) {
    state
        .lock()
        .expect("tunnel state mutex poisoned")
        .tunnels
        .remove(&tunnel_id);
}

async fn send_outgoing(
    outgoing: &mpsc::Sender<LinkOutgoing>,
    cancel: &CancellationToken,
    item: LinkOutgoing,
) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        result = outgoing.send(item) => result.is_ok(),
    }
}

fn encode_binary(tunnel_id: u64, data: Bytes) -> Bytes {
    let mut buf = BytesMut::with_capacity(TUNNEL_ID_LEN + data.len());
    buf.put_u64(tunnel_id);
    buf.put_slice(&data);
    buf.freeze()
}
