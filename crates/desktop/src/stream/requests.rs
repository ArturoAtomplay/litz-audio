use crate::audio::voice::Worker;
use crate::log::{info, warning};
use crate::media::Media;
use crate::server::{capture_active, open_capture, play_phone};
use litz_core::{
    media::{codec::Encoder, receiver::Receiver},
    protocol::{Code, Config, Message, Record, Route, Stream},
    transport::{self, Result},
};
use std::sync::atomic::Ordering;

use super::{Exit, MicStart, RouteWork, Streaming, VoiceChange, label, retire};
impl Streaming<'_> {
    pub(super) async fn request(&mut self, request: Record) -> Result<Option<Exit>> {
        let id = request.request_id;
        let message = match request.message {
            Message::Unpair {} => {
                let cert = transport::peer_certificate(self.c)?;
                self.hub.forget(&cert).await?;
                return Ok(Some(Exit::Unpaired));
            }
            Message::Release {} => return Ok(Some(Exit::Released(id))),
            Message::GetOwnership {} => self.hub.status(self.c),
            Message::GetState {} => self.status(),
            Message::Capabilities { .. } => {
                self.list_outputs(id, false);
                return Ok(None);
            }
            Message::Start(config) => match self.start(id, config).await? {
                Some(message) => message,
                None => return Ok(None),
            },
            Message::Stop { stream } => self.stop(stream).await?,
            Message::ApplyVoice {
                expected_revision,
                voice,
            } => match self.apply_voice(id, expected_revision, voice) {
                Some(message) => message,
                None => return Ok(None),
            },
            Message::ApplySettings {
                expected_revision,
                route,
            } => match self.apply_settings(id, expected_revision, route)? {
                Some(message) => message,
                None => return Ok(None),
            },
            Message::MuteOutput { muted } => self.mute_output(muted),
            Message::MediaControl { action } => match &self.playback.media {
                Some(media) if media.control(action).await => self.status(),
                Some(_) => Message::Error {
                    code: Code::Invalid,
                },
                None => Message::Error {
                    code: Code::RouteConflict,
                },
            },
            _ => Message::Error {
                code: Code::Unsupported,
            },
        };
        self.reply(id, message).await?;
        Ok(None)
    }

    /// Returns `None` when the reply is sent later, after the voice worker is ready.
    pub(super) async fn start(
        &mut self,
        request_id: u32,
        config: Config,
    ) -> Result<Option<Message>> {
        let error = |code| Ok(Some(Message::Error { code }));
        if config.stream == Stream::Mic
            && (self.mic.mic_start.is_some() || self.voice_state.voice_change.is_some())
        {
            return error(Code::Busy);
        }
        if let Err(code) = self.session.validate_start(config) {
            return error(code);
        }
        if config.stream == Stream::Phone {
            if let Some(phone) = &mut self.playback.phone {
                phone.receiver = Receiver::try_new(config)?;
                self.session.start(config).map_err(|_| "start")?;
                return Ok(Some(self.status()));
            }
            self.route_state.route_work = Some(RouteWork::PlayPhone {
                request_id,
                config,
                task: play_phone(self.ports, Some(self.ports.route.clone())),
            });
            return Ok(None);
        }
        if config.stream == Stream::Mic {
            if !self.ports.mic_available.load(Ordering::Acquire) {
                return error(Code::RouteConflict);
            }
            let mut settings = self.ports.voice;
            if !crate::server::available_suppression().contains(&settings.suppression) {
                warning!("saved noise suppression is not installed; starting without it");
                settings.suppression = litz_core::protocol::Suppression::None;
            }
            let level = self.voice_state.voice_level;
            self.mic.mic_start = Some(MicStart {
                request_id,
                config,
                worker: tokio::task::spawn_blocking(move || {
                    Worker::warm(settings, std::collections::VecDeque::new(), level)
                }),
            });
            return Ok(None);
        }
        let encoder = Encoder::try_new(config)?;
        if self
            .ports
            .capture
            .as_ref()
            .is_none_or(|capture| capture.fault.load(Ordering::Acquire))
            || !self.activate_capture().await
        {
            self.reopen(Some((request_id, config)));
            return Ok(None);
        }
        self.begin_playback(config, encoder).map(Some)
    }

    /// The chosen output as the person knows it, for the log.
    async fn activate_capture(&mut self) -> bool {
        self.drain_capture();
        if let Some(capture) = &self.ports.capture {
            capture.fault.store(false, Ordering::Release);
        }
        capture_active(self.ports, true).await.is_ok()
    }

    /// Listening to an output that is gone starts silent and waits for it.
    pub(super) async fn start_playback(&mut self, config: Config) -> Result<Message> {
        let encoder = Encoder::try_new(config)?;
        if self.ports.capture.is_some() && !self.activate_capture().await {
            return Ok(Message::Error {
                code: Code::RouteConflict,
            });
        }
        self.begin_playback(config, encoder)
    }

    fn begin_playback(&mut self, config: Config, encoder: Encoder) -> Result<Message> {
        self.mic.encoder = Some(encoder);
        self.mic.captured_frames = 0;
        self.session.start(config).map_err(|_| "start")?;
        if self.ports.media_controls {
            self.playback.media = Some(Media::start());
        }
        let output = self.describe();
        if self.ports.capture.is_some() {
            info!("listening to {output}");
        } else {
            warning!("listening to {output}, which is not connected; waiting for it");
        }
        Ok(self.status())
    }

    pub(super) fn drop_capture(&mut self) {
        self.ports.capture = None;
        self.mic.captured_frames = 0;
    }

    pub(super) async fn stop(&mut self, stream: Stream) -> Result<Message> {
        if stream == Stream::Mic && self.mic.mic_start.is_some() {
            return Ok(Message::Error { code: Code::Busy });
        }
        if self.session.running[stream.index()].is_some_and(|running| running.stream == stream) {
            match stream {
                Stream::Mic => info!("microphone off"),
                Stream::Playback | Stream::Phone => info!("listening stopped"),
            }
        }
        self.session.stop(stream);
        match stream {
            Stream::Mic => {
                if let Some(level) = self.voice_state.voice.as_ref().and_then(Worker::level) {
                    self.voice_state.voice_level = Some(level);
                }
                retire(self.voice_state.voice.take());
                self.mic.receiver = None;
                self.mic.block.clear();
                self.ports.reset.store(true, Ordering::Release);
            }
            Stream::Playback => {
                if self.ports.capture.is_some()
                    && let Err(error) = capture_active(self.ports, false).await
                {
                    warning!("capture deactivation failed: {error}");
                }
                self.mic.encoder = None;
                self.route_state.mute_output = false;
                self.playback.media = None;
                self.mic.captured_frames = 0;
                self.drain_capture();
            }
            Stream::Phone => self.stop_phone().await,
        }
        Ok(self.status())
    }

    /// Returns `None` when the reply is sent later, after the change commits.
    fn apply_settings(
        &mut self,
        request_id: u32,
        expected: u64,
        route: Route,
    ) -> Result<Option<Message>> {
        let error = |code| Ok(Some(Message::Error { code }));
        if expected != self.session.revision {
            return error(Code::RevisionConflict);
        }
        if matches!(
            self.voice_state.voice_change,
            Some(VoiceChange::Committing { .. })
        ) {
            return error(Code::Busy);
        }
        if self.session.running[1].is_some() {
            return error(Code::RouteConflict);
        }
        let saved = crate::settings::Settings {
            revision: self.next_revision()?,
            label: label(&route, &self.route_state.advertised.endpoints),
            route: Some(route.clone()),
            ..self.ports.settings()
        };
        let open = open_capture(self.ports, route.clone());
        self.route_state.route_work = Some(RouteWork::Apply {
            request_id,
            route,
            task: Box::pin(async move {
                let Some(next) = open.await? else {
                    return Ok(None);
                };
                let persisted = tokio::task::spawn_blocking(move || {
                    crate::settings::save(&saved).map_err(|e| e.to_string())
                })
                .await?;
                Ok(Some((next, persisted)))
            }),
        });
        Ok(None)
    }
}
