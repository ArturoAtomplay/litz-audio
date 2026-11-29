//! The mute of the endpoint listening captures. Loopback records the mix
//! before the endpoint's volume and mute, so muting it keeps listening.
use super::DeviceWork;
use super::capture::Result;
use crate::audio::hold::{Hold, Muting, OutputMute, warn_failed};
use std::sync::mpsc;
use windows::Win32::Media::Audio::AUDIO_VOLUME_NOTIFICATION_DATA;
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::core::implement;

#[implement(IAudioEndpointVolumeCallback)]
struct Changed(mpsc::Sender<DeviceWork>);

impl IAudioEndpointVolumeCallback_Impl for Changed_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        let _ = self.0.send(DeviceWork::Volume);
        Ok(())
    }
}

/// An endpoint's volume control, reporting each change to the device thread.
pub struct Volume {
    pub id: String,
    endpoint: IAudioEndpointVolume,
    callback: IAudioEndpointVolumeCallback,
}

impl Volume {
    pub fn open(id: &str, notify: mpsc::Sender<DeviceWork>) -> Result<Self> {
        let device = wasapi::DeviceEnumerator::new()?.get_device(id)?;
        // SAFETY: the IMMDevice is live and belongs to this thread's apartment.
        let endpoint: IAudioEndpointVolume =
            unsafe { device.as_immdevice().Activate(CLSCTX_ALL, None)? };
        let callback: IAudioEndpointVolumeCallback = Changed(notify).into();
        // SAFETY: the callback stays registered only while this Volume holds it.
        unsafe { endpoint.RegisterControlChangeNotify(&callback)? };
        Ok(Self {
            id: id.to_owned(),
            endpoint,
            callback,
        })
    }

    pub fn muted(&self) -> Result<bool> {
        // SAFETY: the endpoint volume interface is live.
        Ok(unsafe { self.endpoint.GetMute()? }.as_bool())
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        // SAFETY: the endpoint volume interface is live; no event context.
        unsafe { self.endpoint.SetMute(muted, std::ptr::null())? };
        Ok(())
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        // SAFETY: the callback was registered on this endpoint in `open`.
        let _ = unsafe { self.endpoint.UnregisterControlChangeNotify(&self.callback) };
    }
}

/// The captured endpoint's mute, and what listening changed on it.
pub struct Listened {
    notify: mpsc::Sender<DeviceWork>,
    state: tokio::sync::watch::Sender<Option<OutputMute>>,
    watched: Option<Volume>,
    held: Option<(Muting, Volume)>,
}

impl Listened {
    pub fn new(
        notify: mpsc::Sender<DeviceWork>,
        state: tokio::sync::watch::Sender<Option<OutputMute>>,
    ) -> Self {
        Self {
            notify,
            state,
            watched: None,
            held: None,
        }
    }

    fn open(&self, id: &str) -> Option<Volume> {
        Volume::open(id, self.notify.clone())
            .inspect_err(|error| crate::log::warning!("cannot watch the output: {error}"))
            .ok()
    }

    /// Follows the endpoint the capture is on.
    pub fn watch(&mut self, id: Option<&str>) {
        if self.watched.as_ref().map(|volume| volume.id.as_str()) != id {
            self.watched = id.and_then(|id| self.open(id));
        }
        self.refresh();
    }

    pub fn hold(&mut self, hold: Option<Hold>) {
        match (self.held.take(), hold) {
            (Some(held), Some(hold)) if held.1.id == hold.output => self.held = Some(held),
            (previous, hold) => {
                if let Some((mut muting, volume)) = previous
                    && let Some(mute) = muting.release()
                {
                    warn_failed(volume.set_mute(mute));
                }
                self.held =
                    hold.and_then(|hold| Some((Muting::default(), self.open(&hold.output)?)));
            }
        }
        self.refresh();
    }

    /// Applies the hold to the endpoint's current mute and reports the
    /// watched endpoint's mute.
    pub fn refresh(&mut self) {
        if let Some((muting, volume)) = &mut self.held
            && let Ok(muted) = volume.muted()
            && let Some(mute) = muting.update(muted)
        {
            warn_failed(volume.set_mute(mute));
        }
        let state = self.watched.as_ref().and_then(|watched| {
            Some(OutputMute {
                muted: watched.muted().ok()?,
                muting: match &self.held {
                    Some((muting, held)) if held.id == watched.id => *muting,
                    _ => Muting::Released,
                },
            })
        });
        self.state.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
    }
}

/// Unmutes `id` if it is still muted: an earlier litzd held it muted and
/// ended before it could undo that.
pub fn restore_mute(id: &str) -> Result<()> {
    let (notify, _) = mpsc::channel();
    let volume = Volume::open(id, notify)?;
    if volume.muted()? {
        volume.set_mute(false)?;
        crate::log::info!("unmuted the output an earlier litzd left muted");
    }
    Ok(())
}
