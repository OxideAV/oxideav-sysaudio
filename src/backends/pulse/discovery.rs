//! Read-only sink discovery through libpulse's introspection API.
//!
//! A private, non-threaded main loop owns each query. No server connection
//! or device snapshot survives the call. The default playback path still
//! needs only libpulse-simple.
//!
//! Public ABI documentation:
//! <https://www.freedesktop.org/software/pulseaudio/doxygen/introspect_8h.html>

use super::{bind_error, pa_sample_spec};
use crate::{Device, Error, Result, SampleFormat, StreamFormat};
use dlsym::{Bindings, Library};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::time::{Duration, Instant};

// Only the leading fields we read. The server owns both records and
// everything they point to for the lifetime of the callback.
#[repr(C)]
struct SinkInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    sample_spec: pa_sample_spec,
}

#[repr(C)]
struct ServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
    sample_spec: pa_sample_spec,
    default_sink_name: *const c_char,
}

type Handle = *mut c_void;
type ServerCallback = unsafe extern "C" fn(Handle, *const ServerInfo, Handle);
type SinkCallback = unsafe extern "C" fn(Handle, *const SinkInfo, c_int, Handle);

dlsym::library! {
    struct PulseQuery {
        unsafe extern "C" {
            fn pa_mainloop_new() -> Handle;
            fn pa_mainloop_free(loop_: Handle);
            fn pa_mainloop_get_api(loop_: Handle) -> Handle;
            fn pa_mainloop_iterate(loop_: Handle, block: c_int, retval: *mut c_int) -> c_int;
            fn pa_context_new(api: Handle, name: *const c_char) -> Handle;
            fn pa_context_connect(ctx: Handle, server: *const c_char, flags: c_int, spawn: *const c_void) -> c_int;
            fn pa_context_get_state(ctx: Handle) -> c_int;
            fn pa_context_get_server_info(ctx: Handle, cb: ServerCallback, data: Handle) -> Handle;
            fn pa_context_get_sink_info_list(ctx: Handle, cb: SinkCallback, data: Handle) -> Handle;
            fn pa_context_disconnect(ctx: Handle);
            fn pa_context_unref(ctx: Handle);
            fn pa_operation_get_state(op: Handle) -> c_int;
            fn pa_operation_cancel(op: Handle);
            fn pa_operation_unref(op: Handle);
        }
    }
}

const SYMBOLS: &[&str] = &[
    "pa_mainloop_new",
    "pa_mainloop_free",
    "pa_mainloop_get_api",
    "pa_mainloop_iterate",
    "pa_context_new",
    "pa_context_connect",
    "pa_context_get_state",
    "pa_context_get_server_info",
    "pa_context_get_sink_info_list",
    "pa_context_disconnect",
    "pa_context_unref",
    "pa_operation_get_state",
    "pa_operation_cancel",
    "pa_operation_unref",
];

fn error(detail: &str) -> Error {
    Error::DeviceOpen {
        backend: "pulse",
        detail: detail.into(),
    }
}

#[derive(Default)]
struct Snapshot {
    default: Option<String>,
    devices: Vec<(Device, StreamFormat)>,
    complete: bool,
}

impl Snapshot {
    fn finish(mut self) -> Result<Vec<(Device, StreamFormat)>> {
        if !self.complete {
            return Err(error("incomplete PulseAudio sink list"));
        }
        for (dev, _) in &mut self.devices {
            dev.is_default = self.default.as_deref() == Some(dev.id.as_str());
        }
        Ok(self.devices)
    }
}

unsafe fn label(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the caller passes a PulseAudio string during its callback.
    let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    (!text.is_empty()).then(|| text.into_owned())
}

unsafe extern "C" fn server_info(_: Handle, info: *const ServerInfo, data: Handle) {
    // SAFETY: discover supplies the snapshot, and the synchronous main
    // loop serializes both callbacks. A null info denotes a failed query.
    if let Some(info) = unsafe { info.as_ref() } {
        unsafe { (*data.cast::<Snapshot>()).default = label(info.default_sink_name) };
    }
}

