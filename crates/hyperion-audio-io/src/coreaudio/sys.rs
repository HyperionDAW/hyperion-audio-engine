//! macOS HAL property access and the system HAL ([`MacHal`]).
//!
//! [`MacHal::devices`] reads, through `AudioObjectGetPropertyData`, one [`HalDevice`] per
//! `kAudioHardwarePropertyDevices` entry: `kAudioDevicePropertyDeviceUID`,
//! `kAudioObjectPropertyName`, `kAudioDevicePropertyStreamConfiguration` (input and output
//! scope), `kAudioObjectPropertyElementName` per channel,
//! `kAudioDevicePropertyAvailableNominalSampleRates`, `kAudioDevicePropertyNominalSampleRate`,
//! `kAudioDevicePropertyBufferFrameSizeRange`, `kAudioDevicePropertyBufferFrameSize` and the
//! default input / output device ids. Streams are in `stream`.

use core::ffi::{c_char, c_void};
use core::ptr::NonNull;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use objc2_core_audio::{
    AudioObjectAddPropertyListener, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyScope,
    AudioObjectPropertySelector, AudioObjectRemovePropertyListener, AudioObjectSetPropertyData,
    kAudioDevicePropertyAvailableNominalSampleRates, kAudioDevicePropertyBufferFrameSize,
    kAudioDevicePropertyBufferFrameSizeRange, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwarePropertyDefaultInputDevice, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyElementName, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};

use super::listeners::Listeners;
use super::model::{self, HalDevice};
use super::{HalSystem, OpenRequest};
use crate::events::{EventDispatcher, EventHub, lock};
use crate::{AudioCallback, AudioIoError, AudioStream, StreamEvent, StreamEventHandler};

/// Channel names read per scope at most (a device with more channels gets generic names past
/// this).
const MAX_NAMED_CHANNELS: usize = 256;

/// `kAudioObjectSystemObject` as an object id.
pub(super) const SYSTEM: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

/// `kCFStringEncodingUTF8`.
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

// SAFETY: signatures from <CoreFoundation/CFString.h> and <CoreFoundation/CFBase.h>; `CFIndex` is
// `isize`, `Boolean` is `u8`, `CFStringEncoding` is `u32`.
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetLength(string: *const c_void) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(object: *const c_void);
}

/// A property address on the main element.
pub(super) fn address(
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// The input or output scope.
pub(super) fn scope(input: bool) -> AudioObjectPropertyScope {
    if input {
        kAudioObjectPropertyScopeInput
    } else {
        kAudioObjectPropertyScopeOutput
    }
}

/// An `OSStatus` as an error unless it is `noErr`.
pub(super) fn check(code: i32, what: &str) -> Result<(), AudioIoError> {
    if code == 0 {
        return Ok(());
    }
    let message = format!("{what}: {}", model::status_text(code));
    // kAudioDevicePermissionsError: another process holds the device in hog mode.
    if code == i32::from_be_bytes(*b"!hog") {
        return Err(AudioIoError::DeviceBusy(message));
    }
    Err(AudioIoError::Backend {
        code: i64::from(code),
        message,
    })
}

/// Property values read as raw bytes: any bit pattern is a valid value.
pub(super) trait PlainData: Copy {
    /// The value before the HAL writes it.
    const ZERO: Self;
}

impl PlainData for u32 {
    const ZERO: Self = 0;
}

impl PlainData for f64 {
    const ZERO: Self = 0.0;
}

impl PlainData for *const c_void {
    const ZERO: Self = core::ptr::null();
}

/// Reads a fixed-size property.
pub(super) fn get<T: PlainData>(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<T, AudioIoError> {
    let mut value = T::ZERO;
    let mut size = u32::try_from(size_of::<T>()).unwrap_or(0);
    // SAFETY: `address`, `size` and `value` are live locals; `size` is the byte size of `value`,
    // so the HAL writes at most that many bytes into it, and `T` accepts any bit pattern.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            core::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    check(status, "AudioObjectGetPropertyData")?;
    Ok(value)
}

/// Size in bytes of a property value.
fn data_size(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<usize, AudioIoError> {
    let mut size = 0u32;
    // SAFETY: `address` and `size` are live locals; no qualifier.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&address),
            0,
            core::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    check(status, "AudioObjectGetPropertyDataSize")?;
    Ok(size as usize)
}

/// Reads an array property. Allocates.
pub(super) fn get_array<T: PlainData>(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<Vec<T>, AudioIoError> {
    let count = data_size(object, address)? / size_of::<T>();
    let mut values = vec![T::ZERO; count];
    if count == 0 {
        return Ok(values);
    }
    let mut size = u32::try_from(count * size_of::<T>()).unwrap_or(0);
    // SAFETY: `values` holds `size` bytes of `T`, which accepts any bit pattern; the HAL writes at
    // most `size` bytes and reports how many it wrote.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            core::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(values.as_mut_slice()).cast(),
        )
    };
    check(status, "AudioObjectGetPropertyData")?;
    values.truncate(size as usize / size_of::<T>());
    Ok(values)
}

/// Writes a fixed-size property.
pub(super) fn set<T: PlainData>(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
    value: T,
) -> Result<(), AudioIoError> {
    let size = u32::try_from(size_of::<T>()).unwrap_or(0);
    // SAFETY: `address` and `value` are live locals and `size` is the byte size of `value`.
    let status = unsafe {
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&address),
            0,
            core::ptr::null(),
            size,
            NonNull::from(&value).cast(),
        )
    };
    check(status, "AudioObjectSetPropertyData")
}

