//! OSS output backend.
//!
//! Drives `/dev/dsp` directly through the Linux kernel UAPI
//! (`<sys/soundcard.h>`). Because OSS is a character-device interface
//! the only thing we need from userspace is libc's `open`/`close`/
//! `write`/`ioctl` — those are reached via `dlsym` the same way the
//! other Linux backends reach `libasound`/`libpulse-simple`, so the
//! crate stays free of build-time C linkage.
//!
//! The user callback is called from a worker thread that loops:
//! invoke the callback for one period of f32 frames, convert to S16_LE
//! (the format every OSS driver advertises), `write` one period to the
//! device fd, repeat. `Stream::drop` flips an atomic stop flag that the
//! worker checks each iteration; the worker then exits, the main thread
//! joins it, and the fd is closed.

#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use std::ffi::{c_int, c_ulong, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use oscall::OwnedHandle;
use oscall::io::unix::ioctl;
use oscall::raw::linux::syscall;

use crate::backend::{Backend, Callback};
use crate::format::{CallbackInfo, SampleFormat, StreamFormat, StreamRequest};
use crate::stream::StreamImpl;
use crate::{Error, Result};

// ---------------------------------------------------------------------------
// System calls. The OSS interface is a kernel UAPI exposed as a character
// device: `openat`, `write` and `ioctl` on `/dev/dsp` are all it needs.
// oscall makes them directly, so this backend works the same in a glibc
// program and in a static fullrust one with no libc at all.
// ---------------------------------------------------------------------------

/// `openat(2)` flags from the kernel's `<asm-generic/fcntl.h>`, the same on
/// every architecture oscall supports.
const O_WRONLY: usize = 0o1;
const O_NONBLOCK: usize = 0o4000;
const O_CLOEXEC: usize = 0o2000000;
/// `openat(2)`'s "relative to the current directory" descriptor.
const AT_FDCWD: i32 = -100;

/// The `ioctl` request type: the kernel takes an `unsigned long`.
type c_ulong_ioctl = c_ulong;

/// Opens an OSS character device for writing, close-on-exec.
///
/// The open itself is non-blocking so a device held by another program
/// fails with `EBUSY` at once instead of hanging. With `blocking` the
/// handle then switches to blocking writes, which the worker thread uses.
fn open_device(path: &str, blocking: bool) -> oscall::Result<OwnedHandle> {
    let fd = oscall::raw::with_cstr(path, |c| {
        // SAFETY: `c` is a NUL-terminated path that outlives the call, and
        // the flags are valid `openat` flags.
        unsafe {
            syscall!(
                OPENAT,
                AT_FDCWD,
                c.as_ptr(),
                O_WRONLY | O_NONBLOCK | O_CLOEXEC,
                0
            )
        }
    })?;
    // SAFETY: a successful `openat` returns a new descriptor nobody else owns.
    let handle = unsafe { OwnedHandle::from_raw(fd as i32) };
    if blocking {
        oscall::io::set_nonblocking(&handle, false)?;
    }
    Ok(handle)
}

/// Sends an OSS `_IOWR(.., int)` request, which reads `value` and writes
/// back what the driver granted.
fn ioctl_int(handle: &OwnedHandle, request: c_ulong_ioctl, value: &mut c_int) -> bool {
    // SAFETY: every request passed here takes a pointer to one `int` that
    // the driver reads and writes for the duration of the call.
    unsafe { ioctl(handle, request, (value as *mut c_int).cast::<c_void>()) }.is_ok()
}

// ---------------------------------------------------------------------------
// OSS / `<sys/soundcard.h>` constants — Linux kernel UAPI.
//
// The OSS interface predates ALSA: every Linux kernel still ships an
// `oss-emulator` (or kept-compatible) `/dev/dsp` whose ioctl numbers
// have been fixed since the 1990s. The macro derivation is the standard
// Linux `_IOC(dir, type, nr, size)` packing:
//
//   _IOC = (dir << 30) | (size << 16) | (type << 8) | nr
//   _IOC_READ  = 2, _IOC_WRITE = 1
//   _IOWR(t,n,s) = _IOC(3, t, n, sizeof(s))
//   _IOR (t,n,s) = _IOC(2, t, n, sizeof(s))
//   _IO  (t,n)   = _IOC(0, t, n, 0)
//
// Every `SNDCTL_DSP_*` ioctl below is `_IOWR('P', N, int)` (size 4)
// except where noted. Values verified against the kernel UAPI header
// `include/uapi/linux/soundcard.h` shipped with every Linux distro.
// ---------------------------------------------------------------------------

