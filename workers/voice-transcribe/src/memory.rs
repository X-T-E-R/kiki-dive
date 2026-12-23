// SPDX-License-Identifier: MIT
// Ported from upstream Handy/src-tauri/src/memory.rs:1-57
// (author: cjpais, Handy v0.10.3 / snapshot da0efb5, MIT license).
//
//! glibc allocator tuning (Linux GNU only).
//!
//! Pins glibc's mmap threshold and trims freed arenas after inference runs so
//! large transient PCM and mel/FFT buffers return to the OS promptly. Both
//! entry points are no-ops on Windows, macOS, and musl.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn init_allocator() {
    // SAFETY: FFI call with no memory arguments; mallopt only updates
    // malloc's internal parameters.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn init_allocator() {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim_freed_memory() {
    // SAFETY: FFI call with no memory arguments; malloc_trim releases whole
    // free pages back to the OS via madvise and is thread-safe.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim_freed_memory() {}
