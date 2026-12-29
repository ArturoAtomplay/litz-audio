use super::super::settings::{
    Listen, Settings, can_reuse_audio, capture_source, capture_sources, stream_restarts,
};
use super::Connected;
use crate::audio::{Audio, GainLimiter};
use crate::failure::Failure;
use litz_core::media::codec::Encoder;
use litz_core::protocol::{Code, Config, Message, Stream};
use litz_core::transport::Result;
use std::num::NonZeroU32;
use std::time::Instant;

impl Connected {
    pub(crate) async fn apply(&mut self, desired: &Settings) -> Result<()> {
        let mute_changed = self.media.settings.mutes.computer != desired.mutes.computer;
        self.apply_audio(desired).await?;
        // A listening start already asked; this covers a change while listening.
        if mute_changed && self.running[1].is_some_and(|running| running.stream == Stream::Playback)
        {
            self.mute_computer(desired.mutes.computer).await?;
        }
        Ok(())
    }

    /// Asks the computer to mute or unmute its output; a computer that
    /// cannot keep listening while muted refuses, which changes nothing.
    async fn mute_computer(&mut self, muted: bool) -> Result<()> {
        self.rpc(Message::MuteOutput { muted }).await?;
        Ok(())
    }

    async fn apply_audio(&mut self, desired: &Settings) -> Result<()> {
        if !desired.microphone.enabled && desired.listen == Listen::Off {
            return self.release().await;
        }
        self.acquire(desired.takeover).await?;
        let listening_present = match desired.listen {
            Listen::Off => true,
            Listen::Computer => self.media.listening.is_some(),
            Listen::Phone => self.media.sending.is_some(),
        };
        let reusable = self
            .media
            .audio
            .as_ref()
            .is_some_and(|audio| !audio.fault())
            && can_reuse_audio(
                &self.media.settings,
                desired,
                self.media.encoder.is_some(),
                listening_present,
            );
        if reusable {
            if desired.microphone.enabled
                && self.media.settings.microphone.muted != desired.microphone.muted
            {
                if desired.microphone.muted {
                    self.mute().await?;
                } else {
                    self.unmute().await?;
                }
            }
            self.media.settings = desired.clone();
            return Ok(());
        }
        let wanted = [
            desired.microphone.enabled && !desired.microphone.muted,
            desired.listen != Listen::Off,
        ];
        self.stop_restarted(desired, wanted).await?;
        self.media.settings = desired.clone();
        self.direction_errors = [None, None];
        if wanted == [false, false] {
            return Ok(());
        }
        // Sending the phone's playback needs no device: the app captures it.
        let device = [wanted[0], wanted[1] && desired.plays()];
        if device == [false, false] {
            let mut enabled = wanted;
            self.run_streams(desired.listen, &mut enabled).await?;
            if !enabled[1] {
                return Err(Failure::Refused.into());
            }
            return Ok(());
        }
        let (mut audio, opened) = self.open_audio(desired, device)?;
        let mut enabled = [opened[0], wanted[1] && (opened[1] || !desired.plays())];
        self.run_streams(desired.listen, &mut enabled).await?;
        let needed = [enabled[0], enabled[1] && desired.plays()];
        if needed != opened {
            drop(audio);
            if needed == [false, false] {
                if !enabled[1] {
                    return Err(Failure::Refused.into());
                }
                self.media.settings.microphone.enabled = false;
                return Ok(());
            }
            let source = capture_source(desired);
            audio = Audio::open(needed[0], needed[1], desired.input, desired.output, source)?;
        }
        audio.set_playback_gain(desired.playback_gain);
        audio.start()?;
        self.media.last_capture_at = Instant::now();
        self.media.settings.microphone.enabled = enabled[0];
        if !enabled[1] {
            self.media.settings.listen = Listen::Off;
        }
        self.media.audio = Some(audio);
        self.media.listen(self.media.listening)
    }

    /// Stops the running streams `enabled` leaves out, and the listening
    /// direction `listen` does not want, then starts the rest. A stream the
    /// computer refuses is cleared from `enabled`.
    async fn run_streams(&mut self, listen: Listen, enabled: &mut [bool; 2]) -> Result<()> {
        let streams = [Some(Stream::Mic), listen.stream()];
        for (index, wanted) in streams.into_iter().enumerate() {
            if let Some(running) = self.running[index]
                && (!enabled[index] || Some(running.stream) != wanted)
            {
                self.stop_stream(running.stream).await?;
            }
        }
        for (index, wanted) in streams.into_iter().enumerate() {
            let Some(stream) = wanted else {
                continue;
            };
            if !enabled[index] || self.running[index].is_some() {
                continue;
            }
            match self.start_stream(stream).await? {
                Ok(config) if stream == Stream::Mic => {
                    self.media.encoder = Some(Encoder::try_new(config)?);
                }
                // The receiver is installed once the device is open.
                Ok(config) if stream == Stream::Playback => self.media.listening = Some(config),
                Ok(config) => self.media.begin_listening(config)?,
                Err(code) => {
                    self.direction_errors[index] = Some(Failure::ComputerRefused { reason: code });
                    enabled[index] = false;
                }
            }
        }
        Ok(())
    }

