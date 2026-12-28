use crate::audio::voice::Worker;
use litz_core::{
    protocol::{Code, Message, VoiceSettings},
    transport::Result,
};

use super::{RouteWork, Streaming, VoiceChange, VoiceStep, retire};
impl Streaming<'_> {
    pub(super) async fn voice_step(&mut self, step: VoiceStep) -> Result<()> {
        match (self.voice_state.voice_change.take(), step) {
            (
                Some(VoiceChange::Preparing {
                    request_id,
                    settings,
                    expected,
                    ..
                }),
                VoiceStep::Prepared(prepared),
            ) => {
                let prepared = prepared.map_err(|e| e.to_string()).and_then(|r| r);
                self.voice_prepared(request_id, settings, expected, prepared)
                    .await
            }
            (
                Some(VoiceChange::Committing {
                    request_id,
                    settings,
                    expected,
                    next,
                    ..
                }),
                VoiceStep::Persisted(persisted),
            ) => {
                if self.session.revision != expected {
                    retire(next);
                    return self.error(request_id, Code::RevisionConflict).await;
                }
                if !matches!(persisted, Ok(Ok(()))) {
                    retire(next);
                    return self.error(request_id, Code::Invalid).await;
                }
                self.voice_committed(request_id, settings, next).await
            }
            _ => Err("voice change out of order".into()),
        }
    }

    async fn voice_prepared(
        &mut self,
        request_id: u32,
        settings: VoiceSettings,
        expected: u64,
        prepared: std::result::Result<Option<Worker>, String>,
    ) -> Result<()> {
        let routing = matches!(self.route_state.route_work, Some(RouteWork::Apply { .. }));
        let next = match prepared {
            Ok(next) if self.session.revision == expected && !routing => next,
            Ok(next) => {
                retire(next);
                return self.error(request_id, Code::RevisionConflict).await;
            }
            Err(_) => return self.error(request_id, Code::Invalid).await,
        };
        let saved = crate::settings::Settings {
            revision: self.next_revision()?,
            voice: settings,
            ..self.ports.settings()
        };
        let task = tokio::task::spawn_blocking(move || {
            crate::settings::save(&saved).map_err(|e| e.to_string())
        });
        self.voice_state.voice_change = Some(VoiceChange::Committing {
            request_id,
            settings,
            expected,
            next,
            task,
        });
        Ok(())
    }

    async fn voice_committed(
        &mut self,
        request_id: u32,
        settings: VoiceSettings,
        next: Option<Worker>,
    ) -> Result<()> {
        if let Some(mut next) = next {
            if let Some(old) = &self.voice_state.voice {
                next.transition_from(old);
            }
            retire(self.voice_state.voice.replace(next));
        } else if let Some(current) = &mut self.voice_state.voice {
            current.configure(settings);
        }
        // Keep the pending PCM tail: dropping it splices the waveform.
        let revision = self.next_revision()?;
        self.ports.voice = settings;
        self.ports.revision = revision;
        self.session.revision = revision;
        self.reply(request_id, self.status()).await
    }

    pub(super) fn apply_voice(
        &mut self,
        request_id: u32,
        expected: u64,
        settings: VoiceSettings,
    ) -> Option<Message> {
        let error = |code| Some(Message::Error { code });
        if expected != self.session.revision {
            return error(Code::RevisionConflict);
        }
        if self.voice_state.voice_change.is_some() || self.mic.mic_start.is_some() {
            return error(Code::Busy);
        }
        if !crate::server::available_suppression().contains(&settings.suppression) {
            return error(Code::Unsupported);
        }
        let current = self.voice_state.voice.as_ref();
        let reuse = current.is_some_and(|voice| voice.can_configure(settings));
        let history = current.map(Worker::history).unwrap_or_default();
        let level = current.and_then(Worker::level);
        let task = tokio::task::spawn_blocking(move || {
            if reuse {
                Ok(None)
            } else {
                Worker::warm(settings, history, level).map(Some)
            }
        });
        self.voice_state.voice_change = Some(VoiceChange::Preparing {
            request_id,
            settings,
            expected,
            task,
        });
        None
    }
}