const IOC_DIR_WRITE: u32 = 1;
const IOC_DIR_READ: u32 = 2;
const IOC_TYPE_P: u32 = b'P' as u32;

/// Build a Linux `_IOC` request number at const time so the constants
/// below are computed from first principles (kernel ABI macro) rather
/// than transcribed magic hex.
const fn ioc(dir: u32, ty: u32, nr: u32, sz: u32) -> c_ulong_ioctl {
    ((dir << 30) | (sz << 16) | (ty << 8) | nr) as c_ulong_ioctl
}
const fn iowr_int(nr: u32) -> c_ulong_ioctl {
    ioc(IOC_DIR_READ | IOC_DIR_WRITE, IOC_TYPE_P, nr, 4)
}

/// `SNDCTL_DSP_RESET = _IO('P', 0)` — stops the device, drops any
/// queued audio.
const SNDCTL_DSP_RESET: c_ulong_ioctl = ioc(0, IOC_TYPE_P, 0, 0);
/// `SNDCTL_DSP_SYNC = _IO('P', 1)` — block until everything queued has
/// played, then return. Resolved but unused today; kept around for the
/// `drain()` surface a future round will add.
#[allow(dead_code)]
const SNDCTL_DSP_SYNC: c_ulong_ioctl = ioc(0, IOC_TYPE_P, 1, 0);
/// `SNDCTL_DSP_SPEED = _IOWR('P', 2, int)` — request sample rate;
/// kernel writes the snapped rate back.
const SNDCTL_DSP_SPEED: c_ulong_ioctl = iowr_int(2);
/// `SNDCTL_DSP_SETFMT = _IOWR('P', 5, int)` — request sample format
/// (one of the `AFMT_*` constants below); kernel writes the granted
/// format back.
const SNDCTL_DSP_SETFMT: c_ulong_ioctl = iowr_int(5);
/// `SNDCTL_DSP_CHANNELS = _IOWR('P', 6, int)` — request channel count;
/// kernel writes the snapped count back.
const SNDCTL_DSP_CHANNELS: c_ulong_ioctl = iowr_int(6);

/// `AFMT_S16_LE = 0x10` — the one format every OSS driver advertises;
/// even the kernel's `oss-emulator` on top of ALSA guarantees it.
const AFMT_S16_LE: c_int = 0x10;

// ---------------------------------------------------------------------------
// Backend impl.
// ---------------------------------------------------------------------------

pub(crate) struct OssBackend;

impl Backend for OssBackend {
    fn name(&self) -> &'static str {
        "oss"
    }
    fn description(&self) -> &'static str {
        "OSS / /dev/dsp (direct system calls)"
    }

    fn probe(&self) -> Result<()> {
        // A throwaway open with no `ioctl` is enough to learn whether the
        // character device exists and is openable; the real `open()` path
        // does the format negotiation. The handle closes when dropped.
        open_device("/dev/dsp", false).map_err(|e| Error::DeviceOpen {
            backend: "oss",
            detail: format!("open(/dev/dsp): {e}"),
        })?;
        Ok(())
    }

    fn open(&self, req: StreamRequest, cb: Callback) -> Result<Box<dyn StreamImpl>> {
        // OSS has no per-endpoint enumeration; honour `req.device` by
        // letting the caller name an alternate character device
        // (`/dev/dsp1`, `/dev/dsp_hw0`, …). `None` keeps the historical
        // default of `/dev/dsp`.
        let path = req.device.as_deref().unwrap_or("/dev/dsp");
        // Blocking write semantics on the worker thread match what the
        // ALSA + PulseAudio backends do; the worker stops when the atomic
        // flag flips. A failed configuration drops (and closes) the handle.
        let device = open_device(path, true).map_err(|e| Error::DeviceOpen {
            backend: "oss",
            detail: format!("open({path}): {e}"),
        })?;
        configure_and_spawn(Arc::new(device), req, cb, ioctl_int)
    }
}

