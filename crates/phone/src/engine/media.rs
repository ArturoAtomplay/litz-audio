use super::settings::Settings;
use super::shared::{Feed, Shared};
use crate::audio::{Audio, GainLimiter};
use crate::failure::Failure;
use litz_core::media::codec::Encoder;
use litz_core::media::receiver::Receiver;
use litz_core::protocol::{Config, FRAME, MAX_DATAGRAM, Stream};
use litz_core::transport::{MediaSender, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub(super) struct Media {
    pub(super) connection: quinn::Connection,
    pub(super) audio: Option<Audio>,
    pub(super) listening: Option<Config>,
    pub(super) encoder: Option<Encoder>,
    pub(super) outbox: Outbox,
    pub(super) settings: Settings,
    pub(super) captured: [f32; FRAME],
    pub(super) rms: Arc<AtomicU32>,
    pub(super) last_capture_at: Instant,
    pub(super) captured_len: usize,
    pub(super) capture_block: Option<crate::audio::Captured>,
    pub(super) capture_offset: usize,
    pub(super) microphone_level: GainLimiter,
    pub(super) feed: Arc<Feed>,
    pub(super) sending: Option<Sending>,
}
/// The phone's own playback on its way to the computer.
pub(super) struct Sending {
    encoder: Encoder,
    outbox: Outbox,
    frame: [f32; FRAME * 2],
    len: usize,
}
impl Sending {
    pub(super) fn new(encoder: Encoder) -> Self {
        Self {
            encoder,
            outbox: Outbox::new(),
            frame: [0.0; FRAME * 2],
            len: 0,
        }
    }
}
impl Media {
    pub(super) fn set_settings(&mut self, settings: &Settings) {
        self.settings = settings.clone();
    }

    pub(super) fn audio(&self) -> Option<&Audio> {
        self.audio.as_ref()
    }

    pub(super) fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    pub(super) fn is_listening(&self) -> bool {
        self.listening.is_some()
    }

    pub(super) fn microphone_running(&self) -> bool {
        self.encoder.is_some() && self.audio.is_some()
    }

    pub(super) fn listening_running(&self) -> bool {
        (self.listening.is_some() && self.audio.is_some()) || self.sending.is_some()
    }

    pub(super) fn transport_drops(&self) -> u64 {
        self.outbox.dropped
    }

    pub(super) fn new(connection: quinn::Connection, shared: Shared) -> Self {
        Self {
            connection,
            audio: None,
            encoder: None,
            listening: None,
            outbox: Outbox::new(),
            settings: Settings::default(),
            captured: [0.0; FRAME],
            rms: shared.rms,
            last_capture_at: Instant::now(),
            captured_len: 0,
            capture_block: None,
            capture_offset: 0,
            microphone_level: GainLimiter::new(1.0),
            feed: shared.feed,
            sending: None,
        }
    }
    /// Plays the computer, or sends the phone's playback from what the app
    /// captures next, as the started `config` says.
    pub(super) fn begin_listening(&mut self, config: Config) -> Result<()> {
        match config.stream {
            Stream::Playback => self.listen(Some(config)),
            Stream::Phone => {
                self.feed.clear();
                self.sending = Some(Sending::new(Encoder::try_new(config)?));
                Ok(())
            }
            Stream::Mic => Err("the microphone is not a listening stream".into()),
        }
    }
    pub(super) fn end_listening(&mut self) -> Result<()> {
        self.sending = None;
        self.listen(None)
    }
    pub(super) fn clear(&mut self) {
        self.audio.take();
        self.listening = None;
        self.sending = None;
        self.encoder = None;
        self.captured_len = 0;
        self.rms.store(0, Ordering::Relaxed);
        self.last_capture_at = Instant::now();
        self.capture_block = None;
        self.capture_offset = 0;
        self.outbox.pending = None;
        self.outbox.sender = MediaSender::default();
    }
    pub(super) fn listen(&mut self, config: Option<Config>) -> Result<()> {
        self.listening = config;
        if let Some(audio) = &mut self.audio {
            let receiver = config.map(Receiver::try_new).transpose()?.map(Box::new);
            audio.listen(receiver)?;
        }
        Ok(())
    }
    pub(super) async fn event(&mut self) -> Result<()> {
        tokio::select! {
            packet = self.connection.read_datagram() => {
                let packet = packet?;
                if self.listening.is_some() && let Some(audio) = &mut self.audio {
                    audio.push_packet(&packet);
                }
                self.handoffs().await?;
            }
            ready = litz_core::optional(self.audio.as_ref().map(|audio| audio.wake.wait())) => {
                ready?;
                self.handoffs().await?;
            }
            () = self.feed.ready.notified(), if self.sending.is_some() => {
                self.send_phone().await?;
            }
        }
        Ok(())
    }
    /// Encodes and sends whole frames of the phone's playback. Cancellation
    /// keeps both the partial frame and the pending packet.
    async fn send_phone(&mut self) -> Result<()> {
        let Some(sending) = &mut self.sending else {
            return Ok(());
        };
        for _ in 0..32 {
            sending.outbox.flush(&self.connection).await?;
            {
                let mut consumer = self.feed.consumer.lock().unwrap();
                let take = (sending.frame.len() - sending.len).min(consumer.slots());
                if let Ok(queued) = consumer.read_chunk(take) {
                    let (first, second) = queued.as_slices();
                    let target = &mut sending.frame[sending.len..sending.len + take];
                    target[..first.len()].copy_from_slice(first);
                    target[first.len()..].copy_from_slice(second);
                    queued.commit_all();
                    sending.len += take;
                }
            }
            if sending.len < sending.frame.len() {
                return Ok(());
            }
            sending.len = 0;
            let limit = self.connection.max_datagram_size().unwrap_or(0);
            let len = sending
                .encoder
                .encode(&sending.frame, &mut sending.outbox.packet, limit)?;
            sending.outbox.pending = Some(len);
            sending
                .encoder
                .adapt(sending.outbox.flush(&self.connection).await?)?;
        }
        // More is queued than one turn sends; the next turn picks it up.
        self.feed.ready.notify_one();
        Ok(())
    }
    async fn handoffs(&mut self) -> Result<()> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        if audio.fault() {
            audio.silence();
            return Ok(());
        }
        audio.collect();
        audio.set_playback_gain(self.settings.playback_gain);
        if self.last_capture_at.elapsed() > Duration::from_millis(40) {
            self.outbox.pending = None;
        }
        for _ in 0..32 {
            // event() is cancelled whenever a control/status request wins select!.
            // Keep both the encoded packet and the unread callback samples in
            // Media until the transport has actually accepted them.
            self.outbox.flush(&self.connection).await?;
            if self.capture_block.is_none() {
                self.capture_block = audio.capture();
                self.capture_offset = 0;
                if self.capture_block.as_ref().is_some_and(|block| block.gap) {
                    self.captured_len = 0;
                }
            }
            let Some(block) = &self.capture_block else {
                break;
            };
            if block.at.elapsed() > Duration::from_millis(40) {
                self.capture_block = None;
                self.captured_len = 0;
                self.outbox.pending = None;
                continue;
            }
            let Some(e) = &mut self.encoder else {
                self.capture_block = None;
                continue;
            };
            while self.capture_offset < block.len {
                let s = block.samples[self.capture_offset];
                self.capture_offset += 1;
                self.captured[self.captured_len] = sanitize(s);
                self.captured_len += 1;
                if self.captured_len < FRAME {
                    continue;
                }
                if audio.fault() {
                    audio.silence();
                    return Err(Failure::AudioDiscontinuity.into());
                }
                self.microphone_level.process::<1>(&mut self.captured, 1.0);
                let rms = (self.captured.iter().map(|x| x * x).sum::<f32>()
                    / f32::from(u16::try_from(FRAME).expect("FRAME fits in u16")))
                .sqrt();
                self.rms.store(rms.to_bits(), Ordering::Relaxed);
                self.last_capture_at = Instant::now();
                let limit = self.connection.max_datagram_size().unwrap_or(0);
                let len = e.encode(&self.captured, &mut self.outbox.packet, limit)?;
                if audio.fault() {
                    audio.silence();
                    return Err(Failure::AudioDiscontinuity.into());
                }
                self.captured_len = 0;
                self.outbox.pending = Some(len);
                e.adapt(self.outbox.flush(&self.connection).await?)?;
            }
            self.capture_block = None;
        }
        Ok(())
    }
}

/// The encoded microphone packet on its way out. It stays pending until the
/// transport takes it, because `Media::event` can be cancelled mid-send.
pub(super) struct Outbox {
    pub(super) sender: MediaSender,
    pub(super) packet: [u8; MAX_DATAGRAM],
    pub(super) pending: Option<usize>,
    pub(super) dropped: u64,
}

impl Outbox {
    pub(super) fn new() -> Self {
        Self {
            sender: MediaSender::default(),
            packet: [0; MAX_DATAGRAM],
            pending: None,
            dropped: 0,
        }
    }

    /// Sends the pending packet, if any; false when the transport dropped it.
    async fn flush(&mut self, connection: &quinn::Connection) -> Result<bool> {
        let Some(len) = self.pending else {
            return Ok(true);
        };
        let sent = self.sender.send(connection, &self.packet[..len]).await?;
        if !sent {
            self.dropped += 1;
        }
        self.pending = None;
        Ok(sent)
    }
}

pub(super) fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
impl Media {
    pub(super) fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }
}
