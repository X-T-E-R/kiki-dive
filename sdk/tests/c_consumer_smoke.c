/*
 * Real C consumer smoke test for sdk/include/cua_driver_abi.h and libcua_driver_sdk.
 *
 * Modes:
 *   c_consumer_smoke
 *       Offline mode: points ipc_endpoint at a guaranteed-missing endpoint and
 *       verifies the SDK reports RuntimeUnavailable instead of a fake success.
 *   c_consumer_smoke --endpoint <pipe-or-uds-path>
 *       Live mode: connects to a loopback E1 IPC stub and runs
 *       status / observe / acquire_lease / stop plus a structured Busy refusal.
 */

#include "cua_driver_abi.h"

#include <inttypes.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#ifdef _WIN32
#include <process.h>
#include <windows.h>
static unsigned long current_pid(void) {
    return (unsigned long)_getpid();
}
static void sleep_ms(unsigned int ms) {
    Sleep(ms);
}
#else
#include <unistd.h>
static unsigned long current_pid(void) {
    return (unsigned long)getpid();
}
static void sleep_ms(unsigned int ms) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ms / 1000);
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}
#endif

static void fail_at(const char *file, int line, const char *fmt, ...) {
    va_list args;
    fprintf(stderr, "FAIL %s:%d: ", file, line);
    va_start(args, fmt);
    vfprintf(stderr, fmt, args);
    va_end(args);
    fprintf(stderr, "\n");
    fflush(stderr);
    exit(1);
}

#define CHECK(cond, ...)                            \
    do {                                            \
        if (!(cond)) {                              \
            fail_at(__FILE__, __LINE__, __VA_ARGS__); \
        }                                           \
    } while (0)

static void free_buffer(CuaDriverBuffer *buffer) {
    cua_driver_buffer_free_v1(buffer);
}

static int buffer_contains(const CuaDriverBuffer *buffer, const char *needle) {
    size_t needle_len = strlen(needle);
    if (needle_len == 0) {
        return 1;
    }
    if (buffer->data == NULL || buffer->len < needle_len) {
        return 0;
    }
    for (size_t i = 0; i + needle_len <= buffer->len; ++i) {
        if (memcmp(buffer->data + i, needle, needle_len) == 0) {
            return 1;
        }
    }
    return 0;
}

static void print_buffer(const char *label, const CuaDriverBuffer *buffer) {
    printf("%s: ", label);
    if (buffer->data != NULL && buffer->len > 0) {
        fwrite(buffer->data, 1, buffer->len, stdout);
    } else {
        printf("<empty>");
    }
    printf("\n");
    fflush(stdout);
}

struct Completion {
    atomic_int called;
    CuaDriverStatus status;
    CuaDriverBuffer result;
    CuaDriverBuffer error;
};

static void completion_init(struct Completion *completion) {
    memset(completion, 0, sizeof(*completion));
    atomic_init(&completion->called, 0);
}

static void on_completion(
    void *context,
    CuaDriverStatus status,
    CuaDriverBuffer result,
    CuaDriverBuffer error
) {
    struct Completion *completion = (struct Completion *)context;
    completion->status = status;
    completion->result = result;
    completion->error = error;
    atomic_store_explicit(&completion->called, 1, memory_order_release);
}

static void wait_completion(struct Completion *completion) {
    for (int i = 0; i < 4000; ++i) {
        if (atomic_load_explicit(&completion->called, memory_order_acquire)) {
            return;
        }
        sleep_ms(5);
    }
    fail_at(__FILE__, __LINE__, "completion callback did not fire within 20s");
}

static void require_callback_ok(const struct Completion *completion, const char *label) {
    if (completion->status != CUA_DRIVER_STATUS_OK) {
        fprintf(stderr, "FAIL %s: callback status %d\n", label, (int)completion->status);
        if (completion->error.data != NULL && completion->error.len > 0) {
            fprintf(stderr, "callback error: %.*s\n", (int)completion->error.len, (const char *)completion->error.data);
        }
        fflush(stderr);
        exit(1);
    }
}

