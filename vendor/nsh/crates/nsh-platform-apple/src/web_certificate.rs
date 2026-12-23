//! Server certificates of a `WKWebView`, shared by the macOS and iOS
//! backends: which ones a web view accepts although they do not verify
//! (`allowCertificateErrors`), which pages it shows that way, and which
//! failed loads they caused.
//!
//! WebKit asks the navigation delegate about the certificate of each new TLS
//! connection ([`answer`]). Only a request at a listed origin, for a page at
//! the same origin, is answered here; every other one gets the system's own
//! handling, which is what a delegate without the method gets.
//!
//! A connection WebKit reuses is not asked about again, so whether a page is
//! shown despite its certificate is read when it arrives
//! ([`is_exception`]), not from the question.
//!
//! App Transport Security has the last word: it refuses such a server even
//! when the delegate accepts it, unless the app's `Info.plist` sets
//! `NSAllowsLocalNetworking` (or a wider exception).

use std::{cell::RefCell, ffi::c_void, ptr::null_mut};

use nsh_core::access::{LoopbackOrigins, WebOrigin};
use objc2::{
    encode::{Encoding, RefEncode},
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::{NSString, NSURL};

/// Security.framework's `struct __SecTrust`.
#[repr(C)]
struct SecTrust {
    _opaque: [u8; 0],
}

// SAFETY: the Objective-C encoding of a `SecTrustRef`.
unsafe impl RefEncode for SecTrust {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__SecTrust", &[]));
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTrustSetNetworkFetchAllowed(trust: *mut SecTrust, allowed: u8) -> i32;
    fn SecTrustEvaluateWithError(trust: *mut SecTrust, error: *mut *mut c_void) -> bool;
}

// NSURLSessionAuthChallengeDisposition.
const USE_CREDENTIAL: isize = 0;
const DEFAULT_HANDLING: isize = 1;

thread_local! {
    /// The origins (on the main thread, where WebKit asks) whose latest
    /// certificate was accepted although it did not verify.
    static ACCEPTED: RefCell<Vec<WebOrigin>> = const { RefCell::new(Vec::new()) };
}

/// Answers `webView:didReceiveAuthenticationChallenge:completionHandler:`,
/// calling `complete` once: a certificate that does not verify is accepted
/// when one of `origins` covers the request and the page `web` shows or goes
/// to; anything else (another origin, a certificate that verifies, a
/// password or client certificate) gets the default handling.
pub fn answer(
    web: &AnyObject,
    origins: &LoopbackOrigins,
    challenge: &AnyObject,
    complete: &block2::Block<dyn Fn(isize, *mut AnyObject)>,
) {
    match credential(web, origins, challenge) {
        Some(credential) => {
            complete.call((USE_CREDENTIAL, Retained::as_ptr(&credential).cast_mut()))
        }
        None => complete.call((DEFAULT_HANDLING, null_mut())),
    }
}

/// The credential that accepts `challenge`'s certificate, if this web view
/// may accept it and it does not verify.
fn credential(
    web: &AnyObject,
    origins: &LoopbackOrigins,
    challenge: &AnyObject,
) -> Option<Retained<AnyObject>> {
    if origins.is_empty() {
        return None;
    }
    // SAFETY: getters of NSURLAuthenticationChallenge and
    // NSURLProtectionSpace; `serverTrust` is null unless the question is
    // about a server's certificate, and lives as long as its space.
    let (space, host, port) = unsafe {
        let space: Retained<AnyObject> = msg_send![challenge, protectionSpace];
        let host: Option<Retained<NSString>> = msg_send![&space, host];
        let port: isize = msg_send![&space, port];
        (space, host?.to_string(), port)
    };
    // SAFETY: as above.
    let trust: *mut SecTrust = unsafe { msg_send![&space, serverTrust] };
    if trust.is_null() {
        return None;
    }
    let port = match port {
        0 => 443,
        port => u16::try_from(port).ok()?,
    };
    let origin = origins.covering(&https_url(&host, port), &page_url(web)?)?;
    let verifies = verifies(trust);
    ACCEPTED.with_borrow_mut(|accepted| {
        accepted.retain(|o| o != origin);
        if !verifies {
            accepted.push(origin.clone());
        }
    });
    if verifies {
        return None;
    }
    let class = AnyClass::get(c"NSURLCredential")?;
    // SAFETY: a Foundation class method taking the trust checked above.
    unsafe { msg_send![class, credentialForTrust: trust] }
}

/// Whether the page `web` now shows arrived although its certificate does
/// not verify: at one of its `origins`, or over a connection another web view
/// of the app accepted.
pub fn is_exception(web: &AnyObject, origins: &LoopbackOrigins) -> bool {
    let Some(url) = page_url(web) else {
        return false;
    };
    if ACCEPTED.with_borrow(|accepted| accepted.iter().any(|origin| origin.contains(&url))) {
        return true;
    }
    if origins.covering(&url, &url).is_none() {
        return false;
    }
    // SAFETY: a WKWebView getter; the trust lives as long as its page.
    let trust: *mut SecTrust = unsafe { msg_send![web, serverTrust] };
    !trust.is_null() && !verifies(trust)
}

/// Whether a failed load's `error` says that the server's certificate does
/// not verify: `NSURLErrorServerCertificateNotYetValid` (-1204) to
/// `NSURLErrorServerCertificateHasBadDate` (-1201).
pub fn is_certificate_error(domain: &str, code: isize) -> bool {
    domain == "NSURLErrorDomain" && (-1204..=-1201).contains(&code)
}

/// Evaluates `trust` without network fetches (missing intermediates,
/// revocation), which would block the main thread.
fn verifies(trust: *mut SecTrust) -> bool {
    // SAFETY: Security.framework functions on a live trust object; the error
    // is not asked for.
    unsafe {
        SecTrustSetNetworkFetchAllowed(trust, 0);
        SecTrustEvaluateWithError(trust, null_mut())
    }
}

/// `web`'s URL: of the navigation under way, else of the page it shows.
fn page_url(web: &AnyObject) -> Option<String> {
    // SAFETY: a WKWebView getter.
    let url: Option<Retained<NSURL>> = unsafe { msg_send![web, URL] };
    url?.absoluteString().map(|s| s.to_string())
}

/// The root URL of the TLS server at `host` (an IPv6 address with or without
/// brackets) and `port`.
fn https_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("https://[{host}]:{port}/")
    } else {
        format!("https://{host}:{port}/")
    }
}
