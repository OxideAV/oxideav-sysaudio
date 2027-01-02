//! Drive libasound's discard PCM without opening physical audio hardware.

#![cfg(all(target_os = "linux", feature = "alsa", not(miri)))]

use oxideav_sysaudio::{Device, Error, SampleFormat, StreamRequest, driver_by_name, open_on};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

#[test]
fn null_pcm_preserves_callback_position_across_pause() {
    let driver = driver_by_name("alsa").unwrap();
    let null = Device::new("null".into(), "Discard".into(), false);
    let preferred = match driver.preferred_format(Some(&null)) {
        Ok(Some(format)) => format,
        Err(Error::LibraryLoad { .. } | Error::DeviceOpen { .. }) => {
            eprintln!("SKIP: ALSA or its null PCM is unavailable");
            return;
        }
        other => panic!("ALSA null format query failed: {other:?}"),
    };
    assert!(preferred.channels > 0 && preferred.sample_rate > 0);

    let bad = Device::new("null\0extra".into(), "Invalid".into(), false);
    assert!(matches!(
        driver.preferred_format(Some(&bad)),
        Err(Error::DeviceOpen { .. })
    ));
    assert!(matches!(
        open_on(driver, &bad, StreamRequest::new(48_000, 2), |_, _| {}),
        Err(Error::DeviceOpen { .. })
    ));

    let timeout = Duration::from_secs(5);
    let (sent, received) = channel();
    let (proceed, wait) = channel();
    let req = StreamRequest::new(44_100, 2)
        .with_buffer_frames(Some(256))
        .with_start_paused(true);
    let mut periods = 0;
    let mut stream = open_on(driver, &null, req, move |buf, info| {
        buf.fill(0.0);
        // The null PCM is unpaced. Hold the first two callbacks until
        // the control thread has changed the stream state.
        if periods < 2 {
            periods += 1;
            let _ = sent.send((info.frames_played, buf.len()));
            let _ = wait.recv_timeout(timeout);
        }
    })
    .unwrap();
    assert!(!stream.is_playing());
    assert!(!stream.callback_panicked());
    assert_eq!(
        received.recv_timeout(Duration::from_millis(50)),
        Err(RecvTimeoutError::Timeout)
    );
    stream.play().unwrap();
    assert!(stream.is_playing());
    let format = stream.format();
    assert_eq!(format.channels, 2);
    assert_eq!(format.sample_rate, 44_100);
    assert_eq!(format.format, SampleFormat::F32);
    assert_eq!(received.recv_timeout(timeout).unwrap(), (0, 512));
    stream.pause().unwrap();
    proceed.send(()).unwrap();
    assert_eq!(
        received.recv_timeout(Duration::from_millis(50)),
        Err(RecvTimeoutError::Timeout)
    );
    stream.play().unwrap();
    assert_eq!(received.recv_timeout(timeout).unwrap(), (256, 512));
    assert!(stream.latency().is_some());
    stream.pause().unwrap();
    proceed.send(()).unwrap();
    stream.stop();
}