unsafe extern "C" fn sink_info(_: Handle, info: *const SinkInfo, eol: c_int, data: Handle) {
    // SAFETY: same lifetime and single-threaded ownership as server_info.
    let snapshot = unsafe { &mut *data.cast::<Snapshot>() };
    if eol != 0 {
        snapshot.complete = eol > 0;
        return;
    }
    let Some(info) = (unsafe { info.as_ref() }) else {
        return;
    };
    let Some(id) = (unsafe { label(info.name) }) else {
        return;
    };
    let description = unsafe { label(info.description) }.unwrap_or_else(|| id.clone());
    let spec = info.sample_spec;
    let fmt = StreamFormat::new(
        spec.rate,
        u16::from(spec.channels).clamp(1, 8),
        SampleFormat::F32,
    );
    snapshot
        .devices
        .push((Device::new(id, description, false), fmt));
}

struct Connection {
    lib: PulseQuery,
    mainloop: Handle,
    context: Handle,
    deadline: Instant,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: the connection owns both objects, even on early exit.
        unsafe {
            if !self.context.is_null() {
                self.lib.pa_context_disconnect(self.context);
                self.lib.pa_context_unref(self.context);
            }
            self.lib.pa_mainloop_free(self.mainloop);
        }
    }
}

impl Connection {
    fn open() -> Result<Self> {
        const SONAME: &str = "libpulse.so.0";
        // SAFETY: dynamically bind the documented PulseAudio client ABI.
        let library = unsafe { Library::open(SONAME) }.map_err(|source| Error::LibraryLoad {
            backend: "pulse",
            soname: SONAME,
            source,
        })?;
        let lib = unsafe { PulseQuery::load(library) }
            .map_err(|e| bind_error("pulse", SONAME, SYMBOLS, e))?;
        let mainloop = unsafe { lib.pa_mainloop_new() };
        if mainloop.is_null() {
            return Err(error("could not allocate PulseAudio main loop"));
        }
        let mut conn = Self {
            lib,
            mainloop,
            context: ptr::null_mut(),
            deadline: Instant::now() + Duration::from_secs(2),
        };
        // SAFETY: the private mainloop outlives the context and all operations.
        unsafe {
            let api = conn.lib.pa_mainloop_get_api(mainloop);
            conn.context = conn.lib.pa_context_new(api, c"oxideav-sysaudio".as_ptr());
            if conn.context.is_null()
                || conn
                    .lib
                    .pa_context_connect(conn.context, ptr::null(), 0, ptr::null())
                    < 0
            {
                return Err(error("could not connect to PulseAudio"));
            }
            loop {
                match conn.lib.pa_context_get_state(conn.context) {
                    4 => return Ok(conn), // PA_CONTEXT_READY
                    0..=3 => conn.step()?,
                    _ => return Err(error("PulseAudio connection failed")),
                }
            }
        }
    }

    fn step(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(error("PulseAudio device query timed out"));
        }
        // SAFETY: only this thread drives the loop. Nonblocking iteration
        // lets a stalled server expire even when it produces no events.
        let n = unsafe {
            self.lib
                .pa_mainloop_iterate(self.mainloop, 0, ptr::null_mut())
        };
        if n < 0 {
            return Err(error("PulseAudio main loop stopped"));
        }
        if n == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn finish(&self, operation: Handle) -> Result<()> {
        if operation.is_null() {
            return Err(error("could not start PulseAudio device query"));
        }
        // SAFETY: each query transfers exactly one operation reference.
        // Cancel it on timeout before the callback data can go out of scope.
        unsafe {
            let result = loop {
                match self.lib.pa_operation_get_state(operation) {
                    0 => {
                        if let Err(e) = self.step() {
                            self.lib.pa_operation_cancel(operation);
                            break Err(e);
                        }
                    }
                    1 => break Ok(()),
                    _ => break Err(error("PulseAudio query cancelled")),
                }
            };
            self.lib.pa_operation_unref(operation);
            result
        }
    }
}

