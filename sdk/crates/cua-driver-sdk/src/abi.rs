// Ported and adapted from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-sdk/src/abi.rs:36-109,
// 143-171, 391-456, 473-708, 710-1180, 1842-1863, 1865-2044
//! Stable C ABI below the UniFFI shell for the RustCUA IPC-only SDK.
//!
//! The exported functions are deliberately smaller and more conservative than
//! UniFFI's generated ABI. They use versioned symbols, opaque handles,
//! caller-visible ownership, and status codes. Every operation goes through
//! [`crate::CoreIpcClient`] to the E1 service: this crate loads no native
//! desktop write backend and opens no listener.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::{Arc, OnceLock};

use serde_json::Value;

use crate::DriverError;
use crate::long_call::LongCallCancel;
use crate::runtime::{DriverOptions, DriverRuntime, RuntimeOptions, RuntimeSession, TrustedSessionOptions};

pub const CUA_DRIVER_ABI_MAJOR: u16 = 1;
pub const CUA_DRIVER_ABI_MINOR: u16 = 1;
pub const CUA_DRIVER_ABI_PATCH: u16 = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Version of the implementation-neutral RustCUA Driver ABI.
pub struct CuaDriverAbiVersion {
    pub struct_size: u32,
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    pub reserved: u16,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Stable status codes returned across the C ABI.
pub enum CuaDriverStatus {
    Ok = 0,
    InvalidArgument = 1,
    NullPointer = 2,
    RuntimeUnavailable = 3,
    Shutdown = 4,
    Cancelled = 5,
    Internal = 6,
    Panic = 7,
    RuntimeConflict = 8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
/// Caller-owned byte buffer returned by the ABI.
/// Pass it to `cua_driver_buffer_free_v1`; freeing an empty buffer is harmless.
pub struct CuaDriverBuffer {
    pub data: *mut u8,
    pub len: usize,
    pub capacity: usize,
}

impl CuaDriverBuffer {
    const fn empty() -> Self {
        Self {
            data: ptr::null_mut(),
            len: 0,
            capacity: 0,
        }
    }

    fn from_string(value: String) -> Self {
        if value.is_empty() {
            return Self::empty();
        }
        let mut bytes = std::mem::ManuallyDrop::new(value.into_bytes());
        let len = bytes.len();
        let capacity = bytes.capacity();
        let data = bytes.as_mut_ptr();
        Self { data, len, capacity }
    }
}

/// Opaque IPC-only driver handle.
pub struct CuaDriverHandle {
    runtime: Arc<DriverRuntime>,
}

/// Opaque session handle whose actions are bound to one immutable public
/// session name and SDK client identity.
pub struct CuaDriverSessionHandle {
    session: Arc<RuntimeSession>,
}

// Its cancellation signal is the shared LongCallCancel primitive behind
// cua_driver_operation_cancel_v1, so a future C ABI long-call operation can
// share the same local signal without emitting a global stop.
/// Opaque token for one asynchronous operation.
pub struct CuaDriverOperation {
    state: Arc<LongCallCancel>,
}

/// Completion callback for asynchronous operations. It is called exactly once
/// unless the process terminates. Result and error buffers are caller-owned.
pub type CuaDriverCompletionV1 =
    extern "C" fn(context: *mut c_void, status: CuaDriverStatus, result: CuaDriverBuffer, error: CuaDriverBuffer);

#[derive(Debug)]
struct AbiFailure {
    status: CuaDriverStatus,
    message: String,
}

impl AbiFailure {
    fn new(status: CuaDriverStatus, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

fn abi_failure(error: DriverError) -> AbiFailure {
    let message = error.to_string();
    let status = match error {
        DriverError::Configuration { .. } | DriverError::InvalidArguments { .. } => CuaDriverStatus::InvalidArgument,
        DriverError::RuntimeUnavailable { .. } => CuaDriverStatus::RuntimeUnavailable,
        DriverError::Protocol { .. } => CuaDriverStatus::Internal,
        DriverError::Shutdown => CuaDriverStatus::Shutdown,
    };
    AbiFailure::new(status, message)
}

fn with_ffi_guard(
    out_error: *mut CuaDriverBuffer,
    operation: impl FnOnce() -> Result<(), AbiFailure>,
) -> CuaDriverStatus {
    // SAFETY: `out_error` is either null or a valid caller-owned out parameter.
    if let Some(out_error) = unsafe { out_error.as_mut() } {
        *out_error = CuaDriverBuffer::empty();
    }
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(Ok(())) => CuaDriverStatus::Ok,
        Ok(Err(error)) => {
            // SAFETY: `out_error` was validated above as null or writable.
            unsafe { write_error(out_error, error.message) };
            error.status
        }
        Err(_) => {
            // SAFETY: `out_error` was validated above as null or writable.
            unsafe {
                write_error(
                    out_error,
                    "the RustCUA SDK panicked; no panic crossed the C ABI".to_owned(),
                );
            }
            CuaDriverStatus::Panic
        }
    }
}

unsafe fn write_error(out_error: *mut CuaDriverBuffer, message: String) {
    // SAFETY: The caller guarantees `out_error` is null or a valid writable
    // CuaDriverBuffer pointer for the duration of this call.
    if let Some(out_error) = unsafe { out_error.as_mut() } {
        *out_error = CuaDriverBuffer::from_string(message);
    }
}

unsafe fn input_bytes<'a>(data: *const u8, len: usize) -> Result<&'a [u8], AbiFailure> {
    if len == 0 {
        return Ok(&[]);
    }
    if data.is_null() {
        return Err(AbiFailure::new(
            CuaDriverStatus::NullPointer,
            "non-empty input used a null data pointer",
        ));
    }
    // SAFETY: The caller guarantees `data` points to `len` readable bytes that
    // stay valid and unmodified for the duration of this call.
    Ok(unsafe { std::slice::from_raw_parts(data, len) })
}

unsafe fn required_handle<'a>(handle: *mut CuaDriverHandle) -> Result<&'a CuaDriverHandle, AbiFailure> {
    // SAFETY: The caller passes either a null pointer or a valid driver handle
    // pointer that remains alive and unmodified for the duration of this call.
    let handle = unsafe { handle.as_ref() };
    handle.ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "driver handle must not be null"))
}

unsafe fn required_session_handle<'a>(
    handle: *mut CuaDriverSessionHandle,
) -> Result<&'a CuaDriverSessionHandle, AbiFailure> {
    // SAFETY: The caller passes either a null pointer or a valid session handle
    // pointer that remains alive and unmodified for the duration of this call.
    let handle = unsafe { handle.as_ref() };
    handle.ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "session handle must not be null"))
}

