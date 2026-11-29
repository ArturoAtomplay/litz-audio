//! Muting the output listening captures, and undoing it once listening no
//! longer wants it.
use litz_core::protocol::OutputState;

/// Listening asks to mute `output`. While the hold lasts, capture ignores
/// the output's volume and mute where the backend can, so the phone keeps
/// hearing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    pub output: String,
}

/// Litz's mute of one output. Litz unmutes only what it muted itself, and
/// stops managing the mute once the person unmutes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Muting {
    #[default]
    Released,
    /// Litz asked for the mute and waits to see it applied.
    Requested,
    Held,
    /// The person had muted it already, so it stays muted after listening.
    Theirs,
    /// The person unmuted it while listening: Litz leaves it alone.
    Overridden,
}

impl Muting {
    /// Records the output's current `muted`; returns the mute the backend
    /// must set, if any.
    pub fn update(&mut self, muted: bool) -> Option<bool> {
        match (*self, muted) {
            (Self::Released, true) => *self = Self::Theirs,
            (Self::Released, false) => {
                *self = Self::Requested;
                return Some(true);
            }
            (Self::Requested, true) => *self = Self::Held,
            (Self::Held | Self::Theirs, false) => *self = Self::Overridden,
            _ => (),
        }
        None
    }

    /// Lets go of the output; returns the mute to restore, if Litz's is
    /// still in place.
    pub fn release(&mut self) -> Option<bool> {
        let restore = match self {
            Self::Requested | Self::Held => Some(false),
            Self::Released | Self::Theirs | Self::Overridden => None,
        };
        *self = Self::Released;
        restore
    }
}

/// The listened output's mute as the backend last saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputMute {
    pub muted: bool,
    pub muting: Muting,
}

impl OutputMute {
    pub fn state(self) -> OutputState {
        OutputState {
            muted: self.muted,
            held: self.muting == Muting::Held,
        }
    }
}

pub fn warn_failed(result: Result<(), Box<dyn std::error::Error>>) {
    if let Err(error) = result {
        crate::log::warning!("could not change the listened output: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn litz_unmutes_only_the_mute_it_set() {
        let mut muting = Muting::default();
        assert_eq!(muting.update(false), Some(true));
        assert_eq!(muting.update(false), None, "an event from before the mute");
        assert_eq!(muting, Muting::Requested);
        assert_eq!(muting.update(true), None);
        assert_eq!(muting, Muting::Held);
        assert_eq!(muting.release(), Some(false));
        assert_eq!(muting, Muting::Released);
    }

    #[test]
    fn an_output_muted_before_listening_stays_muted() {
        let mut muting = Muting::default();
        assert_eq!(muting.update(true), None);
        assert_eq!(muting, Muting::Theirs);
        assert_eq!(muting.release(), None);
    }

    #[test]
    fn the_person_unmuting_ends_litzs_mute_for_good() {
        for already in [false, true] {
            let mut muting = Muting::default();
            muting.update(already);
            muting.update(true);
            assert_eq!(muting.update(false), None, "never mutes again by itself");
            assert_eq!(muting, Muting::Overridden);
            assert_eq!(muting.update(true), None);
            assert_eq!(muting, Muting::Overridden, "the person muted it, not Litz");
            assert_eq!(muting.release(), None);
        }
    }

    #[test]
    fn letting_go_before_the_mute_shows_still_restores_it() {
        let mut muting = Muting::default();
        muting.update(false);
        assert_eq!(muting.release(), Some(false));
    }
}
