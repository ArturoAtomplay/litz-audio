use crate::audio::voice::Worker;
use crate::log::{info, warning};
use crate::server::play_phone;
use litz_core::{
    media::receiver::Receiver,
    protocol::{Code, FRAME, Stream},
    transport::Result,
};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::task::JoinError;

use super::{MicStart, Streaming, fill_mic, retire};
impl Streaming<'_> {
    pub(super) fn drain_capture(&mut self) {
        if let Some(capture) = &mut self.ports.capture {
            while capture.samples.pop().is_ok() {}
        }
    }

    pub(super) async fn mic_ready(
        &mut self,
        prepared: std::result::Result<std::result::Result<Worker, String>, JoinError>,
    ) -> Result<()> {
        let MicStart {
            request_id, config, ..
        } = self.mic_start.take().ok_or("missing microphone start")?;
        let next = match prepared.map_err(|e| e.to_string()).and_then(|r| r) {
            Ok(worker) => worker,
            Err(error) => {
                warning!("microphone voice preparation failed: {error}");
                return self.error(request_id, Code::Invalid).await;
            }
        };
        retire(self.voice.replace(next));
        self.receiver = Some(Receiver::try_new(config)?);
        self.mic.clear();
        self.ports.reset.store(true, Ordering::Release);
        self.session.start(config).map_err(|_| "start")?;
        info!("microphone on");
        self.reply(request_id, self.status()).await
    }

    /// Only this loop changes the worker and listening, so checking after
    /// each event reports every change as it happens.
    pub(super) fn datagram(&mut self, datagram: &[u8]) -> Result<()> {
        let arrival = self.origin.elapsed().as_secs_f64();
        if let Some(phone) = &mut self.phone
            && phone.receiver.push(datagram, arrival).is_ok()
        {
            return Ok(());
        }
        let Some(receiver) = &mut self.receiver else {
            return Ok(());
        };
        let generation = receiver.generation();
        let _ = receiver.push(datagram, arrival);
        if receiver.generation() != generation {
            self.mic.clear();
            self.ports.reset.store(true, Ordering::Release);
            if let Some(voice) = &mut self.voice {
                voice.reset()?;
            }
        }
        Ok(())
    }

    pub(super) async fn audio_ready(&mut self) -> Result<()> {
        if self.receiver.is_some() && !self.ports.mic_available.load(Ordering::Acquire) {
            return Err("Virtual microphone endpoint disconnected".into());
        }
        self.fill_demand().await?;
        self.play_phone().await?;
        self.send_capture().await
    }

    pub(super) async fn play_phone(&mut self) -> Result<()> {
        let Some(phone) = &mut self.phone else {
            return Ok(());
        };
        if !phone.port.fault.load(Ordering::Acquire) {
            return phone.fill(self.origin);
        }
        warning!("the phone's audio could not play on {}", self.describe());
        self.stop_phone().await;
        self.session.stop(Stream::Phone);
        self.error(0, Code::RouteConflict).await
    }

    pub(super) async fn stop_phone(&mut self) {
        if self.phone.take().is_some()
            && let Err(error) = play_phone(self.ports, None).await
        {
            warning!("could not stop playing the phone: {error}");
        }
    }

    async fn fill_demand(&mut self) -> Result<()> {
        while let Ok(demand) = self.ports.demand.pop() {
            let Some(receiver) = &mut self.receiver else {
                continue;
            };
            let stale = demand.at.elapsed() > Duration::from_millis(40);
            if stale || demand.reset {
                receiver.clear();
                self.mic.clear();
                if let Some(voice) = &mut self.voice {
                    voice.reset()?;
                }
            }
            if stale {
                self.ports.reset.store(true, Ordering::Release);
                continue;
            }
            let now = demand.at.saturating_duration_since(self.origin);
            tokio::time::timeout(
                Duration::from_millis(40),
                fill_mic(
                    &mut self.ports.mic,
                    receiver,
                    demand.frames,
                    now.as_secs_f64(),
                    &mut self.mic,
                    self.voice.as_mut(),
                ),
            )
            .await??;
        }
        Ok(())
    }

    async fn send_capture(&mut self) -> Result<()> {
        let Some(capture) = &mut self.ports.capture else {
            return Ok(());
        };
        if capture.fault.swap(false, Ordering::AcqRel) {
            self.lose_capture();
            return Ok(());
        }
        for popped in 0..crate::audio::CAPACITY {
            let Ok(frame) = capture.samples.pop() else {
                break;
            };
            if popped == 0 && frame.at.elapsed() > Duration::from_millis(40) {
                while capture.samples.pop().is_ok() {}
                self.captured_frames = 0;
                break;
            }
            let Some(encoder) = &mut self.encoder else {
                continue;
            };
            let at = self.captured_frames * 2;
            self.captured[at..at + 2].copy_from_slice(&frame.samples);
            self.captured_frames += 1;
            if self.captured_frames < FRAME {
                continue;
            }
            self.captured_frames = 0;
            let limit = self.c.max_datagram_size().unwrap_or(0);
            let size = encoder.encode(&self.captured, &mut self.packet, limit)?;
            let sent = self.sender.send(self.c, &self.packet[..size]).await?;
            encoder.adapt(sent)?;
        }
        Ok(())
    }

    pub(super) fn lose_capture(&mut self) {
        if self.encoder.is_some() {
            warning!("lost {}; listening waits for it", self.describe());
        }
        self.drop_capture();
        self.lost = true;
        self.recover_capture();
    }

    /// A capture that failed while listening is tried once more after other
    /// route work settles; if its output is gone, a later output change
    /// brings it back.
    pub(super) fn recover_capture(&mut self) {
        if self.lost && self.route_work.is_none() {
            self.lost = false;
            if self.encoder.is_some() && self.ports.capture.is_none() {
                self.reopen(None);
            }
        }
    }
}