struct AbiExecutor {
    runtime: tokio::runtime::Runtime,
}

impl AbiExecutor {
    fn handle(&self) -> &tokio::runtime::Handle {
        self.runtime.handle()
    }
}

/// The executor that drives asynchronous ABI completions.
fn abi_executor() -> Result<&'static AbiExecutor, AbiFailure> {
    static EXECUTOR: OnceLock<Result<AbiExecutor, String>> = OnceLock::new();
    match EXECUTOR.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("cua-driver-sdk-abi")
            .enable_all()
            .build()
            .map(|runtime| AbiExecutor { runtime })
            .map_err(|error| error.to_string())
    }) {
        Ok(executor) => Ok(executor),
        Err(error) => Err(AbiFailure::new(
            CuaDriverStatus::RuntimeUnavailable,
            format!("create RustCUA SDK ABI executor: {error}"),
        )),
    }
}

async fn invoke_driver_to_json(
    runtime: Arc<DriverRuntime>,
    name: String,
    arguments: Value,
) -> Result<String, AbiFailure> {
    let result = runtime.invoke_default(&name, arguments).await.map_err(abi_failure)?;
    Ok(result.raw_json)
}

async fn invoke_session_to_json(
    session: Arc<RuntimeSession>,
    name: String,
    arguments: Value,
) -> Result<String, AbiFailure> {
    let result = session.invoke(&name, arguments).await.map_err(abi_failure)?;
    Ok(result.raw_json)
}

fn spawn_completion<F>(
    executor: tokio::runtime::Handle,
    future: F,
    callback: CuaDriverCompletionV1,
    context: *mut c_void,
) -> Result<*mut CuaDriverOperation, AbiFailure>
where
    F: Future<Output = Result<String, AbiFailure>> + Send + 'static,
{
    let state = Arc::new(LongCallCancel::new());
    let operation = Box::new(CuaDriverOperation {
        state: Arc::clone(&state),
    });
    let context = context as usize;
    executor.spawn(async move {
        // A nested task converts a panic into a JoinError so it cannot unwind
        // through either the callback or the exported C function.
        let mut work = tokio::spawn(future);
        let completed = tokio::select! {
            joined = &mut work => match joined {
                Ok(result) => result,
                Err(error) if error.is_panic() => Err(AbiFailure::new(
                    CuaDriverStatus::Panic,
                    "the RustCUA SDK panicked during an asynchronous operation",
                )),
                Err(error) => Err(AbiFailure::new(
                    CuaDriverStatus::Internal,
                    format!("RustCUA SDK task failed: {error}"),
                )),
            },
            _ = state.cancelled() => {
                work.abort();
                Err(AbiFailure::new(
                    CuaDriverStatus::Cancelled,
                    "RustCUA operation was cancelled",
                ))
            }
        };
        let (status, result, error) = match completed {
            Ok(result) => (
                CuaDriverStatus::Ok,
                CuaDriverBuffer::from_string(result),
                CuaDriverBuffer::empty(),
            ),
            Err(error) => (
                error.status,
                CuaDriverBuffer::empty(),
                CuaDriverBuffer::from_string(error.message),
            ),
        };
        callback(context as *mut c_void, status, result, error);
    });
    Ok(Box::into_raw(operation))
}

