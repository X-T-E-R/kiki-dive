//! Stateful RFB session management with route-scoped generation tracking,
//! RAII credential cleanup, canonical route resolution, readiness gating and
//! the PVE Unicode/QGA delivery gate.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::error::RemoteDriverError;
use crate::pve_qmp::{PveQmpBridge, UnicodeRoute, check_pve_unicode_support};
use crate::types::{CanonicalRouteIdentity, ConnectionPhase, SecretString};

use super::client::{
    Framebuffer, MAX_CLIPBOARD_BYTES, MAX_FRAMEBUFFER_PIXELS_DEFAULT, RfbAction, RfbActionBatch,
    RfbBatchResult, RfbClient, RfbClientOptions, RfbStepResult, RfbSupports, RfbTiming,
    is_ascii_only_text,
};
use super::passwords::RoutePasswordStore;
use super::transport::{
    ChildKillHandle, ChildStdioStream, assert_valid_pve_vmid, assert_valid_ssh_host,
    assert_valid_vnc_host, assert_valid_vnc_port, open_direct_tcp,
    open_pve_vncproxy_bridge_with_bin, open_ssh_vnc_tunnel_with_bin,
};

/// Concrete RFB byte stream: direct loopback/TCP sockets or a bridged SSH child
/// process (PVE `qm vncproxy` or OpenSSH `-W` tunnel).
pub enum RfbStream {
    Tcp(TcpStream),
    Child(ChildStdioStream),
}

impl AsyncRead for RfbStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Child(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RfbStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Child(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            Self::Child(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Child(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// Injectable async opener for tests or host-managed tunnels (SSH `-W`).
pub type TunnelOpener = Arc<
    dyn Fn(
            &CanonicalRouteIdentity,
            Duration,
        ) -> Pin<Box<dyn Future<Output = Result<RfbStream, RemoteDriverError>> + Send>>
        + Send
        + Sync,
>;

/// Injectable async opener for the PVE `qm vncproxy` bridge; returns the RFB
/// stream plus the one-time VNC ticket password.
pub type PveBridgeOpener = Arc<
    dyn Fn(
            &CanonicalRouteIdentity,
            Duration,
        ) -> Pin<
            Box<dyn Future<Output = Result<(RfbStream, SecretString), RemoteDriverError>> + Send>,
        > + Send
        + Sync,
>;

/// Guest-side PVE capabilities supplied by the caller (from QGA probe /
/// `PveStatus`) for the fail-closed Unicode gate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PveGuestCapabilities {
    pub vdagent_configured: bool,
    pub vdagent_connected: bool,
    pub qga_available: bool,
    pub os_type: Option<String>,
    pub is_legacy_nt5: bool,
}

/// Session manager configuration.
#[derive(Clone, Debug)]
pub struct RfbSessionConfig {
    pub connect_timeout: Duration,
    pub banner_timeout: Duration,
    pub initial_frame_timeout: Duration,
    pub ssh_connect_timeout_sec: u64,
    pub ssh_binary: String,
    pub max_clipboard_bytes: usize,
    pub max_framebuffer_pixels: u64,
    pub timing: RfbTiming,
    pub wait_for_initial_frame_on_connect: bool,
}

impl Default for RfbSessionConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            banner_timeout: Duration::from_secs(10),
            initial_frame_timeout: Duration::from_millis(4_000),
            ssh_connect_timeout_sec: 8,
            ssh_binary: "ssh".to_owned(),
            max_clipboard_bytes: MAX_CLIPBOARD_BYTES,
            max_framebuffer_pixels: MAX_FRAMEBUFFER_PIXELS_DEFAULT,
            timing: RfbTiming::default(),
            wait_for_initial_frame_on_connect: true,
        }
    }
}

/// Point-in-time snapshot of a live RFB session.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RfbSessionInfo {
    pub route: CanonicalRouteIdentity,
    pub target_id: String,
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub desktop_name: String,
    pub supports: RfbSupports,
    pub geometry_rev: u64,
    pub frame_seq: u64,
    pub phase: ConnectionPhase,
    pub ready: bool,
}

type SessionMap = HashMap<CanonicalRouteIdentity, RfbSessionEntry>;

struct RfbSessionEntry {
    generation: u64,
    client: Arc<RfbClient<RfbStream>>,
    kill_handle: Option<ChildKillHandle>,
}

fn lock_passwords(store: &StdMutex<RoutePasswordStore>) -> std::sync::MutexGuard<'_, RoutePasswordStore> {
    match store.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn lock_sessions(sessions: &StdMutex<SessionMap>) -> std::sync::MutexGuard<'_, SessionMap> {
    match sessions.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// RAII credential guard: if dropped while armed (cancelled connect, handshake
