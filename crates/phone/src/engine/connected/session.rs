use super::super::settings::{Listen, Settings};
use super::Connected;
use super::rpc::refusal;
use crate::failure::Failure;
use litz_core::protocol::{Code, Message, Route};
use litz_core::transport::Result;

impl Connected {
    pub(crate) async fn stop_listening(&mut self) -> Result<()> {
        let mut remaining = self.media.settings.clone();
        remaining.listen = Listen::Off;
        self.apply(&remaining).await?;
        self.direction_errors[1] = Some(Failure::ComputerRefused {
            reason: Code::RouteConflict,
        });
        self.refresh_routes().await
    }

    pub(crate) async fn refresh_routes(&mut self) -> Result<()> {
        match self.rpc(Message::Capabilities { desktop: None }).await? {
            Message::Capabilities { desktop } => {
                if let Some(d) = &desktop {
                    self.revision = d.revision;
                }
                self.desktop = desktop;
                Ok(())
            }
            _ => Err(Failure::UnexpectedReply.into()),
        }
    }
    pub(crate) async fn route(
        &mut self,
        expected_revision: u64,
        route: Route,
        desired: &Settings,
    ) -> Result<Option<Failure>> {
        self.acquire(None).await?;
        self.refresh_routes().await?;
        if expected_revision != self.revision {
            return Ok(Some(Failure::OutputsChanged));
        }
        if let Some(running) = self.running[1] {
            let _ = self
                .rpc(Message::Stop {
                    stream: running.stream,
                })
                .await?;
        }
        self.media.end_listening()?;
        let response = self
            .rpc(Message::ApplySettings {
                expected_revision,
                route,
            })
            .await?;
        self.refresh_routes().await?;
        let old = &self.media.settings;
        let can_preserve_audio = self.media.audio.is_some()
            && old.microphone.enabled == desired.microphone.enabled
            && old.microphone.muted == desired.microphone.muted
            && old.source == desired.source
            && old.input == desired.input
            && old.output == desired.output;
        if can_preserve_audio {
            self.media.settings = desired.clone();
            self.media.settings.listen = Listen::Off;
            if let Some(stream) = desired.listen.stream() {
                match self.start_stream(stream).await? {
                    Ok(config) => {
                        self.media.begin_listening(config)?;
                        self.media.settings.listen = desired.listen;
                        self.direction_errors[1] = None;
                    }
                    Err(code) => {
                        self.direction_errors[1] = Some(Failure::ComputerRefused { reason: code });
                    }
                }
            }
        } else {
            self.media.settings.listen = Listen::Off;
            self.apply(desired).await?;
        }
        Ok(refusal(&response))
    }
    /// Applies a computer-wide setting, holding the audio only while needed.
    pub(crate) async fn configure(&mut self, message: Message) -> Result<Option<Failure>> {
        self.acquire(None).await?;
        let response = self.rpc(message).await?;
        self.refresh_routes().await?;
        if self.media.settings.listen == Listen::Off && !self.media.settings.microphone.enabled {
            self.release().await?;
        }
        Ok(refusal(&response))
    }

    async fn stop_streams(&mut self) -> Result<()> {
        self.media.clear(); // immediate local mute before any reliable RPC
        for running in self.running.into_iter().flatten() {
            if !matches!(
                self.rpc(Message::Stop {
                    stream: running.stream
                })
                .await?,
                Message::Status { .. }
            ) {
                return Err(Failure::UnexpectedReply.into());
            }
        }
        self.media.settings.microphone.enabled = false;
        self.media.settings.listen = Listen::Off;
        Ok(())
    }

    pub(crate) async fn release(&mut self) -> Result<()> {
        self.stop_streams().await?;
        if self.owned {
            self.rpc(Message::Release {}).await?;
        }
        Ok(())
    }

    pub(crate) async fn acquire(&mut self, expected: Option<u64>) -> Result<()> {
        if !self.owned {
            self.rpc(Message::Acquire {
                expected_generation: expected,
            })
            .await?;
            if !self.owned && expected.is_some_and(|g| g != self.generation) {
                self.rpc(Message::Acquire {
                    expected_generation: Some(self.generation),
                })
                .await?;
            }
            if !self.owned {
                return Err(Failure::InUse {
                    owner: self.owner.clone(),
                }
                .into());
            }
            self.refresh_routes().await?;
        }
        Ok(())
    }
}
