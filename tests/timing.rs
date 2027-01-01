//! Conversion between callback frame counts and wall-clock durations.
use oxideav_sysaudio::{CallbackInfo, Device, Error, SampleFormat, StreamFormat, StreamRequest};
use std::time::Duration;

#[test]
fn period_hint_rounds_up_once_and_preserves_routing() {
    let device = Device::new("sink-1".into(), "Headphones".into(), false);
    let req = StreamRequest::new(48_000, 2)
        .with_device(device.id.clone())
        .with_channels(6)
        .with_format(SampleFormat::F32)
        .with_sample_rate(44_100)
        .with_buffer_duration(Duration::from_millis(5))
        .unwrap();
    assert_eq!(req.buffer_frames, Some(221));
    assert_eq!(req.device.as_ref(), Some(&device.id));
    assert_eq!(req.channels, 6);
    assert_eq!(req.format, SampleFormat::F32);
    let req = req.with_sample_rate(48_000);
    assert_eq!(req.buffer_frames, Some(221));
    let req = req.with_buffer_duration(Duration::from_millis(5)).unwrap();
    assert_eq!(req.buffer_frames, Some(240));
    let req = req.with_buffer_duration(Duration::from_nanos(1)).unwrap();
    assert_eq!(req.buffer_frames, Some(1));
    assert_eq!(req.with_buffer_frames(None).buffer_frames, None);
}

#[test]
fn period_limits_return_a_format_error_before_opening_a_device() {
    let max = StreamRequest::new(u32::MAX, 1)
        .with_buffer_duration(Duration::from_secs(1))
        .unwrap();
    assert_eq!(max.buffer_frames, Some(u32::MAX));
    for (rate, duration) in [
        (0, Duration::from_secs(1)),
        (44_100, Duration::ZERO),
        (u32::MAX, Duration::new(1, 1)),
        (u32::MAX, Duration::MAX),
    ] {
        let err = StreamRequest::new(rate, 2)
            .with_buffer_duration(duration)
            .unwrap_err();
        assert!(matches!(err, Error::UnsupportedFormat { .. }));
        assert!(err.to_string().contains("buffer duration"));
    }
}

#[test]
fn frame_clock_handles_fractional_nanoseconds_and_long_streams() {
    let fmt = StreamFormat::new(44_100, 2, SampleFormat::F32);
    assert_eq!(
        fmt.duration_for_frames(1),
        Some(Duration::from_nanos(22_675))
    );
    let info = CallbackInfo::new(44_100 * 60 * 60 * 24 * 365);
    assert_eq!(
        fmt.duration_for_frames(info.frames_played),
        Some(Duration::from_secs(31_536_000))
    );
    let fmt = StreamFormat::new(1, 2, SampleFormat::F32);
    assert_eq!(
        fmt.duration_for_frames(u64::MAX),
        Some(Duration::from_secs(u64::MAX))
    );
    let fmt = StreamFormat::new(0, 2, SampleFormat::F32);
    assert_eq!(fmt.duration_for_frames(0), None);
}