/// failure, initial-frame timeout, new-generation teardown), the stored VNC
/// password for `(route, generation)` is scrubbed immediately.
pub struct ConnectionPasswordGuard {
    store: Arc<StdMutex<RoutePasswordStore>>,
    route: CanonicalRouteIdentity,
    generation: u64,
    armed: bool,
}

impl ConnectionPasswordGuard {
    fn new(
        store: Arc<StdMutex<RoutePasswordStore>>,
        route: CanonicalRouteIdentity,
        generation: u64,
    ) -> Self {
        Self {
            store,
            route,
            generation,
            armed: true,
        }
    }

    pub fn arm(&mut self) {
        self.armed = true;
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for ConnectionPasswordGuard {
    fn drop(&mut self) {
        if self.armed {
            lock_passwords(&self.store).clear_generation(&self.route, self.generation);
        }
    }
}

/// Owns live RFB sessions and their in-memory route credentials.
///
/// The session map is shared with each client's `on_disconnect` hook so a
/// passive EOF drops the lost session entry (and with it the client's cached
/// password copy and bridge handles) immediately instead of retaining it
/// until an explicit teardown.
pub struct RfbSessionManager {
    config: RfbSessionConfig,
    next_generation: AtomicU64,
    sessions: Arc<StdMutex<SessionMap>>,
    passwords: Arc<StdMutex<RoutePasswordStore>>,
    pve_caps: StdMutex<HashMap<CanonicalRouteIdentity, PveGuestCapabilities>>,
    pve_bridge: Option<Arc<PveQmpBridge>>,
    tunnel_opener: Option<TunnelOpener>,
    pve_bridge_opener: Option<PveBridgeOpener>,
}

impl Drop for RfbSessionManager {
    fn drop(&mut self) {
        // Drain under the lock, drop outside it: dropping an entry drops its
        // RfbClient whose disconnect hook re-enters the session map.
        let drained: Vec<RfbSessionEntry> = {
            let mut map = lock_sessions(&self.sessions);
            map.drain().map(|(_, entry)| entry).collect()
        };
        drop(drained);
    }
}

impl Default for RfbSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RfbSessionManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(RfbSessionConfig::default())
    }

    #[must_use]
    pub fn with_config(config: RfbSessionConfig) -> Self {
        Self {
            config,
            next_generation: AtomicU64::new(0),
            sessions: Arc::new(StdMutex::new(HashMap::new())),
            passwords: Arc::new(StdMutex::new(RoutePasswordStore::new())),
            pve_caps: StdMutex::new(HashMap::new()),
            pve_bridge: None,
            tunnel_opener: None,
            pve_bridge_opener: None,
        }
    }

    #[must_use]
    pub fn config(&self) -> &RfbSessionConfig {
        &self.config
    }

    #[must_use]
    pub fn config_mut(&mut self) -> &mut RfbSessionConfig {
        &mut self.config
    }

    /// Allocates the next monotonic session generation (starting at 1) without
    /// requiring an exclusive `&mut self` lock across unrelated routes.
    pub fn allocate_generation_shared(&self) -> u64 {
        loop {
            let cur = self.next_generation.load(Ordering::Relaxed);
            let next = cur.wrapping_add(1).max(1);
            if self
                .next_generation
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    /// Allocates the next monotonic session generation (starting at 1).
    pub fn allocate_generation(&mut self) -> u64 {
        self.allocate_generation_shared()
    }

    pub fn password_store(&self) -> std::sync::MutexGuard<'_, RoutePasswordStore> {
        lock_passwords(&self.passwords)
    }

    pub fn password_store_mut(&mut self) -> std::sync::MutexGuard<'_, RoutePasswordStore> {
        lock_passwords(&self.passwords)
    }

    /// Shared handle to the in-memory route password store, for independent
    /// observation while a connect future is still in flight.
    #[must_use]
    pub fn password_store_handle(&self) -> Arc<StdMutex<RoutePasswordStore>> {
        Arc::clone(&self.passwords)
    }

    /// Stores a VNC password under `(route, generation)` in memory only.
    pub fn store_vnc_password(
        &mut self,
        route: &CanonicalRouteIdentity,
        generation: u64,
        password: SecretString,
    ) {
        lock_passwords(&self.passwords).store(route.clone(), generation, password);
    }

    #[must_use]
    pub fn has_password(&self, route: &CanonicalRouteIdentity, generation: u64) -> bool {
        lock_passwords(&self.passwords).contains(route, generation)
    }

    /// Registers guest capabilities for a PVE route using interior synchronization
    /// so concurrent routes are never blocked during connect/probe.
    pub fn set_pve_guest_capabilities_shared(
        &self,
        route: &CanonicalRouteIdentity,
        caps: PveGuestCapabilities,
    ) {
        self.pve_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(route.clone(), caps);
    }

