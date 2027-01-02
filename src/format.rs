//! Sample-format types exposed on the public API.
//!
//! The callback always receives f32 interleaved samples at the device's
//! sample rate. Backends convert internally when the device wants
//! something else (e.g. S16LE on very old ALSA cards).

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SampleFormat {
    /// 32-bit IEEE 754 float, native endian, interleaved. The only
    /// format the public callback API currently speaks.
    F32,
}

/// Caller-supplied preferred format. Backends may return a different
/// actual format in [`StreamFormat`] if the device can't honor the
/// request exactly.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StreamRequest {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
    /// Requested buffer size in frames (one frame = `channels` samples).
    /// `None` lets the backend pick. Backends treat this as a hint, not
    /// a constraint.
    pub buffer_frames: Option<u32>,
    /// Keep the callback idle until [`play`](crate::Stream::play). Defaults
    /// to false. While paused, a backend may still send silence.
    pub start_paused: bool,
    /// Bind the stream to a specific enumerated device, identified by the
    /// opaque `id` returned in [`Device::id`] by the same backend's
    /// [`crate::Driver::output_devices`] call.
    ///
    /// `None` (the default) opens the system default endpoint — the same
    /// behaviour as [`crate::open_default`]. When `Some(id)`, the backend
    /// resolves `id` to the matching device and opens against it. Each
    /// backend interprets `id` in its native format:
    ///
    /// - **ALSA**: passed straight to `snd_pcm_open` as the PCM name
    ///   (e.g. `"plughw:CARD=PCH,DEV=0"` or `"default"`).
    /// - **PulseAudio**: checked against the server's sink list before
    ///   passing its name to `pa_simple_new`.
    /// - **WASAPI**: resolved through `IMMDeviceEnumerator::GetDevice`
    ///   against the LPWSTR endpoint id `output_devices()` returned.
    /// - **CoreAudio**: the decimal `AudioDeviceID` from `Device::id` is
    ///   resolved to its CFString UID via the HAL property
    ///   `kAudioDevicePropertyDeviceUID`, then handed to
    ///   `AudioQueueSetProperty(kAudioQueueProperty_CurrentDevice, &cfstr)`
    ///   before the queue starts. `latency()` follows the bound device.
    ///   Fabricated / cross-backend strings that don't parse as a decimal
    ///   id surface as [`crate::Error::UnsupportedFormat`].
    ///
    /// Passing an id that the backend can't resolve surfaces as a normal
    /// [`crate::Error::DeviceOpen`].
    pub device: Option<String>,
}

impl StreamRequest {
    /// Set [`StreamRequest::sample_rate`].
    #[must_use]
    pub fn with_sample_rate(mut self, v: u32) -> Self {
        self.sample_rate = v;
        self
    }

    /// Set [`StreamRequest::channels`].
    #[must_use]
    pub fn with_channels(mut self, v: u16) -> Self {
        self.channels = v;
        self
    }

    /// Set [`StreamRequest::format`].
    #[must_use]
    pub fn with_format(mut self, v: SampleFormat) -> Self {
        self.format = v;
        self
    }
}