/// Reads a `CFString` property as a `String`. Allocates.
pub(super) fn get_string(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<String, AudioIoError> {
    let string = get::<*const c_void>(object, address)?;
    if string.is_null() {
        return Ok(String::new());
    }
    // SAFETY: the HAL returns a retained CFString for string properties; it is read and then
    // released exactly once here.
    let text = unsafe {
        let length = CFStringGetLength(string);
        let capacity = CFStringGetMaximumSizeForEncoding(length, CF_STRING_ENCODING_UTF8)
            .saturating_add(1)
            .max(1);
        let mut bytes = vec![0u8; usize::try_from(capacity).unwrap_or(1)];
        let ok = CFStringGetCString(
            string,
            bytes.as_mut_ptr().cast(),
            capacity,
            CF_STRING_ENCODING_UTF8,
        );
        CFRelease(string);
        if ok == 0 {
            String::new()
        } else {
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        }
    };
    Ok(text)
}

/// `kAudioDevicePropertyStreamConfiguration` of one scope: channels per buffer.
fn buffer_layout(device: AudioObjectID, input: bool) -> Result<Vec<u16>, AudioIoError> {
    let address = address(kAudioDevicePropertyStreamConfiguration, scope(input));
    // An `AudioBufferList` of variable length, read into 8-byte aligned storage.
    let size = data_size(device, address)?;
    let mut storage = vec![0u64; size.div_ceil(8).max(1)];
    let mut written = u32::try_from(storage.len() * 8).unwrap_or(0);
    // SAFETY: `storage` holds `written` writable bytes, aligned for `AudioBufferList`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&address),
            0,
            core::ptr::null(),
            NonNull::from(&mut written),
            NonNull::from(storage.as_mut_slice()).cast(),
        )
    };
    check(status, "kAudioDevicePropertyStreamConfiguration")?;
    let written = (written as usize).min(storage.len() * 8);
    let first = core::mem::offset_of!(AudioBufferList, mBuffers);
    if written < first {
        return Ok(Vec::new());
    }
    let list = storage.as_ptr().cast::<AudioBufferList>();
    // SAFETY: at least the header was written; only buffers that lie entirely inside the
    // written bytes are read.
    let layout = unsafe {
        let count = (*list).mNumberBuffers as usize;
        let fit = (written - first) / size_of::<AudioBuffer>();
        let buffers = core::ptr::addr_of!((*list).mBuffers).cast::<AudioBuffer>();
        (0..count.min(fit))
            .map(|i| u16::try_from((*buffers.add(i)).mNumberChannels).unwrap_or(u16::MAX))
            .collect()
    };
    Ok(layout)
}

