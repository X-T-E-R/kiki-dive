//! Request-owned cancellation during DNS, TCP, TLS and response headers.
//! The HTTP parser and TLS verification remain ureq/rustls responsibilities.
use super::{BackendError, map_ureq_error};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
    /// Request-scoped cancellation waker installed by `with_cancel_waker` on
    /// the calling thread, used to wake idle socket waits immediately.
    static CANCEL_WAKER: RefCell<Option<CancelWaker>> = const { RefCell::new(None) };
    static FIRST_HTTP_WRITE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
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

/// Thread-safe cancellation wake handle for interrupting a blocking socket
/// wait on a thread running inside `with_cancel_waker`.
///
/// Cloning shares the same underlying OS primitive. One `CancelWaker` is a
/// one-shot cancel signal: once `wake` is called it stays woken.
#[derive(Clone)]
pub struct CancelWaker {
    inner: Arc<CancelWakerInner>,
}

struct CancelWakerInner {
    #[cfg(windows)]
    handle: isize,
    #[cfg(unix)]
    read_fd: libc::c_int,
    #[cfg(unix)]
    write_fd: libc::c_int,
    woken: AtomicBool,
}

impl std::fmt::Debug for CancelWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelWaker")
            .field("woken", &self.is_woken())
            .finish()
    }
}

impl std::fmt::Debug for CancelWakerInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut ds = f.debug_struct("CancelWakerInner");
        #[cfg(windows)]
        ds.field("handle", &self.handle);
        #[cfg(unix)]
        ds.field("read_fd", &self.read_fd)
            .field("write_fd", &self.write_fd);
        ds.field("woken", &self.woken).finish()
    }
}

impl Default for CancelWaker {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelWaker {
    /// Create a fresh, unsignaled waker backed by a native OS event/pipe.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelWakerInner::new()),
        }
    }

    /// Signal cancellation and wake any thread blocked in a transport wait.
    /// Idempotent and safe to call from any thread, even before entering
    /// `with_cancel_waker`.
    pub fn wake(&self) {
        self.inner.wake();
    }

    pub fn is_woken(&self) -> bool {
        self.inner.woken.load(Ordering::SeqCst)
    }
}

impl CancelWakerInner {
    fn new() -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::CreateEventW;
            // SAFETY: default security attributes, manual-reset (`1`), initially
            // non-signaled (`0`), unnamed event handle owned by `CancelWakerInner`.
            let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            assert!(
                !handle.is_null(),
                "CreateEventW failed: {}",
                io::Error::last_os_error()
            );
            Self {
                handle: handle as isize,
                woken: AtomicBool::new(false),
            }
        }
        #[cfg(unix)]
        {
            let mut fds = [-1; 2];
            // SAFETY: `fds` has space for the two pipe descriptors created by `pipe`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                panic!(
                    "failed to create cancel waker pipe: {}",
                    io::Error::last_os_error()
                );
            }
            for fd in fds {
                // SAFETY: `fd` is a freshly created pipe descriptor. Set both
                // non-blocking mode and close-on-exec so exec/wake never block.
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                let nonblock = flags >= 0
                    && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0;
                let cloexec =
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0;
                if !nonblock || !cloexec {
                    let error = io::Error::last_os_error();
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    panic!("failed to configure cancel waker pipe: {error}");
                }
            }
            Self {
                read_fd: fds[0],
                write_fd: fds[1],
                woken: AtomicBool::new(false),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {
                woken: AtomicBool::new(false),
            }
        }
    }

    fn wake(&self) {
        self.woken.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        {
            use windows_sys::Win32::{Foundation::HANDLE, System::Threading::SetEvent};
            // SAFETY: `handle` stays open for the lifetime of `self` (`Arc`).
            unsafe { SetEvent(self.handle as HANDLE) };
        }
        #[cfg(unix)]
        {
            let byte = [1_u8];
            loop {
                // SAFETY: `write_fd` stays open for the lifetime of `self` (`Arc`)
                // and is non-blocking, so a full pipe never stalls the canceller.
                let written =
                    unsafe { libc::write(self.write_fd, byte.as_ptr().cast(), byte.len()) };
                if written >= 0 {
                    break;
                }
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // `WouldBlock` means wake bytes are already queued in the pipe.
                break;
            }
        }
    }
}

impl Drop for CancelWakerInner {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            // SAFETY: `handle` was created by `CreateEventW` and is closed once
            // when the last `Arc` reference is released.
            unsafe { CloseHandle(self.handle as HANDLE) };
        }
        #[cfg(unix)]
        {
            // SAFETY: both descriptors were returned by `pipe` and are closed once.
            unsafe {
                libc::close(self.read_fd);
                libc::close(self.write_fd);
            }
        }
    }
}

