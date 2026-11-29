//! The media session Windows itself shows in its volume flyout. Windows
//! chooses that current session; Litz follows it through its events.
use litz_core::protocol::{MediaAction, MediaActions, MediaState, MediaStatus, media_text};
use std::sync::Arc;
use tokio::sync::{Notify, mpsc, watch};
use windows::ApplicationModel::AppInfo;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};

pub async fn serve(
    state: watch::Sender<Option<MediaState>>,
    mut commands: mpsc::Receiver<super::Command>,
) -> windows::core::Result<()> {
    let changed = Arc::new(Notify::new());
    let manager = Manager::RequestAsync()?.await?;
    let _current = Registration::current(&manager, &changed)?;
    let mut session: Option<(Session, Registration)> = None;
    loop {
        let current = manager.GetCurrentSession().ok();
        if session.as_ref().map(|(session, _)| session) != current.as_ref() {
            session = match current {
                Some(current) => {
                    let registration = Registration::session(&current, &changed)?;
                    Some((current, registration))
                }
                None => None,
            };
        }
        let read = match &session {
            Some((session, _)) => read(session).await.ok(),
            None => None,
        };
        state.send_if_modified(|seen| {
            let differs = *seen != read;
            *seen = read;
            differs
        });
        tokio::select! {
            () = changed.notified() => (),
            command = commands.recv() => {
                let Some((action, reply)) = command else {
                    return Ok(());
                };
                let accepted = match &session {
                    Some((session, _)) => control(session, action).await.unwrap_or(false),
                    None => false,
                };
                let _ = reply.send(accepted);
            }
        }
    }
}

async fn read(session: &Session) -> windows::core::Result<MediaState> {
    let properties = session.TryGetMediaPropertiesAsync()?.await?;
    let playback = session.GetPlaybackInfo()?;
    let controls = playback.Controls()?;
    let text = |value: windows::core::Result<windows::core::HSTRING>| {
        value
            .ok()
            .and_then(|value| media_text(&value.to_string_lossy()))
    };
    let id = session.SourceAppUserModelId()?;
    Ok(MediaState {
        player: app_name(&id),
        title: text(properties.Title()),
        artist: text(properties.Artist()),
        album: text(properties.AlbumTitle()),
        status: match playback.PlaybackStatus()? {
            Status::Playing => MediaStatus::Playing,
            Status::Paused => MediaStatus::Paused,
            _ => MediaStatus::Stopped,
        },
        actions: MediaActions {
            play: controls.IsPlayEnabled()?,
            pause: controls.IsPauseEnabled()?,
            next: controls.IsNextEnabled()?,
            previous: controls.IsPreviousEnabled()?,
        },
    })
}

/// The app's name as Windows shows it, or its id when Windows has none.
fn app_name(id: &windows::core::HSTRING) -> String {
    AppInfo::GetFromAppUserModelId(id)
        .and_then(|app| app.DisplayInfo()?.DisplayName())
        .ok()
        .and_then(|name| media_text(&name.to_string_lossy()))
        .or_else(|| media_text(id.to_string_lossy().trim_end_matches(".exe")))
        .unwrap_or_else(|| id.to_string_lossy())
}

async fn control(session: &Session, action: MediaAction) -> windows::core::Result<bool> {
    let operation = match action {
        MediaAction::Play => session.TryPlayAsync()?,
        MediaAction::Pause => session.TryPauseAsync()?,
        MediaAction::Next => session.TrySkipNextAsync()?,
        MediaAction::Previous => session.TrySkipPreviousAsync()?,
    };
    operation.await
}

/// Event handlers that wake the loop, removed when dropped.
enum Registration {
    Current(Manager, i64),
    Session(Session, i64, i64),
}

impl Registration {
    fn current(manager: &Manager, changed: &Arc<Notify>) -> windows::core::Result<Self> {
        let changed = changed.clone();
        let token = manager.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            changed.notify_one();
            Ok(())
        }))?;
        Ok(Self::Current(manager.clone(), token))
    }

    fn session(session: &Session, changed: &Arc<Notify>) -> windows::core::Result<Self> {
        let properties = changed.clone();
        let playback = changed.clone();
        let properties = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
            properties.notify_one();
            Ok(())
        }))?;
        let playback = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            playback.notify_one();
            Ok(())
        }))?;
        Ok(Self::Session(session.clone(), properties, playback))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        match self {
            Self::Current(manager, token) => {
                let _ = manager.RemoveCurrentSessionChanged(*token);
            }
            Self::Session(session, properties, playback) => {
                let _ = session.RemoveMediaPropertiesChanged(*properties);
                let _ = session.RemovePlaybackInfoChanged(*playback);
            }
        }
    }
}