    /// Registers guest capabilities for a PVE route (used by the Unicode gate).
    pub fn set_pve_guest_capabilities(
        &mut self,
        route: &CanonicalRouteIdentity,
        caps: PveGuestCapabilities,
    ) {
        self.set_pve_guest_capabilities_shared(route, caps);
    }

    /// Returns the last probed guest-side PVE capabilities recorded for `route`, if any.
    #[must_use]
    pub fn pve_guest_capabilities(
        &self,
        route: &CanonicalRouteIdentity,
    ) -> Option<PveGuestCapabilities> {
        self.pve_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(route)
            .cloned()
    }

    /// Attaches the QMP/QGA bridge used for PVE QGA clipboard delivery.
    pub fn set_pve_qmp_bridge(&mut self, bridge: Arc<PveQmpBridge>) {
        self.pve_bridge = Some(bridge);
    }

    /// Installs a custom tunnel opener (used for host-managed SSH or tests).
    pub fn set_tunnel_opener(&mut self, opener: TunnelOpener) {
        self.tunnel_opener = Some(opener);
    }

    /// Installs a custom PVE bridge opener.
    pub fn set_pve_bridge_opener(&mut self, opener: PveBridgeOpener) {
        self.pve_bridge_opener = Some(opener);
    }

    #[must_use]
    pub fn session_generation(&self, route: &CanonicalRouteIdentity) -> Option<u64> {
        let (client, generation) = {
            let map = lock_sessions(&self.sessions);
            let entry = map.get(route)?;
            (Arc::clone(&entry.client), entry.generation)
        };
        if client.is_connected() {
            Some(generation)
        } else {
            None
        }
    }

    #[must_use]
    pub fn is_connected(&self, route: &CanonicalRouteIdentity) -> bool {
        self.client(route).is_some()
    }

    #[must_use]
    pub fn client(
        &self,
        route: &CanonicalRouteIdentity,
    ) -> Option<Arc<RfbClient<RfbStream>>> {
        let client = lock_sessions(&self.sessions)
            .get(route)
            .map(|entry| Arc::clone(&entry.client))?;
        if client.is_connected() {
            Some(client)
        } else {
            None
        }
    }

    /// Number of retained session slots (live or not yet reaped). Passive EOF
    /// removes the lost slot via its disconnect hook, so this drops without a
    /// later explicit teardown.
    #[must_use]
    pub fn session_count(&self) -> usize {
        lock_sessions(&self.sessions).len()
    }

    #[must_use]
    pub fn active_routes(&self) -> Vec<CanonicalRouteIdentity> {
        let clients: Vec<(CanonicalRouteIdentity, Arc<RfbClient<RfbStream>>)> = lock_sessions(
            &self.sessions,
        )
        .iter()
        .map(|(route, entry)| (route.clone(), Arc::clone(&entry.client)))
        .collect();
        clients
            .into_iter()
            .filter(|(_, client)| client.is_connected())
            .map(|(route, _)| route)
            .collect()
    }