/// Run `body` with `waker` installed on this thread so idle socket waits wake
/// immediately on `waker.wake()` instead of waiting for the 250 ms fallback slice.
///
/// Compatible with `with_cancellation` in either nesting order; the previous
/// registration on this thread is restored on exit, including on unwind.
pub fn with_cancel_waker<T>(waker: &CancelWaker, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<CancelWaker>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCEL_WAKER.with(|current| {
                *current.borrow_mut() = self.0.take();
            });
        }
    }
    let previous =
        CANCEL_WAKER.with(|current| current.borrow_mut().replace(waker.clone()));
    let _restore = Restore(previous);
    body()
}

fn current_cancel_waker() -> Option<CancelWaker> {
    CANCEL_WAKER.with(|current| current.borrow().clone())
}

fn cancelled_error() -> ureq::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "provider request cancelled",
    )
    .into()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Cancellation;
impl Cancellation {
    fn check(&self) -> Result<(), ureq::Error> {
        // SAFETY: see `with_cancellation`; the pointer is live while set.
        let cancelled = CANCELLED
            .with(Cell::get)
            .is_some_and(|cancelled| unsafe { (*cancelled)() });
        if cancelled { Err(cancelled_error()) } else { Ok(()) }
    }
}
/// Scope the callback to this blocking send, not the lifetime of a pooled connection.
pub(super) fn on_first_http_write<T>(notify: impl FnOnce() + 'static, send: impl FnOnce() -> T) -> T {
    struct Restore(Option<Box<dyn FnOnce()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FIRST_HTTP_WRITE.set(self.0.take());
        }
    }
    let _restore = Restore(FIRST_HTTP_WRITE.replace(Some(Box::new(notify))));
    send()
}

/// Observe the HTTP side of the TLS connector: proxy CONNECT and TLS handshake
/// bytes alone are not evidence that an inference request was dispatched.
#[derive(Debug)]
struct HttpWriteObserver;

impl<T: Transport> Connector<T> for HttpWriteObserver {
    type Out = ObservedHttp<T>;

    fn connect(&self, _: &ConnectionDetails, chained: Option<T>) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(ObservedHttp))
    }
}

#[derive(Debug)]
struct ObservedHttp<T>(T);

