//! The computer's media player while a phone listens to the computer: what
//! it plays and the controls the phone may use. Nothing runs otherwise.
#[cfg(windows)]
mod gsmtc;
#[cfg(target_os = "linux")]
mod mpris;

use litz_core::protocol::{MediaAction, MediaState};
use tokio::sync::{mpsc, oneshot, watch};

type Command = (MediaAction, oneshot::Sender<bool>);

pub struct Media {
    state: watch::Receiver<Option<MediaState>>,
    commands: mpsc::Sender<Command>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Media {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Media {
    pub fn start() -> Self {
        let (state, receiver) = watch::channel(None);
        let (commands, requests) = mpsc::channel(4);
        let task = tokio::spawn(async move {
            #[cfg(target_os = "linux")]
            let served = mpris::serve_session(state, requests).await;
            #[cfg(windows)]
            let served = gsmtc::serve(state, requests).await;
            if let Err(error) = served {
                crate::log::warning!("media controls unavailable: {error}");
            }
        });
        Self {
            state: receiver,
            commands,
            task,
        }
    }

    pub fn current(&self) -> Option<MediaState> {
        self.state.borrow().clone()
    }

    /// Resolves when the player or what it plays changes.
    pub async fn changed(&mut self) {
        if self.state.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Whether the player accepted `action`.
    pub async fn control(&self, action: MediaAction) -> bool {
        let (reply, accepted) = oneshot::channel();
        if self.commands.send((action, reply)).await.is_err() {
            return false;
        }
        accepted.await.unwrap_or(false)
    }
}
