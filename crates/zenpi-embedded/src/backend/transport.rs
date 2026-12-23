//! Request-owned cancellation during DNS, TCP, TLS and response headers.
//! The HTTP parser and TLS verification remain ureq/rustls responsibilities.
use super::{BackendError, map_ureq_error};
use serde_json::Value;
use std::{
    cell::Cell,
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    time::{Duration, Instant},
};
use ureq::{
    config::Config,
    unversioned::{
        resolver::{ResolvedSocketAddrs, Resolver},
        transport::{
            Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers,
            NextTimeout, RustlsConnector, Transport,
        },
    },
};
/// Fallback cancellation poll while a socket is idle. Cancellation is a plain
/// flag without a wake fd, so this bounds both its latency and idle wakeups.
pub(crate) const SLICE: Duration = Duration::from_millis(250);

thread_local! {
    /// The calling thread's request cancellation callback, visible to every
    /// connector, resolver and pooled transport poll on that thread.
    static CANCELLED: Cell<Option<*const (dyn Fn() -> bool + 'static)>> =
        const { Cell::new(None) };
    /// Absolute deadline for the calling thread's current transport read.
    static READ_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Bound transport reads on this thread until `deadline`. Reads still wake
/// immediately on data; this only limits how long an idle poll may wait.
pub(crate) fn with_read_deadline<T>(deadline: Instant, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            READ_DEADLINE.with(|current| current.set(self.0));
        }
    }
    let _restore = Restore(READ_DEADLINE.with(|current| current.replace(Some(deadline))));
    body()
}

/// Run `body` with `cancelled` checked by every transport poll on this thread.
/// Requests run on the calling thread, so one shared agent (keep-alive pool)
/// still observes each request's own cancellation (ZE-301).
pub(crate) fn with_cancellation<T>(cancelled: &dyn Fn() -> bool, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<*const (dyn Fn() -> bool + 'static)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCELLED.with(|current| current.set(self.0));
        }
    }
    // SAFETY: only the lifetime is erased. The pointer is read on this thread
    // alone, by `Cancellation::check`, while `body` runs; `Restore` removes it
    // before `cancelled` can go out of scope, including on unwind.
    let erased: *const (dyn Fn() -> bool + 'static) =
        unsafe { std::mem::transmute::<*const (dyn Fn() -> bool + '_), _>(cancelled as *const _) };
    let _restore = Restore(CANCELLED.with(|current| current.replace(Some(erased))));
    body()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Cancellation;
impl Cancellation {
    fn check(&self) -> Result<(), ureq::Error> {
        // SAFETY: see `with_cancellation`; the pointer is live while set.
        let cancelled = CANCELLED
            .with(Cell::get)
            .is_some_and(|cancelled| unsafe { (*cancelled)() });
        if cancelled {
            Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "provider request cancelled",
            )
            .into())
        } else {
            Ok(())
        }
    }
}
/// One agent per backend: its connections are reused across requests.
pub(crate) fn client(config: Config) -> ureq::Agent {
    let connector =
        ().chain(ConnectProxyConnector::default())
            .chain(CancelConnector(Cancellation))
            .chain(RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, CancelResolver(Cancellation))
}
/// Send on the calling thread; DNS, TCP, TLS and header waits all observe
/// `cancelled` through `with_cancellation`.
pub(crate) fn send_json(
    builder: ureq::RequestBuilder<ureq::typestate::WithBody>,
    body: &Value,
    cancelled: &dyn Fn() -> bool,
) -> Result<ureq::http::Response<ureq::Body>, BackendError> {
    send_with_control(move || builder.send_json(body), cancelled)
}

pub(crate) fn send_bytes(
    builder: ureq::RequestBuilder<ureq::typestate::WithBody>,
    body: &[u8],
    cancelled: &dyn Fn() -> bool,
) -> Result<ureq::http::Response<ureq::Body>, BackendError> {
    send_with_control(move || builder.send(body), cancelled)
}

fn send_with_control(
    send: impl FnOnce() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    cancelled: &dyn Fn() -> bool,
) -> Result<ureq::http::Response<ureq::Body>, BackendError> {
    if cancelled() {
        return Err(BackendError::Cancelled);
    }
    let response = with_cancellation(cancelled, send);
    if cancelled() {
        return Err(BackendError::Cancelled);
    }
    // The response body moves to the caller, which reads it inside
    // `with_cancellation` with the same callback.
    response.map_err(map_ureq_error)
}

pub(crate) fn read_bytes(
    body: &mut ureq::Body,
    limit: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, BackendError> {
    with_cancellation(cancelled, || read_bytes_inner(body, limit, cancelled))
}

fn read_bytes_inner(
    body: &mut ureq::Body,
    limit: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, BackendError> {
    let mut reader = body
        .with_config()
        .limit(limit.saturating_add(1) as u64)
        .reader();
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        if cancelled() {
            return Err(BackendError::Cancelled);
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                if count > limit.saturating_sub(bytes.len()) {
                    return Err(BackendError::InvalidResponse(
                        "response body exceeds byte limit".into(),
                    ));
                }
                bytes.extend_from_slice(&chunk[..count]);
            }
            Err(error)
                if error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<ureq::Error>())
                    .is_some_and(|error| {
                        matches!(error, ureq::Error::Timeout(ureq::Timeout::RecvBody))
                    }) => {}
            Err(error) => return Err(BackendError::Transport(error.to_string())),
        }
    }
    if cancelled() {
        return Err(BackendError::Cancelled);
    }
    Ok(bytes)
}