fn configure_and_spawn(
    device: Arc<OwnedHandle>,
    req: StreamRequest,
    cb: Callback,
    mut negotiate: impl FnMut(&OwnedHandle, c_ulong_ioctl, &mut c_int) -> bool,
) -> Result<Box<dyn StreamImpl>> {
    // OSS ioctls are `_IOWR('P', N, int)`: the kernel reads the
    // requested value, snaps it to what the driver supports, and writes
    // the granted value back through the same pointer. Each call here
    // therefore both requests and discovers.
    let mut fmt: c_int = AFMT_S16_LE;
    if !negotiate(&device, SNDCTL_DSP_SETFMT, &mut fmt) || fmt != AFMT_S16_LE {
        return Err(Error::UnsupportedFormat {
            backend: "oss",
            detail: format!("driver refused S16_LE (got 0x{fmt:x})"),
        });
    }

    let mut channels: c_int = req.channels.clamp(1, 8) as c_int;
    if !negotiate(&device, SNDCTL_DSP_CHANNELS, &mut channels)
        || !(1..=i32::from(u16::MAX)).contains(&channels)
    {
        return Err(Error::UnsupportedFormat {
            backend: "oss",
            detail: format!("driver refused channel count (got {channels})"),
        });
    }

    let mut rate = c_int::try_from(req.sample_rate).map_err(|_| Error::UnsupportedFormat {
        backend: "oss",
        detail: "sample rate exceeds the OSS integer range".into(),
    })?;
    if !negotiate(&device, SNDCTL_DSP_SPEED, &mut rate) || rate <= 0 {
        return Err(Error::UnsupportedFormat {
            backend: "oss",
            detail: format!("driver refused sample rate (got {rate})"),
        });
    }

    // Target ~20 ms periods unless the caller hinted otherwise — same
    // policy as the ALSA + PulseAudio workers. OSS doesn't expose a
    // separate "set period size" ioctl in the historic UAPI surface,
    // so the worker's write size IS the effective period.
    let period_frames = req
        .buffer_frames
        .map(|b| (b as usize).max(64))
        .unwrap_or_else(|| ((rate as usize) / 50).max(64));
    let channels_us = channels as usize;
    let sample_rate = rate as u32;

    let stop = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(req.start_paused));
    // OSS has no `SNDCTL_DSP_GETODELAY`-equivalent we can rely on across
    // every kernel; we publish the queued-byte estimate (period_frames
    // × channels × 2 bytes/frame) instead so `Stream::latency()` reports
    // at least the worker's own buffering.
    let queued_frames = Arc::new(AtomicI32::new(0));

    let state = OssWorkerState {
        device: device.clone(),
        cb,
        period_frames,
        channels: channels_us,
        stop: stop.clone(),
        paused: paused.clone(),
        queued_frames: queued_frames.clone(),
    };

    let thread = std::thread::Builder::new()
        .name("oxideav-sysaudio-oss".into())
        .spawn(move || state.run())
        .map_err(|e| Error::Runtime {
            backend: "oss",
            detail: format!("spawn worker: {e}"),
        })?;

    Ok(Box::new(OssStream {
        device,
        paused,
        stop,
        thread: Some(thread),
        queued_frames,
        format: StreamFormat {
            sample_rate,
            channels: channels as u16,
            format: SampleFormat::F32,
        },
    }))
}

struct OssWorkerState {
    device: Arc<OwnedHandle>,
    cb: Callback,
    period_frames: usize,
    channels: usize,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    queued_frames: Arc<AtomicI32>,
}

impl OssWorkerState {
    fn run(mut self) {
        let mut f32_buf = vec![0.0f32; self.period_frames * self.channels];
        use super::period::{Write, submit};
        let mut byte_buf = vec![0u8; f32_buf.len() * 2];
        let mut frames_played = 0;

        while !self.stop.load(Ordering::Relaxed) {
            // Sample pause once so a concurrent change cannot cause us
            // to count silence as played audio, or omit a real period.
            let paused = self.paused.load(Ordering::Relaxed);
            if paused {
                byte_buf.fill(0);
            } else {
                (self.cb)(&mut f32_buf, &CallbackInfo { frames_played });
                convert_f32_to_s16(&f32_buf, &mut byte_buf);
            }

            if !submit(
                byte_buf.len(),
                &self.stop,
                |offset| match oscall::io::write(&*self.device, &byte_buf[offset..]) {
                    Ok(n) => Write::Accepted(n),
                    Err(e) if e.kind() == oscall::ErrorKind::Interrupted => Write::Retry,
                    Err(_) => Write::Failed,
                },
            ) {
                return;
            }
            if !paused {
                frames_played = frames_played.wrapping_add(self.period_frames as u64);
            }
            // Worker-side buffering estimate — at least one period sits
            // in our own write buffer when the loop is up to speed.
            self.queued_frames
                .store(self.period_frames as i32, Ordering::Relaxed);
        }
    }
}