#[unsafe(no_mangle)]
/// Read the runtime ABI version into `out_version`.
///
/// # Safety
/// `out_version` must be null or a valid pointer to writable `CuaDriverAbiVersion` storage.
pub unsafe extern "C" fn cua_driver_abi_version_v1(out_version: *mut CuaDriverAbiVersion) -> CuaDriverStatus {
    with_ffi_guard(ptr::null_mut(), || {
        // SAFETY: `out_version` is null or a valid caller-owned out parameter.
        let out_version = unsafe { out_version.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_version must not be null"))?;
        *out_version = CuaDriverAbiVersion {
            struct_size: std::mem::size_of::<CuaDriverAbiVersion>() as u32,
            major: CUA_DRIVER_ABI_MAJOR,
            minor: CUA_DRIVER_ABI_MINOR,
            patch: CUA_DRIVER_ABI_PATCH,
            reserved: 0,
        };
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Return whether this runtime supports a caller compiled for `major.minor`.
pub extern "C" fn cua_driver_abi_is_compatible_v1(major: u16, minor: u16) -> bool {
    catch_unwind(|| {
        major == CUA_DRIVER_ABI_MAJOR
            && matches!(
                minor.cmp(&CUA_DRIVER_ABI_MINOR),
                std::cmp::Ordering::Less | std::cmp::Ordering::Equal
            )
    })
    .unwrap_or(false)
}

#[unsafe(no_mangle)]
/// Free and clear a buffer returned by this ABI. Repeated calls are harmless.
///
/// # Safety
/// `buffer` must be null or point to a valid `CuaDriverBuffer` returned by this ABI.
pub unsafe extern "C" fn cua_driver_buffer_free_v1(buffer: *mut CuaDriverBuffer) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `buffer` is null or a valid caller-owned buffer slot.
        let Some(buffer) = (unsafe { buffer.as_mut() }) else {
            return;
        };
        if !buffer.data.is_null() && buffer.capacity > 0 {
            // SAFETY: `data`, `len`, and `capacity` were produced by
            // `CuaDriverBuffer::from_string` via `ManuallyDrop<Vec<u8>>`; the
            // buffer is reset to empty below so repeated frees are harmless.
            drop(unsafe { Vec::from_raw_parts(buffer.data, buffer.len, buffer.capacity) });
        }
        *buffer = CuaDriverBuffer::empty();
    }));
}

#[unsafe(no_mangle)]
/// Create an IPC-only driver client. `options_json` is empty or a UTF-8 JSON
/// object accepting optional `ipc_endpoint` and `timeout_ms` fields. Unknown
/// fields fail closed. Creation never connects and loads no native desktop
/// writer.
///
/// # Safety
/// `options_json` must point to `options_len` readable bytes when `options_len > 0`; `out_handle` and
/// `out_error` must be null or valid writable out parameters.
pub unsafe extern "C" fn cua_driver_create_v1(
    options_json: *const u8,
    options_len: usize,
    out_handle: *mut *mut CuaDriverHandle,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `out_handle` is null or a valid caller-owned out parameter.
        let out_handle = unsafe { out_handle.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_handle must not be null"))?;
        *out_handle = ptr::null_mut();
        // SAFETY: `options_json` / `options_len` follow the input-buffer contract.
        let bytes = unsafe { input_bytes(options_json, options_len) }?;
        let options: DriverOptions = if bytes.is_empty() {
            DriverOptions::default()
        } else {
            serde_json::from_slice(bytes).map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("invalid driver options JSON: {error}"),
                )
            })?
        };
        let runtime = DriverRuntime::create(RuntimeOptions {
            ipc_endpoint: options.ipc_endpoint,
            timeout_ms: options.timeout_ms,
            activity_observer: None,
        })
        .map_err(abi_failure)?;
        *out_handle = Box::into_raw(Box::new(CuaDriverHandle { runtime }));
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Destroy and clear a driver handle. Repeated calls are harmless. In-flight
/// operations retain their own runtime reference until completion.
///
/// # Safety
/// `handle` must be null or point to a valid `CuaDriverHandle` pointer slot created by this ABI.
pub unsafe extern "C" fn cua_driver_destroy_v1(handle: *mut *mut CuaDriverHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is null or a valid caller-owned handle slot.
        let Some(handle) = (unsafe { handle.as_mut() }) else {
            return;
        };
        let owned = std::mem::replace(handle, ptr::null_mut());
        if !owned.is_null() {
            // SAFETY: `owned` was allocated by `Box::into_raw` in `cua_driver_create_v1`.
            let owned = unsafe { Box::from_raw(owned) };
            drop(owned);
        }
    }));
}