/// Element names of the first `count` channels of one scope (empty where the device has none).
fn channel_names(device: AudioObjectID, input: bool, count: usize) -> Vec<String> {
    (1..=count.min(MAX_NAMED_CHANNELS))
        .map(|channel| {
            let address = AudioObjectPropertyAddress {
                mElement: u32::try_from(channel).unwrap_or(u32::MAX),
                ..address(kAudioObjectPropertyElementName, scope(input))
            };
            get_string(device, address).unwrap_or_default()
        })
        .collect()
}

/// Every device id.
pub(super) fn device_ids() -> Result<Vec<AudioObjectID>, AudioIoError> {
    get_array::<u32>(
        SYSTEM,
        address(
            kAudioHardwarePropertyDevices,
            kAudioObjectPropertyScopeGlobal,
        ),
    )
}

/// The UID of `device`.
pub(super) fn device_uid(device: AudioObjectID) -> Result<String, AudioIoError> {
    get_string(
        device,
        address(
            kAudioDevicePropertyDeviceUID,
            kAudioObjectPropertyScopeGlobal,
        ),
    )
}

/// The device whose UID is `uid`.
pub(super) fn find_device(uid: &str) -> Result<AudioObjectID, AudioIoError> {
    device_ids()?
        .into_iter()
        .find(|&id| device_uid(id).is_ok_and(|u| u == uid))
        .ok_or_else(|| AudioIoError::DeviceNotFound(uid.to_owned()))
}

/// The properties of one device; `None` when it vanished while being read.
fn read_device(
    device: AudioObjectID,
    default_input: AudioObjectID,
    default_output: AudioObjectID,
) -> Option<HalDevice> {
    let global = kAudioObjectPropertyScopeGlobal;
    let uid = device_uid(device).ok()?;
    let name = get_string(device, address(kAudioObjectPropertyName, global))
        .ok()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| uid.clone());
    let input_buffers = buffer_layout(device, true).unwrap_or_default();
    let output_buffers = buffer_layout(device, false).unwrap_or_default();
    let count = |buffers: &[u16]| buffers.iter().map(|&c| usize::from(c)).sum::<usize>();
    let input_names = channel_names(device, true, count(&input_buffers));
    let output_names = channel_names(device, false, count(&output_buffers));
    let rates = get_array::<f64>(
        device,
        address(kAudioDevicePropertyAvailableNominalSampleRates, global),
    )
    .unwrap_or_default();
    let frame_range = get_array::<f64>(
        device,
        address(kAudioDevicePropertyBufferFrameSizeRange, global),
    )
    .unwrap_or_default();
    Some(HalDevice {
        uid,
        name,
        input_buffers,
        output_buffers,
        input_names,
        output_names,
        rate_ranges: model::rate_ranges(&rates),
        nominal_rate: get::<f64>(
            device,
            address(kAudioDevicePropertyNominalSampleRate, global),
        )
        .unwrap_or(0.0),
        buffer_frame_range: model::frame_range(&frame_range),
        buffer_frames: get::<u32>(device, address(kAudioDevicePropertyBufferFrameSize, global))
            .unwrap_or(0),
        is_default_input: device == default_input,
        is_default_output: device == default_output,
    })
}

/// The system HAL.
#[derive(Debug, Default)]
pub(super) struct MacHal {
    watcher: Mutex<Option<Watcher>>,
}

impl MacHal {
    pub(super) fn new() -> Self {
        Self::default()
    }
}

impl HalSystem for MacHal {
    fn devices(&self) -> Result<Vec<HalDevice>, AudioIoError> {
        let global = kAudioObjectPropertyScopeGlobal;
        let default_input = get::<u32>(
            SYSTEM,
            address(kAudioHardwarePropertyDefaultInputDevice, global),
        )
        .unwrap_or(0);
        let default_output = get::<u32>(
            SYSTEM,
            address(kAudioHardwarePropertyDefaultOutputDevice, global),
        )
        .unwrap_or(0);
        Ok(device_ids()?
            .into_iter()
            .filter_map(|id| read_device(id, default_input, default_output))
            .collect())
    }

