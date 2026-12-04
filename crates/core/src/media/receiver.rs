use super::codec::Decoder;
use crate::protocol::{Config, FRAME, HEADER, Header, MAX_DATAGRAM};
use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

/// Frames produced per `render` call.
pub const CHUNK: usize = FRAME / 4;
const _: () = assert!(
    FRAME.is_multiple_of(CHUNK),
    "a frame renders as whole chunks"
);
const SLOTS: usize = 64;
const RATE: f64 = crate::pcm::RATE as f64;
const FRAME_SECONDS: f64 = FRAME as f64 / RATE;
const INITIAL_DELAY: f64 = 0.010;
const MARGIN: f64 = 0.003;
const WINDOW: f64 = 2.0;
const HISTORY: usize = 4;
const STRETCH: f64 = 0.005;
const QUIET: f32 = 0.03;
const PEAK_DECAY: f32 = 0.9995;
const CROSSFADE: usize = 240;
const STALL: f64 = 0.080;

struct Slot {
    sequence: u32,
    len: usize,
    /// Arrival time; for a packet concealed as lost, the time it was needed
    /// less the receiver's offset then.
    arrival: f64,
    missed: bool,
    data: [u8; MAX_DATAGRAM - HEADER],
}

/// Adaptive jitter buffer with clock-drift correction.
///
/// Slack is the time from a packet's arrival until its audio is needed; late
/// packets report negative slack. The minimum slack of each window is kept
/// for HISTORY windows, so a network that stalls now and then keeps the delay
/// it needs. The lowest of them, less the consumer quantum and MARGIN, is
/// delay that can be removed (or must be added): by dropping quiet frames, and
/// otherwise by resampling 0.5% faster or slower. A packet missing while
/// nothing newer has arrived is concealed and still awaited, so audio held up
/// by a Wi-Fi stall is played late instead of lost, and a sender that pauses
/// resumes where it stopped. After STALL without packets, concealment is
/// silence.
pub struct Receiver {
    config: Config,
    slots: [Slot; SLOTS],
    decoder: Decoder,
    asrc: Async<f32>,
    pcm: [f32; FRAME * 6],
    pcm_frames: usize,
    next: Option<(u32, u64)>,
    first_deadline: f64,
    render_quantum: usize,
    started: bool,
    holding: bool,
    clock_anchor: Option<(u64, f64)>,
    rate: f64,
    ratio: f64,
    latest_timestamp: u64,
    last_arrival: f64,
    window_start: f64,
    /// Slack history and the current window's minimum, stored less `offset`.
    history: [f64; HISTORY],
    recorded: usize,
    window_min: f64,
    /// Delay added to the playout timeline since the last clear, so that
    /// slack recorded before a shift compares with slack after it.
    offset: f64,
    peak: f32,
    /// Seconds of delay still to remove (positive) or add (negative).
    adjust: f64,
    delay: f64,
    late: u64,
    concealed: u64,
    resets: u64,
    generation: u64,
}