static struct Completion run_driver_invoke(
    CuaDriverHandle *handle,
    const char *name,
    const char *arguments_json,
    CuaDriverStatus *sync_status
) {
    struct Completion completion;
    completion_init(&completion);
    CuaDriverOperation *operation = NULL;
    CuaDriverBuffer error = {0};
    CuaDriverStatus status = cua_driver_invoke_v1(
        handle,
        (const uint8_t *)name,
        strlen(name),
        (const uint8_t *)arguments_json,
        strlen(arguments_json),
        on_completion,
        &completion,
        &operation,
        &error
    );
    *sync_status = status;
    if (status != CUA_DRIVER_STATUS_OK) {
        completion.error = error;
        return completion;
    }
    free_buffer(&error);
    wait_completion(&completion);
    cua_driver_operation_release_v1(&operation);
    CHECK(operation == NULL, "driver invoke operation token was not released");
    return completion;
}

static struct Completion run_session_invoke(
    CuaDriverSessionHandle *session,
    const char *name,
    const char *arguments_json,
    CuaDriverStatus *sync_status
) {
    struct Completion completion;
    completion_init(&completion);
    CuaDriverOperation *operation = NULL;
    CuaDriverBuffer error = {0};
    CuaDriverStatus status = cua_driver_session_invoke_v1(
        session,
        (const uint8_t *)name,
        strlen(name),
        (const uint8_t *)arguments_json,
        strlen(arguments_json),
        on_completion,
        &completion,
        &operation,
        &error
    );
    *sync_status = status;
    if (status != CUA_DRIVER_STATUS_OK) {
        completion.error = error;
        return completion;
    }
    free_buffer(&error);
    wait_completion(&completion);
    cua_driver_operation_release_v1(&operation);
    CHECK(operation == NULL, "session invoke operation token was not released");
    return completion;
}

static char *make_options_json(const char *endpoint) {
    size_t endpoint_len = strlen(endpoint);
    size_t capacity = endpoint_len * 2 + 64;
    char *out = (char *)malloc(capacity);
    CHECK(out != NULL, "malloc options JSON failed");
    size_t pos = 0;
    int written = snprintf(out + pos, capacity - pos, "{\"ipc_endpoint\":\"");
    CHECK(written > 0, "snprintf prefix failed");
    pos += (size_t)written;
    for (size_t i = 0; i < endpoint_len; ++i) {
        unsigned char ch = (unsigned char)endpoint[i];
        CHECK(ch >= 0x20 && ch < 0x7f, "endpoint must be printable ASCII");
        CHECK(pos + 2 < capacity, "options JSON buffer overflow");
        if (ch == '\\' || ch == '"') {
            out[pos++] = '\\';
        }
        out[pos++] = (char)ch;
    }
    written = snprintf(out + pos, capacity - pos, "\",\"timeout_ms\":1500}");
    CHECK(written > 0, "snprintf suffix failed");
    return out;
}

static void build_missing_endpoint(char *buffer, size_t size) {
#ifdef _WIN32
    int written = snprintf(buffer, size, "\\\\.\\pipe\\cua-wu12-c-smoke-absent-%lu", current_pid());
#else
    int written = snprintf(buffer, size, "/tmp/cua-wu12-c-smoke-absent-%lu.sock", current_pid());
#endif
    CHECK(written > 0 && (size_t)written < size, "missing endpoint format failed");
}