fn deadline(timeout: NextTimeout) -> Option<Instant> {
    if timeout.after.is_not_happening() {
        None
    } else {
        Instant::now().checked_add(*timeout.after)
    }
}
fn earliest(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}
fn remaining(end: Option<Instant>, reason: ureq::Timeout) -> Result<Duration, ureq::Error> {
    match end {
        Some(end) => {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                Err(ureq::Error::Timeout(reason))
            } else {
                Ok(left.min(SLICE))
            }
        }
        None => Ok(SLICE),
    }
}
#[cfg(unix)]
fn ready(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
) -> Result<(), ureq::Error> {
    loop {
        cancel.check()?;
        let left = remaining(end, reason)?;
        let mut poll = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: poll points to one initialized record and borrows an owned fd.
        let result = unsafe { libc::poll(&mut poll, 1, left.as_millis().max(1) as i32) };
        if result > 0 {
            if poll.revents & libc::POLLNVAL != 0 {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid provider socket").into(),
                );
            }
            cancel.check()?;
            return Ok(());
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
}
#[derive(Debug)]
struct CancelConnector(Cancellation);
impl<In: Transport> Connector<In> for CancelConnector {
    type Out = Either<In, CancelTransport>;
    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if let Some(chained) = chained {
            return Ok(Some(Either::A(chained)));
        }
        self.0.check()?;
        let end = deadline(details.timeout);
        let mut last = None;
        for (index, addr) in details.addrs.iter().enumerate() {
            // Preserve a bounded share for later DNS addresses; one blackhole
            // address must not consume the entire connection deadline.
            let address_end = end.map(|end| {
                let now = Instant::now();
                let left = end.saturating_duration_since(now);
                let remaining_addresses = details.addrs.len() - index;
                let fraction = 1.0 / (2.0 - 0.5f64.powi(remaining_addresses as i32 - 1));
                now + left
                    .mul_f64(fraction)
                    .max(Duration::from_millis(10))
                    .min(left)
            });
            match connect_socket(*addr, address_end, details.timeout.reason, &self.0) {
                Ok(stream) => {
                    stream.set_nodelay(details.config.no_delay())?;
                    return Ok(Some(Either::B(CancelTransport {
                        stream,
                        buffers: LazyBuffers::new(
                            details.config.input_buffer_size(),
                            details.config.output_buffer_size(),
                        ),
                        cancel: Cancellation,
                    })));
                }
                Err(e) => {
                    self.0.check()?;
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or(ureq::Error::HostNotFound))
    }
}
#[cfg(unix)]
fn connect_socket(
    addr: SocketAddr,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
) -> Result<TcpStream, ureq::Error> {
    use std::os::fd::{AsRawFd, FromRawFd};
    cancel.check()?;
    remaining(end, reason)?;
    // SAFETY: socket returns a fresh descriptor; immediately owned by TcpStream
    // on success so every cancellation/error path closes it exactly once.
    #[cfg(target_os = "linux")]
    let socket_kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let socket_kind = libc::SOCK_STREAM;
    let raw = unsafe {
        libc::socket(
            if addr.is_ipv4() {
                libc::AF_INET
            } else {
                libc::AF_INET6
            },
            socket_kind,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let stream = unsafe { TcpStream::from_raw_fd(raw) };
    stream.set_nonblocking(true)?;
    // Match std socket inheritance guarantees before any concurrent exec.
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let result = match addr {
        SocketAddr::V4(a) => {
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sa.sin_family = libc::AF_INET as _;
            sa.sin_port = a.port().to_be();
            sa.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            {
                sa.sin_len = std::mem::size_of_val(&sa) as _;
            }
            unsafe {
                libc::connect(
                    raw,
                    (&sa as *const libc::sockaddr_in).cast(),
                    std::mem::size_of_val(&sa) as _,
                )
            }
        }
        SocketAddr::V6(a) => {
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            sa.sin6_family = libc::AF_INET6 as _;
            sa.sin6_port = a.port().to_be();
            sa.sin6_addr.s6_addr = a.ip().octets();
            sa.sin6_flowinfo = a.flowinfo();
            sa.sin6_scope_id = a.scope_id();
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            {
                sa.sin6_len = std::mem::size_of_val(&sa) as _;
            }
            unsafe {
                libc::connect(
                    raw,
                    (&sa as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of_val(&sa) as _,
                )
            }
        }
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EINPROGRESS) | Some(libc::EWOULDBLOCK) | Some(libc::EINTR)
        ) {
            return Err(error.into());
        }
        ready(stream.as_raw_fd(), libc::POLLOUT, end, reason, cancel)?;
        if let Some(error) = stream.take_error()? {
            return Err(error.into());
        }
    }
    cancel.check()?;
    Ok(stream)
}
#[cfg(windows)]
fn ensure_winsock_initialized() -> Result<(), ureq::Error> {
    use std::sync::OnceLock;
    use windows_sys::Win32::Networking::WinSock::{WSADATA, WSAStartup};
    static INIT: OnceLock<i32> = OnceLock::new();
    let code = *INIT.get_or_init(|| {
        let mut data: WSADATA = unsafe { std::mem::zeroed() };
        // SAFETY: `WSAStartup` initializes Winsock 2.2 once for the process.
        unsafe { WSAStartup(0x0202, &raw mut data) }
    });
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code).into())
    }
}