impl Receiver {
    pub fn try_new(config: Config) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let params = SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2)
            .oversampling_factor(256)
            .interpolation(SincInterpolationType::Linear);
        Ok(Self {
            config,
            slots: std::array::from_fn(|_| Slot {
                sequence: 0,
                len: 0,
                arrival: 0.0,
                missed: false,
                data: [0; MAX_DATAGRAM - HEADER],
            }),
            decoder: Decoder::try_new(config)?,
            asrc: Async::new_sinc(
                1.0,
                1.01,
                &params,
                CHUNK,
                config.channels(),
                FixedAsync::Output,
            )?,
            pcm: [0.0; FRAME * 6],
            pcm_frames: 0,
            next: None,
            first_deadline: 0.0,
            render_quantum: CHUNK,
            started: false,
            holding: false,
            clock_anchor: None,
            rate: 1.0,
            ratio: 1.0,
            latest_timestamp: 0,
            last_arrival: 0.0,
            window_start: f64::NAN,
            history: [0.0; HISTORY],
            recorded: 0,
            window_min: f64::INFINITY,
            offset: 0.0,
            peak: 0.0,
            adjust: 0.0,
            delay: INITIAL_DELAY,
            late: 0,
            concealed: 0,
            resets: 0,
            generation: 0,
        })
    }
    pub fn buffer_ms(&self) -> f64 {
        self.delay * 1000.0
    }
    pub fn late_packets(&self) -> u64 {
        self.late
    }
    pub fn concealed_frames(&self) -> u64 {
        self.concealed
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn set_render_quantum(&mut self, frames: usize) {
        let frames = frames.clamp(CHUNK, crate::pcm::CAPACITY);
        if frames > self.render_quantum {
            if !self.started {
                self.first_deadline += (frames - self.render_quantum) as f64 / RATE;
            }
            self.render_quantum = frames;
        }
    }

    pub fn push(&mut self, packet: &[u8], arrival: f64) -> Result<(), &'static str> {
        if !arrival.is_finite() {
            return Err("arrival time");
        }
        let (header, payload) = Header::parse(packet, self.config, MAX_DATAGRAM)?;
        let (sequence, timestamp) = match self.next {
            Some(next) => next,
            None => {
                self.latest_timestamp = header.timestamp;
                self.first_deadline = arrival + INITIAL_DELAY + self.render_quantum as f64 / RATE;
                *self.next.insert((header.sequence, header.timestamp))
            }
        };
        let distance = header.sequence.wrapping_sub(sequence) as i32;
        let slot = &mut self.slots[header.sequence as usize % SLOTS];
        if distance < 0 {
            if distance >= -(SLOTS as i32) && slot.missed && slot.sequence == header.sequence {
                slot.missed = false;
                self.last_arrival = arrival;
                self.late += 1;
                self.window_min = self.window_min.min(slot.arrival - arrival);
            }
            return Ok(());
        }
        if header.timestamp != timestamp.wrapping_add(distance as u64 * FRAME as u64) {
            return Err("timestamp discontinuity");
        }
        if distance >= SLOTS as i32 {
            self.clear();
            self.resets += 1;
            return self.push(packet, arrival);
        }
        self.last_arrival = arrival;
        if slot.len == 0 {
            slot.sequence = header.sequence;
            slot.len = payload.len();
            slot.arrival = arrival;
            slot.missed = false;
            slot.data[..payload.len()].copy_from_slice(payload);
        }
        if header.timestamp.wrapping_sub(self.latest_timestamp) as i64 > 0 {
            self.latest_timestamp = header.timestamp;
        }
        match self.clock_anchor {
            Some((ts, time)) if arrival - time >= 10.0 && header.timestamp > ts => {
                let measured = (header.timestamp - ts) as f64 / (RATE * (arrival - time));
                if (0.998..=1.002).contains(&measured) {
                    self.rate += 0.25 * (measured - self.rate);
                }
                self.clock_anchor = Some((header.timestamp, arrival));
            }
            Some(_) => {}
            None => self.clock_anchor = Some((header.timestamp, arrival)),
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.len = 0;
            slot.missed = false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.next = None;
        self.started = false;
        self.holding = false;
        self.latest_timestamp = 0;
        self.clock_anchor = None;
        self.pcm_frames = 0;
        self.rate = 1.0;
        self.ratio = 1.0;
        self.window_start = f64::NAN;
        self.recorded = 0;
        self.window_min = f64::INFINITY;
        self.offset = 0.0;
        self.peak = 0.0;
        self.adjust = 0.0;
        self.asrc.reset();
        self.decoder.reset();
    }

    fn evaluate(&mut self, now: f64) {
        if self.window_start.is_nan() {
            self.window_start = now;
            return;
        }
        if now - self.window_start < WINDOW {
            return;
        }
        self.window_start = now;
        if self.window_min.is_finite() {
            self.history[self.recorded % HISTORY] =
                std::mem::replace(&mut self.window_min, f64::INFINITY);
            self.recorded += 1;
        }
        if self.recorded < 2 || self.adjust != 0.0 {
            return;
        }
        let slack = self.history[..self.recorded.min(HISTORY)]
            .iter()
            .fold(f64::INFINITY, |lowest, &slack| lowest.min(slack))
            + self.offset;
        // The consumer pulls a whole quantum at once, so decoding can happen
        // up to one quantum before the audio is needed.
        let floor = self.render_quantum as f64 / RATE + MARGIN;
        let surplus = slack - floor;
        if surplus.abs() >= 0.001 {
            self.adjust = surplus.max(-FRAME_SECONDS);
        }
    }

    fn decode_next(&mut self, now: f64, needed: usize) -> Result<(), &'static str> {
        let channels = self.config.channels();
        let (seq, ts) = self.next.ok_or("receiver state")?;
        let advance = Some((seq.wrapping_add(1), ts.wrapping_add(FRAME as u64)));
        let needed_at = now + (self.pcm_frames + CHUNK).saturating_sub(needed) as f64 / RATE;
        let newer = self.latest_timestamp.wrapping_sub(ts) as i64 > 0;
        let slot = &mut self.slots[seq as usize % SLOTS];
        let dest = &mut self.pcm[self.pcm_frames * channels..(self.pcm_frames + FRAME) * channels];
        if slot.len != 0 && slot.sequence == seq {
            if self.decoder.decode(&slot.data[..slot.len], dest).is_err() {
                self.concealed += 1;
                self.decoder.decode(&[], dest)?;
            }
            let slack = needed_at - slot.arrival;
            slot.len = 0;
            let level = (dest.iter().map(|s| s * s).sum::<f32>() / dest.len() as f32).sqrt();
            self.window_min = self.window_min.min(slack - self.offset);
            self.delay += 0.05 * (slack - self.delay);
            self.holding = false;
            self.next = advance;
            self.peak = level.max(self.peak * PEAK_DECAY);
            let following = seq.wrapping_add(1);
            let after = &mut self.slots[following as usize % SLOTS];
            if self.adjust >= FRAME_SECONDS
                && level <= self.peak * QUIET
                && after.len != 0
                && after.sequence == following
            {
                let mut joined = [0.0; FRAME * 2];
                let joined = &mut joined[..FRAME * channels];
                if self
                    .decoder
                    .decode(&after.data[..after.len], joined)
                    .is_err()
                {
                    self.concealed += 1;
                    self.decoder.decode(&[], joined)?;
                }
                let slack = needed_at - after.arrival;
                after.len = 0;
                for (i, (out, new)) in dest.iter_mut().zip(joined.iter()).enumerate() {
                    let weight = ((i / channels) as f32 + 1.0) / (CROSSFADE + 1) as f32;
                    *out = if weight < 1.0 {
                        *out * (1.0 - weight) + new * weight
                    } else {
                        *new
                    };
                }
                self.next = Some((following.wrapping_add(1), ts.wrapping_add(2 * FRAME as u64)));
                self.adjust -= FRAME_SECONDS;
                self.offset -= FRAME_SECONDS;
                self.window_min = self.window_min.min(slack - self.offset);
            }
        } else if newer {
            slot.sequence = seq;
            slot.arrival = needed_at - self.offset;
            slot.missed = true;
            self.next = advance;
            if std::mem::take(&mut self.holding) {
                // The first frame concealed while holding stood in for this one.
                self.offset -= FRAME_SECONDS;
                return Ok(());
            }
            self.concealed += 1;
            self.decoder.decode(&[], dest)?;
        } else {
            if now - self.last_arrival > STALL {
                dest.fill(0.0);
            } else {
                self.concealed += 1;
                self.decoder.decode(&[], dest)?;
            }
            self.offset += FRAME_SECONDS;
            if !std::mem::replace(&mut self.holding, true) {
                self.adjust = self.adjust.min(0.0);
            }
        }
        self.pcm_frames += FRAME;
        Ok(())
    }

    pub fn render(&mut self, now: f64, out: &mut [f32]) -> Result<(), &'static str> {
        let channels = self.config.channels();
        if out.len() != CHUNK * channels {
            return Err("destination chunk");
        }
        if self.next.is_none() || now < self.first_deadline {
            out.fill(0.0);
            return Ok(());
        }
        self.started = true;
        self.evaluate(now);
        let speed = if self.adjust > 0.0 {
            1.0 - STRETCH
        } else if self.adjust < 0.0 {
            1.0 + STRETCH
        } else {
            1.0
        };
        self.ratio += (speed / self.rate - self.ratio).clamp(-0.000125, 0.000125);
        self.asrc
            .as_adjustable()
            .ok_or("ASRC not adjustable")?
            .set_resample_ratio(self.ratio, true)
            .map_err(|_| "ASRC ratio")?;
        let needed = self.asrc.input_frames_next();
        while self.pcm_frames < needed {
            if (self.pcm_frames + FRAME) * channels > self.pcm.len() {
                return Err("ASRC capacity");
            }
            self.decode_next(now, needed)?;
        }
        let input = InterleavedSlice::new(&self.pcm[..needed * channels], channels, needed)
            .map_err(|_| "ASRC input")?;
        let mut output =
            InterleavedSlice::new_mut(out, channels, CHUNK).map_err(|_| "ASRC output")?;
        let (used, _) = self
            .asrc
            .process_into_buffer(&input, &mut output, None)
            .map_err(|_| "ASRC process")?;
        self.pcm
            .copy_within(used * channels..self.pcm_frames * channels, 0);
        self.pcm_frames -= used;
        let removed = (used as f64 - CHUNK as f64 * self.rate) / RATE;
        self.offset -= removed;
        if self.adjust > 0.0 {
            self.adjust = (self.adjust - removed).max(0.0);
        } else if self.adjust < 0.0 {
            self.adjust = (self.adjust - removed).min(0.0);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::codec::Encoder;
    use crate::protocol::Stream;
    use std::num::NonZeroU32;

    fn tone(n: usize) -> f32 {
        (n as f32 * 0.03).sin() * 0.2
    }

    /// The tone in 250 ms bursts every 400 ms, like speech with its pauses.
    fn speech(n: usize) -> f32 {
        if n / FRAME % 40 < 25 { tone(n) } else { 0.0 }
    }

    /// Wi-Fi holds back what is sent during a stall and delivers it at once
    /// when the stall ends.
    fn stall(seq: u32, at: f64, length: f64) -> f64 {
        let sent = seq as f64 * FRAME_SECONDS;
        if (at..at + length).contains(&sent) {
            at + length - sent
        } else {
            0.0
        }
    }

    /// Streams `signal(sample)` as stereo packets into device callbacks of
    /// `quantum` frames, and returns the receiver with the left channel it
    /// rendered. `delay(seq)` is extra network delay; `None` drops the packet.
    fn run(
        seconds: f64,
        quantum: usize,
        ppm: f64,
        signal: impl Fn(usize) -> f32,
        delay: impl Fn(u32) -> Option<f64>,
    ) -> (Receiver, Vec<f32>) {
        let config = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        let mut encoder = Encoder::try_new(config).unwrap();
        let mut receiver = Receiver::try_new(config).unwrap();
        receiver.set_render_quantum(quantum);
        let period = FRAME_SECONDS / (1.0 + ppm / 1e6);
        let mut arrivals: Vec<(f64, u32)> = (0..(seconds / period) as u32)
            .filter_map(|seq| Some((seq as f64 * period + 0.002 + delay(seq)?, seq)))
            .collect();
        arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut packet = [0; MAX_DATAGRAM];
        let mut out = [0.0; CHUNK * 2];
        let mut heard = Vec::new();
        let (mut next, mut queued) = (0, 0);
        let callback = quantum as f64 / RATE;
        for step in 0..(seconds / callback) as usize {
            let now = step as f64 * callback;
            while let Some(&(arrival, seq)) = arrivals.get(next).filter(|a| a.0 <= now) {
                let pcm: [f32; FRAME * 2] =
                    std::array::from_fn(|i| signal(seq as usize * FRAME + i / 2));
                let size = encoder.encode(&pcm, &mut packet, MAX_DATAGRAM).unwrap();
                Header {
                    config,
                    sequence: seq,
                    timestamp: seq as u64 * FRAME as u64,
                }
                .write(&mut packet)
                .unwrap();
                receiver.push(&packet[..size], arrival).unwrap();
                next += 1;
            }
            while queued < quantum {
                receiver.render(now, &mut out).unwrap();
                assert!(out.iter().all(|s| s.is_finite()));
                heard.extend(out.as_chunks::<2>().0.iter().map(|frame| frame[0]));
                queued += CHUNK;
            }
            queued -= quantum;
        }
        (receiver, heard)
    }

    #[test]
    fn clean_network_settles_near_the_device_quantum() {
        for quantum in [96, 192, 1024, 2048] {
            let (r, _) = run(15.0, quantum, 0.0, tone, |seq| {
                Some((seq as f64 * 0.37).sin().abs() * 0.001)
            });
            let floor = quantum as f64 / 48.0;
            assert_eq!(r.concealed_frames(), 0, "quantum={quantum}");
            assert!(
                r.buffer_ms() < floor * 1.5 + 8.0,
                "quantum={quantum}: {}",
                r.buffer_ms()
            );
        }
    }

    #[test]
    fn wifi_stalls_play_late_audio_without_a_reset() {
        for length in [0.100, 0.300] {
            let (r, _) = run(80.0, 256, 0.0, speech, |seq| Some(stall(seq, 5.0, length)));
            let held = (length / FRAME_SECONDS) as u64;
            assert_eq!(r.resets, 0, "stall={length}");
            assert_eq!(r.generation, 0, "stall={length}");
            assert!(
                r.concealed_frames() <= held,
                "stall={length}: PLC={}",
                r.concealed_frames()
            );
            assert!(
                r.buffer_ms() < 15.0,
                "stall={length}: buffer {}",
                r.buffer_ms()
            );
        }
    }

    #[test]
    fn a_network_that_stalls_again_keeps_the_delay_it_needs() {
        let (r, _) = run(40.0, 256, 0.0, tone, |seq| {
            Some(
                (0..7)
                    .map(|n| stall(seq, 5.0 + n as f64 * 5.0, 0.090))
                    .fold(0.0, f64::max),
            )
        });
        assert!(r.concealed_frames() <= 9, "PLC={}", r.concealed_frames());
        assert!(r.buffer_ms() > 80.0, "buffer {}", r.buffer_ms());
    }

    #[test]
    fn quiet_frames_drain_the_delay_left_by_a_stall() {
        let delay = |seq| Some(stall(seq, 5.0, 0.200));
        let (spoken, _) = run(25.0, 256, 0.0, speech, delay);
        let (steady, _) = run(25.0, 256, 0.0, tone, delay);
        assert!(
            spoken.buffer_ms() < 15.0,
            "speech buffer {}",
            spoken.buffer_ms()
        );
        assert!(
            steady.buffer_ms() > spoken.buffer_ms() + 50.0,
            "tone buffer {}",
            steady.buffer_ms()
        );
    }

    #[test]
    fn draining_through_a_quiet_passage_does_not_click() {
        let signal = |n: usize| {
            let amplitude = if n % 480_000 < 24_000 { 0.5 } else { 0.005 };
            (n as f32 * std::f32::consts::TAU * 317.0 / RATE as f32).sin() * amplitude
        };
        let (r, heard) = run(80.0, 256, 0.0, signal, |seq| Some(stall(seq, 5.0, 0.200)));
        assert!(r.buffer_ms() < 15.0, "buffer {}", r.buffer_ms());
        let largest_step = heard
            .windows(961)
            .filter(|window| window.iter().all(|x| x.abs() < 0.01))
            .map(|window| (window[481] - window[480]).abs())
            .fold(0.0, f32::max);
        assert!(largest_step < 0.002, "step {largest_step}");
    }

    #[test]
    fn drift_loss_and_reordering_stay_bounded() {
        for ppm in [-500.0, 500.0] {
            let (r, _) = run(120.0, 480, ppm, tone, |seq| match seq {
                _ if seq % 503 < 3 => None,
                _ if seq.is_multiple_of(97) => Some(0.014),
                _ => Some((seq as f64 * 0.17).sin().abs() * 0.001),
            });
            assert_eq!(r.resets, 0, "ppm={ppm}");
            assert!(
                r.concealed_frames() < 1200,
                "ppm={ppm}: {}",
                r.concealed_frames()
            );
            assert!(r.buffer_ms() < 40.0, "ppm={ppm}: {}", r.buffer_ms());
            assert!((1.0 / r.rate - 1.0 / (1.0 + ppm / 1e6)).abs() < 0.0002);
        }
    }

    #[test]
    fn audio_after_a_source_pause_is_played() {
        for pause in [0.030, 0.050, 0.070] {
            let (r, _) = run(20.0, 192, 0.0, tone, |seq| {
                Some(if seq >= 200 { pause } else { 0.0 })
            });
            assert_eq!(r.resets, 0, "pause={pause}");
            assert!(
                r.concealed_frames() <= 10,
                "pause={pause}: PLC={}",
                r.concealed_frames()
            );
            assert!(r.buffer_ms() < 15.0, "pause={pause}: {}", r.buffer_ms());
        }
    }

    #[test]
    fn starvation_is_silence_not_endless_plc() {
        let config = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        let mut packet = [0; MAX_DATAGRAM];
        let size = Encoder::try_new(config)
            .unwrap()
            .encode(&[0.2; FRAME * 2], &mut packet, MAX_DATAGRAM)
            .unwrap();
        let mut receiver = Receiver::try_new(config).unwrap();
        let mut out = [1.0; CHUNK * 2];
        receiver.push(&packet[..size], 0.0).unwrap();
        for step in 0..100 {
            receiver
                .render(step as f64 * CHUNK as f64 / RATE, &mut out)
                .unwrap();
        }
        assert!(out.iter().all(|v| *v == 0.0));
        assert_eq!(receiver.generation, 0);
    }
}
