use litz_core::protocol::Stream;
use litz_core::transport::Result;

/// Which way listening carries audio, if any. One type, so the phone never
/// asks for both directions at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum Listen {
    #[default]
    Off,
    /// The phone plays the computer's output.
    Computer,
    /// The computer plays the phone's own playback.
    Phone,
}

impl Listen {
    /// The session stream that carries it.
    pub(super) fn stream(self) -> Option<Stream> {
        match self {
            Self::Off => None,
            Self::Computer => Some(Stream::Playback),
            Self::Phone => Some(Stream::Phone),
        }
    }
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Settings {
    #[uniffi(default)]
    pub mic: bool,
    pub listen: Listen,
    #[uniffi(default)]
    pub muted: bool,
    /// Mutes the computer while the phone listens to it; Litz unmutes it
    /// when listening ends.
    #[uniffi(default)]
    pub mute_computer: bool,
    /// Keeps the phone silent while the computer plays its sound. The app's
    /// capture applies it; the engine only carries it.
    #[uniffi(default)]
    pub mute_phone: bool,
    #[uniffi(default = 1.0)]
    pub playback_gain: f32,
    #[uniffi(default)]
    pub input: i32,
    #[uniffi(default)]
    pub source: i32,
    #[uniffi(default)]
    pub output: i32,
    #[uniffi(default = true)]
    pub reconnect: bool,
    #[uniffi(default)]
    pub takeover: Option<u64>,
    #[uniffi(default)]
    pub raw_supported: bool,
    #[uniffi(default)]
    pub headset_ids: Vec<i32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mic: false,
            listen: Listen::Off,
            muted: false,
            mute_computer: false,
            mute_phone: false,
            playback_gain: 1.0,
            input: 0,
            source: 0,
            output: 0,
            reconnect: true,
            takeover: None,
            raw_supported: false,
            headset_ids: Vec::new(),
        }
    }
}
/// Whether `source` is a recording mode the engine accepts; 0 lets it choose.
/// Modes keep the numbers of Android's `MediaRecorder.AudioSource`.
#[uniffi::export]
pub fn is_capture_source(source: i32) -> bool {
    [0, 1, 5, 6, 7, 9, 10].contains(&source)
}

/// Whether applying `next` opens, closes or restarts the phone's audio.
/// Muting keeps the open audio and only stops or starts the mic stream.
#[uniffi::export]
pub fn changes_audio_path(current: Settings, next: Settings) -> bool {
    current.mic != next.mic
        || current.listen != next.listen
        || current.source != next.source
        || current.input != next.input
        || current.output != next.output
}

impl Settings {
    pub(super) fn validate(&self) -> Result<()> {
        if !self.playback_gain.is_finite()
            || !(0.0..=2.0).contains(&self.playback_gain)
            || !is_capture_source(self.source)
            || self.headset_ids.len() > 64
            || self.input < 0
            || self.output < 0
        {
            return Err("invalid gain/device".into());
        }
        Ok(())
    }

    /// The phone's speaker or headset plays the computer.
    pub(super) fn plays(&self) -> bool {
        self.listen == Listen::Computer
    }
}

pub(super) fn capture_source(settings: &Settings) -> i32 {
    if settings.source == 0 {
        if settings.raw_supported { 9 } else { 6 }
    } else {
        settings.source
    }
}

pub(super) fn capture_sources(settings: &Settings) -> Vec<i32> {
    let source = capture_source(settings);
    let mut sources = vec![source];
    if settings.source == 0 {
        if source == 9 {
            sources.push(6);
        }
        sources.push(1);
    }
    sources.dedup();
    sources
}

pub(super) fn stream_restarts(
    old: &Settings,
    desired: &Settings,
    missing_codec: [bool; 2],
) -> [bool; 2] {
    let source_changed = old.mic && capture_source(old) != capture_source(desired);
    [
        desired.mic
            && !desired.muted
            && (old.mic != desired.mic
                || old.muted != desired.muted
                || old.input != desired.input
                || source_changed
                || missing_codec[0]),
        desired.listen != Listen::Off
            && (old.listen != desired.listen
                || (desired.plays() && old.output != desired.output)
                || missing_codec[1]),
    ]
}

pub(super) fn can_reuse_audio(
    old: &Settings,
    desired: &Settings,
    encoder_present: bool,
    listening_present: bool,
) -> bool {
    old.mic == desired.mic
        && old.listen == desired.listen
        && (!old.mic || capture_source(old) == capture_source(desired))
        && old.input == desired.input
        && old.output == desired.output
        && (!desired.mic || desired.muted || encoder_present || old.muted)
        && (desired.listen == Listen::Off || listening_present)
}

#[cfg(test)]
mod tests {
    use super::super::media::sanitize;
    use super::*;

    #[test]
    fn unmute_reuses_duplex_audio_without_a_microphone_encoder() {
        let muted = Settings {
            mic: true,
            muted: true,
            listen: Listen::Computer,
            ..Settings::default()
        };
        let unmuted = Settings {
            mic: true,
            muted: false,
            ..muted.clone()
        };
        assert!(can_reuse_audio(&muted, &unmuted, false, true));
        assert!(can_reuse_audio(&unmuted, &muted, true, true));
        assert!(!can_reuse_audio(&unmuted, &unmuted, false, true));
        assert!(!can_reuse_audio(&muted, &unmuted, false, false));
    }

