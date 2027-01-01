//! Per-target-os backend registration. The `DRIVERS` slice is ordered
//! by the preference documented in the crate README: on Linux and
//! fullrust,
//! `pipewire → pulse → alsa → oss`; on Windows, `wasapi → asio`; on
//! macOS, `coreaudio`.

use crate::backend::Backend;

/// Map a `dlsym::library!` load failure onto the crate error.
///
/// `names` is the struct's symbol list (the names as the library
/// exports them); it lets [`Error::SymbolMissing`] keep naming the
/// symbol as a `&'static str`. A failure that is not about one of those
/// symbols is reported against the library itself.
#[cfg(any(
    all(
        any(target_os = "linux", target_os = "fullrust"),
        any(feature = "alsa", feature = "pulse")
    ),
    all(target_os = "windows", feature = "wasapi"),
    all(target_os = "macos", feature = "coreaudio")
))]
pub(crate) fn bind_error(
    backend: &'static str,
    soname: &'static str,
    names: &[&'static str],
    source: dlsym::Error,
) -> crate::Error {
    let symbol = match &source {
        dlsym::Error::SymbolNotFound { name, .. } | dlsym::Error::NullSymbol { name } => names
            .iter()
            .copied()
            .find(|n| n.as_bytes() == name.to_bytes()),
        _ => None,
    };
    match symbol {
        Some(symbol) => crate::Error::SymbolMissing {
            backend,
            symbol,
            source,
        },
        None => crate::Error::LibraryLoad {
            backend,
            soname,
            source,
        },
    }
}

#[cfg(all(any(target_os = "linux", target_os = "fullrust"), feature = "alsa"))]
pub(crate) mod alsa;
#[cfg(all(any(target_os = "linux", target_os = "fullrust"), feature = "oss"))]
pub(crate) mod oss;
#[cfg(all(
    any(target_os = "linux", target_os = "fullrust"),
    any(feature = "alsa", feature = "oss")
))]
mod period;
#[cfg(all(any(target_os = "linux", target_os = "fullrust"), feature = "pipewire"))]
pub(crate) mod pipewire;
#[cfg(all(any(target_os = "linux", target_os = "fullrust"), feature = "pulse"))]
pub(crate) mod pulse;

#[cfg(all(target_os = "windows", feature = "asio"))]
pub(crate) mod asio;
#[cfg(all(target_os = "windows", feature = "wasapi"))]
pub(crate) mod wasapi;

#[cfg(all(target_os = "macos", feature = "coreaudio"))]
pub(crate) mod coreaudio;

// The virtual mock backend is target-independent and always last in
// the preference order, so it never shadows a working real backend.
#[cfg(feature = "mock")]
pub(crate) mod mock;

pub(crate) fn drivers() -> &'static [&'static dyn Backend] {
    #[cfg(any(target_os = "linux", target_os = "fullrust"))]
    {
        &[
            #[cfg(feature = "pipewire")]
            &pipewire::PipeWireBackend,
            #[cfg(feature = "pulse")]
            &pulse::PulseBackend,
            #[cfg(feature = "alsa")]
            &alsa::AlsaBackend,
            #[cfg(feature = "oss")]
            &oss::OssBackend,
            #[cfg(feature = "mock")]
            &mock::MockBackend,
        ]
    }
    #[cfg(target_os = "windows")]
    {
        &[
            #[cfg(feature = "wasapi")]
            &wasapi::WasapiBackend,
            #[cfg(feature = "asio")]
            &asio::AsioBackend,
            #[cfg(feature = "mock")]
            &mock::MockBackend,
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            #[cfg(feature = "coreaudio")]
            &coreaudio::CoreAudioBackend,
            #[cfg(feature = "mock")]
            &mock::MockBackend,
        ]
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "fullrust",
        target_os = "windows",
        target_os = "macos"
    )))]
    {
        &[
            #[cfg(feature = "mock")]
            &mock::MockBackend,
        ]
    }
}
