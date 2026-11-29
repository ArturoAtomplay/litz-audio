pub mod hold;
#[cfg(target_os = "linux")]
mod mic;
#[cfg(target_os = "linux")]
pub mod pipewire;
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(all(feature = "test-tone", target_os = "linux"))]
mod tone;
pub mod voice;
#[cfg(windows)]
pub mod wasapi;
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub enum CommandSender {
    PipeWire(::pipewire::channel::Sender<crate::server::CaptureCommand>),
    Pulse(pulse::CommandSender),
}
#[cfg(target_os = "linux")]
impl CommandSender {
    pub fn send(
        &self,
        command: crate::server::CaptureCommand,
    ) -> Result<(), crate::server::CaptureCommand> {
        match self {
            Self::PipeWire(sender) => sender.send(command),
            Self::Pulse(sender) => sender.send(command),
        }
    }
}
#[cfg(windows)]
pub type CommandSender = wasapi::CommandSender;

pub fn run(
    tone: bool,
    route: Option<litz_core::protocol::Route>,
) -> Result<(), Box<dyn std::error::Error>> {
    let claim = crate::server::claim()?;
    #[cfg(target_os = "linux")]
    {
        if !tone && pulse::serves_audio() {
            crate::log::info!("using PulseAudio");
            return pulse::run(&claim, route.as_ref());
        }
        crate::log::info!("using PipeWire");
        pipewire::run(&claim, tone, route.as_ref())
    }
    #[cfg(windows)]
    wasapi::run(&claim, tone, route)
}

#[cfg(target_os = "linux")]
pub const PLATFORM: &str = "Linux";
#[cfg(windows)]
pub const PLATFORM: &str = "Windows";

/// Frames a capture route may hold for the network loop.
pub const CAPACITY: usize = 2048;

/// One stereo frame of computer audio and when its buffer arrived.
#[derive(Clone, Copy)]
pub struct Captured {
    pub samples: [f32; 2],
    pub at: std::time::Instant,
}

impl Captured {
    /// A non-finite sample would poison the encoder, so it becomes silence.
    pub fn new(samples: [f32; 2], at: std::time::Instant) -> Self {
        Self {
            samples: samples.map(|sample| if sample.is_finite() { sample } else { 0.0 }),
            at,
        }
    }
}

/// The frames of interleaved 32-bit little-endian float stereo, the one
/// format every capture asks for.
pub fn stereo(bytes: &[u8]) -> impl Iterator<Item = [f32; 2]> + '_ {
    let (samples, _) = bytes.as_chunks::<4>();
    samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[left, right]| [f32::from_le_bytes(*left), f32::from_le_bytes(*right)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_finite_sample_is_captured_as_silence() {
        let at = std::time::Instant::now();
        assert_eq!(Captured::new([0.5, -0.25], at).samples, [0.5, -0.25]);
        assert_eq!(Captured::new([f32::NAN, 0.5], at).samples, [0.0, 0.5]);
        assert_eq!(
            Captured::new([f32::INFINITY, f32::NEG_INFINITY], at).samples,
            [0.0, 0.0]
        );
    }

    #[test]
    fn stereo_reads_little_endian_pairs_and_drops_a_partial_frame() {
        let bytes: Vec<u8> = [0.5f32, -1.0, 0.25]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        assert_eq!(stereo(&bytes).collect::<Vec<_>>(), [[0.5, -1.0]]);
    }
}