    fn client_options(
        &self,
        target_id: String,
        password: Option<SecretString>,
        on_disconnect: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> RfbClientOptions {
        RfbClientOptions {
            target_id,
            shared: true,
            password,
            max_clipboard_bytes: self.config.max_clipboard_bytes,
            max_framebuffer_pixels: self.config.max_framebuffer_pixels,
            timing: self.config.timing,
            request_canonical_pixel_format: true,
            on_disconnect,
        }
    }

    /// Completes the RFB handshake on an already-opened byte stream, optionally
    /// waiting for the first real pixel frame, and records the live session.
    async fn install(
        &self,
        route: CanonicalRouteIdentity,
        stream: RfbStream,
        kill_handle: Option<ChildKillHandle>,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        let generation = self.allocate_generation_shared();
        if let Some(pw) = password.as_ref() {
            lock_passwords(&self.passwords).store(route.clone(), generation, pw.clone());
        }
        let mut guard =
            ConnectionPasswordGuard::new(Arc::clone(&self.passwords), route.clone(), generation);

        let store_for_hook = Arc::clone(&self.passwords);
        let sessions_for_hook = Arc::clone(&self.sessions);
        let route_for_hook = route.clone();
        // Synchronized under `sessions_for_hook` so a peer EOF arriving right
        // after the initial frame (before `sessions.insert`) can never leave a
        // dead `Lost` slot stranded in `self.sessions`.
        let hook_disconnected = Arc::new(AtomicBool::new(false));
        let hook_disconnected_for_cb = Arc::clone(&hook_disconnected);
        let on_disconnect: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            lock_passwords(&store_for_hook).clear_generation(&route_for_hook, generation);
            let stale = {
                let mut map = lock_sessions(&sessions_for_hook);
                hook_disconnected_for_cb.store(true, Ordering::SeqCst);
                if map
                    .get(&route_for_hook)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    map.remove(&route_for_hook)
                } else {
                    None
                }
            };
            // Drop outside the map lock: dropping RfbClient re-enters the
            // disconnect hook (idempotent) and must never deadlock.
            drop(stale);
        });
        let target_id = route.target_id();
        let options = self.client_options(target_id, password, Some(on_disconnect));
        let client = match RfbClient::connect(stream, options).await {
            Ok(client) => client,
            Err(err) => {
                if let Some(handle) = kill_handle {
                    handle.terminate();
                }
                return Err(err);
            }
        };
        if self.config.wait_for_initial_frame_on_connect {
            match client
                .wait_for_initial_frame(self.config.initial_frame_timeout)
                .await
            {
                Ok(fb) if fb.frame_seq > 0 => {}
                Ok(_) => {
                    if let Some(handle) = kill_handle {
                        handle.terminate();
                    }
                    client.close().await;
                    return Err(RemoteDriverError::Timeout {
                        operation: format!("rfb_initial_frame:{}", route.target_id()),
                        timeout_ms: self.config.initial_frame_timeout.as_millis() as u64,
                    });
                }
                Err(RemoteDriverError::Timeout { .. })
                    if client.is_connected() && client.frame_seq().await > 0 =>
                {
                    // Some real pixels landed but the full framebuffer is not
                    // covered yet: keep the session in Verifying (not Ready);
                    // the readiness gate rejects input until coverage completes.
                }
                Err(err) => {
                    if let Some(handle) = kill_handle {
                        handle.terminate();
                    }
                    client.close().await;
                    return Err(err);
                }
            }
        }
        let mut info = snapshot_info(&route, generation, &client).await;
        let client = Arc::new(client);
        let mut dead_session: Option<(Arc<RfbClient<RfbStream>>, Option<ChildKillHandle>)> = None;
        let replaced = {
            let mut map = lock_sessions(&self.sessions);
            if hook_disconnected.load(Ordering::SeqCst) || !client.is_connected() {
                // Disconnect fired before install could publish this slot:
                // never insert a dead Lost entry into `sessions`.
                dead_session = Some((client, kill_handle));
                None
            } else {
                guard.disarm();
                map.insert(
                    route.clone(),
                    RfbSessionEntry {
                        generation,
                        client,
                        kill_handle,
                    },
                )
            }
        };
        drop(replaced);
        if let Some((dead_client, dead_handle)) = dead_session {
            lock_passwords(&self.passwords).clear_generation(&route, generation);
            if let Some(handle) = dead_handle {
                handle.terminate();
            }
            dead_client.close().await;
            drop(dead_client);
            info.phase = ConnectionPhase::Lost;
            info.ready = false;
            return Ok(info);
        }
        Ok(info)
    }

    /// Connects directly to a VNC endpoint without holding an exclusive manager lock.
    pub async fn connect_direct_shared(
        &self,
        host: &str,
        port: u16,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        let valid_host = assert_valid_vnc_host(host)?;
        let valid_port = assert_valid_vnc_port(port)?;
        let route = CanonicalRouteIdentity::DirectVnc {
            host: valid_host.clone(),
            port: valid_port,
        };
        self.teardown_route(&route).await;
        let stream = open_direct_tcp(&valid_host, valid_port, self.config.connect_timeout).await?;
        self.install(route, RfbStream::Tcp(stream), None, password)
            .await
    }

    /// Connects directly to a VNC endpoint (normally loopback or LAN).
    pub async fn connect_direct(
        &mut self,
        host: &str,
        port: u16,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        self.connect_direct_shared(host, port, password).await
    }

    /// Opens an OpenSSH `-W` tunnel and performs the RFB session over it without
    /// holding an exclusive manager lock across unrelated routes.
    pub async fn connect_ssh_tunnel_shared(
        &self,
        ssh_host: &str,
        vnc_host: &str,
        vnc_port: u16,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        let valid_ssh = assert_valid_ssh_host(ssh_host)?;
        let valid_vnc = assert_valid_vnc_host(vnc_host)?;
        let valid_port = assert_valid_vnc_port(vnc_port)?;
        let route = CanonicalRouteIdentity::SshTunnelVnc {
            ssh_host: valid_ssh.clone(),
            vnc_host: valid_vnc.clone(),
            vnc_port: valid_port,
        };
        self.teardown_route(&route).await;
        let opener = self.tunnel_opener.clone();
        if let Some(opener) = opener {
            let stream = opener(&route, self.config.banner_timeout).await?;
            return self.install(route, stream, None, password).await;
        }
        let (stream, _banner) = open_ssh_vnc_tunnel_with_bin(
            &self.config.ssh_binary,
            &valid_ssh,
            &valid_vnc,
            valid_port,
            self.config.ssh_connect_timeout_sec,
            self.config.banner_timeout,
        )
        .await?;
        let kill_handle = stream.kill_handle();
        self.install(
            route,
            RfbStream::Child(stream),
            Some(kill_handle),
            password,
        )
        .await
    }

    /// Opens an OpenSSH `-W` tunnel and performs the RFB session over it.
    pub async fn connect_ssh_tunnel(
        &mut self,
        ssh_host: &str,
        vnc_host: &str,
        vnc_port: u16,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        self.connect_ssh_tunnel_shared(ssh_host, vnc_host, vnc_port, password)
            .await
    }

    /// Opens a Proxmox VE `qm vncproxy` bridge without holding an exclusive manager lock.
    pub async fn connect_pve_shared(
        &self,
        ssh_host: &str,
        vmid: u64,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        let valid_ssh = assert_valid_ssh_host(ssh_host)?;
        let valid_vmid = assert_valid_pve_vmid(vmid)?;
        let route = CanonicalRouteIdentity::PveVncProxy {
            ssh_host: valid_ssh.clone(),
            vmid: valid_vmid,
        };
        self.teardown_route(&route).await;
        let opener = self.pve_bridge_opener.clone();
        if let Some(opener) = opener {
            let (stream, ticket) = opener(&route, self.config.banner_timeout).await?;
            return self.install(route, stream, None, Some(ticket)).await;
        }
        let (stream, ticket, _banner) = open_pve_vncproxy_bridge_with_bin(
            &self.config.ssh_binary,
            &valid_ssh,
            valid_vmid,
            self.config.ssh_connect_timeout_sec,
            self.config.banner_timeout,
        )
        .await?;
        let kill_handle = stream.kill_handle();
        self.install(
            route,
            RfbStream::Child(stream),
            Some(kill_handle),
            Some(ticket),
        )
        .await
    }

    /// Opens a Proxmox VE `qm vncproxy` bridge, captures the one-time VNC
    /// ticket into the in-memory password store, and completes the RFB session.
    pub async fn connect_pve(
        &mut self,
        ssh_host: &str,
        vmid: u64,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        self.connect_pve_shared(ssh_host, vmid).await
    }

    /// Resolves a caller-supplied target ID against the currently active
    /// canonical routes (exact match wins; ambiguous short VNC IDs fail).
    pub fn resolve_route(
        &self,
        target_id: &str,
    ) -> Result<CanonicalRouteIdentity, RemoteDriverError> {
        let known = self.active_routes();
        match CanonicalRouteIdentity::resolve_known(target_id, &known) {
            Ok(route) => Ok(route.clone()),
            Err(RemoteDriverError::NotFound(_)) => {
                CanonicalRouteIdentity::parse_target_id(target_id)
            }
            Err(err) => Err(err),
        }
    }

    /// Dispatches by canonical target ID (`vnc:...`, `vnc:...@ssh:...`,
    /// `pve:...`).
    pub async fn connect_target_id(
        &mut self,
        target_id: &str,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        let route = self.resolve_route(target_id)?;
        self.connect_route(&route, password).await
    }

    /// Connects a canonical route identity without holding an exclusive manager lock.
    pub async fn connect_route_shared(
        &self,
        route: &CanonicalRouteIdentity,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        match route {
            CanonicalRouteIdentity::DirectVnc { host, port } => {
                self.connect_direct_shared(host, *port, password).await
            }
            CanonicalRouteIdentity::SshTunnelVnc {
                ssh_host,
                vnc_host,
                vnc_port,
            } => {
                self.connect_ssh_tunnel_shared(ssh_host, vnc_host, *vnc_port, password)
                    .await
            }
            CanonicalRouteIdentity::PveVncProxy { ssh_host, vmid } => {
                self.connect_pve_shared(ssh_host, *vmid).await
            }
        }
    }

    /// Connects a canonical route identity.
    pub async fn connect_route(
        &mut self,
        route: &CanonicalRouteIdentity,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        self.connect_route_shared(route, password).await
    }

    /// Reconnects a canonical route, reusing a supplied password for
    /// direct/tunneled VNC routes.
    pub async fn reconnect_route(
        &mut self,
        route: &CanonicalRouteIdentity,
        password: Option<SecretString>,
    ) -> Result<RfbSessionInfo, RemoteDriverError> {
        self.connect_route_shared(route, password).await
    }

    async fn teardown_route(&self, route: &CanonicalRouteIdentity) {
        let removed = lock_sessions(&self.sessions).remove(route);
        if let Some(mut entry) = removed {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                entry.client.release_all_inputs(),
            )
            .await;
            if let Some(handle) = entry.kill_handle.take() {
                handle.terminate();
            }
            entry.client.close().await;
        }
        lock_passwords(&self.passwords).clear_route(route);
    }

    /// Tears down a session without requiring an exclusive manager lock.
    pub async fn disconnect_shared(
        &self,
        route: &CanonicalRouteIdentity,
    ) -> Result<(), RemoteDriverError> {
        self.teardown_route(route).await;
        Ok(())
    }

    /// Tears down a session, kills any bridge process tree, and scrubs all
    /// stored credentials for the route. Idempotent when no session exists.
    pub async fn disconnect(
        &mut self,
        route: &CanonicalRouteIdentity,
    ) -> Result<(), RemoteDriverError> {
        self.disconnect_shared(route).await
    }

    /// Disconnects every active session and clears every stored credential.
    pub async fn disconnect_all(&mut self) {
        let routes: Vec<CanonicalRouteIdentity> = {
            let map = lock_sessions(&self.sessions);
            map.keys().cloned().collect()
        };
        for route in routes {
            self.teardown_route(&route).await;
        }
        lock_passwords(&self.passwords).clear_all();
    }

    /// Executes an input/action batch on the session for `route`.
    ///
    /// Readiness gate: a session that has not received a real pixel frame for
    /// its current geometry (`ConnectionPhase::Verifying` / `Lost`) rejects all
    /// input with `NotDispatched`.
    ///
    /// PVE gate: on `pve:<host>:<vmid>` routes, clipboard and non-ASCII text
    /// actions require either a negotiated RFB ExtendedClipboard with a
    /// connected vdagent, or an attached QMP/QGA bridge; otherwise they fail
    /// closed with `UnicodeInputUnsupported` before any wire byte.
    pub async fn execute_actions(
        &self,
        route: &CanonicalRouteIdentity,
        batch: &RfbActionBatch,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        self.execute_actions_inner(route, batch, None).await
    }

    /// Executes an action batch while observing `abort_rx` before every wire
    /// segment and sleep so Human takeover / emergency stop interrupts mid-drag
    /// immediately and releases held inputs in-place.
    pub async fn execute_actions_with_abort(
        &self,
        route: &CanonicalRouteIdentity,
        batch: &RfbActionBatch,
        abort_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        self.execute_actions_inner(route, batch, Some(abort_rx))
            .await
    }

    async fn execute_actions_inner(
        &self,
        route: &CanonicalRouteIdentity,
        batch: &RfbActionBatch,
        abort_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        if abort_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!("control_revoked: RFB action aborted before dispatch on {}", route.target_id()),
            });
        }
        let Some(client) = self.client(route) else {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!("no active RFB session for {}", route.target_id()),
            });
        };
        let Some(batch_geometry_rev) = client.ready_geometry_rev().await else {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!(
                    "RFB session for {} is not ready (awaiting real pixel frame for current geometry)",
                    route.target_id()
                ),
            });
        };
        if let CanonicalRouteIdentity::PveVncProxy { ssh_host, vmid } = route {
            let needs_gate = batch.actions.iter().any(|action| match action {
                RfbAction::ClipboardSet { .. } => true,
                RfbAction::Text { text, .. } => !is_ascii_only_text(text),
                _ => false,
            });
            if needs_gate {
                let supports = client.supports().await;
                let caps = self
                    .pve_caps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(route)
                    .cloned()
                    .unwrap_or_default();
                let verdict = check_pve_unicode_support(
                    &route.target_id(),
                    supports.extended_clipboard && supports.unicode_clipboard,
                    caps.vdagent_configured,
                    caps.vdagent_connected,
                    caps.qga_available,
                )?;
                match verdict {
                    UnicodeRoute::RfbExtendedClipboard => {
                        return match abort_rx {
                            Some(rx) => {
                                client
                                    .execute_actions_in_geometry_rev_with_abort(
                                        batch,
                                        batch_geometry_rev,
                                        rx,
                                    )
                                    .await
                            }
                            None => {
                                client
                                    .execute_actions_in_geometry_rev(batch, batch_geometry_rev)
                                    .await
                            }
                        };
                    }
                    UnicodeRoute::QgaGuestAgent => {
                        let Some(bridge) = self.pve_bridge.as_ref() else {
                            return Err(RemoteDriverError::Unsupported(
                                "PVE QGA clipboard route requires an attached PveQmpBridge"
                                    .to_owned(),
                            ));
                        };
                        return Self::execute_pve_qga_actions(
                            &client,
                            bridge,
                            ssh_host,
                            *vmid,
                            &route.target_id(),
                            self.config.max_clipboard_bytes,
                            &caps,
                            batch_geometry_rev,
                            batch,
                            abort_rx,
                        )
                        .await;
                    }
                }
            }
        }
        match abort_rx {
            Some(rx) => {
                client
                    .execute_actions_in_geometry_rev_with_abort(batch, batch_geometry_rev, rx)
                    .await
            }
            None => {
                client
                    .execute_actions_in_geometry_rev(batch, batch_geometry_rev)
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_pve_qga_actions(
        client: &RfbClient<RfbStream>,
        bridge: &Arc<PveQmpBridge>,
        ssh_host: &str,
        vmid: u64,
        target_id: &str,
        max_clipboard_bytes: usize,
        caps: &PveGuestCapabilities,
        batch_geometry_rev: u64,
        batch: &RfbActionBatch,
        abort_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        // R4: preflight the entire mixed batch BEFORE the first side effect.
        // A later invalid argument (e.g. an unsupported key name) must reject
        // the whole batch as NotDispatched without touching the guest clipboard.
        for action in &batch.actions {
            RfbClient::<RfbStream>::validate_action_syntax(action, max_clipboard_bytes)?;
        }
        let mut step_results = Vec::with_capacity(batch.actions.len());
        let mut completed_steps = 0usize;
        let mut side_effects = false;
        let is_aborted = || abort_rx.as_ref().is_some_and(|rx| *rx.borrow());
        let fail = |completed_steps: usize, side_effects: bool, err: RemoteDriverError| {
            if completed_steps > 0 || side_effects {
                RemoteDriverError::UnknownDelivery {
                    reason: format!(
                        "PVE QGA batch failed after partial side effects on {target_id}; remaining actions were NOT replayed: {err}"
                    ),
                    completed_steps,
                    replay_suppressed: true,
                }
            } else {
                err
            }
        };
        let wait_aborted = |rx: Option<tokio::sync::watch::Receiver<bool>>| async move {
            let Some(mut rx) = rx else {
                std::future::pending::<()>().await;
                return;
            };
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        for (idx, action) in batch.actions.iter().enumerate() {
            if is_aborted() {
                return Err(fail(
                    completed_steps,
                    side_effects,
                    RemoteDriverError::NotDispatched {
                        reason: format!(
                            "control_revoked: PVE QGA action aborted before step {idx} on {target_id}"
                        ),
                    },
                ));
            }
            match action {
                RfbAction::ClipboardSet { text } => {
                    let result = tokio::select! {
                        biased;
                        () = wait_aborted(abort_rx.clone()) => {
                            return Err(fail(
                                completed_steps,
                                true,
                                RemoteDriverError::Cancelled {
                                    operation: format!(
                                        "control_revoked: PVE QGA clipboard_set aborted on {target_id}"
                                    ),
                                },
                            ));
                        }
                        res = bridge.qga_clipboard_set(
                            ssh_host,
                            vmid,
                            text,
                            caps.os_type.as_deref(),
                            Some(caps.is_legacy_nt5),
                        ) => match res {
                            Ok(result) => result,
                            Err(err) => return Err(fail(completed_steps, side_effects, err)),
                        }
                    };
                    if !result.ok {
                        return Err(fail(
                            completed_steps,
                            side_effects,
                            RemoteDriverError::ExecutionFailed(
                                "PVE QGA clipboard_set was not confirmed (ok=false)".to_owned(),
                            ),
                        ));
                    }
                    side_effects = true;
                    completed_steps += 1;
                    step_results.push(RfbStepResult {
                        index: idx,
                        kind: "clipboard_set".to_owned(),
                        detail: Some(format!("clipboard_set(bytes={})", text.len())),
                    });
                }
                RfbAction::Text { text, submit } if !is_ascii_only_text(text) => {
                    let result = tokio::select! {
                        biased;
                        () = wait_aborted(abort_rx.clone()) => {
                            return Err(fail(
                                completed_steps,
                                true,
                                RemoteDriverError::Cancelled {
                                    operation: format!(
                                        "control_revoked: PVE QGA clipboard_set aborted on {target_id}"
                                    ),
                                },
                            ));
                        }
                        res = bridge.qga_clipboard_set(
                            ssh_host,
                            vmid,
                            text,
                            caps.os_type.as_deref(),
                            Some(caps.is_legacy_nt5),
                        ) => match res {
                            Ok(result) => result,
                            Err(err) => return Err(fail(completed_steps, side_effects, err)),
                        }
                    };
                    if !result.ok {
                        return Err(fail(
                            completed_steps,
                            side_effects,
                            RemoteDriverError::ExecutionFailed(
                                "PVE QGA clipboard_set was not confirmed (ok=false)".to_owned(),
                            ),
                        ));
                    }
                    // The guest clipboard has been overwritten: from here on
                    // this batch carries a real guest side effect.
                    side_effects = true;
                    if is_aborted() {
                        return Err(fail(
                            completed_steps,
                            true,
                            RemoteDriverError::Cancelled {
                                operation: format!(
                                    "control_revoked: PVE QGA paste aborted after clipboard_set on {target_id}"
                                ),
                            },
                        ));
                    }
                    let mut paste_actions = vec![RfbAction::Key {
                        keys: "Ctrl+v".to_owned(),
                    }];
                    if *submit {
                        paste_actions.push(RfbAction::Key {
                            keys: "Enter".to_owned(),
                        });
                    }
                    let paste_batch = RfbActionBatch { actions: paste_actions, owner_id: batch.owner_id.clone() };
                    let delegated_res = match abort_rx.clone() {
                        Some(rx) => {
                            client
                                .execute_actions_in_geometry_rev_with_abort(
                                    &paste_batch,
                                    batch_geometry_rev,
                                    rx,
                                )
                                .await
                        }
                        None => {
                            client
                                .execute_actions_in_geometry_rev(&paste_batch, batch_geometry_rev)
                                .await
                        }
                    };
                    let delegated = match delegated_res {
                        Ok(delegated) => delegated,
                        Err(err) => return Err(fail(completed_steps, side_effects, err)),
                    };
                    for mut step in delegated.step_results {
                        step.index = idx;
                        step_results.push(step);
                    }
                    completed_steps += 1;
                }
                other => {
                    let single_batch = RfbActionBatch { actions: vec![other.clone()], owner_id: batch.owner_id.clone() };
                    let delegated_res = match abort_rx.clone() {
                        Some(rx) => {
                            client
                                .execute_actions_in_geometry_rev_with_abort(
                                    &single_batch,
                                    batch_geometry_rev,
                                    rx,
                                )
                                .await
                        }
                        None => {
                            client
                                .execute_actions_in_geometry_rev(&single_batch, batch_geometry_rev)
                                .await
                        }
                    };
                    let delegated = match delegated_res {
                        Ok(delegated) => delegated,
                        Err(err) => return Err(fail(completed_steps, side_effects, err)),
                    };
                    side_effects |= delegated.bytes_sent;
                    completed_steps += 1;
                    if let Some(mut step) = delegated.step_results.into_iter().next() {
                        step.index = idx;
                        step_results.push(step);
                    }
                }
            }
        }
        Ok(RfbBatchResult {
            outcome: crate::types::DeliveryOutcome::Accepted,
            completed_steps,
            step_results,
            bytes_sent: side_effects,
        })
    }

    pub async fn framebuffer(&self, route: &CanonicalRouteIdentity) -> Option<Framebuffer> {
        Some(self.client(route)?.framebuffer().await)
    }

    pub async fn shared_framebuffer(
        &self,
        route: &CanonicalRouteIdentity,
    ) -> Option<crate::rfb::SharedFramebuffer> {
        Some(self.client(route)?.shared_framebuffer().await)
    }

    pub async fn supports(&self, route: &CanonicalRouteIdentity) -> Option<RfbSupports> {
        Some(self.client(route)?.supports().await)
    }

    pub async fn desktop_name(&self, route: &CanonicalRouteIdentity) -> Option<String> {
        Some(self.client(route)?.desktop_name().await)
    }

    pub async fn session_info(
        &self,
        route: &CanonicalRouteIdentity,
    ) -> Option<RfbSessionInfo> {
        let (client, generation) = {
            let map = lock_sessions(&self.sessions);
            let entry = map.get(route)?;
            (Arc::clone(&entry.client), entry.generation)
        };
        if !client.is_connected() {
            return None;
        }
        Some(snapshot_info(route, generation, &client).await)
    }

    pub async fn wait_for_initial_frame(
        &self,
        route: &CanonicalRouteIdentity,
        timeout: Duration,
    ) -> Result<Framebuffer, RemoteDriverError> {
        let Some(client) = self.client(route) else {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!("no active RFB session for {}", route.target_id()),
            });
        };
        client.wait_for_initial_frame(timeout).await
    }
}

async fn snapshot_info(
    route: &CanonicalRouteIdentity,
    generation: u64,
    client: &RfbClient<RfbStream>,
) -> RfbSessionInfo {
    let meta = client.framebuffer_meta().await;
    let supports = client.supports().await;
    let desktop_name = client.desktop_name().await;
    let ready = client.is_ready().await;
    let connected = client.is_connected();
    let phase = if !connected {
        ConnectionPhase::Lost
    } else if ready {
        ConnectionPhase::Ready
    } else {
        ConnectionPhase::Verifying
    };
    RfbSessionInfo {
        route: route.clone(),
        target_id: route.target_id(),
        generation,
        width: meta.width,
        height: meta.height,
        desktop_name,
        supports,
        geometry_rev: meta.geometry_rev,
        frame_seq: meta.frame_seq,
        phase,
        ready,
    }
}
