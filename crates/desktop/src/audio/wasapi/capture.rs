use litz_core::protocol::{Endpoint, MAX_ENDPOINTS, Route};
use std::time::Instant;
use wasapi::{
    AudioClient, Device, DeviceEnumerator, DeviceState, Direction, Handle, SampleType, StreamMode,
    WaveFormat,
};
use windows::Win32::Media::Audio::{AUDCLNT_BUFFERFLAGS_SILENT, IAudioCaptureClient};

use crate::audio::{CAPACITY, Captured};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Matches the adapter Litz's driver installs, not an endpoint name people can
/// rename in Sound settings. Its only output feeds Litz Microphone, so it is
/// never a listening source.
pub fn is_litz(device: &Device) -> bool {
    device
        .get_interface_friendlyname()
        .is_ok_and(|name| name == "Litz Audio")
}
pub fn outputs() -> Result<Vec<Endpoint>> {
    let devices = DeviceEnumerator::new()?.get_device_collection(Direction::Render)?;
    Ok((0..devices.get_nbr_devices()?)
        .filter_map(|i| devices.get_device_at_index(i).ok())
        .filter(|device| !is_litz(device))
        .filter_map(|device| {
            Endpoint::new(
                device.get_id().ok()?,
                device.get_friendlyname().unwrap_or_default(),
            )
        })
        .take(MAX_ENDPOINTS)
        .collect())
}
pub fn select(route: &Route) -> Result<Device> {
    let enumerator = DeviceEnumerator::new()?;
    let device = match route {
        // Activating an endpoint that is not attached can leave it invalid
        // after it comes back.
        Route::Mirror { name: Some(id) } => match enumerator.get_device(id)? {
            device if device.get_state()? == DeviceState::Active => device,
            _ => return Err("the chosen output is not connected".into()),
        },
        Route::Mirror { name: None } => enumerator.get_default_device(Direction::Render)?,
    };
    if device.get_direction() != Direction::Render {
        return Err("the chosen device is not an output".into());
    }
    if is_litz(&device) {
        return Err("Microphone loopback is not a listening source".into());
    }
    Ok(device)
}

pub struct Capture {
    pub client: AudioClient,
    capture: IAudioCaptureClient,
    pub event: Handle,
    pub id: String,
    pub active: bool,
    bytes: [u8; CAPACITY * 8],
}
impl Capture {
    pub fn open(route: &Route) -> Result<Self> {
        let device = select(route)?;
        let id = device.get_id()?;
        let mut client = device.get_iaudioclient()?;
        let rate = litz_core::pcm::RATE as usize;
        let format = WaveFormat::new(32, 32, SampleType::Float, rate, 2, None);
        client.initialize_client(
            &format,
            Direction::Capture,
            StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 200000,
            },
            None,
        )?;
        let event = client.set_get_eventhandle()?;
        // SAFETY: WASAPI initialized for capture; COM keeps this service alive.
        let capture = unsafe {
            client
                .as_iaudioclient()
                .GetService::<IAudioCaptureClient>()?
        };
        Ok(Self {
            client,
            capture,
            event,
            id,
            active: false,
            bytes: [0; CAPACITY * 8],
        })
    }
    pub fn set_active(&mut self, active: bool) -> Result<()> {
        if active != self.active {
            if active {
                self.client.start_stream()?;
            } else {
                self.client.stop_stream()?;
                self.client.reset_stream()?;
            }
            self.active = active;
        }
        Ok(())
    }
    pub fn drain(&mut self, output: &mut rtrb::Producer<Captured>) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        for _ in 0..8 {
            // SAFETY: capture COM object belongs to this audio thread.
            let available = unsafe { self.capture.GetNextPacketSize()? } as usize;
            if available == 0 {
                break;
            }
            if available > CAPACITY {
                return Err("WASAPI capture backlog".into());
            }
            let mut pointer = std::ptr::null_mut();
            let (mut frames, mut flags) = (0u32, 0u32);
            // Do not use wasapi 0.26's slice helper here: a SILENT buffer is
            // allowed to have a null data pointer. Copy only non-silent PCM.
            // SAFETY: the out pointers are valid locals; the returned buffer
            // stays ours until ReleaseBuffer below.
            unsafe {
                self.capture
                    .GetBuffer(&mut pointer, &mut frames, &mut flags, None, None)
            }?;
            let copied = if frames as usize > CAPACITY {
                Err("Oversized WASAPI packet")
            } else {
                let bytes = &mut self.bytes[..frames as usize * 8];
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    bytes.fill(0);
                    Ok(())
                } else if pointer.is_null() {
                    Err("Missing WASAPI PCM")
                } else {
                    // SAFETY: GetBuffer returned `frames` stereo float frames,
                    // 8 bytes each, at `pointer`, not yet released.
                    bytes.copy_from_slice(unsafe {
                        std::slice::from_raw_parts(pointer, bytes.len())
                    });
                    Ok(())
                }
            };
            // SAFETY: releases exactly the frames GetBuffer handed out.
            unsafe { self.capture.ReleaseBuffer(frames) }?;
            copied?;
            let at = Instant::now();
            for frame in crate::audio::stereo(&self.bytes[..frames as usize * 8]) {
                if output.push(Captured::new(frame, at)).is_err() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}