#[unsafe(no_mangle)]
/// Return whether the driver client still accepts operations.
///
/// # Safety
/// `handle` must be a valid live handle or null; `out_available` must be null or writable; `out_error` must be null or writable.
pub unsafe extern "C" fn cua_driver_is_available_v1(
    handle: *mut CuaDriverHandle,
    out_available: *mut bool,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI handle contract.
        let driver = unsafe { required_handle(handle) }?;
        // SAFETY: `out_available` is null or a valid caller-owned out parameter.
        let out_available = unsafe { out_available.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_available must not be null"))?;
        *out_available = driver.runtime.is_running();
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Return driver metadata as caller-owned UTF-8 JSON. `transport` is always
/// `"ipc"` and `native_desktop_write` is always `false`.
///
/// # Safety
/// `handle` must be a valid live handle or null; `out_json` and `out_error` must be null or writable buffers.
pub unsafe extern "C" fn cua_driver_metadata_json_v1(
    handle: *mut CuaDriverHandle,
    out_json: *mut CuaDriverBuffer,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI handle contract.
        let driver = unsafe { required_handle(handle) }?;
        if !driver.runtime.is_running() {
            return Err(AbiFailure::new(
                CuaDriverStatus::Shutdown,
                "the Cua Driver SDK has been shut down",
            ));
        }
        // SAFETY: `out_json` is null or a valid caller-owned out parameter.
        let out_json = unsafe { out_json.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_json must not be null"))?;
        let metadata = driver.runtime.metadata().map_err(abi_failure)?;
        let json = serde_json::to_string(&metadata)
            .map_err(|error| AbiFailure::new(CuaDriverStatus::Internal, error.to_string()))?;
        *out_json = CuaDriverBuffer::from_string(json);
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Return the canonical IPC tool inventory as caller-owned UTF-8 JSON.
///
/// # Safety
/// `handle` must be a valid live handle or null; `out_json` and `out_error` must be null or writable buffers.
pub unsafe extern "C" fn cua_driver_list_tools_json_v1(
    handle: *mut CuaDriverHandle,
    out_json: *mut CuaDriverBuffer,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI handle contract.
        let driver = unsafe { required_handle(handle) }?;
        if !driver.runtime.is_running() {
            return Err(AbiFailure::new(
                CuaDriverStatus::Shutdown,
                "the Cua Driver SDK has been shut down",
            ));
        }
        // SAFETY: `out_json` is null or a valid caller-owned out parameter.
        let out_json = unsafe { out_json.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_json must not be null"))?;
        let json = driver.runtime.tools_list_json().map_err(abi_failure)?;
        *out_json = CuaDriverBuffer::from_string(json);
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Invoke a named IPC tool asynchronously. `arguments_json` must be a JSON
/// object. Cancellation is requested with `cua_driver_operation_cancel_v1`;
/// release the token after completion.
///
/// # Safety
/// `handle` must be a valid live handle or null; pointer/length pairs must be readable; `callback` must be a valid function pointer; `out_operation` and `out_error` must be null or writable out parameters.
pub unsafe extern "C" fn cua_driver_invoke_v1(
    handle: *mut CuaDriverHandle,
    name: *const u8,
    name_len: usize,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI handle contract.
        let driver = unsafe { required_handle(handle) }?;
        let callback = callback
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "completion callback must not be null"))?;
        // SAFETY: `out_operation` is null or a valid caller-owned out parameter.
        let out_operation = unsafe { out_operation.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_operation must not be null"))?;
        *out_operation = ptr::null_mut();
        // SAFETY: `name` / `name_len` follow the input-buffer contract.
        let name_bytes = unsafe { input_bytes(name, name_len) }?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("tool name must be UTF-8: {error}"),
                )
            })?
            .to_owned();
        if name.is_empty() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool name must not be empty",
            ));
        }
        // SAFETY: `arguments_json` / `arguments_len` follow the input-buffer contract.
        let argument_bytes = unsafe { input_bytes(arguments_json, arguments_len) }?;
        let arguments: Value = serde_json::from_slice(argument_bytes).map_err(|error| {
            AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                format!("invalid tool arguments JSON: {error}"),
            )
        })?;
        if !arguments.is_object() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool arguments must be a JSON object",
            ));
        }
        let runtime = Arc::clone(&driver.runtime);
        let executor = abi_executor()?.handle().clone();
        *out_operation = spawn_completion(
            executor,
            invoke_driver_to_json(runtime, name, arguments),
            callback,
            context,
        )?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Create a session handle binding a public session name and SDK client