int main(int argc, char **argv) {
    bool live = false;
    const char *live_endpoint = NULL;
    if (argc == 3 && strcmp(argv[1], "--endpoint") == 0) {
        live = true;
        live_endpoint = argv[2];
        CHECK(strlen(live_endpoint) > 0, "endpoint must not be empty");
    } else if (argc != 1) {
        fprintf(stderr, "usage: %s [--endpoint <ipc-endpoint>]\n", argv[0]);
        return 2;
    }

    printf("== cua_driver_abi C consumer smoke (%s mode) ==\n", live ? "live" : "offline");

    CuaDriverAbiVersion version;
    memset(&version, 0, sizeof(version));
    CHECK(cua_driver_abi_version_v1(&version) == CUA_DRIVER_STATUS_OK, "cua_driver_abi_version_v1 failed");
    CHECK(version.struct_size == sizeof(CuaDriverAbiVersion), "struct_size mismatch: %" PRIu32, version.struct_size);
    CHECK(version.major == CUA_DRIVER_ABI_MAJOR, "major mismatch: %" PRIu16, version.major);
    CHECK(version.minor == CUA_DRIVER_ABI_MINOR, "minor mismatch: %" PRIu16, version.minor);
    CHECK(version.patch == CUA_DRIVER_ABI_PATCH, "patch mismatch: %" PRIu16, version.patch);
    CHECK(version.reserved == 0, "reserved must be zero");
    CHECK(cua_driver_abi_is_compatible_v1(1, 0), "1.0 must be compatible");
    CHECK(cua_driver_abi_is_compatible_v1(1, 1), "1.1 must be compatible");
    CHECK(!cua_driver_abi_is_compatible_v1(1, 2), "1.2 must be rejected");
    CHECK(!cua_driver_abi_is_compatible_v1(2, 0), "2.0 must be rejected");
    printf(
        "abi version: %" PRIu16 ".%" PRIu16 ".%" PRIu16 " struct_size=%" PRIu32 " compatible=ok\n",
        version.major,
        version.minor,
        version.patch,
        version.struct_size
    );

    /* Null-pointer defenses. */
    CHECK(cua_driver_abi_version_v1(NULL) == CUA_DRIVER_STATUS_NULL_POINTER, "version(NULL) must return NULL_POINTER");
    CuaDriverBuffer error = {0};
    CuaDriverHandle *null_handle = NULL;
    CHECK(
        cua_driver_create_v1(NULL, 0, NULL, &error) == CUA_DRIVER_STATUS_NULL_POINTER,
        "create with null out_handle must return NULL_POINTER"
    );
    CHECK(buffer_contains(&error, "out_handle"), "create null out_handle error should mention out_handle");
    free_buffer(&error);
    CHECK(
        cua_driver_create_v1(NULL, 3, &null_handle, &error) == CUA_DRIVER_STATUS_NULL_POINTER,
        "create with null data and non-zero length must return NULL_POINTER"
    );
    CHECK(null_handle == NULL, "handle must stay null after failed create");
    CHECK(buffer_contains(&error, "null data pointer"), "create null data error should mention null data pointer");
    free_buffer(&error);
    cua_driver_buffer_free_v1(NULL);
    cua_driver_destroy_v1(NULL);
    cua_driver_session_destroy_v1(NULL);
    cua_driver_operation_cancel_v1(NULL);
    cua_driver_operation_release_v1(NULL);
    printf("null-pointer defenses: ok\n");

    /* Unknown options fail closed. */
    const char *bad_options = "{\"native_desktop_write\":true}";
    CuaDriverHandle *bad_handle = NULL;
    CuaDriverStatus status = cua_driver_create_v1(
        (const uint8_t *)bad_options,
        strlen(bad_options),
        &bad_handle,
        &error
    );
    CHECK(status == CUA_DRIVER_STATUS_INVALID_ARGUMENT, "unknown option must fail with INVALID_ARGUMENT, got %d", (int)status);
    CHECK(bad_handle == NULL, "invalid options must not create a handle");
    free_buffer(&error);

    /* Create an IPC-only driver. */
    char missing_endpoint[256];
    const char *endpoint = live_endpoint;
    if (!live) {
        build_missing_endpoint(missing_endpoint, sizeof(missing_endpoint));
        endpoint = missing_endpoint;
    }
    char *options_json = make_options_json(endpoint);
    CuaDriverHandle *handle = NULL;
    status = cua_driver_create_v1(
        (const uint8_t *)options_json,
        strlen(options_json),
        &handle,
        &error
    );
    CHECK(status == CUA_DRIVER_STATUS_OK, "create failed with status %d", (int)status);
    CHECK(handle != NULL, "create returned a null handle");
    free_buffer(&error);
    free(options_json);

    /* Null out-parameter defenses with a live handle. */
    CuaDriverBuffer probe = {0};
    CHECK(
        cua_driver_metadata_json_v1(NULL, &probe, &error) == CUA_DRIVER_STATUS_NULL_POINTER,
        "metadata with null handle must return NULL_POINTER"
    );
    free_buffer(&error);
    CHECK(
        cua_driver_metadata_json_v1(handle, NULL, &error) == CUA_DRIVER_STATUS_NULL_POINTER,
        "metadata with null out_json must return NULL_POINTER"
    );
    free_buffer(&error);
    CHECK(
        cua_driver_list_tools_json_v1(handle, NULL, &error) == CUA_DRIVER_STATUS_NULL_POINTER,
        "list_tools with null out_json must return NULL_POINTER"
    );
    free_buffer(&error);
    CHECK(
        cua_driver_is_available_v1(handle, NULL, &error) == CUA_DRIVER_STATUS_NULL_POINTER,
        "is_available with null output must return NULL_POINTER"
    );
    free_buffer(&error);

    bool available = false;
    CHECK(
        cua_driver_is_available_v1(handle, &available, &error) == CUA_DRIVER_STATUS_OK,
        "is_available failed"
    );
    CHECK(available, "driver must be available right after creation");
    free_buffer(&error);

    CuaDriverOperation *probe_operation = NULL;
    status = cua_driver_invoke_v1(
        handle,
        (const uint8_t *)"status",
        6,
        (const uint8_t *)"{}",
        2,
        NULL,
        NULL,
        &probe_operation,
        &error
    );
    CHECK(status == CUA_DRIVER_STATUS_NULL_POINTER, "invoke with null callback must return NULL_POINTER");
    free_buffer(&error);
    struct Completion probe_completion;
    completion_init(&probe_completion);
    status = cua_driver_invoke_v1(
        handle,
        (const uint8_t *)"status",
        6,
        (const uint8_t *)"[]",
        2,
        on_completion,
        &probe_completion,
        &probe_operation,
        &error
    );
    CHECK(status == CUA_DRIVER_STATUS_INVALID_ARGUMENT, "invoke with non-object args must return INVALID_ARGUMENT, got %d", (int)status);
    CHECK(probe_operation == NULL, "rejected invoke must not return an operation token");
    free_buffer(&error);

    /* Metadata: transport must be ipc and no native desktop write exists. */
    CuaDriverBuffer metadata = {0};
    status = cua_driver_metadata_json_v1(handle, &metadata, &error);
    CHECK(status == CUA_DRIVER_STATUS_OK, "metadata failed with status %d", (int)status);
    free_buffer(&error);
    CHECK(buffer_contains(&metadata, "\"transport\":\"ipc\""), "metadata transport must be ipc");
    CHECK(buffer_contains(&metadata, "\"native_desktop_write\":false"), "metadata must report no native desktop write");
    CHECK(buffer_contains(&metadata, "\"embedded\":false"), "metadata must report embedded=false");
    CHECK(buffer_contains(&metadata, "\"ipc_protocol_version\":2"), "metadata must report ipc protocol version 2");
    print_buffer("metadata", &metadata);
    cua_driver_buffer_free_v1(&metadata);
    cua_driver_buffer_free_v1(&metadata);
    CHECK(metadata.data == NULL && metadata.len == 0 && metadata.capacity == 0, "repeated buffer free must clear buffer");

    /* Tool inventory. */
    CuaDriverBuffer tools = {0};
    status = cua_driver_list_tools_json_v1(handle, &tools, &error);
    CHECK(status == CUA_DRIVER_STATUS_OK, "list_tools failed with status %d", (int)status);
    free_buffer(&error);
    CHECK(buffer_contains(&tools, "\"transport\":\"ipc\""), "tool inventory transport must be ipc");
    const char *expected_tools[] = {
        "\"status\"",
        "\"observe\"",
        "\"acquire_lease\"",
        "\"release_lease\"",
        "\"submit\"",
        "\"stop\"",
    };
    for (size_t i = 0; i < sizeof(expected_tools) / sizeof(expected_tools[0]); ++i) {
        CHECK(buffer_contains(&tools, expected_tools[i]), "tool inventory missing %s", expected_tools[i]);
    }
    print_buffer("tools", &tools);
    free_buffer(&tools);

    /* Session creation binds a public session name; it performs no IPC yet. */
    const char *session_options =
        "{\"public_session\":\"c-consumer-smoke\",\"mode\":\"standard\",\"ttl_seconds\":60,\"idle_ttl_seconds\":30}";
    CuaDriverSessionHandle *session = NULL;
    status = cua_driver_session_create_v1(
        handle,
        (const uint8_t *)session_options,
        strlen(session_options),
        &session,
        &error
    );
    CHECK(status == CUA_DRIVER_STATUS_OK, "session_create failed with status %d", (int)status);
    CHECK(session != NULL, "session_create returned null");
    free_buffer(&error);

    CuaDriverOperation *session_probe_operation = NULL;
    status = cua_driver_session_invoke_v1(
        NULL,
        (const uint8_t *)"status",
        6,
        (const uint8_t *)"{}",
        2,
        on_completion,
        &probe_completion,
        &session_probe_operation,
        &error
    );
    CHECK(status == CUA_DRIVER_STATUS_NULL_POINTER, "session_invoke with null session must return NULL_POINTER");
    free_buffer(&error);
    printf("session create: public_session=c-consumer-smoke\n");

    CuaDriverStatus sync_status = CUA_DRIVER_STATUS_OK;

    if (!live) {
        struct Completion completion = run_driver_invoke(handle, "status", "{}", &sync_status);
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "offline invoke start must succeed, got %d", (int)sync_status);
        CHECK(
            completion.status == CUA_DRIVER_STATUS_RUNTIME_UNAVAILABLE,
            "offline invoke must report RUNTIME_UNAVAILABLE, got %d",
            (int)completion.status
        );
        CHECK(
            completion.result.data == NULL && completion.result.len == 0,
            "offline failure must not carry a fake result payload"
        );
        CHECK(completion.error.len > 0, "offline failure must carry an error message");
        CHECK(buffer_contains(&completion.error, "IPC runtime unavailable"), "offline error must name IPC runtime unavailable");
        print_buffer("offline invoke error", &completion.error);
        free_buffer(&completion.result);
        free_buffer(&completion.error);

        completion = run_session_invoke(session, "observe", "{}", &sync_status);
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "offline session invoke start must succeed");
        CHECK(
            completion.status == CUA_DRIVER_STATUS_RUNTIME_UNAVAILABLE,
            "offline session invoke must report RUNTIME_UNAVAILABLE, got %d",
            (int)completion.status
        );
        CHECK(completion.result.data == NULL && completion.result.len == 0, "offline session failure must not carry fake result");
        free_buffer(&completion.result);
        free_buffer(&completion.error);
    } else {
        /* 1. status round trip through the driver handle. */
        struct Completion completion = run_driver_invoke(handle, "status", "{}", &sync_status);
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "status invoke start must succeed");
        require_callback_ok(&completion, "status");
        CHECK(buffer_contains(&completion.result, "\"tool\":\"status\""), "status result tool field missing");
        CHECK(buffer_contains(&completion.result, "\"transport\":\"ipc\""), "status result transport field missing");
        CHECK(buffer_contains(&completion.result, "\"is_error\":false"), "status result must not be an error");
        CHECK(buffer_contains(&completion.result, "\"session_id\":\"stub-session\""), "status result missing stub session");
        print_buffer("invoke status", &completion.result);
        free_buffer(&completion.result);
        free_buffer(&completion.error);

        /* 2. observe round trip through the session handle. */
        completion = run_session_invoke(session, "observe", "{\"max_size\":[640,480]}", &sync_status);
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "observe invoke start must succeed");
        require_callback_ok(&completion, "observe");
        CHECK(buffer_contains(&completion.result, "\"tool\":\"observe\""), "observe result tool field missing");
        CHECK(buffer_contains(&completion.result, "\"is_error\":false"), "observe result must not be an error");
        CHECK(buffer_contains(&completion.result, "\"response\":\"accepted\""), "observe response must be accepted");
        print_buffer("session invoke observe", &completion.result);
        free_buffer(&completion.result);
        free_buffer(&completion.error);

        /* 3. acquire_lease round trip through the session handle. */
        completion = run_session_invoke(
            session,
            "acquire_lease",
            "{\"domain\":\"local:desktop\",\"ttl_ms\":5000}",
            &sync_status
        );
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "acquire_lease invoke start must succeed");
        require_callback_ok(&completion, "acquire_lease");
        CHECK(buffer_contains(&completion.result, "\"tool\":\"acquire_lease\""), "acquire_lease tool field missing");
        CHECK(buffer_contains(&completion.result, "\"response\":{\"lease_granted\":"), "acquire_lease missing lease_granted response");
        CHECK(buffer_contains(&completion.result, "\"lease_id\":1"), "acquire_lease lease_id mismatch");
        CHECK(buffer_contains(&completion.result, "\"domain\":\"local:desktop\""), "acquire_lease domain mismatch");
        CHECK(buffer_contains(&completion.result, "\"is_error\":false"), "acquire_lease result must not be an error");
        print_buffer("session invoke acquire_lease", &completion.result);
        free_buffer(&completion.result);
        free_buffer(&completion.error);

        /* 4. stop round trip through the driver handle. */
        completion = run_driver_invoke(handle, "stop", "{}", &sync_status);
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "stop invoke start must succeed");
        require_callback_ok(&completion, "stop");
        CHECK(buffer_contains(&completion.result, "\"tool\":\"stop\""), "stop result tool field missing");
        CHECK(buffer_contains(&completion.result, "\"response\":\"accepted\""), "stop response must be accepted");
        print_buffer("invoke stop", &completion.result);
        free_buffer(&completion.result);
        free_buffer(&completion.error);

        /* 5. Structured server refusal: the stub answers Pause with Busy. */
        completion = run_driver_invoke(handle, "pause", "{}", &sync_status);
        CHECK(sync_status == CUA_DRIVER_STATUS_OK, "pause invoke start must succeed");
        require_callback_ok(&completion, "pause");
        CHECK(buffer_contains(&completion.result, "\"is_error\":true"), "busy refusal must be marked is_error");
        CHECK(buffer_contains(&completion.result, "\"error_code\":\"busy\""), "busy refusal must expose error_code=busy");
        print_buffer("invoke pause (structured busy)", &completion.result);
        free_buffer(&completion.result);
        free_buffer(&completion.error);
    }

    /* Destroy the session handle (idempotent). */
    cua_driver_session_destroy_v1(&session);
    cua_driver_session_destroy_v1(&session);
    CHECK(session == NULL, "session handle must be cleared after destroy");

    /* Shutdown this SDK client. */
    struct Completion shutdown_completion;
    completion_init(&shutdown_completion);
    CuaDriverOperation *shutdown_operation = NULL;
    status = cua_driver_shutdown_v1(handle, on_completion, &shutdown_completion, &shutdown_operation, &error);
    CHECK(status == CUA_DRIVER_STATUS_OK, "shutdown start failed with status %d", (int)status);
    free_buffer(&error);
    wait_completion(&shutdown_completion);
    require_callback_ok(&shutdown_completion, "shutdown");
    CHECK(buffer_contains(&shutdown_completion.result, "null"), "shutdown result must be JSON null");
    print_buffer("shutdown result", &shutdown_completion.result);
    free_buffer(&shutdown_completion.result);
    free_buffer(&shutdown_completion.error);
    cua_driver_operation_release_v1(&shutdown_operation);
    CHECK(shutdown_operation == NULL, "shutdown operation token must be released");

    CHECK(cua_driver_is_available_v1(handle, &available, &error) == CUA_DRIVER_STATUS_OK, "is_available after shutdown failed");
    free_buffer(&error);
    CHECK(!available, "driver must be unavailable after shutdown");

    CuaDriverBuffer after_shutdown_metadata = {0};
    status = cua_driver_metadata_json_v1(handle, &after_shutdown_metadata, &error);
    CHECK(status == CUA_DRIVER_STATUS_SHUTDOWN, "metadata after shutdown must return SHUTDOWN, got %d", (int)status);
    CHECK(buffer_contains(&error, "shut down"), "shutdown metadata error must mention shut down");
    free_buffer(&after_shutdown_metadata);
    free_buffer(&error);

    struct Completion after_shutdown = run_driver_invoke(handle, "status", "{}", &sync_status);
    CHECK(sync_status == CUA_DRIVER_STATUS_OK, "invoke after shutdown start must succeed synchronously");
    CHECK(
        after_shutdown.status == CUA_DRIVER_STATUS_SHUTDOWN,
        "invoke after shutdown must report SHUTDOWN, got %d",
        (int)after_shutdown.status
    );
    CHECK(after_shutdown.result.data == NULL && after_shutdown.result.len == 0, "shutdown invoke must not return result");
    CHECK(buffer_contains(&after_shutdown.error, "shut down"), "invoke after shutdown error must mention shut down");
    free_buffer(&after_shutdown.result);
    free_buffer(&after_shutdown.error);

    /* Destroy the driver handle (idempotent). */
    cua_driver_destroy_v1(&handle);
    cua_driver_destroy_v1(&handle);
    CHECK(handle == NULL, "driver handle must be cleared after destroy");

    printf("C_SMOKE_OK mode=%s\n", live ? "live" : "offline");
    return 0;
}
