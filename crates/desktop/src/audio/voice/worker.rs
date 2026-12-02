use super::level::Level;
use super::pipeline::Pipeline;
use crate::log::warning;
use litz_core::protocol::{FRAME, VoiceSettings};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(super) type Result<T> = std::result::Result<T, String>;

struct Job {
    settings: VoiceSettings,
    generation: u64,
    at: Instant,
    samples: [f32; FRAME],
    reply: tokio::sync::oneshot::Sender<Result<([f32; FRAME], Level)>>,
}

/// The pipeline on its own thread, and what it knows about the jobs so far.
struct Voice {
    pipeline: Pipeline,
    generation: u64,
    /// When replayed history warmed the pipeline; cleared by the first job.
    warmed_at: Option<Instant>,
}

impl Voice {
    fn warm(
        settings: VoiceSettings,
        history: VecDeque<[f32; FRAME]>,
        previous_level: Option<(f32, f32)>,
    ) -> Result<Self> {
        let warmed_at = (!history.is_empty()).then(Instant::now);
        let mut pipeline = Pipeline::try_new(settings)?;
        for mut frame in history {
            pipeline.process(&mut frame)?;
        }
        if let Some((gain_db, limiter)) = previous_level {
            pipeline.level.gain_db = gain_db;
            pipeline.level.limiter = limiter;
        }
        Ok(Self {
            pipeline,
            generation: 0,
            warmed_at,
        })
    }

