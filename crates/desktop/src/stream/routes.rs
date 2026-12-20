use crate::audio::hold::{Hold, Muting, OutputMute};
use crate::log::{info, warning};
use crate::server::{
    CaptureRoute, capture_active, find_endpoint, hold, install_capture, inventory, listed,
    open_capture, play_phone, remember_label, routes,
};
use litz_core::{
    media::receiver::Receiver,
    protocol::{Code, Config, Endpoint, Message, OutputState, Route},
    transport::{MediaSender, Result},
};

use super::{PhoneAudio, RouteDone, RouteWork, Streaming, VoiceChange, label, save};
impl Streaming<'_> {
    /// The listened output's mute, while listening.
    fn output_mute(&self) -> Option<OutputMute> {
        self.mic.encoder.as_ref()?;
        *self.ports.capture.as_ref()?.output.borrow()
    }

    pub(super) fn output_state(&self) -> Option<OutputState> {
        self.output_mute().map(OutputMute::state)
    }

    fn wanted_hold(&self) -> Option<Hold> {
        self.mic.encoder.as_ref()?;
        if !self.route_state.mute_output {
            return None;
        }
        Some(Hold {
            output: self.ports.output()?,
        })
    }

    /// Once the person unmutes the computer themselves, the phone's request
    /// to mute it no longer stands.
    pub(super) fn output_changed(&mut self) {
        if self.route_state.mute_output
            && self
                .output_mute()
                .is_some_and(|mute| mute.muting == Muting::Overridden)
        {
            info!("the computer was unmuted on the computer");
            self.route_state.mute_output = false;
        }
    }

    /// Tells the audio thread what listening wants of its output. A failure
    /// is not retried: the next change of what listening wants sends it again.
    pub(super) async fn update_hold(&mut self) {
        let wanted = self.wanted_hold();
        if self.route_state.route_work.is_some() || wanted == self.route_state.hold {
            return;
        }
        if let Err(error) = hold(self.ports, wanted.clone()).await {
            warning!("could not change the listened output: {error}");
        }
        self.route_state.hold = wanted;
    }

    /// Undoes the hold when the session ends. A save still running would
    /// otherwise land after the one that forgets the held output.
    pub(super) async fn release_output(&mut self) {
        match self.route_state.route_work.take() {
            Some(RouteWork::PlayPhone { task, .. }) => {
                if let Ok(Some(_)) = task.await
                    && let Err(error) = play_phone(self.ports, None).await
                {
                    warning!("could not stop playing the phone: {error}");
                }
            }
            Some(RouteWork::SaveHeld { task }) => {
                if let Err(error) = task.await {
                    warning!("could not save the muted output: {error}");
                }
            }
            _ => (),
        }
        if self.route_state.hold.take().is_some()
            && let Err(error) = hold(self.ports, None).await
        {
            warning!("could not restore the listened output: {error}");
        }
        if self.ports.held_output.take().is_some()
            && let Err(error) = save(self.ports.settings()).await
        {
            warning!("could not save settings: {error}");
        }
    }

    /// Saves which output Litz holds muted, so a later litzd unmutes it.
    pub(super) fn save_held_output(&mut self) {
        let held = self
            .output_mute()
            .filter(|mute| mute.muting == Muting::Held)
            .and_then(|_| self.ports.output());
        let saving_voice = matches!(
            self.voice_state.voice_change,
            Some(VoiceChange::Committing { .. })
        );
        if self.route_state.route_work.is_some() || saving_voice || held == self.ports.held_output {
            return;
        }
        self.ports.held_output = held;
        self.route_state.route_work = Some(RouteWork::SaveHeld {
            task: save(self.ports.settings()),
        });
    }

    pub(super) fn list_outputs(&mut self, request_id: u32, recover: bool) {
        self.route_state.route_work = Some(RouteWork::Inventory {
            request_id,
            recover,
            task: inventory(self.ports),
        });
    }

    fn listed_again(&self, endpoints: &[Endpoint]) -> bool {
        self.mic.encoder.is_some()
            && self.ports.capture.is_none()
            && self
                .ports
                .route
                .output()
                .is_none_or(|name| find_endpoint(endpoints, name).is_some())
    }

    pub(super) async fn route_finished(&mut self, done: RouteDone) -> Result<()> {
        match (self.route_state.route_work.take(), done) {
            (
                Some(RouteWork::Inventory {
                    request_id,
                    recover,
                    ..
                }),
                RouteDone::Inventory(endpoints),
            ) => {
                let back = recover && endpoints.as_ref().is_ok_and(|e| self.listed_again(e));
                let last = std::mem::take(&mut self.route_state.advertised.endpoints);
                let endpoints = listed(endpoints, last);
                remember_label(self.ports, &endpoints);
                self.route_state.advertised = routes(self.ports, endpoints);
                self.route_state.advertised.voice_runtime = self.voice_runtime();
                self.route_state.advertised.output = self.output_state();
                self.reply(request_id, self.capabilities()).await?;
                if back {
                    self.reopen(None);
                }
                Ok(())
            }
            (
                Some(RouteWork::Apply {
                    request_id, route, ..
                }),
                RouteDone::Apply(applied),
            ) => {
                let Some((next, persisted)) = applied? else {
                    return self.error(request_id, Code::RouteConflict).await;
                };
                if let Err(error) = persisted {
                    warning!("route applied but settings persistence failed: {error}");
                }
                self.ports.label = label(&route, &self.route_state.advertised.endpoints);
                self.install(route, next);
                info!("output set to {}", self.describe());
                self.ports.revision = self.next_revision()?;
                self.session.revision = self.ports.revision;
                self.playback.sender = MediaSender::default();
                self.reply(request_id, self.status()).await
            }
            (Some(RouteWork::Reopen { start, .. }), RouteDone::Reopen(reopened)) => {
                self.capture_reopened(start.is_none(), reopened).await;
                if let Some((request_id, config)) = start {
                    let reply = self.start_playback(config).await?;
                    self.reply(request_id, reply).await?;
                }
                self.list_outputs(0, false);
                Ok(())
            }
            (Some(RouteWork::SaveHeld { .. }), RouteDone::Saved(saved)) => {
                if let Err(error) = saved {
                    warning!("could not save the muted output: {error}");
                }
                Ok(())
            }
            (
                Some(RouteWork::PlayPhone {
                    request_id, config, ..
                }),
                RouteDone::Playing(opened),
            ) => {
                let Some(port) = opened? else {
                    warning!("cannot play the phone on {}", self.describe());
                    return self.error(request_id, Code::RouteConflict).await;
                };
                self.playback.phone = Some(PhoneAudio::new(Receiver::try_new(config)?, port));
                self.session.start(config).map_err(|_| "start")?;
                info!("playing the phone on {}", self.describe());
                self.reply(request_id, self.status()).await
            }
            _ => Err("route work out of order".into()),
        }
    }

    pub(super) fn reopen(&mut self, start: Option<(u32, Config)>) {
        self.route_state.route_work = Some(RouteWork::Reopen {
            start,
            task: open_capture(self.ports, self.ports.route.clone()),
        });
    }

    fn install(&mut self, route: Route, next: CaptureRoute) {
        install_capture(self.ports, route, next);
        self.mic.lost = false;
        self.mic.captured_frames = 0;
    }

    /// While listening, a reopened capture starts at once; one that will not
    /// start is as good as gone.
    async fn capture_reopened(&mut self, listening: bool, reopened: Result<Option<CaptureRoute>>) {
        match reopened {
            Ok(Some(next)) => {
                self.install(self.ports.route.clone(), next);
                if !listening {
                    return;
                }
                if capture_active(self.ports, true).await.is_ok() {
                    info!("capturing {} again", self.describe());
                } else {
                    self.drop_capture();
                }
            }
            Ok(None) => self.drop_capture(),
            Err(error) => {
                warning!("capture route unavailable: {error}");
                self.drop_capture();
            }
        }
    }

    pub(super) fn mute_output(&mut self, muted: bool) -> Message {
        if self.mic.encoder.is_none() {
            return Message::Error {
                code: Code::RouteConflict,
            };
        }
        self.route_state.mute_output = muted;
        self.status()
    }
}