#[cfg(windows)]
fn ready_windows(
    socket: std::os::windows::io::RawSocket,
    write: bool,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
) -> Result<(), ureq::Error> {
    use windows_sys::Win32::Networking::WinSock::{
        POLLNVAL, POLLRDNORM, POLLWRNORM, SOCKET, SOCKET_ERROR, WSAGetLastError, WSAPOLLFD,
        WSAPoll,
    };
    let events = if write { POLLWRNORM } else { POLLRDNORM };
    loop {
        cancel.check()?;
        let left = remaining(end, reason)?;
        let mut poll = WSAPOLLFD {
            fd: socket as SOCKET,
            events,
            revents: 0,
        };
        let timeout_ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: `poll` points to one initialized `WSAPOLLFD` referencing a
        // live socket borrowed from the caller for the duration of `WSAPoll`.
        let result = unsafe { WSAPoll(&raw mut poll, 1, timeout_ms) };
        if result > 0 {
            if poll.revents & POLLNVAL != 0 {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid provider socket").into(),
                );
            }
            cancel.check()?;
            return Ok(());
        }
        if result == SOCKET_ERROR {
            let err_code = unsafe { WSAGetLastError() };
            let error = io::Error::from_raw_os_error(err_code);
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
}

#[cfg(windows)]
fn connect_socket(
    addr: SocketAddr,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
) -> Result<TcpStream, ureq::Error> {
    use std::os::windows::io::{AsRawSocket, FromRawSocket, RawSocket};
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, FIONBIO, INVALID_SOCKET, IPPROTO_TCP, SOCK_STREAM, SOCKADDR_IN,
        SOCKADDR_IN6, SOCKET_ERROR, WSAEINPROGRESS, WSAEINTR, WSAEINVAL, WSAEWOULDBLOCK,
        WSAGetLastError, connect, ioctlsocket, socket,
    };
    cancel.check()?;
    remaining(end, reason)?;
    ensure_winsock_initialized()?;
    let family = if addr.is_ipv4() { AF_INET } else { AF_INET6 };
    // SAFETY: Creates a fresh TCP socket; immediately transferred into
    // `TcpStream::from_raw_socket` so every exit path closes it exactly once.
    let raw = unsafe { socket(i32::from(family), SOCK_STREAM, IPPROTO_TCP) };
    if raw == INVALID_SOCKET {
        let err_code = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(err_code).into());
    }
    let stream = unsafe { TcpStream::from_raw_socket(raw as RawSocket) };
    let mut nonblocking: u32 = 1;
    // SAFETY: `raw` is live and owned by `stream`; `FIONBIO` toggles nonblocking mode.
    if unsafe { ioctlsocket(raw, FIONBIO, &raw mut nonblocking) } == SOCKET_ERROR {
        let err_code = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(err_code).into());
    }
    let result = match addr {
        SocketAddr::V4(a) => {
            let mut sa: SOCKADDR_IN = unsafe { std::mem::zeroed() };
            sa.sin_family = AF_INET;
            sa.sin_port = a.port().to_be();
            sa.sin_addr.S_un.S_addr = u32::from_ne_bytes(a.ip().octets());
            unsafe {
                connect(
                    raw,
                    (&raw const sa).cast(),
                    std::mem::size_of_val(&sa) as i32,
                )
            }
        }
        SocketAddr::V6(a) => {
            let mut sa: SOCKADDR_IN6 = unsafe { std::mem::zeroed() };
            sa.sin6_family = AF_INET6;
            sa.sin6_port = a.port().to_be();
            sa.sin6_addr.u.Byte = a.ip().octets();
            sa.sin6_flowinfo = a.flowinfo();
            sa.Anonymous.sin6_scope_id = a.scope_id();
            unsafe {
                connect(
                    raw,
                    (&raw const sa).cast(),
                    std::mem::size_of_val(&sa) as i32,
                )
            }
        }
    };
    if result == SOCKET_ERROR {
        let err_code = unsafe { WSAGetLastError() };
        if !matches!(
            err_code,
            WSAEWOULDBLOCK | WSAEINPROGRESS | WSAEINVAL | WSAEINTR
        ) {
            return Err(io::Error::from_raw_os_error(err_code).into());
        }
        ready_windows(stream.as_raw_socket(), true, end, reason, cancel)?;
        if let Some(error) = stream.take_error()? {
            return Err(error.into());
        }
    }
    cancel.check()?;
    Ok(stream)
}