    /// Processes the job's samples in place. History older than one frame
    /// period no longer continues the stream, so it is dropped but the level
    /// it reached is kept.
    fn answer(&mut self, job: &mut Job) -> Result<Level> {
        let obsolete_history = self
            .warmed_at
            .take()
            .is_some_and(|at| job.at.saturating_duration_since(at) > Duration::from_millis(20));
        if job.generation != self.generation {
            self.pipeline.reset(job.settings)?;
            self.generation = job.generation;
        } else if obsolete_history {
            let (gain_db, limiter) = (self.pipeline.level.gain_db, self.pipeline.level.limiter);
            self.pipeline.reset(job.settings)?;
            self.pipeline.level.gain_db = gain_db;
            self.pipeline.level.limiter = limiter;
        }
        if job.at.elapsed() > Duration::from_millis(20) {
            return Err("Voice processing deadline missed".into());
        }
        self.pipeline.configure(job.settings);
        self.pipeline.process(&mut job.samples)?;
        Ok(self.pipeline.level)
    }
}
pub struct Worker {
    settings: VoiceSettings,
    history: VecDeque<[f32; FRAME]>,
    tx: Option<mpsc::SyncSender<Job>>,
    thread: Option<thread::JoinHandle<()>>,
    generation: u64,
    disabled: bool,
    retry_at: Instant,
    retry_attempt: u32,
    restarting: Option<tokio::task::JoinHandle<Result<Worker>>>,
    level: Option<Level>,
    last_output: Option<f32>,
    transition: bool,
}
impl Worker {
    /// Call from spawn_blocking before acknowledging a new microphone epoch.
    pub fn try_new(settings: VoiceSettings) -> Result<Self> {
        Self::warm(settings, VecDeque::new(), None)
    }
    pub fn runtime(&self) -> litz_core::protocol::VoiceRuntime {
        use litz_core::protocol::VoiceRuntime;
        if !self.settings.enabled() {
            VoiceRuntime::Off
        } else if self.disabled && self.restarting.is_some() {
            VoiceRuntime::Recovering
        } else if self.disabled {
            VoiceRuntime::Bypassed
        } else {
            VoiceRuntime::Active
        }
    }
    pub fn transition_from(&mut self, previous: &Self) {
        self.last_output = previous.last_output;
        self.transition = true;
    }
    fn finish(&mut self, samples: &mut [f32; FRAME]) {
        if self.transition
            && let Some(previous) = self.last_output
        {
            for (i, sample) in samples[..240].iter_mut().enumerate() {
                let amount = (i + 1) as f32 / 240.0;
                *sample = previous * (1.0 - amount) + *sample * amount;
            }
        }
        self.last_output = Some(samples[FRAME - 1]);
        self.transition = false;
    }
    pub fn can_configure(&self, settings: VoiceSettings) -> bool {
        !self.disabled && settings.suppression == self.settings.suppression
    }
    pub fn configure(&mut self, settings: VoiceSettings) {
        if self.settings.enabled() != settings.enabled() {
            self.generation = self.generation.wrapping_add(1);
            self.level = None;
            self.transition = true;
        }
        self.settings = settings;
    }
    pub fn history(&self) -> VecDeque<[f32; FRAME]> {
        self.history.clone()
    }
    pub fn level(&self) -> Option<(f32, f32)> {
        self.level.map(|level| (level.gain_db, level.limiter))
    }
    pub fn warm(
        settings: VoiceSettings,
        history: VecDeque<[f32; FRAME]>,
        previous_level: Option<(f32, f32)>,
    ) -> Result<Self> {
        let retained_history = history.clone();
        let (tx, input) = mpsc::sync_channel::<Job>(1);
        let (ready, initialized) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("litz-voice".into())
            .spawn(move || {
                // Tract owns thread-local inference state. Build and use it on
                // this worker rather than asserting Send for upstream objects.
                let mut voice = match Voice::warm(settings, history, previous_level) {
                    Ok(voice) => voice,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let _ = ready.send(Ok(()));
                while let Ok(mut job) = input.recv() {
                    let result = voice.answer(&mut job).map(|level| (job.samples, level));
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|e| e.to_string())?;
        if let Err(error) = initialized.recv().map_err(|e| e.to_string())? {
            let _ = thread.join();
            return Err(error);
        }
        Ok(Self {
            settings,
            history: retained_history,
            tx: Some(tx),
            thread: Some(thread),
            generation: 0,
            disabled: false,
            retry_at: Instant::now(),
            retry_attempt: 0,
            restarting: None,
            last_output: None,
            transition: false,
            level: previous_level.map(|(gain_db, limiter)| {
                let mut level = Level::new(settings.auto_level);
                level.gain_db = gain_db;
                level.limiter = limiter;
                level
            }),
        })
    }
    pub fn reset(&mut self) -> Result<()> {
        self.history.clear();
        self.level = None;
        self.last_output = None;
        self.transition = false;
        if let Some(restarting) = self.restarting.take() {
            restarting.abort();
            self.back_off();
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or("Voice generation exhausted")?;
        Ok(())
    }
    pub async fn process(&mut self, samples: &mut [f32; FRAME]) -> Result<()> {
        if samples.iter().any(|x| !x.is_finite() || x.abs() > 16.0) {
            samples.fill(0.0);
            self.reset()?;
            return Ok(());
        }
        // With every effect off, keep the PCM on this task. A worker round trip
        // on each 10 ms block can stall the virtual microphone even though the
        // worker would return the samples unchanged.
        if !self.settings.enabled() {
            self.remember(samples);
            self.finish(samples);
            return Ok(());
        }
        if self.disabled {
            if let Some(task) = self.restarting.take_if(|task| task.is_finished()) {
                if let Ok(Ok(mut next)) = task.await {
                    next.transition_from(self);
                    next.history = self.history.clone();
                    *self = next;
                } else {
                    self.back_off();
                }
            }
            if self.restarting.is_none() && Instant::now() >= self.retry_at && self.alive() {
                self.disabled = false;
                self.generation = self.generation.wrapping_add(1);
            }
            if self.disabled {
                self.remember(samples);
                if self.restarting.is_none() && Instant::now() >= self.retry_at {
                    let settings = self.settings;
                    let history = self.history.clone();
                    let level = self.level();
                    self.restarting = Some(tokio::task::spawn_blocking(move || {
                        Worker::warm(settings, history, level)
                    }));
                }
                self.finish(samples);
                return Ok(());
            }
        }
        let dry = *samples;
        if let Err(error) = self.process_current(samples).await {
            warning!("voice processing bypassed ({error}); retrying automatically");
            *samples = dry;
            self.disabled = true;
            self.transition = true;
            self.back_off();
            if !self.alive() {
                self.tx.take();
                if let Some(thread) = self.thread.take() {
                    tokio::task::spawn_blocking(move || {
                        let _ = thread.join();
                    });
                }
            }
        } else if self.retry_attempt > 0 && self.retry_at.elapsed() > Duration::from_secs(30) {
            self.retry_attempt = 0;
        }
        self.finish(samples);
        Ok(())
    }
    fn alive(&self) -> bool {
        self.tx.is_some() && self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
    fn back_off(&mut self) {
        self.retry_at = Instant::now() + Duration::from_secs(2u64 << self.retry_attempt);
        self.retry_attempt = (self.retry_attempt + 1).min(4);
    }
    fn remember(&mut self, samples: &[f32; FRAME]) {
        if self.history.len() == 20 {
            self.history.pop_front();
        }
        self.history.push_back(*samples);
    }
    async fn process_current(&mut self, samples: &mut [f32; FRAME]) -> Result<()> {
        self.remember(samples);
        let (reply, response) = tokio::sync::oneshot::channel();
        self.tx
            .as_ref()
            .ok_or("Voice worker stopped")?
            .try_send(Job {
                settings: self.settings,
                generation: self.generation,
                at: Instant::now(),
                samples: *samples,
                reply,
            })
            .map_err(|_| "Voice worker overloaded or stopped")?;
        samples.fill(0.0);
        let (processed, level) = tokio::time::timeout(Duration::from_millis(20), response)
            .await
            .map_err(|_| "Voice processing deadline missed")?
            .map_err(|_| "Voice worker stopped")??;
        *samples = processed;
        self.level = Some(level);
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bypass_sanitizes_invalid_pcm_and_reset_forgets_gain() {
        let mut worker = Worker::try_new(VoiceSettings::default()).unwrap();
        let mut invalid = [f32::NAN; FRAME];
        worker.process(&mut invalid).await.unwrap();
        assert_eq!(invalid, [0.0; FRAME]);
        let mut level = Level::new(true);
        level.gain_db = 18.0;
        level.limiter = 0.5;
        worker.level = Some(level);
        worker.reset().unwrap();
        assert!(worker.level().is_none());
        assert!(worker.history().is_empty());
    }
    #[tokio::test]
    async fn obsolete_warmup_cannot_replay_previous_speech() {
        let settings = VoiceSettings {
            suppression: litz_core::protocol::Suppression::DeepFilterNet,
            ..Default::default()
        };
        let history = std::iter::repeat_n([0.1; FRAME], 20).collect();
        let Some(mut worker) = Worker::warm(settings, history, None).ok() else {
            return;
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut silent = [0.0; FRAME];
        worker.process(&mut silent).await.unwrap();
        assert!(silent.iter().all(|x| x.abs() < 1e-6));
    }
    #[test]
    fn effect_transition_is_bounded_and_finishes_within_one_frame() {
        let mut worker = Worker::try_new(VoiceSettings::default()).unwrap();
        worker.last_output = Some(0.5);
        worker.transition = true;
        let mut frame = [-0.5; FRAME];
        worker.finish(&mut frame);
        assert!((frame[0] - 0.5).abs() < 0.005);
        assert_eq!(frame[239], -0.5);
        assert_eq!(frame[FRAME - 1], -0.5);
        assert!(!worker.transition);
    }
    #[tokio::test]
    async fn live_eq_does_not_recreate_denoiser_or_reset_epoch() {
        let settings = VoiceSettings {
            suppression: litz_core::protocol::Suppression::Rnnoise,
            ..Default::default()
        };
        let mut worker = Worker::try_new(settings).unwrap();
        worker.process(&mut [0.1; FRAME]).await.unwrap();
        let thread = worker.thread.as_ref().unwrap().thread().id();
        let next = VoiceSettings {
            eq_db: [1, 0, 0],
            ..settings
        };
        assert!(worker.can_configure(next));
        worker.configure(next);
        worker.process(&mut [0.1; FRAME]).await.unwrap();
        assert_eq!(worker.thread.as_ref().unwrap().thread().id(), thread);
        assert_eq!(worker.generation, 0);
        assert_eq!(worker.history().len(), 2);
        worker.reset().unwrap();
        assert!(worker.history().is_empty());
    }
    #[tokio::test]
    async fn replacement_warms_from_history_without_gating_the_stream() {
        let mut old = Worker::try_new(VoiceSettings {
            auto_level: true,
            ..Default::default()
        })
        .unwrap();
        for _ in 0..25 {
            let mut voice = std::array::from_fn(|i| {
                let phase = i as f32 * std::f32::consts::TAU * 200.0 / 48000.0;
                0.028 * phase.sin()
            });
            old.process(&mut voice).await.unwrap();
        }
        assert_eq!(old.history().len(), 20);
        let previous_level = old.level().unwrap();
        assert!(previous_level.0 > 0.0);
        let settings = VoiceSettings {
            auto_level: true,
            ..Default::default()
        };
        let mut next = Worker::warm(settings, old.history(), old.level()).unwrap();
        assert_eq!(next.level().unwrap(), previous_level);
        tokio::task::spawn_blocking(move || drop(old));
        let mut frame = [0.1; FRAME];
        next.process(&mut frame).await.unwrap();
        assert!(frame.iter().all(|sample| sample.is_finite()));
        next.reset().unwrap();
        let mut silence = [0.0; FRAME];
        next.process(&mut silence).await.unwrap();
        assert_eq!(silence, [0.0; FRAME]);
    }
    #[tokio::test]
    async fn missed_deadline_resumes_the_loaded_effect_on_its_thread() {
        let mut worker = Worker::try_new(VoiceSettings {
            auto_level: true,
            ..Default::default()
        })
        .unwrap();
        let thread = worker.thread.as_ref().unwrap().thread().id();
        let (reply, response) = tokio::sync::oneshot::channel();
        drop(response);
        worker
            .tx
            .as_ref()
            .unwrap()
            .send(Job {
                settings: worker.settings,
                generation: worker.generation,
                at: Instant::now(),
                samples: [0.1; FRAME],
                reply,
            })
            .unwrap();
        worker.disabled = true;
        for _ in 0..100 {
            worker.retry_at = Instant::now();
            worker.process(&mut [0.1; FRAME]).await.unwrap();
            assert!(worker.restarting.is_none());
            if !worker.disabled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!worker.disabled);
        assert_eq!(worker.thread.as_ref().unwrap().thread().id(), thread);
    }
    #[tokio::test]
    async fn stream_resets_do_not_cut_the_retry_backoff_short() {
        let mut worker = Worker::try_new(VoiceSettings {
            auto_level: true,
            ..Default::default()
        })
        .unwrap();
        worker.disabled = true;
        worker.back_off();
        for _ in 0..10 {
            worker.reset().unwrap();
            let mut frame = [0.1; FRAME];
            worker.process(&mut frame).await.unwrap();
            assert!(worker.disabled);
            assert!(worker.restarting.is_none());
            assert_eq!(frame, [0.1; FRAME]);
        }
    }
    #[tokio::test]
    async fn overloaded_effect_recovers_without_settings_change() {
        let mut worker = Worker::try_new(VoiceSettings {
            auto_level: true,
            ..Default::default()
        })
        .unwrap();
        worker.tx.take();
        worker.process(&mut [0.1; FRAME]).await.unwrap();
        assert!(worker.disabled);
        worker.retry_at = Instant::now();
        for _ in 0..100 {
            let mut frame = [0.1; FRAME];
            worker.process(&mut frame).await.unwrap();
            if !worker.disabled {
                assert!(worker.tx.is_some());
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("effect did not recover");
    }
    #[tokio::test]
    async fn disabled_effects_preserve_pcm_without_waiting_for_worker() {
        let mut worker = Worker::try_new(VoiceSettings::default()).unwrap();
        worker.tx.take();
        for n in 0..25 {
            let mut frame = [n as f32 / 100.0; FRAME];
            worker.process(&mut frame).await.unwrap();
            assert_eq!(frame, [n as f32 / 100.0; FRAME]);
        }
        assert!(!worker.disabled);
        assert_eq!(worker.history().len(), 20);
    }
    #[tokio::test]
    async fn enabling_effects_after_bypass_resets_worker_state() {
        let settings = VoiceSettings {
            auto_level: true,
            ..Default::default()
        };
        let mut worker = Worker::try_new(settings).unwrap();
        worker.process(&mut [0.02; FRAME]).await.unwrap();
        assert!(worker.level().is_some());
        worker.configure(VoiceSettings::default());
        assert!(worker.level().is_none());
        let generation = worker.generation;
        worker.process(&mut [0.02; FRAME]).await.unwrap();
        worker.configure(settings);
        assert_eq!(worker.generation, generation + 1);
        worker.process(&mut [0.02; FRAME]).await.unwrap();
        assert!(worker.level().is_some());
    }
    #[tokio::test]
    async fn worker_reset_discards_filter_history() {
        let settings = VoiceSettings {
            eq_db: [12, 12, 12],
            ..Default::default()
        };
        let mut worker = Worker::try_new(settings).unwrap();
        worker.process(&mut [0.5; FRAME]).await.unwrap();
        worker.reset().unwrap();
        let mut silent = [0.0; FRAME];
        worker.process(&mut silent).await.unwrap();
        assert!(silent.iter().all(|v| *v == 0.0));
    }
    #[tokio::test]
    async fn unavailable_worker_bypasses_effect_without_stopping_audio() {
        let (tx, input) = mpsc::sync_channel(1);
        drop(input);
        let settings = VoiceSettings {
            auto_level: true,
            ..Default::default()
        };
        let mut worker = Worker {
            settings,
            history: VecDeque::new(),
            tx: Some(tx),
            thread: None,
            generation: 0,
            disabled: false,
            retry_at: Instant::now(),
            retry_attempt: 0,
            restarting: None,
            level: None,
            last_output: None,
            transition: false,
        };
        let mut frame = [0.5; FRAME];
        worker.process(&mut frame).await.unwrap();
        assert_eq!(frame, [0.5; FRAME]);
        assert!(worker.disabled);
        assert!(!worker.can_configure(settings));
    }
}