pub(super) fn discover() -> Result<Vec<(Device, StreamFormat)>> {
    let mut snapshot = Snapshot::default();
    let connection = Connection::open()?;
    let data = ptr::from_mut(&mut snapshot).cast();
    // SAFETY: the snapshot lives until both operations complete or are
    // cancelled. No callback can run outside the private main loop.
    unsafe {
        connection.finish(connection.lib.pa_context_get_server_info(
            connection.context,
            server_info,
            data,
        ))?;
        connection.finish(connection.lib.pa_context_get_sink_info_list(
            connection.context,
            sink_info,
            data,
        ))?;
    }
    drop(connection);
    snapshot.finish()
}

pub(super) fn resolve(id: Option<&str>) -> Result<(Device, StreamFormat)> {
    discover()?
        .into_iter()
        .find(|(dev, _)| match id {
            None | Some("@DEFAULT_SINK@") => dev.is_default,
            Some(name) => dev.id == name,
        })
        .ok_or_else(|| {
            error(&format!(
                "unknown PulseAudio sink {}",
                id.unwrap_or("(default)")
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_copies_names_and_reports_the_actual_sink_rate() {
        let mut snapshot = Snapshot::default();
        let data = ptr::from_mut(&mut snapshot).cast();
        let spec = pa_sample_spec {
            format: 3,
            rate: 44_100,
            channels: 2,
        };
        let server = ServerInfo {
            user_name: ptr::null(),
            host_name: ptr::null(),
            server_version: ptr::null(),
            server_name: ptr::null(),
            sample_spec: spec,
            default_sink_name: c"usb".as_ptr(),
        };
        let mut sink = SinkInfo {
            name: c"builtin".as_ptr(),
            index: 0,
            description: ptr::null(),
            sample_spec: spec,
        };
        // SAFETY: the synthetic records and userdata outlive all calls.
        unsafe {
            server_info(ptr::null_mut(), &server, data);
            sink_info(ptr::null_mut(), &sink, 0, data);
            sink.name = c"usb".as_ptr();
            sink.description = c"External speakers".as_ptr();
            sink.sample_spec.rate = 96_000;
            sink.sample_spec.channels = 6;
            sink_info(ptr::null_mut(), &sink, 0, data);
            sink_info(ptr::null_mut(), ptr::null(), 1, data);
        }
        let devices = snapshot.finish().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].0.name, "builtin");
        assert!(!devices[0].0.is_default);
        assert_eq!(devices[1].0.id, "usb");
        assert_eq!(devices[1].0.name, "External speakers");
        assert!(devices[1].0.is_default);
        assert_eq!(devices[1].1.sample_rate, 96_000);
        assert_eq!(devices[1].1.channels, 6);
        assert_eq!(devices[1].1.format, SampleFormat::F32);
    }

    #[test]
    fn errors_are_distinct_from_an_empty_list() {
        for eol in [-1, 0, 1] {
            let mut snapshot = Snapshot::default();
            let data = ptr::from_mut(&mut snapshot).cast();
            // SAFETY: null records model a missing reply and list completion.
            unsafe {
                server_info(ptr::null_mut(), ptr::null(), data);
                sink_info(ptr::null_mut(), ptr::null(), eol, data);
            }
            assert_eq!(snapshot.finish().is_ok(), eol == 1);
        }
    }

    #[test]
    #[ignore = "requires a running PulseAudio or PipeWire-Pulse server with a default sink"]
    fn live_sink_list_and_rate() {
        let devices = discover().unwrap();
        let default = devices.iter().find(|s| s.0.is_default).unwrap();
        assert_eq!(resolve(None).unwrap().0, default.0);
        assert_eq!(resolve(Some("@DEFAULT_SINK@")).unwrap().0, default.0);
        for (device, format) in devices {
            assert!(!device.id.is_empty());
            assert!(format.sample_rate > 0 && format.channels > 0);
            let (again, fmt) = resolve(Some(&device.id)).unwrap();
            assert_eq!(device, again);
            assert_eq!(format.sample_rate, fmt.sample_rate);
        }
        assert!(resolve(Some("absent-oxideav-output")).is_err());
    }
}
