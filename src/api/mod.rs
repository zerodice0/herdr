pub mod client;
mod event_hub;
pub mod schema;
mod server;
mod status;
mod subscriptions;
mod wait;

pub use event_hub::EventHub;
pub use server::ServerHandle;
pub(crate) use server::{api_method_name, start_server_with_stop_control};
pub use status::{read_runtime_status_at, RuntimeStatus};

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::api::schema::{ErrorBody, PaneReadResult, Request};
use crate::pane::TerminalReadSnapshot;

pub const SOCKET_PATH_ENV_VAR: &str = "HERDR_SOCKET_PATH";

pub(crate) fn request_changes_ui(request: &Request) -> bool {
    request.method.operation().changes_ui
}

pub struct ApiRequestMessage {
    pub request: Request,
    pub respond_to: std::sync::mpsc::Sender<String>,
    pub response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
}

pub type ApiRequestSender = mpsc::UnboundedSender<ApiRequestMessage>;

#[derive(Debug)]
pub(crate) struct WatchedPaneRead {
    pub(crate) read: PaneReadResult,
    pub(crate) snapshot: Arc<TerminalReadSnapshot>,
}

impl WatchedPaneRead {
    pub(crate) fn into_wire(self) -> PaneReadResult {
        PaneReadResult {
            text: Arc::unwrap_or_clone(self.snapshot).text,
            ..self.read
        }
    }
}

type WatchReadResult = Result<WatchedPaneRead, ErrorBody>;

/// The normal API reply channel signals completion, without serializing the
/// snapshot. Each request has its own payload slot, including after a timeout.
#[derive(Clone, Debug, Default)]
pub(crate) struct WatchReadReply(Arc<Mutex<Option<WatchReadResult>>>);

impl PartialEq for WatchReadReply {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for WatchReadReply {}

impl WatchReadReply {
    pub(crate) fn complete(&self, read: WatchReadResult) -> String {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(read);
        String::new()
    }

    fn take(&self) -> Option<WatchReadResult> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    #[cfg(test)]
    pub(crate) fn complete_test(&self, mut read: PaneReadResult) -> String {
        let snapshot = Arc::new(TerminalReadSnapshot {
            text: std::mem::take(&mut read.text),
            truncated: read.truncated,
        });
        self.complete(Ok(WatchedPaneRead { read, snapshot }))
    }
}

pub fn socket_path() -> PathBuf {
    crate::session::active_api_socket_path()
}