    #[test]
    fn changing_one_direction_keeps_the_other_wire_stream() {
        let listening = Settings {
            listen: Listen::Computer,
            raw_supported: true,
            ..Settings::default()
        };
        let duplex = Settings {
            mic: true,
            ..listening.clone()
        };
        let microphone = Settings {
            mic: true,
            ..Settings::default()
        };
        let with = |base: &Settings, change: fn(&mut Settings)| {
            let mut next = base.clone();
            change(&mut next);
            next
        };
        let check = |old: &Settings, new: &Settings, missing: [bool; 2], restarts: [bool; 2]| {
            assert_eq!(
                stream_restarts(old, new, missing),
                restarts,
                "{old:?} -> {new:?}"
            );
        };
        let none = [false; 2];
        check(&listening, &duplex, none, [true, false]);
        check(&duplex, &listening, none, [false, false]);
        check(
            &duplex,
            &with(&duplex, |s| s.output = 12),
            none,
            [false, true],
        );
        check(
            &duplex,
            &with(&duplex, |s| s.source = 5),
            none,
            [true, false],
        );
        check(
            &microphone,
            &with(&microphone, |s| s.source = 5),
            none,
            [true, false],
        );
        check(&duplex, &duplex, [true, true], [true, true]);
        check(&microphone, &microphone, [true, false], [true, false]);
    }

    #[test]
    fn a_chosen_capture_source_wins_over_the_raw_default() {
        let selected = Settings {
            source: 5,
            ..Settings::default()
        };
        assert_eq!(capture_source(&selected), 5);
        let listening = Settings {
            listen: Listen::Computer,
            ..selected.clone()
        };
        assert_eq!(capture_source(&listening), 5);
        let raw = Settings {
            source: 0,
            raw_supported: true,
            ..selected
        };
        assert_eq!(capture_source(&raw), 9);
    }

    #[test]
    fn every_stream_the_engine_restarts_counts_as_an_audio_path_change() {
        let base = Settings {
            mic: true,
            listen: Listen::Computer,
            ..Settings::default()
        };
        let changes = [
            Settings {
                mic: false,
                ..base.clone()
            },
            Settings {
                listen: Listen::Off,
                ..base.clone()
            },
            Settings {
                source: 7,
                ..base.clone()
            },
            Settings {
                input: 3,
                ..base.clone()
            },
            Settings {
                output: 4,
                ..base.clone()
            },
        ];
        for next in changes {
            assert!(changes_audio_path(base.clone(), next.clone()));
            assert!(changes_audio_path(next, base.clone()));
        }
        let louder = Settings {
            playback_gain: 0.5,
            reconnect: false,
            ..base.clone()
        };
        assert!(!changes_audio_path(base.clone(), louder.clone()));
        let muted = Settings {
            mic: true,
            muted: true,
            ..base.clone()
        };
        assert!(!changes_audio_path(base.clone(), muted.clone()));
        assert!(!changes_audio_path(muted, base.clone()));
        assert!(can_reuse_audio(&base, &louder, true, true));
        assert_eq!(
            stream_restarts(&base, &louder, [false, false]),
            [false, false]
        );
        assert!(is_capture_source(0) && is_capture_source(10) && !is_capture_source(2));
    }

    #[test]
    fn capture_sources_returns_expected_sources() {
        assert_eq!(
            capture_sources(&Settings {
                listen: Listen::Computer,
                ..Default::default()
            }),
            vec![6, 1]
        );
        assert_eq!(
            capture_sources(&Settings {
                listen: Listen::Computer,
                raw_supported: true,
                ..Default::default()
            }),
            vec![9, 6, 1]
        );
        assert_eq!(
            capture_sources(&Settings {
                listen: Listen::Computer,
                source: 7,
                ..Default::default()
            }),
            vec![7]
        );
    }

    #[test]
    fn defaults_are_stopped_raw_and_gains_are_bounded() {
        let s = Settings::default();
        assert!(!s.mic && s.listen == Listen::Off && s.reconnect);
        assert_eq!(sanitize(0.25), 0.25);
        assert_eq!(sanitize(f32::NAN), 0.0);
        assert_eq!(sanitize(1.5), 1.0);
        assert!(
            Settings {
                playback_gain: f32::INFINITY,
                ..s
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn every_recording_mode_has_explicit_capture_policy() {
        for source in [0, 1, 5, 6, 7, 9, 10] {
            for listen in [Listen::Off, Listen::Computer, Listen::Phone] {
                for raw_supported in [false, true] {
                    let settings = Settings {
                        mic: true,
                        source,
                        listen,
                        raw_supported,
                        ..Settings::default()
                    };
                    settings.validate().unwrap();
                    let sources = capture_sources(&settings);
                    if source != 0 {
                        assert_eq!(sources, vec![source]);
                    } else {
                        assert_eq!(sources[0], if raw_supported { 9 } else { 6 });
                        assert_eq!(*sources.last().unwrap(), 1);
                    }
                }
            }
        }
    }
}
