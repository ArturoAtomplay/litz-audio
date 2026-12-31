#[cfg(test)]
mod audit;
mod fastenhancer;
mod filter;
mod gate;
mod level;
mod limiter;
mod noise_floor;
mod pipeline;
mod suppression;
mod worker;

pub use fastenhancer::available as available_fastenhancer;
pub use level::Level;
pub use suppression::deep_filter_model;
pub use worker::Worker;

const _: () = assert!(
    litz_core::pcm::RATE == 48_000,
    "the time constants and filters of the voice effects are designed at 48 kHz"
);