    /// Closes the device and stops each running stream that `desired` no
    /// longer wants or has to restart.
    async fn stop_restarted(&mut self, desired: &Settings, wanted: [bool; 2]) -> Result<()> {
        let missing_codec = [
            self.running[0].is_some() && self.media.encoder.is_none(),
            self.running[1].is_some()
                && self.media.listening.is_none()
                && self.media.sending.is_none(),
        ];
        let restarts = stream_restarts(&self.media.settings, desired, missing_codec);
        self.media.audio.take();
        self.media.capture_block = None;
        self.media.capture_offset = 0;
        self.media.captured_len = 0;
        self.media.microphone_level = GainLimiter::new(1.0);
        self.media.outbox.pending = None;
        for (index, running) in self.running.into_iter().enumerate() {
            if let Some(running) = running
                && (!wanted[index] || restarts[index])
            {
                self.stop_stream(running.stream).await?;
            }
        }
        Ok(())
    }

    /// Opens the device for `wanted` (microphone, playback). If both cannot
    /// open together, keeps the one that opens and records why the other did
    /// not; the result says which directions are open.
    fn open_audio(&mut self, desired: &Settings, wanted: [bool; 2]) -> Result<(Audio, [bool; 2])> {
        let open = |mic, playback, source| {
            Audio::open(mic, playback, desired.input, desired.output, source)
        };
        let [mic, playback] = wanted;
        let source = capture_source(desired);
        let mut opened = open(mic, playback, source);
        if mic {
            for fallback in capture_sources(desired).into_iter().skip(1) {
                if opened.is_ok() {
                    break;
                }
                opened = open(mic, playback, fallback);
            }
        }
        let error = match opened {
            Ok(audio) => return Ok((audio, wanted)),
            Err(error) if mic && playback => error,
            Err(error) => return Err(error),
        };
        match open(true, false, source) {
            Ok(audio) => {
                self.direction_errors[1] = Some(Failure::of(error.as_ref()));
                Ok((audio, [true, false]))
            }
            Err(input_error) => {
                self.direction_errors[0] = Some(Failure::of(input_error.as_ref()));
                Ok((open(false, true, source)?, [false, true]))
            }
        }
    }

    async fn mute(&mut self) -> Result<()> {
        self.media.captured_len = 0;
        self.media.encoder = None;
        // A refusal while the microphone is still starting is harmless.
        self.rpc(Message::Stop {
            stream: Stream::Mic,
        })
        .await?;
        Ok(())
    }

    async fn unmute(&mut self) -> Result<()> {
        self.media.captured_len = 0;
        let Ok(config) = self.start_stream(Stream::Mic).await? else {
            return Err(Failure::UnexpectedReply.into());
        };
        self.media.encoder = Some(Encoder::try_new(config)?);
        self.media.last_capture_at = Instant::now();
        Ok(())
    }

    /// Starts `stream` under a fresh epoch. The inner error is the
    /// computer's refusal.
    pub(crate) async fn start_stream(
        &mut self,
        stream: Stream,
    ) -> Result<std::result::Result<Config, Code>> {
        let epoch = self
            .epoch
            .checked_add(1)
            .and_then(NonZeroU32::new)
            .ok_or("epoch exhausted")?;
        self.epoch = epoch.get();
        let config = Config { stream, epoch };
        if stream == Stream::Playback {
            // The computer pushes its player from the start of listening on.
            self.player = None;
        }
        match self.rpc(Message::Start(config)).await? {
            Message::Status { running, .. } if running[stream.index()] == Some(config) => {
                // Every listening start asks again, so a reconnection mutes too.
                if stream == Stream::Playback && self.media.settings.mutes.computer {
                    self.mute_computer(true).await?;
                }
                Ok(Ok(config))
            }
            Message::Error { code } => Ok(Err(code)),
            _ => Err(Failure::UnexpectedReply.into()),
        }
    }

    pub(super) async fn stop_stream(&mut self, stream: Stream) -> Result<()> {
        if !matches!(
            self.rpc(Message::Stop { stream }).await?,
            Message::Status { .. }
        ) {
            return Err(Failure::UnexpectedReply.into());
        }
        match stream {
            Stream::Mic => self.media.encoder = None,
            Stream::Playback => self.media.listening = None,
            Stream::Phone => self.media.sending = None,
        }
        Ok(())
    }
}