impl StreamRequest {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
            format: SampleFormat::F32,
            buffer_frames: None,
            start_paused: false,
            device: None,
        }
    }

    /// Set whether to defer the first callback until [`play`](crate::Stream::play).
    /// This lets the producer queue data or set a gain before rendering starts.
    #[must_use]
    pub fn with_start_paused(mut self, paused: bool) -> Self {
        self.start_paused = paused;
        self
    }

    /// Bind this request to a specific enumerated device, identified by
    /// the opaque `id` from [`Device::id`]. See [`StreamRequest::device`]
    /// for per-backend semantics.
    pub fn with_device(mut self, id: impl Into<String>) -> Self {
        self.device = Some(id.into());
        self
    }

    /// Hint a period at the current requested sample rate, rounding up
    /// to a whole frame. Set the rate first. Changing it later leaves
    /// the computed frame count unchanged.
    ///
    /// Returns [`crate::Error::UnsupportedFormat`] for a zero sample rate,
    /// a zero duration or a period larger than `u32::MAX` frames.
    pub fn with_buffer_duration(self, duration: Duration) -> crate::Result<Self> {
        // Even Duration::MAX in nanoseconds times u32::MAX fits in u128.
        let frames = (duration.as_nanos() * u128::from(self.sample_rate)).div_ceil(1_000_000_000);
        if !(1..=u128::from(u32::MAX)).contains(&frames) {
            return Err(crate::Error::UnsupportedFormat {
                backend: "request",
                detail: format!(
                    "buffer duration {duration:?} at {} Hz must span 1..={} frames",
                    self.sample_rate,
                    u32::MAX
                ),
            });
        }
        Ok(self.with_buffer_frames(Some(frames as u32)))
    }

    /// Override the hinted buffer size (period in frames). `None` lets
    /// the backend pick its own ~20 ms default.
    pub fn with_buffer_frames(mut self, frames: Option<u32>) -> Self {
        self.buffer_frames = frames;
        self
    }
}

/// Actual stream parameters after the backend has reconciled the
/// request with what the device supports.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct StreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
}

impl StreamFormat {
    /// Elapsed time for a count of interleaved frames at the actual
    /// stream rate, rounded down to nanoseconds. Returns `None` for a
    /// zero rate. Pass the total [`CallbackInfo::frames_played`] to
    /// avoid accumulating rounding error across callbacks.
    pub fn duration_for_frames(&self, frames: u64) -> Option<Duration> {
        let rate = u64::from(self.sample_rate);
        let seconds = frames.checked_div(rate)?;
        let nanos = (frames % rate) * 1_000_000_000 / rate;
        Some(Duration::new(seconds, nanos as u32))
    }

    /// Build a [`StreamFormat`] from all of its fields.
    pub fn new(sample_rate: u32, channels: u16, format: SampleFormat) -> Self {
        Self {
            sample_rate,
            channels,
            format,
        }
    }
}

/// Information passed to the callback alongside the output buffer.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct CallbackInfo {
    /// Monotonic count of frames played on this stream. Useful as a
    /// cheap audio master clock.
    pub frames_played: u64,
}

impl CallbackInfo {
    /// Build a [`CallbackInfo`] from all of its fields.
    pub fn new(frames_played: u64) -> Self {
        Self { frames_played }
    }
}

/// A single output device discovered by a backend's enumeration.
///
/// Returned by [`crate::Driver::output_devices`] /
/// [`crate::output_devices`]. The `id` is the backend-native opaque
/// identifier (an ALSA PCM name like `"plughw:CARD=PCH,DEV=0"`, a WASAPI
/// endpoint id wstring rendered as UTF-8, a CoreAudio numeric
/// `AudioDeviceID` formatted as decimal) and is stable enough to log or
/// match against; `name` is the human-friendly label the OS shows in its
/// sound settings. Exactly one device in a non-empty list has
/// `is_default == true` — the one [`crate::default_driver`] / `open()`
/// would use.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Device {
    /// Backend-native opaque identifier. Format differs per backend; do
    /// not parse it — treat it as an opaque token for logging or
    /// equality comparison against another `Device` from the same
    /// backend.
    pub id: String,
    /// Human-readable name as shown in the OS sound settings (e.g.
    /// "MacBook Pro Speakers", "Realtek HD Audio Output", "USB
    /// Headset"). May be empty if the OS exposes no friendly label.
    pub name: String,
    /// `true` for the system's current default output endpoint — the
    /// device a plain `open_default()` plays through.
    pub is_default: bool,
}

impl Device {
    /// Build a [`Device`] from all of its fields.
    pub fn new(id: String, name: String, is_default: bool) -> Self {
        Self {
            id,
            name,
            is_default,
        }
    }
}