/// Pack directly into the device buffer without an intermediate i16 copy.
fn convert_f32_to_s16(src: &[f32], dst: &mut [u8]) {
    for (d, &s) in dst.as_chunks_mut::<2>().0.iter_mut().zip(src) {
        *d = ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes();
    }
}

/// The device handle is shared with the worker thread and closes when the
/// last owner drops it, so a panic or early drop still releases the device.
struct OssStream {
    device: Arc<OwnedHandle>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    queued_frames: Arc<AtomicI32>,
    format: StreamFormat,
}

impl StreamImpl for OssStream {
    fn play(&mut self) -> Result<()> {
        self.paused.store(false, Ordering::Relaxed);
        Ok(())
    }
    fn pause(&mut self) -> Result<()> {
        self.paused.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn format(&self) -> StreamFormat {
        self.format
    }
    fn latency(&self) -> Option<Duration> {
        let frames = self.queued_frames.load(Ordering::Relaxed).max(0) as u64;
        self.format.duration_for_frames(frames)
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // SYNC blocks until queued audio finishes; RESET drops it.
        // We choose RESET to keep `Drop` snappy — a user with a
        // long-tail buffer (e.g. 200 ms) doesn't want their program
        // to hang at exit waiting for the trailing samples.
        // SAFETY: `SNDCTL_DSP_RESET` is `_IO`: it takes no argument.
        let _ = unsafe { ioctl(&*self.device, SNDCTL_DSP_RESET, std::ptr::null_mut()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn worker_writes_whole_interleaved_periods_and_advances_by_frames() {
        use std::io::Read;
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;

        // A socket pair captures the exact bytes the worker submits to
        // write(2) without requiring a DSP device or a kernel emulator.
        let (writer, mut reader) = UnixStream::pair().unwrap();
        // SAFETY: into_raw_fd hands sole ownership to the handle.
        let device = Arc::new(unsafe { OwnedHandle::from_raw(writer.into_raw_fd()) });
        let stop = Arc::new(AtomicBool::new(false));
        let finish = stop.clone();
        let queued = Arc::new(AtomicI32::new(0));
        let mut positions = Vec::new();
        let (send, recv) = std::sync::mpsc::channel();
        let state = OssWorkerState {
            device,
            cb: Box::new(move |samples, info| {
                positions.push(info.frames_played);
                match positions.len() {
                    1 => samples.copy_from_slice(&[-1., 0., 0.5, 1.]),
                    2 => samples.copy_from_slice(&[1., 0.5, 0., -1.]),
                    _ => {
                        finish.store(true, Ordering::Relaxed);
                        send.send(positions.clone()).unwrap();
                    }
                }
            }),
            period_frames: 2,
            channels: 2,
            stop,
            paused: Arc::new(AtomicBool::new(false)),
            queued_frames: queued.clone(),
        };
        state.run();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(recv.try_recv().unwrap(), [0, 2, 4]);
        assert_eq!(queued.load(Ordering::Relaxed), 2);
        assert_eq!(
            bytes,
            [-32767i16, 0, 16383, 32767, 32767, 16383, 0, -32767]
                .map(i16::to_le_bytes)
                .as_flattened()
        );
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn ordinary_file_cannot_be_used_as_a_dsp() {
        let req = StreamRequest::new(48_000, 2).with_device("/dev/null");
        assert!(matches!(
            OssBackend.open(req, Box::new(|_, _| panic!("invalid device"))),
            Err(Error::UnsupportedFormat { backend: "oss", .. })
        ));
    }

    /// Verify the `_IOC` packing against well-known OSS ABI numbers
    /// derived from the same kernel UAPI macro. `_IOWR('P', 2, int)`
    /// (`SNDCTL_DSP_SPEED`) packs as:
    ///   (3 << 30) | (4 << 16) | ('P' << 8) | 2
    /// = 0xC0040000 | 0x5000 | 0x02 = 0xC0045002
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn worker_uses_negotiated_geometry_for_clock_buffer_and_latency() {
        use std::sync::mpsc::{RecvTimeoutError, sync_channel};
        // Exercise the real worker and controls, replacing only the
        // format ioctls that require a physical OSS device.
        let dev = Arc::new(open_device("/dev/null", true).unwrap());
        let req = StreamRequest::new(44_100, 6).with_start_paused(true);
        let (tx, rx) = sync_channel(1);
        let mut stream = configure_and_spawn(
            dev,
            req,
            Box::new(move |samples, info| {
                samples.fill(0.25);
                let _ = tx.try_send((samples.len(), info.frames_played));
            }),
            |_, request, value| {
                match request {
                    SNDCTL_DSP_SETFMT => assert_eq!(*value, AFMT_S16_LE),
                    SNDCTL_DSP_CHANNELS => {
                        assert_eq!(*value, 6);
                        *value = 2;
                    }
                    SNDCTL_DSP_SPEED => {
                        assert_eq!(*value, 44_100);
                        *value = 48_000;
                    }
                    _ => unreachable!(),
                }
                true
            },
        )
        .unwrap();
        let before = rx.recv_timeout(Duration::from_millis(10));
        let fmt = stream.format();
        stream.play().unwrap();
        let after = rx.recv_timeout(Duration::from_secs(5));
        // Wait until the worker has submitted at least one period.
        let next = rx.recv_timeout(Duration::from_secs(5));
        stream.pause().unwrap();
        let latency = stream.latency();
        stream.stop();
        stream.stop();
        assert_eq!(before, Err(RecvTimeoutError::Timeout));
        assert_eq!((fmt.channels, fmt.sample_rate), (2, 48_000));
        assert_eq!(after.unwrap(), (1920, 0));
        assert!(next.unwrap().1 >= 960);
        assert_eq!(latency, Some(Duration::from_millis(20)));
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn refuses_unsupported_or_unrepresentable_device_geometry() {
        let dev = Arc::new(open_device("/dev/null", true).unwrap());
        for (request, reply, rate) in [
            (SNDCTL_DSP_SETFMT, 0, 48_000),
            (SNDCTL_DSP_CHANNELS, 0, 48_000),
            (SNDCTL_DSP_CHANNELS, 65_536, 48_000),
            (SNDCTL_DSP_SPEED, -1, 48_000),
            (SNDCTL_DSP_SPEED, 48_000, u32::MAX),
        ] {
            let result = configure_and_spawn(
                dev.clone(),
                StreamRequest::new(rate, 2),
                Box::new(|_, _| panic!("invalid geometry")),
                |_, which, value| {
                    if which == request {
                        *value = reply;
                    }
                    true
                },
            );
            if let Ok(mut stream) = result {
                stream.stop();
                panic!("accepted invalid geometry");
            }
            assert!(matches!(
                result,
                Err(Error::UnsupportedFormat { backend: "oss", .. })
            ));
        }
    }

    #[test]
    fn ioctl_request_numbers_match_uapi_macro() {
        assert_eq!(SNDCTL_DSP_SPEED, 0xC0045002);
        assert_eq!(SNDCTL_DSP_SETFMT, 0xC0045005);
        assert_eq!(SNDCTL_DSP_CHANNELS, 0xC0045006);
        // `_IO('P', 0)` = (0 << 30) | (0 << 16) | ('P' << 8) | 0 = 0x5000
        assert_eq!(SNDCTL_DSP_RESET, 0x5000);
        // `_IO('P', 1)` = 0x5001
        assert_eq!(SNDCTL_DSP_SYNC, 0x5001);
    }

    #[test]
    fn afmt_s16_le_is_kernel_constant() {
        // From `<sys/soundcard.h>`: `AFMT_S16_LE = 0x00000010`.
        assert_eq!(AFMT_S16_LE, 0x10);
    }

    #[test]
    fn convert_f32_to_s16_clamps_and_scales() {
        let src = [-2.0, -1.0, -0.5, 0., 0.5, 1.0, 2.0, f32::NAN];
        let mut dst = [0u8; 16];
        convert_f32_to_s16(&src, &mut dst);
        assert_eq!(
            dst.as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect::<Vec<_>>(),
            [-32767, -32767, -16383, 0, 16383, 32767, 32767, 0]
        );
    }

    #[test]
    fn convert_f32_to_s16_handles_shorter_dst() {
        let mut dst = [0x55; 5];
        convert_f32_to_s16(&[1.0; 8], &mut dst);
        assert_eq!(dst, [0xff, 0x7f, 0xff, 0x7f, 0x55]);
    }

    #[test]
    fn o_flags_match_linux_uapi() {
        // Kernel UAPI guarantees these octal values on every Linux
        // architecture we care about.
        assert_eq!(O_WRONLY, 1);
        assert_eq!(O_NONBLOCK, 0o4000);
        assert_eq!(O_CLOEXEC, 0o2000000);
    }
}
