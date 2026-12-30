use divekit_contract::{BrowserCall, BrowserReceipt};
use divekit_desktop::control::BrowserServiceAdapter;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

/// Thin `ego.v1` adapter around `cua-browser`'s [`cua_browser::EgoRunner`].
///
/// Compiled only when feature `ego-service` is enabled (Form B / explicit
/// service builds); never enters Form A (`divekit-bridge --no-default-features`).
#[derive(Clone, Debug)]
pub struct EgoBrowserAdapter(cua_browser::EgoRunner);

impl EgoBrowserAdapter {
    pub fn new(runner: cua_browser::EgoRunner) -> Self {
        Self(runner)
    }

    pub fn discover() -> Option<Self> {
        cua_browser::EgoRunner::discover().map(Self)
    }

    pub fn runner(&self) -> &cua_browser::EgoRunner {
        &self.0
    }
}

impl BrowserServiceAdapter for EgoBrowserAdapter {
    fn execute<'a>(&'a self, call: BrowserCall, cancel: CancellationToken) -> BoxFuture<'a, BrowserReceipt> {
        Box::pin(async move { self.0.execute(call, cancel).await })
    }
}