impl<T: Transport> Transport for ObservedHttp<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.0.transmit_output(amount, timeout)?;
        if amount > 0
            && let Some(notify) = FIRST_HTTP_WRITE.take()
        {
            notify();
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// One agent per backend: its connections are reused across requests.
pub(crate) fn client(config: Config) -> ureq::Agent {
    let connector =
        ().chain(ConnectProxyConnector::default())
            .chain(CancelConnector(Cancellation))
            .chain(RustlsConnector::default())
            .chain(HttpWriteObserver);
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

/// Remaining time until `end` without capping to `SLICE`, for socket waits that
/// are natively woken by a `CancelWaker` instead of periodic flag polling.
fn remaining_unsliced(
    end: Option<Instant>,
    reason: ureq::Timeout,
) -> Result<Option<Duration>, ureq::Error> {
    match end {
        Some(end) => {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                Err(ureq::Error::Timeout(reason))
            } else {
                Ok(Some(left))
            }
        }
        None => Ok(None),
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
    if let Some(waker) = current_cancel_waker() {
        return ready_waker_unix(fd, events, end, reason, cancel, &waker);
    }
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

#[cfg(unix)]
fn ready_waker_unix(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
    waker: &CancelWaker,
) -> Result<(), ureq::Error> {
    loop {
        cancel.check()?;
        if waker.is_woken() {
            return Err(cancelled_error());
        }
        let timeout_ms = match remaining_unsliced(end, reason)? {
            Some(left) => left.as_millis().clamp(1, i32::MAX as u128) as i32,
            None => -1,
        };
        let mut fds = [
            libc::pollfd {
                fd,
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: waker.inner.read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to two initialized `pollfd` records. `fd` is a live
        // socket borrowed from the caller and `read_fd` stays open for the
        // lifetime of `waker` (held in an `Arc` for the whole call).
        let result = unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms)
        };
        if result > 0 {
            if fds[0].revents & libc::POLLNVAL != 0 || fds[1].revents & libc::POLLNVAL != 0 {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid provider socket").into(),
                );
            }
            cancel.check()?;
            if fds[1].revents != 0 || waker.is_woken() {
                return Err(cancelled_error());
            }
            if fds[0].revents != 0 {
                return Ok(());
            }
            continue;
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
        // Timeout (`result == 0`) or `EINTR`: loop back through `cancel.check()`
        // and `remaining_unsliced` so `end` is still enforced without slicing.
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
                        tainted: false,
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
    if let Some(waker) = current_cancel_waker() {
        return ready_waker_windows(socket, write, end, reason, cancel, &waker);
    }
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
struct SocketEventGuard {
    socket: windows_sys::Win32::Networking::WinSock::SOCKET,
    event: windows_sys::Win32::Networking::WinSock::WSAEVENT,
}

#[cfg(windows)]
impl Drop for SocketEventGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Networking::WinSock::{WSACloseEvent, WSAEventSelect};
        // SAFETY: `socket` is borrowed from the caller and outlives this guard.
        // Disassociating (`lNetworkEvents = 0`, `hEventObject = 0`) before closing
        // the event prevents Winsock from retaining a dangling event handle on
        // sockets that return to ureq's connection pool.
        unsafe {
            let _ = WSAEventSelect(self.socket, 0, 0);
            let _ = WSACloseEvent(self.event);
        }
    }
}

#[cfg(windows)]
fn ready_waker_windows(
    socket: std::os::windows::io::RawSocket,
    write: bool,
    end: Option<Instant>,
    reason: ureq::Timeout,
    cancel: &Cancellation,
    waker: &CancelWaker,
) -> Result<(), ureq::Error> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Networking::WinSock::{
        FD_CLOSE, FD_CONNECT, FD_READ, FD_WRITE, SOCKET, SOCKET_ERROR, WSACreateEvent,
        WSAEventSelect, WSAGetLastError, WSA_INFINITE, WSA_INVALID_EVENT, WSA_WAIT_EVENT_0,
        WSA_WAIT_FAILED, WSA_WAIT_TIMEOUT, WSAEVENT, WSAWaitForMultipleEvents,
    };
    ensure_winsock_initialized()?;
    cancel.check()?;
    if waker.is_woken() {
        return Err(cancelled_error());
    }
    // SAFETY: creates a fresh manual-reset event owned by `SocketEventGuard`.
    let sock_event: WSAEVENT = unsafe { WSACreateEvent() };
    if sock_event == WSA_INVALID_EVENT {
        let err_code = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(err_code).into());
    }
    let _guard = SocketEventGuard {
        socket: socket as SOCKET,
        event: sock_event,
    };
    // Callers reach `ready_windows` after `recv`/`send` failed with `WouldBlock`
    // (re-arming `FD_READ`/`FD_WRITE`), and `WSAEventSelect` also posts events that
    // are already signaled on association, so readiness cannot be lost between
    // the failed syscall and the wait below.
    let network_events = if write {
        (FD_WRITE | FD_CONNECT | FD_CLOSE) as i32
    } else {
        (FD_READ | FD_CLOSE) as i32
    };
    // SAFETY: `sock_event` is live and `_guard` disassociates it on every exit path.
    if unsafe { WSAEventSelect(socket as SOCKET, sock_event, network_events) } == SOCKET_ERROR {
        let err_code = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(err_code).into());
    }
    let handles = [sock_event as HANDLE, waker.inner.handle as HANDLE];
    loop {
        cancel.check()?;
        if waker.is_woken() {
            return Err(cancelled_error());
        }
        let timeout_ms = match remaining_unsliced(end, reason)? {
            Some(left) => left.as_millis().clamp(1, (WSA_INFINITE - 1) as u128) as u32,
            None => WSA_INFINITE,
        };
        // SAFETY: `handles` holds two valid event handles; `sock_event` is owned by
        // `_guard` and the manual-reset cancel handle is kept alive by `waker`'s
        // `Arc` for the duration of the wait. `wWaitAll = FALSE` returns when either
        // socket readiness or cancellation fires.
        let result = unsafe { WSAWaitForMultipleEvents(2, handles.as_ptr(), 0, timeout_ms, 0) };
        if result == WSA_WAIT_EVENT_0 as u32 {
            cancel.check()?;
            return Ok(());
        }
        if result == (WSA_WAIT_EVENT_0 as u32) + 1 {
            cancel.check()?;
            return Err(cancelled_error());
        }
        if result == WSA_WAIT_TIMEOUT {
            cancel.check()?;
            if waker.is_woken() {
                return Err(cancelled_error());
            }
            // Enforce the real `end` deadline without slicing idle waits to `SLICE`.
            remaining_unsliced(end, reason)?;
            continue;
        }
        if result == WSA_WAIT_FAILED {
            let err_code = unsafe { WSAGetLastError() };
            return Err(io::Error::from_raw_os_error(err_code).into());
        }
        return Err(io::Error::other(format!(
            "unexpected WSAWaitForMultipleEvents status {result:#x}"
        ))
        .into());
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
    tainted: bool,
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

    fn fail(&mut self, error: ureq::Error) -> ureq::Error {
        // Resumable receive timeouts (for example SSE `RecvBody` slice budgets)
        // leave the HTTP stream intact and must not taint the pooled socket.
        // Cancellation or interruption mid-flight always taints it.
        if !matches!(error, ureq::Error::Timeout(_)) || self.cancel.check().is_err() {
            self.tainted = true;
        }
        error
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
            if let Err(e) = self.cancel.check() {
                return Err(self.fail(e));
            }
            match self.stream.write(&self.buffers.output()[sent..amount]) {
                Ok(0) => {
                    let error = ureq::Error::from(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "provider socket closed",
                    ));
                    return Err(self.fail(error));
                }
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Err(e) = self.wait(true, end, timeout.reason) {
                        return Err(self.fail(e));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(self.fail(e.into())),
            }
        }
        Ok(())
    }
    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = timeout.for_read();
        let end = earliest(deadline(timeout), READ_DEADLINE.with(Cell::get));
        loop {
            if let Err(e) = self.cancel.check() {
                return Err(self.fail(e));
            }
            match self.stream.read(self.buffers.input_append_buf()) {
                Ok(n) => {
                    self.buffers.input_appended(n);
                    return Ok(n > 0);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Err(e) = self.wait(false, end, timeout.reason) {
                        return Err(self.fail(e));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(self.fail(e.into())),
            }
        }
    }
    fn is_open(&mut self) -> bool {
        if self.tainted {
            return false;
        }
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

    struct LoopbackServer {
        addr: SocketAddr,
        accepted: Arc<std::sync::atomic::AtomicUsize>,
        stop: Arc<AtomicBool>,
        server_sockets: Arc<std::sync::Mutex<Vec<TcpStream>>>,
        workers: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>>,
        accept_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
            // Unblock any worker still reading on a client socket left open by a
            // failed assertion so teardown never waits on socket timeouts.
            if let Ok(mut sockets) = self.server_sockets.lock() {
                for socket in sockets.drain(..) {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                }
            }
            if let Ok(mut workers) = self.workers.lock() {
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
            }
        }
    }

    fn spawn_loopback_server<F>(handler: F) -> LoopbackServer
    where
        F: Fn(TcpStream, usize) + Send + Sync + 'static,
    {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let server_sockets: Arc<std::sync::Mutex<Vec<TcpStream>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let workers: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let accept_thread = {
            let accepted = Arc::clone(&accepted);
            let stop = Arc::clone(&stop);
            let server_sockets = Arc::clone(&server_sockets);
            let workers = Arc::clone(&workers);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // On Windows, accepted sockets inherit listener nonblocking mode.
                            stream.set_nonblocking(false).ok();
                            let id = accepted.fetch_add(1, Ordering::SeqCst) + 1;
                            if let Ok(clone) = stream.try_clone() {
                                if let Ok(mut sockets) = server_sockets.lock() {
                                    sockets.push(clone);
                                }
                            }
                            let handler = Arc::clone(&handler);
                            let worker = std::thread::spawn(move || handler(stream, id));
                            if let Ok(mut list) = workers.lock() {
                                list.push(worker);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        LoopbackServer {
            addr,
            accepted,
            stop,
            server_sockets,
            workers,
            accept_thread: Some(accept_thread),
        }
    }

    fn read_http_headers(stream: &mut TcpStream) -> bool {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .ok();
        let mut data = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            if data.windows(4).any(|w| w == b"\r\n\r\n") {
                return true;
            }
            match stream.read(&mut buf) {
                Ok(0) => return false,
                Ok(n) => {
                    data.extend_from_slice(&buf[..n]);
                    if data.len() > 1024 * 1024 {
                        return false;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }

    fn wait_for_client_close(stream: &mut TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .ok();
        let mut buf = [0_u8; 256];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    fn loopback_config(recv_timeout: Option<Duration>) -> Config {
        ureq::Agent::config_builder()
            .proxy(None)
            .timeout_resolve(Some(Duration::from_secs(2)))
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_send_request(Some(Duration::from_secs(2)))
            .timeout_recv_response(recv_timeout)
            .http_status_as_error(false)
            .build()
    }

    fn is_connection_aborted(result: &Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> bool {
        matches!(result, Err(ureq::Error::Io(error)) if error.kind() == io::ErrorKind::ConnectionAborted)
    }

    #[test]
    fn cancel_waker_is_send_sync_and_restores_thread_local() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CancelWaker>();

        assert!(current_cancel_waker().is_none());
        let outer = CancelWaker::new();
        let inner = CancelWaker::new();
        inner.wake();

        with_cancel_waker(&outer, || {
            assert!(!current_cancel_waker().unwrap().is_woken());
            assert!(!outer.is_woken());
            with_cancel_waker(&inner, || {
                assert!(current_cancel_waker().unwrap().is_woken());
            });
            assert!(!current_cancel_waker().unwrap().is_woken());
        });
        assert!(current_cancel_waker().is_none());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_cancel_waker(&outer, || {
                assert!(current_cancel_waker().is_some());
                panic!("unwind inside with_cancel_waker");
            });
        }));
        assert!(unwind.is_err());
        assert!(current_cancel_waker().is_none());
    }

    #[test]
    fn cancel_waker_interrupts_silent_response_within_30ms() {
        let (headers_tx, headers_rx) = mpsc::channel::<usize>();
        let (closed_tx, closed_rx) = mpsc::channel::<usize>();
        let server = spawn_loopback_server(move |mut stream, id| {
            if !read_http_headers(&mut stream) {
                return;
            }
            if id == 1 {
                // Server hangs silently for 5s (or until the client closes the socket).
                let _ = headers_tx.send(id);
                wait_for_client_close(&mut stream);
                let _ = closed_tx.send(id);
            } else {
                if stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .is_err()
                {
                    return;
                }
                wait_for_client_close(&mut stream);
                let _ = closed_tx.send(id);
            }
        });
        let url = format!("http://{}/v1/chat/completions", server.addr);
        let agent = client(loopback_config(Some(Duration::from_secs(5))));
        let cancelled = Arc::new(AtomicBool::new(false));
        let waker = CancelWaker::new();
        let trigger_at = Arc::new(std::sync::Mutex::new(None::<Instant>));

        let canceller = {
            let cancelled = Arc::clone(&cancelled);
            let waker = waker.clone();
            let trigger_at = Arc::clone(&trigger_at);
            std::thread::spawn(move || {
                assert_eq!(
                    headers_rx.recv_timeout(Duration::from_secs(2)).ok(),
                    Some(1),
                    "server must receive request headers before cancel timer starts"
                );
                std::thread::sleep(Duration::from_millis(100));
                *trigger_at.lock().unwrap() = Some(Instant::now());
                cancelled.store(true, Ordering::SeqCst);
                waker.wake();
            })
        };

        let started = Instant::now();
        let result = with_cancel_waker(&waker, || {
            with_cancellation(&|| cancelled.load(Ordering::SeqCst), || {
                agent
                    .post(&url)
                    .send_json(&serde_json::json!({"prompt": "silent hang"}))
            })
        });
        let finished = Instant::now();
        canceller.join().unwrap();

        assert!(cancelled.load(Ordering::SeqCst));
        assert!(waker.is_woken());
        assert!(
            is_connection_aborted(&result),
            "expected ConnectionAborted cancellation error, got {result:?}"
        );
        let trigger_time = trigger_at.lock().unwrap().expect("cancel triggered");
        let cancel_to_return = finished.duration_since(trigger_time);
        eprintln!(
            "[P1-4] silent-cancel wake: cancel_to_return={:.3} ms, total={:.3} ms",
            cancel_to_return.as_secs_f64() * 1000.0,
            finished.duration_since(started).as_secs_f64() * 1000.0
        );
        assert!(
            cancel_to_return < Duration::from_millis(30),
            "cancel-to-return took {cancel_to_return:?}, expected < 30ms"
        );
        assert_eq!(
            closed_rx.recv_timeout(Duration::from_secs(1)).ok(),
            Some(1),
            "server must observe cancelled connection closed by client"
        );

        // Reusing the same ureq agent pool must NOT hand back the cancelled socket.
        let fresh_waker = CancelWaker::new();
        let mut response = with_cancel_waker(&fresh_waker, || {
            with_cancellation(&|| false, || {
                agent
                    .post(&url)
                    .send_json(&serde_json::json!({"prompt": "after cancel"}))
            })
        })
        .expect("follow-up request on fresh connection succeeds");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response.body_mut().read_to_string().unwrap(),
            "ok",
            "follow-up body"
        );
        assert_eq!(server.accepted.load(Ordering::SeqCst), 2);
        drop(response);
        drop(agent);
    }

    #[test]
    fn cancel_waker_maps_to_backend_cancelled_on_send_json() {
        let (headers_tx, headers_rx) = mpsc::channel::<()>();
        let server = spawn_loopback_server(move |mut stream, _id| {
            if !read_http_headers(&mut stream) {
                return;
            }
            let _ = headers_tx.send(());
            wait_for_client_close(&mut stream);
        });
        let url = format!("http://{}/v1/chat/completions", server.addr);
        let agent = client(loopback_config(Some(Duration::from_secs(5))));
        let cancelled = Arc::new(AtomicBool::new(false));
        let waker = CancelWaker::new();
        let trigger_at = Arc::new(std::sync::Mutex::new(None::<Instant>));

        let canceller = {
            let cancelled = Arc::clone(&cancelled);
            let waker = waker.clone();
            let trigger_at = Arc::clone(&trigger_at);
            std::thread::spawn(move || {
                headers_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("request headers arrived");
                std::thread::sleep(Duration::from_millis(100));
                *trigger_at.lock().unwrap() = Some(Instant::now());
                cancelled.store(true, Ordering::SeqCst);
                waker.wake();
            })
        };

        let result = with_cancel_waker(&waker, || {
            send_json(
                agent.post(&url),
                &serde_json::json!({"prompt": "cancel me"}),
                &|| cancelled.load(Ordering::SeqCst),
            )
        });
        let finished = Instant::now();
        canceller.join().unwrap();

        assert!(
            matches!(result, Err(BackendError::Cancelled)),
            "expected BackendError::Cancelled, got {result:?}"
        );
        let cancel_to_return = finished.duration_since(trigger_at.lock().unwrap().unwrap());
        assert!(
            cancel_to_return < Duration::from_millis(30),
            "send_json cancel-to-return took {cancel_to_return:?}, expected < 30ms"
        );
        assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
        drop(agent);
    }

    #[test]
    fn cancel_waker_interrupts_partial_body_hang_within_30ms() {
        let (partial_tx, partial_rx) = mpsc::channel::<()>();
        let server = spawn_loopback_server(move |mut stream, id| {
            if !read_http_headers(&mut stream) {
                return;
            }
            if id == 1 {
                // Advertise 64 bytes but send only 4, then stay silent.
                if stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\npart")
                    .is_err()
                {
                    return;
                }
                let _ = partial_tx.send(());
                wait_for_client_close(&mut stream);
            } else if stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .is_ok()
            {
                wait_for_client_close(&mut stream);
            }
        });
        let url = format!("http://{}/stream", server.addr);
        let agent = client(loopback_config(Some(Duration::from_secs(5))));
        let cancelled = Arc::new(AtomicBool::new(false));
        let waker = CancelWaker::new();
        let trigger_at = Arc::new(std::sync::Mutex::new(None::<Instant>));

        let canceller = {
            let cancelled = Arc::clone(&cancelled);
            let waker = waker.clone();
            let trigger_at = Arc::clone(&trigger_at);
            std::thread::spawn(move || {
                partial_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("partial body sent");
                std::thread::sleep(Duration::from_millis(100));
                *trigger_at.lock().unwrap() = Some(Instant::now());
                cancelled.store(true, Ordering::SeqCst);
                waker.wake();
            })
        };

        let body_result = with_cancel_waker(&waker, || {
            with_cancellation(&|| cancelled.load(Ordering::SeqCst), || {
                let mut response = agent
                    .post(&url)
                    .send_json(&serde_json::json!({"body": "hang"}))
                    .map_err(map_ureq_error)?;
                read_bytes(response.body_mut(), 1024, &|| cancelled.load(Ordering::SeqCst))
            })
        });
        let finished = Instant::now();
        // Match `backend.rs` `control.check_cancelled()?` after response body read.
        let mapped: Result<Vec<u8>, BackendError> = if cancelled.load(Ordering::SeqCst) {
            Err(BackendError::Cancelled)
        } else {
            body_result
        };
        canceller.join().unwrap();

        assert!(
            matches!(mapped, Err(BackendError::Cancelled)),
            "expected body cancellation, got {mapped:?}"
        );
        let cancel_to_return = finished.duration_since(trigger_at.lock().unwrap().unwrap());
        eprintln!(
            "[P1-4] partial-body cancel-to-return: {:.3} ms",
            cancel_to_return.as_secs_f64() * 1000.0
        );
        assert!(
            cancel_to_return < Duration::from_millis(30),
            "partial-body cancel-to-return took {cancel_to_return:?}, expected < 30ms"
        );

        let mut response = agent
            .post(&url)
            .send_json(&serde_json::json!({"next": 1}))
            .expect("follow-up request succeeds");
        assert_eq!(response.body_mut().read_to_string().unwrap(), "ok");
        assert_eq!(server.accepted.load(Ordering::SeqCst), 2);
        drop(response);
        drop(agent);
    }

    #[test]
    fn cancel_waker_reads_delayed_and_split_200_and_reuses_connection() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = {
            let calls = Arc::clone(&calls);
            spawn_loopback_server(move |mut stream, _id| {
                stream.set_nodelay(true).ok();
                loop {
                    if !read_http_headers(&mut stream) {
                        break;
                    }
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    let body = format!("response-{call}");
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let ok = match call {
                        0 => {
                            std::thread::sleep(Duration::from_millis(30));
                            stream.write_all(format!("{headers}{body}").as_bytes())
                        }
                        1 => {
                            // Split headers and body across separate TCP writes so
                            // readiness fires while framing is still incomplete.
                            let half = headers.len() / 2;
                            stream
                                .write_all(&headers.as_bytes()[..half])
                                .and_then(|()| {
                                    std::thread::sleep(Duration::from_millis(3));
                                    stream.write_all(&headers.as_bytes()[half..])
                                })
                                .and_then(|()| {
                                    std::thread::sleep(Duration::from_millis(5));
                                    stream.write_all(&body.as_bytes()[..2])
                                })
                                .and_then(|()| {
                                    std::thread::sleep(Duration::from_millis(5));
                                    stream.write_all(&body.as_bytes()[2..])
                                })
                        }
                        2 => {
                            std::thread::sleep(Duration::from_millis(50));
                            stream.write_all(format!("{headers}{body}").as_bytes())
                        }
                        _ => {
                            // Already-writable/immediate response race window.
                            stream.write_all(format!("{headers}{body}").as_bytes())
                        }
                    };
                    if ok.is_err() {
                        break;
                    }
                }
            })
        };
        let url = format!("http://{}/v1/chat/completions", server.addr);
        let agent = client(loopback_config(Some(Duration::from_secs(2))));

        for call in 0..8 {
            let waker = CancelWaker::new();
            let result = with_cancel_waker(&waker, || {
                with_cancellation(&|| false, || {
                    agent
                        .post(&url)
                        .send_json(&serde_json::json!({"seq": call}))
                })
            });
            let mut response = result.unwrap_or_else(|e| panic!("request {call} failed: {e:?}"));
            assert_eq!(response.status().as_u16(), 200);
            let text = response.body_mut().read_to_string().unwrap();
            assert_eq!(text, format!("response-{call}"));
            assert!(!waker.is_woken());
            drop(response);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        assert_eq!(
            server.accepted.load(Ordering::SeqCst),
            1,
            "healthy keep-alive connections must be reused across CancelWaker scopes"
        );
        drop(agent);
    }

    #[test]
    fn cancel_waker_respects_short_read_timeout_without_cancel() {
        let (headers_tx, headers_rx) = mpsc::channel::<usize>();
        let (closed_tx, closed_rx) = mpsc::channel::<usize>();
        let server = spawn_loopback_server(move |mut stream, id| {
            if !read_http_headers(&mut stream) {
                return;
            }
            let _ = headers_tx.send(id);
            // Silent server, never cancelled; hold open until client times out.
            wait_for_client_close(&mut stream);
            let _ = closed_tx.send(id);
        });
        let url = format!("http://{}/slow", server.addr);
        let agent = client(loopback_config(Some(Duration::from_millis(120))));
        let waker = CancelWaker::new();

        let started = Instant::now();
        let result = with_cancel_waker(&waker, || {
            with_cancellation(&|| false, || {
                agent
                    .post(&url)
                    .send_json(&serde_json::json!({"timeout": 120}))
            })
        });
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(ureq::Error::Timeout(ureq::Timeout::RecvResponse))),
            "expected RecvResponse timeout, got {result:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed < Duration::from_secs(1),
            "120ms read timeout fired at unexpected time: {elapsed:?}"
        );
        assert!(!waker.is_woken());
        assert_eq!(closed_rx.recv_timeout(Duration::from_secs(1)).ok(), Some(1));
        assert!(headers_rx.try_recv().is_ok() || server.accepted.load(Ordering::SeqCst) == 1);
        drop(agent);
    }

    #[test]
    fn cancel_waker_respects_with_read_deadline() {
        let server = spawn_loopback_server(move |mut stream, _id| {
            if !read_http_headers(&mut stream) {
                return;
            }
            wait_for_client_close(&mut stream);
        });
        let url = format!("http://{}/deadline", server.addr);
        let agent = client(loopback_config(Some(Duration::from_secs(5))));
        let waker = CancelWaker::new();

        let started = Instant::now();
        let result = with_cancel_waker(&waker, || {
            with_cancellation(&|| false, || {
                with_read_deadline(Instant::now() + Duration::from_millis(110), || {
                    agent
                        .post(&url)
                        .send_json(&serde_json::json!({"deadline": true}))
                })
            })
        });
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(ureq::Error::Timeout(_))),
            "expected timeout from READ_DEADLINE, got {result:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(90) && elapsed < Duration::from_millis(800),
            "READ_DEADLINE (110ms) not honored promptly: {elapsed:?}"
        );
        drop(agent);
    }

    #[test]
    fn cancel_waker_wake_without_cancel_flag_and_pre_woken_abort_fast() {
        let (headers_tx, headers_rx) = mpsc::channel::<()>();
        let server = spawn_loopback_server(move |mut stream, _id| {
            if !read_http_headers(&mut stream) {
                return;
            }
            let _ = headers_tx.send(());
            wait_for_client_close(&mut stream);
        });
        let url = format!("http://{}/hang", server.addr);
        let agent = client(loopback_config(Some(Duration::from_secs(2))));

        // 1. `wake()` without setting `cancelled`: must still abort promptly
        // without spinning until the 2s socket timeout.
        let waker = CancelWaker::new();
        let trigger_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let canceller = {
            let waker = waker.clone();
            let trigger_at = Arc::clone(&trigger_at);
            std::thread::spawn(move || {
                headers_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("headers received");
                std::thread::sleep(Duration::from_millis(80));
                *trigger_at.lock().unwrap() = Some(Instant::now());
                waker.wake();
            })
        };
        let result = with_cancel_waker(&waker, || {
            with_cancellation(&|| false, || {
                agent
                    .post(&url)
                    .send_json(&serde_json::json!({"wake_only": true}))
            })
        });
        let finished = Instant::now();
        canceller.join().unwrap();
        assert!(
            is_connection_aborted(&result),
            "waker-only wake should surface ConnectionAborted, got {result:?}"
        );
        let cancel_to_return = finished.duration_since(trigger_at.lock().unwrap().unwrap());
        assert!(
            cancel_to_return < Duration::from_millis(30),
            "wake-only cancel-to-return took {cancel_to_return:?}"
        );

        // 2. Already-woken waker before the request even starts.
        let pre_woken = CancelWaker::new();
        pre_woken.wake();
        assert!(pre_woken.is_woken());
        let started = Instant::now();
        let result = with_cancel_waker(&pre_woken, || {
            with_cancellation(&|| false, || {
                agent
                    .post(&url)
                    .send_json(&serde_json::json!({"pre_woken": true}))
            })
        });
        assert!(
            is_connection_aborted(&result),
            "pre-woken waker should abort with ConnectionAborted, got {result:?}"
        );
        assert!(started.elapsed() < Duration::from_millis(30));
        drop(agent);
    }

    #[test]
    fn cancel_transport_taints_on_cancel_but_not_on_healthy_idle() {
        use std::net::TcpListener;
        use ureq::unversioned::transport::Transport;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer_tx, peer_rx) = mpsc::channel::<TcpStream>();
        let acceptor = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = peer_tx.send(stream);
            }
        });
        let raw_client = TcpStream::connect(addr).unwrap();
        let peer = peer_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        acceptor.join().unwrap();
        raw_client.set_nonblocking(true).unwrap();

        let mut transport = CancelTransport {
            stream: raw_client,
            buffers: LazyBuffers::new(4096, 4096),
            cancel: Cancellation,
            tainted: false,
        };
        assert!(transport.is_open(), "fresh healthy socket is open");

        // Healthy readable data must clear readiness without tainting.
        let mut writer = &peer;
        writer.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let ready = transport.await_input(NextTimeout {
            after: Duration::from_secs(1).into(),
            reason: ureq::Timeout::RecvBody,
            ..NextTimeout::default()
        });
        assert!(ready.unwrap(), "healthy data should read");
        assert!(!transport.tainted && transport.is_open());

        // Resumable non-cancel timeout must NOT taint the transport (SSE slices).
        let timeout_result = with_cancellation(&|| false, || {
            transport.await_input(NextTimeout {
                after: Duration::from_millis(60).into(),
                reason: ureq::Timeout::RecvBody,
                ..NextTimeout::default()
            })
        });
        assert!(
            matches!(timeout_result, Err(ureq::Error::Timeout(ureq::Timeout::RecvBody))),
            "expected RecvBody timeout on idle healthy transport, got {timeout_result:?}"
        );
        assert!(
            !transport.tainted && transport.is_open(),
            "non-cancel timeout must leave transport untainted and open"
        );

        // Now sit idle on a nonblocking socket (peek returns WouldBlock), and
        // cancel via waker: await_input must fail with ConnectionAborted AND
        // mark the transport tainted so ureq can never pool it again.
        assert!(matches!(
            transport.stream.peek(&mut [0_u8; 8]),
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock
        ));
        let cancelled = Arc::new(AtomicBool::new(false));
        let waker = CancelWaker::new();
        let canceller = {
            let cancelled = Arc::clone(&cancelled);
            let waker = waker.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                cancelled.store(true, Ordering::SeqCst);
                waker.wake();
            })
        };
        let result = with_cancel_waker(&waker, || {
            with_cancellation(&|| cancelled.load(Ordering::SeqCst), || {
                transport.await_input(NextTimeout {
                    after: Duration::from_secs(5).into(),
                    reason: ureq::Timeout::RecvBody,
                    ..NextTimeout::default()
                })
            })
        });
        canceller.join().unwrap();
        assert!(
            matches!(result, Err(ureq::Error::Io(ref e)) if e.kind() == io::ErrorKind::ConnectionAborted),
            "expected ConnectionAborted from await_input, got {result:?}"
        );
        assert!(
            !transport.is_open(),
            "cancelled transport must report is_open=false while its socket is still open"
        );
        drop(peer);
    }
}