// Other non-Unix, non-Windows targets preserve a finite connection timeout.
#[cfg(not(any(unix, windows)))]
fn connect_socket(
    addr: SocketAddr,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
) -> Result<TcpStream, ureq::Error> {
    cancel.check()?;
    remaining(end, reason)?;
    let stream = TcpStream::connect_timeout(
        &addr,
        end.map(|e| e.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(120)),
    )?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}
#[derive(Debug)]
struct CancelTransport {
    stream: TcpStream,
    buffers: LazyBuffers,
    cancel: Cancellation,
}
impl CancelTransport {
    fn wait(
        &self,
        write: bool,
        end: Option<Instant>,
        reason: ureq::Timeout,
    ) -> Result<(), ureq::Error> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            ready(
                self.stream.as_raw_fd(),
                if write { libc::POLLOUT } else { libc::POLLIN },
                end,
                reason,
                &self.cancel,
            )
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            ready_windows(
                self.stream.as_raw_socket(),
                write,
                end,
                reason,
                &self.cancel,
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = write;
            self.cancel.check()?;
            std::thread::sleep(remaining(end, reason)?);
            Ok(())
        }
    }
}
impl Transport for CancelTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }
    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = timeout.for_write();
        let end = deadline(timeout);
        let mut sent = 0;
        while sent < amount {
            self.cancel.check()?;
            match self.stream.write(&self.buffers.output()[sent..amount]) {
                Ok(0) => {
                    return Err(
                        io::Error::new(io::ErrorKind::WriteZero, "provider socket closed").into(),
                    );
                }
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.wait(true, end, timeout.reason)?
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = timeout.for_read();
        let end = earliest(deadline(timeout), READ_DEADLINE.with(Cell::get));
        loop {
            self.cancel.check()?;
            match self.stream.read(self.buffers.input_append_buf()) {
                Ok(n) => {
                    self.buffers.input_appended(n);
                    return Ok(n > 0);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.wait(false, end, timeout.reason)?
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    fn is_open(&mut self) -> bool {
        let mut b = [0];
        matches!(self.stream.peek(&mut b),Err(error)if error.kind()==io::ErrorKind::WouldBlock)
    }
}
#[derive(Debug)]
struct CancelResolver(Cancellation);
impl Resolver for CancelResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        self.0.check()?;
        let host = uri
            .host()
            .ok_or(ureq::Error::HostNotFound)?
            .trim_matches(['[', ']']);
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("https") {
                443
            } else {
                80
            });
        let mut result = self.empty();
        if let Ok(ip) = host.parse::<IpAddr>() {
            for addr in config
                .ip_family()
                .keep_wanted([SocketAddr::new(ip, port)].into_iter())
            {
                result.push(addr);
            }
            return if result.is_empty() {
                Err(ureq::Error::HostNotFound)
            } else {
                Ok(result)
            };
        }
        #[cfg(target_os = "macos")]
        {
            for addr in config
                .ip_family()
                .keep_wanted(dns::resolve(host, port, timeout, &self.0)?.into_iter())
                .take(16)
            {
                result.push(addr);
            }
            if result.is_empty() {
                Err(ureq::Error::HostNotFound)
            } else {
                Ok(result)
            }
        }
        // Poll cancellation and timeout in bounded slices while resolving DNS
        // on a worker thread so neither non-zero timeouts nor user cancellation
        // can hang behind a blocking OS resolver call.
        #[cfg(not(target_os = "macos"))]
        {
            let host_owned = host.to_owned();
            resolve_with_lookup(
                move || std::net::ToSocketAddrs::to_socket_addrs(&(host_owned.as_str(), port)),
                config.ip_family(),
                timeout,
                &self.0,
                result,
            )
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn resolve_with_lookup<F, I>(
    lookup: F,
    ip_family: ureq::config::IpFamily,
    timeout: NextTimeout,
    cancel: &Cancellation,
    mut result: ResolvedSocketAddrs,
) -> Result<ResolvedSocketAddrs, ureq::Error>
where
    F: FnOnce() -> io::Result<I> + Send + 'static,
    I: Iterator<Item = SocketAddr> + Send + 'static,
{
    use std::sync::mpsc::{self, RecvTimeoutError};
    cancel.check()?;
    let end = deadline(timeout);
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = tx.send(lookup().map(|iter| iter.collect::<Vec<_>>()));
    });
    let addrs = loop {
        cancel.check()?;
        let step = remaining(end, timeout.reason)?;
        match rx.recv_timeout(step) {
            Ok(resolved) => {
                cancel.check()?;
                break resolved?;
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("DNS lookup worker exited unexpectedly").into());
            }
        }
    };
    for addr in ip_family.keep_wanted(addrs.into_iter()).take(16) {
        result.push(addr);
    }
    if result.is_empty() {
        Err(ureq::Error::HostNotFound)
    } else {
        Ok(result)
    }
}
#[cfg(target_os = "macos")]
mod dns {
    use super::*;
    use std::{
        ffi::{CString, c_char, c_void},
        net::{Ipv4Addr, Ipv6Addr, SocketAddrV6},
        ptr,
    };
    type Ref = *mut c_void;
    type Reply = unsafe extern "C" fn(
        Ref,
        u32,
        u32,
        i32,
        *const c_char,
        *const libc::sockaddr,
        u32,
        *mut c_void,
    );
    #[link(name = "System")]
    unsafe extern "C" {
        fn DNSServiceGetAddrInfo(
            sd: *mut Ref,
            flags: u32,
            interface: u32,
            protocol: u32,
            host: *const c_char,
            reply: Reply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefSockFD(sd: Ref) -> i32;
        fn DNSServiceProcessResult(sd: Ref) -> i32;
        fn DNSServiceRefDeallocate(sd: Ref);
    }
    struct Query(Ref);
    impl Drop for Query {
        fn drop(&mut self) {
            unsafe { DNSServiceRefDeallocate(self.0) }
        }
    }
    #[derive(Default)]
    struct State {
        addresses: Vec<SocketAddr>,
        done: bool,
        error: bool,
        port: u16,
    }
    unsafe extern "C" fn reply(
        _: Ref,
        flags: u32,
        _: u32,
        error: i32,
        _: *const c_char,
        address: *const libc::sockaddr,
        _: u32,
        context: *mut c_void,
    ) {
        // SAFETY: each query borrows its stable boxed State; callbacks are only
        // invoked synchronously by ProcessResult before Query is deallocated.
        let state = unsafe { &mut *context.cast::<State>() };
        if error != 0 {
            state.error = true;
            state.done = true;
            return;
        }
        if address.is_null() {
            state.error = true;
            state.done = true;
            return;
        }
        let addr = match unsafe { (*address).sa_family } as i32 {
            libc::AF_INET => {
                let a = unsafe { &*address.cast::<libc::sockaddr_in>() };
                SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes())),
                    state.port,
                )
            }
            libc::AF_INET6 => {
                let a = unsafe { &*address.cast::<libc::sockaddr_in6>() };
                SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(a.sin6_addr.s6_addr),
                    state.port,
                    a.sin6_flowinfo,
                    a.sin6_scope_id,
                ))
            }
            _ => {
                state.error = true;
                state.done = true;
                return;
            }
        };
        if flags & 2 != 0 && state.addresses.len() < 16 && !state.addresses.contains(&addr) {
            state.addresses.push(addr);
        }
        state.done = flags & 1 == 0;
    }
    pub(super) fn resolve(
        host: &str,
        port: u16,
        timeout: NextTimeout,
        cancel: &Cancellation,
    ) -> Result<Vec<SocketAddr>, ureq::Error> {
        let host = CString::new(host).map_err(|_| ureq::Error::HostNotFound)?;
        // A host without records for one address family must not pin the query
        // until the global request deadline; bound the wait even when the
        // caller supplied no per-stage timeout.
        let end = deadline(timeout).or_else(|| Some(Instant::now() + Duration::from_secs(10)));
        let mut states = [
            Box::new(State {
                port,
                ..State::default()
            }),
            Box::new(State {
                port,
                ..State::default()
            }),
        ];
        let mut queries = vec![];
        // Separate families provide a finite initial-result boundary for each
        // query, including NoSuchRecord, while preserving both address types.
        for (i, state) in states.iter_mut().enumerate() {
            cancel.check()?;
            let mut raw = ptr::null_mut();
            let status = unsafe {
                DNSServiceGetAddrInfo(
                    &mut raw,
                    0,
                    0,
                    if i == 0 { 1 } else { 2 },
                    host.as_ptr(),
                    reply,
                    (&mut **state as *mut State).cast(),
                )
            };
            if status != 0 || raw.is_null() {
                return Err(ureq::Error::HostNotFound);
            }
            queries.push(Query(raw));
        }
        while states.iter().any(|s| !s.done) {
            // Return as soon as one family has yielded addresses; waiting for a
            // family that has no records (for example an IPv6 query on an
            // A-only host) only stalls the request.
            if states.iter().any(|s| s.done && !s.addresses.is_empty()) {
                break;
            }
            cancel.check()?;
            let wait = remaining(end, timeout.reason)?;
            let mut fds = [libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            }; 2];
            for (i, q) in queries.iter().enumerate() {
                if !states[i].done {
                    fds[i].fd = unsafe { DNSServiceRefSockFD(q.0) };
                    if fds[i].fd < 0 {
                        return Err(ureq::Error::HostNotFound);
                    }
                }
            }
            let result = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as _,
                    wait.as_millis().max(1) as i32,
                )
            };
            if result < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
                continue;
            }
            for (i, fd) in fds.iter().enumerate() {
                if fd.revents != 0
                    && (fd.revents & libc::POLLIN == 0
                        || unsafe { DNSServiceProcessResult(queries[i].0) } != 0)
                {
                    return Err(ureq::Error::HostNotFound);
                }
            }
        }
        cancel.check()?;
        let addresses = states
            .iter_mut()
            .flat_map(|s| std::mem::take(&mut s.addresses))
            .take(16)
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(addresses)
        }
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    #[test]
    fn dns_resolve_respects_nonzero_timeout_when_lookup_stalls() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let started = Instant::now();
        let timeout = NextTimeout {
            after: Duration::from_millis(80).into(),
            reason: ureq::Timeout::Resolve,
            ..Default::default()
        };
        let result = with_cancellation(&|| false, || {
            resolve_with_lookup(
                move || {
                    let _ = release_rx.recv();
                    Ok(vec!["127.0.0.1:443".parse::<SocketAddr>().unwrap()].into_iter())
                },
                ureq::config::IpFamily::Any,
                timeout,
                &Cancellation,
                CancelResolver(Cancellation).empty(),
            )
        });
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        assert!(
            matches!(result, Err(ureq::Error::Timeout(ureq::Timeout::Resolve))),
            "expected Resolve timeout, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "DNS timeout took too long: {elapsed:?}"
        );
    }

    #[test]
    fn dns_resolve_observes_cancellation_even_when_timeout_is_unlimited() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            cancel_trigger.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result = with_cancellation(&|| cancelled.load(Ordering::SeqCst), || {
            resolve_with_lookup(
                move || {
                    let _ = release_rx.recv();
                    Ok(vec!["127.0.0.1:443".parse::<SocketAddr>().unwrap()].into_iter())
                },
                ureq::config::IpFamily::Any,
                NextTimeout::default(),
                &Cancellation,
                CancelResolver(Cancellation).empty(),
            )
        });
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        assert!(
            matches!(result, Err(ureq::Error::Io(ref err)) if err.kind() == io::ErrorKind::ConnectionAborted),
            "expected cancelled ConnectionAborted error, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "DNS cancellation took too long: {elapsed:?}"
        );
    }

    #[test]
    fn dns_resolve_unlimited_timeout_allows_slow_lookup_past_poll_slice() {
        let addr: SocketAddr = "127.0.0.1:8443".parse().unwrap();
        let result = with_cancellation(&|| false, || {
            resolve_with_lookup(
                move || {
                    std::thread::sleep(SLICE + Duration::from_millis(70));
                    Ok(vec![addr].into_iter())
                },
                ureq::config::IpFamily::Any,
                NextTimeout::default(),
                &Cancellation,
                CancelResolver(Cancellation).empty(),
            )
        });
        let addrs = result.expect("unlimited timeout must allow slow DNS lookup past poll slice");
        assert_eq!(&*addrs, &[addr]);
    }
}