/// identity. `options_json` must be a JSON object with `public_session`, `mode`
/// (`standard`, `bounded`, or `unrestricted`), `ttl_seconds`, and
/// `idle_ttl_seconds`. Unknown fields fail closed. E1 remains the authority over
/// physical input and leases.
///
/// # Safety
/// `handle` must be a valid live handle or null; `options_json` must be readable for `options_len` bytes; `out_session` and `out_error` must be null or writable out parameters.
pub unsafe extern "C" fn cua_driver_session_create_v1(
    handle: *mut CuaDriverHandle,
    options_json: *const u8,
    options_len: usize,
    out_session: *mut *mut CuaDriverSessionHandle,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI handle contract.
        let driver = unsafe { required_handle(handle) }?;
        // SAFETY: `out_session` is null or a valid caller-owned out parameter.
        let out_session = unsafe { out_session.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_session must not be null"))?;
        *out_session = ptr::null_mut();
        // SAFETY: `options_json` / `options_len` follow the input-buffer contract.
        let bytes = unsafe { input_bytes(options_json, options_len) }?;
        let options: TrustedSessionOptions = serde_json::from_slice(bytes).map_err(|error| {
            AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                format!("invalid trusted session options JSON: {error}"),
            )
        })?;
        let session = driver.runtime.create_session(options).map_err(abi_failure)?;
        *out_session = Box::into_raw(Box::new(CuaDriverSessionHandle { session }));
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Destroy a session handle and emit its `SessionEnded` lifecycle event.
/// Repeated calls are harmless.
///
/// # Safety
/// `handle` must be null or point to a valid `CuaDriverSessionHandle` pointer slot created by this ABI.
pub unsafe extern "C" fn cua_driver_session_destroy_v1(handle: *mut *mut CuaDriverSessionHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is null or a valid caller-owned session handle slot.
        let Some(handle) = (unsafe { handle.as_mut() }) else {
            return;
        };
        let owned = std::mem::replace(handle, ptr::null_mut());
        if !owned.is_null() {
            // SAFETY: `owned` was allocated by `Box::into_raw` in `cua_driver_session_create_v1`.
            let owned = unsafe { Box::from_raw(owned) };
            owned.session.close();
            drop(owned);
        }
    }));
}

#[unsafe(no_mangle)]
/// Invoke a named IPC tool through an already-bound session context.
///
/// # Safety
/// `handle` must be a valid live session handle or null; pointer/length pairs must be readable; `callback` must be a valid function pointer; `out_operation` and `out_error` must be null or writable out parameters.
pub unsafe extern "C" fn cua_driver_session_invoke_v1(
    handle: *mut CuaDriverSessionHandle,
    name: *const u8,
    name_len: usize,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI session-handle contract.
        let session_handle = unsafe { required_session_handle(handle) }?;
        let callback = callback
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "completion callback must not be null"))?;
        // SAFETY: `out_operation` is null or a valid caller-owned out parameter.
        let out_operation = unsafe { out_operation.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_operation must not be null"))?;
        *out_operation = ptr::null_mut();
        // SAFETY: `name` / `name_len` follow the input-buffer contract.
        let name_bytes = unsafe { input_bytes(name, name_len) }?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("tool name must be UTF-8: {error}"),
                )
            })?
            .to_owned();
        if name.is_empty() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool name must not be empty",
            ));
        }
        // SAFETY: `arguments_json` / `arguments_len` follow the input-buffer contract.
        let argument_bytes = unsafe { input_bytes(arguments_json, arguments_len) }?;
        let arguments: Value = serde_json::from_slice(argument_bytes).map_err(|error| {
            AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                format!("invalid tool arguments JSON: {error}"),
            )
        })?;
        if !arguments.is_object() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool arguments must be a JSON object",
            ));
        }
        let session = Arc::clone(&session_handle.session);
        let executor = abi_executor()?.handle().clone();
        *out_operation = spawn_completion(
            executor,
            invoke_session_to_json(session, name, arguments),
            callback,
            context,
        )?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Stop admission, drain admitted calls, and finalize SDK-owned resources. The
/// result buffer delivered to the callback contains the JSON text `null`.
/// This closes only this SDK client; it does not send `CoreIpcRequest::Shutdown`
/// to the E1 service.
///
/// # Safety
/// `handle` must be a valid live handle or null; `callback` must be a valid function pointer; `out_operation` and `out_error` must be null or writable out parameters.
pub unsafe extern "C" fn cua_driver_shutdown_v1(
    handle: *mut CuaDriverHandle,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        // SAFETY: `handle` follows the C ABI handle contract.
        let driver = unsafe { required_handle(handle) }?;
        let callback = callback
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "completion callback must not be null"))?;
        // SAFETY: `out_operation` is null or a valid caller-owned out parameter.
        let out_operation = unsafe { out_operation.as_mut() }
            .ok_or_else(|| AbiFailure::new(CuaDriverStatus::NullPointer, "out_operation must not be null"))?;
        *out_operation = ptr::null_mut();
        let runtime = Arc::clone(&driver.runtime);
        let executor = abi_executor()?.handle().clone();
        *out_operation = spawn_completion(
            executor,
            async move {
                runtime.shutdown().await;
                Ok("null".to_owned())
            },
            callback,
            context,
        )?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