    fn open_stream(
        &self,
        request: &OpenRequest<'_>,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        Ok(Box::new(super::stream::CoreAudioStream::open(
            request, callback, events,
        )?))
    }

    fn watch_devices(&self, handler: StreamEventHandler) -> Result<(), AudioIoError> {
        let mut watcher = lock(&self.watcher);
        // Unregister and drain the previous handler before the new one starts.
        *watcher = None;
        *watcher = Some(Watcher::start(handler)?);
        Ok(())
    }
}

/// System object properties [`MacHal::watch_devices`] listens to.
const WATCHED: [AudioObjectPropertySelector; 3] = [
    kAudioHardwarePropertyDevices,
    kAudioHardwarePropertyDefaultInputDevice,
    kAudioHardwarePropertyDefaultOutputDevice,
];

/// System listener hubs by key (the listeners' client data), see [`super::listeners`].
static SYSTEM_WATCHES: Listeners<EventHub> = Listeners::new();

/// Device-set listeners on the system object, delivering through a dispatcher thread.
#[derive(Debug)]
struct Watcher {
    /// The `SYSTEM_WATCHES` key of the hub.
    key: usize,
    registered: Vec<AudioObjectPropertySelector>,
    _dispatcher: EventDispatcher,
}

impl Watcher {
    fn start(handler: StreamEventHandler) -> Result<Self, AudioIoError> {
        let hub = Arc::new(EventHub::default());
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler)?;
        let mut watcher = Self {
            key: SYSTEM_WATCHES.register(hub),
            registered: Vec::new(),
            _dispatcher: dispatcher,
        };
        for selector in WATCHED {
            let address = address(selector, kAudioObjectPropertyScopeGlobal);
            // SAFETY: the client data is a key, not a pointer; the listener looks it up.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    SYSTEM,
                    NonNull::from(&address),
                    Some(system_listener),
                    super::stream::key_data(watcher.key),
                )
            };
            check(status, "AudioObjectAddPropertyListener")?;
            watcher.registered.push(selector);
        }
        Ok(watcher)
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        for &selector in &self.registered {
            let address = address(selector, kAudioObjectPropertyScopeGlobal);
            // SAFETY: removes the listener `start` added with the same address, procedure and
            // client data.
            let _ = unsafe {
                AudioObjectRemovePropertyListener(
                    SYSTEM,
                    NonNull::from(&address),
                    Some(system_listener),
                    super::stream::key_data(self.key),
                )
            };
        }
        // A call still running keeps its own clone; later ones find nothing. The dispatcher
        // field drops after this.
        drop(SYSTEM_WATCHES.unregister(self.key));
    }
}

/// System object listener: runs on a HAL notification thread (not the IO thread) and only
/// queues events for the dispatcher.
#[allow(non_upper_case_globals)] // the HAL's selector names in patterns
unsafe extern "C-unwind" fn system_listener(
    _object: AudioObjectID,
    count: u32,
    addresses: NonNull<AudioObjectPropertyAddress>,
    client: *mut c_void,
) -> i32 {
    let Some(hub) = SYSTEM_WATCHES.get(client.addr()) else {
        // The watcher is gone: a late call.
        return 0;
    };
    // SAFETY: the HAL passes `count` addresses.
    let addresses =
        unsafe { core::slice::from_raw_parts(addresses.as_ptr().cast_const(), count as usize) };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        for changed in addresses {
            let event = match changed.mSelector {
                kAudioHardwarePropertyDevices => StreamEvent::DevicesChanged,
                kAudioHardwarePropertyDefaultInputDevice => StreamEvent::DefaultDeviceChanged {
                    input: true,
                    output: false,
                },
                kAudioHardwarePropertyDefaultOutputDevice => StreamEvent::DefaultDeviceChanged {
                    input: false,
                    output: true,
                },
                _ => continue,
            };
            hub.post(event);
        }
    }));
    0
}
