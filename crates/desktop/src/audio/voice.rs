#[cfg(test)]
mod audit;
#[cfg(all(feature = "fastenhancer", not(debug_assertions)))]
compile_error!("FastEnhancer is experimental and is not enabled in release builds");
#[cfg(feature = "fastenhancer")]
mod fastenhancer;
mod filter;
mod gate;
mod level;
mod limiter;
mod noise_floor;
mod pipeline;
mod suppression;
mod worker;

pub use level::Level;
pub use suppression::{available_fastenhancer, deep_filter_model};
pub use worker::Worker;

const _: () = assert!(
    litz_core::pcm::RATE == 48_000,
    "the time constants and filters of the voice effects are designed at 48 kHz"
);