/// Request cancellation of an asynchronous operation.
///
/// # Safety
/// `operation` must be null or a live operation token returned by this ABI.
pub unsafe extern "C" fn cua_driver_operation_cancel_v1(operation: *mut CuaDriverOperation) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `operation` is null or a live token returned by this ABI.
        if let Some(operation) = unsafe { operation.as_ref() } {
            operation.state.cancel();
        }
    }));
}

#[unsafe(no_mangle)]
/// Release and clear an operation token. Repeated calls are harmless.
///
/// # Safety
/// `operation` must be null or point to a valid operation pointer slot returned by this ABI.
pub unsafe extern "C" fn cua_driver_operation_release_v1(operation: *mut *mut CuaDriverOperation) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `operation` is null or a valid caller-owned operation slot.
        let Some(operation) = (unsafe { operation.as_mut() }) else {
            return;
        };
        let owned = std::mem::replace(operation, ptr::null_mut());
        if !owned.is_null() {
            // SAFETY: `owned` was allocated by `Box::into_raw` in `spawn_completion`.
            let owned = unsafe { Box::from_raw(owned) };
            drop(owned);
        }
    }));
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use tokio::sync::oneshot;

    struct TestCallbackResult {
        status: CuaDriverStatus,
        result: String,
        error: String,
    }

    fn buffer_text(buffer: &CuaDriverBuffer) -> String {
        if buffer.data.is_null() || buffer.len == 0 {
            return String::new();
        }
        // SAFETY: `buffer` was produced by the ABI and stays valid until freed.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.data, buffer.len) };
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn take_buffer_text(buffer: &mut CuaDriverBuffer) -> String {
        let text = buffer_text(buffer);
        // SAFETY: `buffer` is a valid ABI buffer; `cua_driver_buffer_free_v1`
        // clears it and repeated frees are harmless.
        unsafe { cua_driver_buffer_free_v1(buffer) };
        text
    }

    extern "C" fn test_completion(
        context: *mut c_void,
        status: CuaDriverStatus,
        mut result: CuaDriverBuffer,
        mut error: CuaDriverBuffer,
    ) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: the test leaks exactly one `Box<oneshot::Sender<_>>` into `context`.
            let sender = unsafe { Box::from_raw(context.cast::<oneshot::Sender<TestCallbackResult>>()) };
            let result_text = take_buffer_text(&mut result);
            let error_text = take_buffer_text(&mut error);
            let _ = sender.send(TestCallbackResult {
                status,
                result: result_text,
                error: error_text,
            });
        }));
    }

    #[test]
    fn abi_layout_and_status_values_are_stable() {
        assert_eq!(std::mem::size_of::<CuaDriverAbiVersion>(), 12);
        assert_eq!(std::mem::size_of::<CuaDriverBuffer>(), std::mem::size_of::<usize>() * 3);
        assert_eq!(CuaDriverStatus::Ok as i32, 0);
        assert_eq!(CuaDriverStatus::NullPointer as i32, 2);
        assert_eq!(CuaDriverStatus::RuntimeUnavailable as i32, 3);
        assert_eq!(CuaDriverStatus::Panic as i32, 7);
        assert_eq!(CuaDriverStatus::RuntimeConflict as i32, 8);
        assert!(cua_driver_abi_is_compatible_v1(1, 0));
        assert!(cua_driver_abi_is_compatible_v1(1, 1));
        assert!(!cua_driver_abi_is_compatible_v1(1, 2));
        assert!(!cua_driver_abi_is_compatible_v1(2, 0));
    }

    #[test]
    fn generated_header_exposes_the_exported_v1_contract() {
        let header = include_str!("../../../include/cua_driver_abi.h");
        assert!(header.contains("Do not edit"));
        for declaration in [
            "#define CUA_DRIVER_ABI_MAJOR 1",
            "#define CUA_DRIVER_ABI_MINOR 1",
            "#define CUA_DRIVER_ABI_PATCH 0",
            "CUA_DRIVER_STATUS_OK = 0",
            "CUA_DRIVER_STATUS_INVALID_ARGUMENT = 1",
            "CUA_DRIVER_STATUS_NULL_POINTER = 2",
            "CUA_DRIVER_STATUS_RUNTIME_UNAVAILABLE = 3",
            "CUA_DRIVER_STATUS_SHUTDOWN = 4",
            "CUA_DRIVER_STATUS_CANCELLED = 5",
            "CUA_DRIVER_STATUS_INTERNAL = 6",
            "CUA_DRIVER_STATUS_PANIC = 7",
            "CUA_DRIVER_STATUS_RUNTIME_CONFLICT = 8",
            "cua_driver_abi_version_v1",
            "cua_driver_abi_is_compatible_v1",
            "cua_driver_buffer_free_v1",
            "cua_driver_create_v1",
            "cua_driver_destroy_v1",
            "cua_driver_is_available_v1",
            "cua_driver_metadata_json_v1",
            "cua_driver_list_tools_json_v1",
            "cua_driver_invoke_v1",
            "cua_driver_session_create_v1",
            "cua_driver_session_destroy_v1",
            "cua_driver_session_invoke_v1",
            "cua_driver_shutdown_v1",
            "cua_driver_operation_cancel_v1",
            "cua_driver_operation_release_v1",
        ] {
            assert!(header.contains(declaration), "header omitted {declaration}");
        }
    }

    #[test]
    fn panic_is_contained_as_status() {
        let mut error = CuaDriverBuffer::empty();
        let status = with_ffi_guard(&mut error, || -> Result<(), AbiFailure> {
            panic!("contained test panic")
        });
        assert_eq!(status, CuaDriverStatus::Panic);
        let message = take_buffer_text(&mut error);
        assert!(message.contains("no panic crossed"));
    }

    #[test]
    fn null_pointer_defenses_return_null_pointer_status() {
        // SAFETY: null is a documented probe input for this function.
        let version_status = unsafe { cua_driver_abi_version_v1(ptr::null_mut()) };
        assert_eq!(version_status, CuaDriverStatus::NullPointer);

        let mut error = CuaDriverBuffer::empty();
        // SAFETY: null out_handle is a documented probe input; `error` is valid.
        let status = unsafe { cua_driver_create_v1(ptr::null(), 0, ptr::null_mut(), &mut error) };
        assert_eq!(status, CuaDriverStatus::NullPointer);
        let message = take_buffer_text(&mut error);
        assert!(message.contains("out_handle"));

        let mut handle = ptr::null_mut();
        // SAFETY: non-empty input with a null pointer must be rejected before dereference.
        let status = unsafe { cua_driver_create_v1(ptr::null(), 4, &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::NullPointer);
        assert!(handle.is_null());
        let message = take_buffer_text(&mut error);
        assert!(message.contains("null data pointer"));

        // SAFETY: null buffer and handle pointers are documented harmless inputs.
        unsafe {
            cua_driver_buffer_free_v1(ptr::null_mut());
            cua_driver_destroy_v1(ptr::null_mut());
            cua_driver_session_destroy_v1(ptr::null_mut());
            cua_driver_operation_cancel_v1(ptr::null_mut());
            cua_driver_operation_release_v1(ptr::null_mut());
        }
        assert!(handle.is_null());
    }

    #[test]
    fn invalid_options_fail_closed() {
        let mut handle = ptr::null_mut();
        let mut error = CuaDriverBuffer::empty();
        let bad_json = br#"{"unknown_field":true}"#;
        // SAFETY: valid input slice and out pointers for the duration of the call.
        let status = unsafe { cua_driver_create_v1(bad_json.as_ptr(), bad_json.len(), &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::InvalidArgument);
        assert!(handle.is_null());
        let message = take_buffer_text(&mut error);
        assert!(message.contains("invalid driver options JSON"), "{message}");

        let empty_endpoint = br#"{"ipc_endpoint":"   "}"#;
        // SAFETY: valid input slice and out pointers for the duration of the call.
        let status =
            unsafe { cua_driver_create_v1(empty_endpoint.as_ptr(), empty_endpoint.len(), &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::InvalidArgument);
        let message = take_buffer_text(&mut error);
        assert!(message.contains("ipc_endpoint"), "{message}");

        let zero_timeout = br#"{"timeout_ms":0}"#;
        // SAFETY: valid input slice and out pointers for the duration of the call.
        let status =
            unsafe { cua_driver_create_v1(zero_timeout.as_ptr(), zero_timeout.len(), &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::InvalidArgument);
        let message = take_buffer_text(&mut error);
        assert!(message.contains("timeout_ms"), "{message}");
    }

    #[test]
    fn owned_buffers_and_handles_are_idempotently_released() {
        let mut buffer = CuaDriverBuffer::from_string("owned".to_owned());
        assert_eq!(buffer.len, 5);
        // SAFETY: valid owned buffer; repeated frees are documented harmless.
        unsafe {
            cua_driver_buffer_free_v1(&mut buffer);
            cua_driver_buffer_free_v1(&mut buffer);
        }
        assert!(buffer.data.is_null());
        assert_eq!(buffer.len, 0);
        assert_eq!(buffer.capacity, 0);

        let mut handle = ptr::null_mut();
        let mut error = CuaDriverBuffer::empty();
        // SAFETY: null options with zero length is valid; out pointers are valid.
        let status = unsafe { cua_driver_create_v1(ptr::null(), 0, &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::Ok);
        assert!(!handle.is_null());
        // SAFETY: valid owned handle; repeated destroys are documented harmless.
        unsafe {
            cua_driver_destroy_v1(&mut handle);
            cua_driver_destroy_v1(&mut handle);
        }
        assert!(handle.is_null());
    }

    #[test]
    fn abi_can_own_two_runtime_handles_concurrently() {
        let mut first = ptr::null_mut();
        let mut second = ptr::null_mut();
        let mut first_error = CuaDriverBuffer::empty();
        let mut second_error = CuaDriverBuffer::empty();
        // SAFETY: null options with zero length and distinct out pointers are valid.
        let first_status = unsafe { cua_driver_create_v1(ptr::null(), 0, &mut first, &mut first_error) };
        // SAFETY: null options with zero length and distinct out pointers are valid.
        let second_status = unsafe { cua_driver_create_v1(ptr::null(), 0, &mut second, &mut second_error) };
        assert_eq!(first_status, CuaDriverStatus::Ok);
        assert_eq!(second_status, CuaDriverStatus::Ok);
        assert!(!first.is_null());
        assert!(!second.is_null());
        assert_ne!(first, second);
        // SAFETY: both handles are valid and owned by this test.
        unsafe {
            cua_driver_destroy_v1(&mut first);
            cua_driver_destroy_v1(&mut second);
        }
        assert!(first.is_null());
        assert!(second.is_null());
    }

    #[test]
    fn metadata_and_tool_inventory_report_ipc_only_surface() {
        let options = br#"{"ipc_endpoint":"\\\\.\\pipe\\cua-sdk-unit-test-absent","timeout_ms":50}"#;
        let mut handle = ptr::null_mut();
        let mut error = CuaDriverBuffer::empty();
        // SAFETY: valid input slice and out pointers for the duration of the call.
        let status = unsafe { cua_driver_create_v1(options.as_ptr(), options.len(), &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::Ok);
        assert!(!handle.is_null());

        let mut metadata_buffer = CuaDriverBuffer::empty();
        // SAFETY: valid handle, out buffers, and error pointer.
        let status = unsafe { cua_driver_metadata_json_v1(handle, &mut metadata_buffer, &mut error) };
        assert_eq!(status, CuaDriverStatus::Ok);
        let metadata_text = take_buffer_text(&mut metadata_buffer);
        let metadata: Value = serde_json::from_str(&metadata_text).unwrap();
        assert_eq!(metadata["transport"], "ipc");
        assert_eq!(metadata["native_desktop_write"], false);
        assert_eq!(metadata["embedded"], false);
        assert_eq!(metadata["ipc_protocol_version"], 2);
        assert_eq!(metadata["ipc_endpoint"], r"\\.\pipe\cua-sdk-unit-test-absent");

        let mut tools_buffer = CuaDriverBuffer::empty();
        // SAFETY: valid handle, out buffers, and error pointer.
        let status = unsafe { cua_driver_list_tools_json_v1(handle, &mut tools_buffer, &mut error) };
        assert_eq!(status, CuaDriverStatus::Ok);
        let tools_text = take_buffer_text(&mut tools_buffer);
        let tools: Value = serde_json::from_str(&tools_text).unwrap();
        assert_eq!(tools["transport"], "ipc");
        let names: Vec<&str> = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        for expected in crate::tools::TOOL_NAMES {
            assert!(names.contains(expected), "tool inventory omitted {expected}");
        }

        // SAFETY: valid owned handle.
        unsafe { cua_driver_destroy_v1(&mut handle) };
        assert!(handle.is_null());
    }

    #[tokio::test]
    async fn cancellation_completes_once_and_release_is_idempotent() {
        let (sender, receiver) = oneshot::channel::<TestCallbackResult>();
        let context = Box::into_raw(Box::new(sender)).cast::<c_void>();
        let mut operation = spawn_completion(
            abi_executor().unwrap().handle().clone(),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("never".to_owned())
            },
            test_completion,
            context,
        )
        .unwrap();
        // SAFETY: `operation` is a live token returned by `spawn_completion`.
        unsafe { cua_driver_operation_cancel_v1(operation) };
        let completed = tokio::time::timeout(Duration::from_secs(2), receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, CuaDriverStatus::Cancelled);
        assert!(completed.result.is_empty());
        assert!(completed.error.contains("cancelled"));
        // SAFETY: operation is live and owned by this test; repeated release is idempotent.
        unsafe {
            cua_driver_operation_release_v1(&mut operation);
            cua_driver_operation_release_v1(&mut operation);
        }
        assert!(operation.is_null());
    }
}
