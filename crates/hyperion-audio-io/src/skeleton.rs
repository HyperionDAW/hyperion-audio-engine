//! Shared shape of the backends that are designed but not implemented yet: they
//! compile on their platform, list no devices and refuse to open, so the device manager's type
//! list, fallback order and settings already cover them.

/// Declares a skeleton backend type `$name` of family `$kind`.
macro_rules! skeleton_backend {
    ($(#[$meta:meta])* $name:ident, $kind:expr) => {
        $(#[$meta])*
        #[derive(Debug, Default, Clone, Copy)]
        pub struct $name {
            _private: (),
        }

        impl $name {
            /// The backend (no system resources are touched until it is filled in).
            pub fn new() -> Self {
                Self::default()
            }
        }

        impl $crate::AudioBackend for $name {
            fn kind(&self) -> $crate::BackendKind {
                $kind
            }

            fn devices(&self) -> Result<Vec<$crate::DeviceInfo>, $crate::AudioIoError> {
                Err($crate::AudioIoError::Unsupported)
            }

            fn open_stream(
                &self,
                _config: &$crate::StreamConfig,
                _callback: Box<dyn $crate::AudioCallback>,
                _events: $crate::StreamEventHandler,
            ) -> Result<Box<dyn $crate::AudioStream>, $crate::AudioIoError> {
                Err($crate::AudioIoError::Unsupported)
            }
        }

        #[cfg(test)]
        mod skeleton_tests {
            use super::*;
            use $crate::{AudioBackend, AudioIoError, CallbackFn, ShareMode, StreamConfig};

            #[test]
            fn skeleton_lists_nothing_and_refuses_to_open() {
                let backend = $name::new();
                assert_eq!(backend.kind(), $kind);
                assert_eq!(backend.devices(), Err(AudioIoError::Unsupported));
                let config = StreamConfig {
                    input_device: None,
                    output_device: None,
                    sample_rate: 48_000,
                    buffer_frames: 0,
                    input_channels: Vec::new(),
                    output_channels: Vec::new(),
                    share_mode: ShareMode::Shared,
                };
                let opened = backend.open_stream(
                    &config,
                    Box::new(CallbackFn(|_: &mut $crate::AudioIo<'_>| {})),
                    Box::new(|_| {}),
                );
                assert!(matches!(opened, Err(AudioIoError::Unsupported)));
                assert_eq!(
                    backend.watch_devices(Box::new(|_| {})),
                    Err(AudioIoError::Unsupported)
                );
            }
        }
    };
}

pub(crate) use skeleton_backend;
