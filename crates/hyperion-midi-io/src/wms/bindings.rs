#![allow(
    non_snake_case,
    non_upper_case_globals,
    non_camel_case_types,
    dead_code,
    clippy::all
)]

windows_core::imp::define_interface!(
    IMidi1PortNameTableEntry,
    IMidi1PortNameTableEntry_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040016000
);
impl windows_core::RuntimeType for IMidi1PortNameTableEntry {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidi1PortNameTableEntry_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Group: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Flow: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut Midi1PortFlow,
    ) -> windows_core::HRESULT,
    pub CustomName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LegacyCompatibleName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub NewStyleName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiApiStatics,
    IMidiApiStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010000000
);
impl windows_core::RuntimeType for IMidiApiStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiApiStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub EnsureServiceAvailable:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub GetCurrentlySelectedApiMode: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiApiMode,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiApiStatics2,
    IMidiApiStatics2_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010000002
);
impl windows_core::RuntimeType for IMidiApiStatics2 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiApiStatics2_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsSystemProvided:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiClockStatics,
    IMidiClockStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010004000
);
impl windows_core::RuntimeType for IMidiClockStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiClockStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Now: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub TimestampConstantSendImmediately:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub TimestampConstantMessageQueueMaximumFutureTicks:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub TimestampFrequency:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub ConvertTimestampTicksToNanoseconds:
        unsafe extern "system" fn(*mut core::ffi::c_void, u64, *mut f64) -> windows_core::HRESULT,
    pub ConvertTimestampTicksToMicroseconds:
        unsafe extern "system" fn(*mut core::ffi::c_void, u64, *mut f64) -> windows_core::HRESULT,
    pub ConvertTimestampTicksToMilliseconds:
        unsafe extern "system" fn(*mut core::ffi::c_void, u64, *mut f64) -> windows_core::HRESULT,
    pub ConvertTimestampTicksToSeconds:
        unsafe extern "system" fn(*mut core::ffi::c_void, u64, *mut f64) -> windows_core::HRESULT,
    pub OffsetTimestampByTicks: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        i64,
        *mut u64,
    ) -> windows_core::HRESULT,
    pub OffsetTimestampByMicroseconds: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        i64,
        *mut u64,
    ) -> windows_core::HRESULT,
    pub OffsetTimestampByMilliseconds: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        i64,
        *mut u64,
    ) -> windows_core::HRESULT,
    pub OffsetTimestampBySeconds: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        i64,
        *mut u64,
    ) -> windows_core::HRESULT,
    pub GetCurrentSystemTimerInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiSystemTimerSettings,
    ) -> windows_core::HRESULT,
    pub BeginLowLatencySystemTimerPeriod:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub EndLowLatencySystemTimerPeriod:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDeclaredDeviceIdentity,
    IMidiDeclaredDeviceIdentity_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040011000
);
impl windows_core::RuntimeType for IMidiDeclaredDeviceIdentity {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDeclaredDeviceIdentity_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsReadOnly:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SystemExclusiveId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut u32,
        *mut *mut u8,
    ) -> windows_core::HRESULT,
    pub SetSystemExclusiveId:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8, u8, u8) -> windows_core::HRESULT,
    pub DeviceFamilyLsb:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub DeviceFamilyMsb:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetDeviceFamily:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8, u8) -> windows_core::HRESULT,
    pub DeviceFamilyModelNumberLsb:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub DeviceFamilyModelNumberMsb:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetDeviceFamilyModelNumber:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8, u8) -> windows_core::HRESULT,
    pub SoftwareRevisionLevel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut u32,
        *mut *mut u8,
    ) -> windows_core::HRESULT,
    pub SetSoftwareRevisionLevel:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8, u8, u8, u8) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDeclaredDeviceIdentityFactory,
    IMidiDeclaredDeviceIdentityFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0040011000
);
impl windows_core::RuntimeType for IMidiDeclaredDeviceIdentityFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDeclaredDeviceIdentityFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u8,
        u8,
        u8,
        u8,
        u8,
        u8,
        u8,
        u8,
        u8,
        u8,
        u8,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDeclaredEndpointInfo,
    IMidiDeclaredEndpointInfo_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040012000
);
impl windows_core::RuntimeType for IMidiDeclaredEndpointInfo {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDeclaredEndpointInfo_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsReadOnly:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ProductInstanceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetProductInstanceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SupportsMidi10Protocol:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSupportsMidi10Protocol:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub SupportsMidi20Protocol:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSupportsMidi20Protocol:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub SupportsReceivingJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSupportsReceivingJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub SupportsSendingJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSupportsSendingJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub HasStaticFunctionBlocks:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetHasStaticFunctionBlocks:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub DeclaredFunctionBlockCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetDeclaredFunctionBlockCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
    pub SpecificationVersionMajor:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetSpecificationVersionMajor:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
    pub SpecificationVersionMinor:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetSpecificationVersionMinor:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDeclaredEndpointInfoFactory,
    IMidiDeclaredEndpointInfoFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0040012000
);
impl windows_core::RuntimeType for IMidiDeclaredEndpointInfoFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDeclaredEndpointInfoFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        bool,
        bool,
        bool,
        bool,
        bool,
        u8,
        u8,
        u8,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDeclaredStreamConfiguration,
    IMidiDeclaredStreamConfiguration_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040013000
);
impl windows_core::RuntimeType for IMidiDeclaredStreamConfiguration {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDeclaredStreamConfiguration_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsReadOnly:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub Protocol: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiProtocol,
    ) -> windows_core::HRESULT,
    pub SetProtocol:
        unsafe extern "system" fn(*mut core::ffi::c_void, MidiProtocol) -> windows_core::HRESULT,
    pub ReceiveJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetReceiveJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub SendJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSendJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDeclaredStreamConfigurationFactory,
    IMidiDeclaredStreamConfigurationFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0040013000
);
impl windows_core::RuntimeType for IMidiDeclaredStreamConfigurationFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDeclaredStreamConfigurationFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiProtocol,
        bool,
        bool,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiDiagnosticsStatics,
    IMidiDiagnosticsStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0030001000
);
impl windows_core::RuntimeType for IMidiDiagnosticsStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiDiagnosticsStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub DiagnosticsLoopbackAEndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    )
        -> windows_core::HRESULT,
    pub DiagnosticsLoopbackBEndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    )
        -> windows_core::HRESULT,
    pub PingService: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u8,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub PingService2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u8,
        u32,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointConnection,
    IMidiEndpointConnection_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010006000
);
impl windows_core::RuntimeType for IMidiEndpointConnection {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointConnection_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub LogMessageDataValidationErrorDetails:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetLogMessageDataValidationErrorDetails:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub Open: unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub MessageProcessingPlugins: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub AddMessageProcessingPlugin: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut MidiMessageProcessingPluginAddResult,
    ) -> windows_core::HRESULT,
    pub RemoveMessageProcessingPlugin: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub SendSingleMessagePacket: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageStruct: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u8,
        &MidiMessageStruct,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageWordArray: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u8,
        u32,
        *const u32,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageWords: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageWords2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageWords3: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        u32,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageWords4: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        u32,
        u32,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendSingleMessageBuffer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u8,
        *mut core::ffi::c_void,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendMultipleMessagesWordList: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        *mut core::ffi::c_void,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendMultipleMessagesWordArray: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        u32,
        *const u32,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendMultipleMessagesPacketList: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendMultipleMessagesStructList: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        *mut core::ffi::c_void,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendMultipleMessagesStructArray: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        u32,
        *const MidiMessageStruct,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub SendMultipleMessagesBuffer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        *mut core::ffi::c_void,
        *mut MidiSendMessageResults,
    ) -> windows_core::HRESULT,
    pub GetSupportedMaxMidiWordsPerTransmission:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointConnectionSettings,
    IMidiEndpointConnectionSettings_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010007000
);
impl windows_core::RuntimeType for IMidiEndpointConnectionSettings {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointConnectionSettings_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub WaitForEndpointReceiptOnSend:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub AutoReconnect:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointConnectionSettingsFactory,
    IMidiEndpointConnectionSettingsFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0010007000
);
impl windows_core::RuntimeType for IMidiEndpointConnectionSettingsFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointConnectionSettingsFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        bool,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        bool,
        bool,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointConnectionSource,
    IMidiEndpointConnectionSource_Vtbl,
    0x8087b303_0519_c0de_31d1_cc001000f030
);
impl windows_core::RuntimeType for IMidiEndpointConnectionSource {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
windows_core::imp::interface_hierarchy!(
    IMidiEndpointConnectionSource,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl IMidiEndpointConnectionSource {
    pub fn EndpointDeviceDisconnected<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    IMidiEndpointConnectionSource,
                    windows_core::IInspectable,
                >,
            >,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).EndpointDeviceDisconnected)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveEndpointDeviceDisconnected(&self, token: i64) -> windows_core::Result<()> {
        let this = self;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveEndpointDeviceDisconnected)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn EndpointDeviceReconnected<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    IMidiEndpointConnectionSource,
                    windows_core::IInspectable,
                >,
            >,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).EndpointDeviceReconnected)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveEndpointDeviceReconnected(&self, token: i64) -> windows_core::Result<()> {
        let this = self;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveEndpointDeviceReconnected)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn Tag(&self) -> Option<windows_core::IInspectable> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Tag)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetTag<P0>(&self, value: P0)
    where
        P0: windows_core::Param<windows_core::IInspectable>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTag)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ConnectionId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConnectionId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ConnectedEndpointDeviceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConnectedEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Settings(&self) -> Option<MidiEndpointConnectionSettings> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Settings)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn IsOpen(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsOpen)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
}
impl windows_core::RuntimeName for IMidiEndpointConnectionSource {
    const NAME: &'static str = "Windows.Devices.Midi2.IMidiEndpointConnectionSource";
}
pub trait IMidiEndpointConnectionSource_Impl: windows_core::IUnknownImpl {
    fn EndpointDeviceDisconnected(
        &self,
        handler: windows_core::Ref<
            windows::Foundation::TypedEventHandler<
                IMidiEndpointConnectionSource,
                windows_core::IInspectable,
            >,
        >,
    ) -> windows_core::Result<i64>;
    fn RemoveEndpointDeviceDisconnected(&self, token: i64) -> windows_core::Result<()>;
    fn EndpointDeviceReconnected(
        &self,
        handler: windows_core::Ref<
            windows::Foundation::TypedEventHandler<
                IMidiEndpointConnectionSource,
                windows_core::IInspectable,
            >,
        >,
    ) -> windows_core::Result<i64>;
    fn RemoveEndpointDeviceReconnected(&self, token: i64) -> windows_core::Result<()>;
    fn Tag(&self) -> Option<windows_core::IInspectable>;
    fn SetTag(&self, value: windows_core::Ref<windows_core::IInspectable>);
    fn ConnectionId(&self) -> windows_core::GUID;
    fn ConnectedEndpointDeviceId(&self) -> windows_core::HSTRING;
    fn Settings(&self) -> Option<MidiEndpointConnectionSettings>;
    fn IsOpen(&self) -> bool;
}
impl IMidiEndpointConnectionSource_Vtbl {
    pub const fn new<Identity: IMidiEndpointConnectionSource_Impl, const OFFSET: isize>() -> Self {
        unsafe extern "system" fn EndpointDeviceDisconnected<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            handler: *mut core::ffi::c_void,
            result__: *mut i64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                match IMidiEndpointConnectionSource_Impl::EndpointDeviceDisconnected(
                    this,
                    core::mem::transmute_copy(&handler),
                ) {
                    Ok(ok__) => {
                        result__.write(core::mem::transmute_copy(&ok__));
                        windows_core::HRESULT(0)
                    }
                    Err(err) => err.into(),
                }
            }
        }
        unsafe extern "system" fn RemoveEndpointDeviceDisconnected<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            token: i64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointConnectionSource_Impl::RemoveEndpointDeviceDisconnected(this, token)
                    .into()
            }
        }
        unsafe extern "system" fn EndpointDeviceReconnected<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            handler: *mut core::ffi::c_void,
            result__: *mut i64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                match IMidiEndpointConnectionSource_Impl::EndpointDeviceReconnected(
                    this,
                    core::mem::transmute_copy(&handler),
                ) {
                    Ok(ok__) => {
                        result__.write(core::mem::transmute_copy(&ok__));
                        windows_core::HRESULT(0)
                    }
                    Err(err) => err.into(),
                }
            }
        }
        unsafe extern "system" fn RemoveEndpointDeviceReconnected<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            token: i64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointConnectionSource_Impl::RemoveEndpointDeviceReconnected(this, token)
                    .into()
            }
        }
        unsafe extern "system" fn Tag<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointConnectionSource_Impl::Tag(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn SetTag<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            value: *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointConnectionSource_Impl::SetTag(this, core::mem::transmute_copy(&value));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn ConnectionId<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut windows_core::GUID,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointConnectionSource_Impl::ConnectionId(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn ConnectedEndpointDeviceId<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointConnectionSource_Impl::ConnectedEndpointDeviceId(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn Settings<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointConnectionSource_Impl::Settings(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn IsOpen<
            Identity: IMidiEndpointConnectionSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut bool,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointConnectionSource_Impl::IsOpen(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        Self {
            base__: windows_core::IInspectable_Vtbl::new::<
                Identity,
                IMidiEndpointConnectionSource,
                OFFSET,
            >(),
            EndpointDeviceDisconnected: EndpointDeviceDisconnected::<Identity, OFFSET>,
            RemoveEndpointDeviceDisconnected: RemoveEndpointDeviceDisconnected::<Identity, OFFSET>,
            EndpointDeviceReconnected: EndpointDeviceReconnected::<Identity, OFFSET>,
            RemoveEndpointDeviceReconnected: RemoveEndpointDeviceReconnected::<Identity, OFFSET>,
            Tag: Tag::<Identity, OFFSET>,
            SetTag: SetTag::<Identity, OFFSET>,
            ConnectionId: ConnectionId::<Identity, OFFSET>,
            ConnectedEndpointDeviceId: ConnectedEndpointDeviceId::<Identity, OFFSET>,
            Settings: Settings::<Identity, OFFSET>,
            IsOpen: IsOpen::<Identity, OFFSET>,
        }
    }
    pub fn matches(iid: &windows_core::GUID) -> bool {
        iid == &<IMidiEndpointConnectionSource as windows_core::Interface>::IID
    }
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointConnectionSource_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub EndpointDeviceDisconnected: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut i64,
    ) -> windows_core::HRESULT,
    pub RemoveEndpointDeviceDisconnected:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
    pub EndpointDeviceReconnected: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut i64,
    ) -> windows_core::HRESULT,
    pub RemoveEndpointDeviceReconnected:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
    pub Tag: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetTag: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ConnectionId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub ConnectedEndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Settings: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub IsOpen:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointConnectionStatics,
    IMidiEndpointConnectionStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010006000
);
impl windows_core::RuntimeType for IMidiEndpointConnectionStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointConnectionStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub GetDeviceSelector: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SendMessageSucceeded: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiSendMessageResults,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub SendMessageFailed: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiSendMessageResults,
        *mut bool,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointDeviceInformation,
    IMidiEndpointDeviceInformation_Vtbl,
    0x8087b303_0519_c0de_31d1_dd004000a000
);
impl windows_core::RuntimeType for IMidiEndpointDeviceInformation {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointDeviceInformation_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub EndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ContainerId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub DeviceInstanceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub EndpointPurpose: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiEndpointDevicePurpose,
    ) -> windows_core::HRESULT,
    pub GetDeclaredEndpointInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeclaredEndpointInfoLastUpdateTime: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows::Foundation::DateTime,
    ) -> windows_core::HRESULT,
    pub GetDeclaredDeviceIdentity: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeclaredDeviceIdentityLastUpdateTime: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows::Foundation::DateTime,
    )
        -> windows_core::HRESULT,
    pub GetDeclaredStreamConfiguration: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeclaredStreamConfigurationLastUpdateTime:
        unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut windows::Foundation::DateTime,
        ) -> windows_core::HRESULT,
    pub GetDeclaredFunctionBlocks: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeclaredFunctionBlocksLastUpdateTime: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows::Foundation::DateTime,
    )
        -> windows_core::HRESULT,
    pub GetGroupTerminalBlocks: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetUserSuppliedInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetTransportSuppliedInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ParentDeviceInstanceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetParentDeviceInformation: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetContainerDeviceInformation: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Properties: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetNameTable: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Midi1PortNamingApproach: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut Midi1PortNamingApproach,
    ) -> windows_core::HRESULT,
    pub IsMuted:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub IsEndpointDiscoveryComplete:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointDeviceInformationStatics,
    IMidiEndpointDeviceInformationStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee004000a000
);
impl windows_core::RuntimeType for IMidiEndpointDeviceInformationStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointDeviceInformationStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateFromEndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FindAll: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FindAll2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiEndpointDeviceInformationSortOrder,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FindAll3: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiEndpointDeviceInformationSortOrder,
        MidiEndpointDeviceInformationFilters,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FindAllForContainer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        windows_core::GUID,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub EndpointInterfaceClass: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub GetAdditionalPropertiesList: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeviceMatchesFilter: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        MidiEndpointDeviceInformationFilters,
        *mut bool,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointMessageProcessingPlugin,
    IMidiEndpointMessageProcessingPlugin_Vtbl,
    0x8087b303_0519_c0de_31d1_cc001000f040
);
impl windows_core::RuntimeType for IMidiEndpointMessageProcessingPlugin {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
windows_core::imp::interface_hierarchy!(
    IMidiEndpointMessageProcessingPlugin,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl IMidiEndpointMessageProcessingPlugin {
    pub fn PluginId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PluginId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PluginName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PluginName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetPluginName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetPluginName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PluginTag(&self) -> Option<windows_core::IInspectable> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PluginTag)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetPluginTag<P0>(&self, value: P0)
    where
        P0: windows_core::Param<windows_core::IInspectable>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetPluginTag)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn IsEnabled(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsEnabled)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetIsEnabled(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetIsEnabled)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Initialize<P0>(&self, endpointconnection: P0)
    where
        P0: windows_core::Param<IMidiEndpointConnectionSource>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).Initialize)(
                windows_core::Interface::as_raw(this),
                endpointconnection.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn OnEndpointConnectionOpened(&self) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).OnEndpointConnectionOpened)(
                windows_core::Interface::as_raw(this),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ProcessIncomingMessage<P0>(
        &self,
        args: P0,
        skipfurtherlisteners: &mut bool,
        skipmainmessagereceivedevent: &mut bool,
    ) where
        P0: windows_core::Param<MidiMessageReceivedEventArgs>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).ProcessIncomingMessage)(
                windows_core::Interface::as_raw(this),
                args.param().abi(),
                skipfurtherlisteners,
                skipmainmessagereceivedevent,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Cleanup(&self) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).Cleanup)(
                windows_core::Interface::as_raw(this),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
}
impl windows_core::RuntimeName for IMidiEndpointMessageProcessingPlugin {
    const NAME: &'static str = "Windows.Devices.Midi2.IMidiEndpointMessageProcessingPlugin";
}
pub trait IMidiEndpointMessageProcessingPlugin_Impl: windows_core::IUnknownImpl {
    fn PluginId(&self) -> windows_core::GUID;
    fn PluginName(&self) -> windows_core::HSTRING;
    fn SetPluginName(&self, value: &windows_core::HSTRING);
    fn PluginTag(&self) -> Option<windows_core::IInspectable>;
    fn SetPluginTag(&self, value: windows_core::Ref<windows_core::IInspectable>);
    fn IsEnabled(&self) -> bool;
    fn SetIsEnabled(&self, value: bool);
    fn Initialize(&self, endpointConnection: windows_core::Ref<IMidiEndpointConnectionSource>);
    fn OnEndpointConnectionOpened(&self);
    fn ProcessIncomingMessage(
        &self,
        args: windows_core::Ref<MidiMessageReceivedEventArgs>,
        skipFurtherListeners: &mut bool,
        skipMainMessageReceivedEvent: &mut bool,
    );
    fn Cleanup(&self);
}
impl IMidiEndpointMessageProcessingPlugin_Vtbl {
    pub const fn new<Identity: IMidiEndpointMessageProcessingPlugin_Impl, const OFFSET: isize>()
    -> Self {
        unsafe extern "system" fn PluginId<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut windows_core::GUID,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointMessageProcessingPlugin_Impl::PluginId(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn PluginName<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointMessageProcessingPlugin_Impl::PluginName(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn SetPluginName<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            value: *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::SetPluginName(
                    this,
                    core::mem::transmute(&value),
                );
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn PluginTag<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointMessageProcessingPlugin_Impl::PluginTag(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn SetPluginTag<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            value: *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::SetPluginTag(
                    this,
                    core::mem::transmute_copy(&value),
                );
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn IsEnabled<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut bool,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiEndpointMessageProcessingPlugin_Impl::IsEnabled(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn SetIsEnabled<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            value: bool,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::SetIsEnabled(this, value);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn Initialize<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            endpointconnection: *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::Initialize(
                    this,
                    core::mem::transmute_copy(&endpointconnection),
                );
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn OnEndpointConnectionOpened<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::OnEndpointConnectionOpened(this);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn ProcessIncomingMessage<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            args: *mut core::ffi::c_void,
            skipfurtherlisteners: *mut bool,
            skipmainmessagereceivedevent: *mut bool,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::ProcessIncomingMessage(
                    this,
                    core::mem::transmute_copy(&args),
                    core::mem::transmute_copy(&skipfurtherlisteners),
                    core::mem::transmute_copy(&skipmainmessagereceivedevent),
                );
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn Cleanup<
            Identity: IMidiEndpointMessageProcessingPlugin_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiEndpointMessageProcessingPlugin_Impl::Cleanup(this);
                windows_core::HRESULT(0)
            }
        }
        Self {
            base__: windows_core::IInspectable_Vtbl::new::<
                Identity,
                IMidiEndpointMessageProcessingPlugin,
                OFFSET,
            >(),
            PluginId: PluginId::<Identity, OFFSET>,
            PluginName: PluginName::<Identity, OFFSET>,
            SetPluginName: SetPluginName::<Identity, OFFSET>,
            PluginTag: PluginTag::<Identity, OFFSET>,
            SetPluginTag: SetPluginTag::<Identity, OFFSET>,
            IsEnabled: IsEnabled::<Identity, OFFSET>,
            SetIsEnabled: SetIsEnabled::<Identity, OFFSET>,
            Initialize: Initialize::<Identity, OFFSET>,
            OnEndpointConnectionOpened: OnEndpointConnectionOpened::<Identity, OFFSET>,
            ProcessIncomingMessage: ProcessIncomingMessage::<Identity, OFFSET>,
            Cleanup: Cleanup::<Identity, OFFSET>,
        }
    }
    pub fn matches(iid: &windows_core::GUID) -> bool {
        iid == &<IMidiEndpointMessageProcessingPlugin as windows_core::Interface>::IID
    }
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointMessageProcessingPlugin_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub PluginId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub PluginName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetPluginName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub PluginTag: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetPluginTag: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub IsEnabled:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetIsEnabled:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub Initialize: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub OnEndpointConnectionOpened:
        unsafe extern "system" fn(*mut core::ffi::c_void) -> windows_core::HRESULT,
    pub ProcessIncomingMessage: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub Cleanup: unsafe extern "system" fn(*mut core::ffi::c_void) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointTransportSuppliedInfo,
    IMidiEndpointTransportSuppliedInfo_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040014000
);
impl windows_core::RuntimeType for IMidiEndpointTransportSuppliedInfo {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointTransportSuppliedInfo_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsReadOnly:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Description: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetDescription: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SerialNumber: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetSerialNumber: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub VendorId:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub SetVendorId:
        unsafe extern "system" fn(*mut core::ffi::c_void, u16) -> windows_core::HRESULT,
    pub ProductId:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub SetProductId:
        unsafe extern "system" fn(*mut core::ffi::c_void, u16) -> windows_core::HRESULT,
    pub ManufacturerName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetManufacturerName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SupportsMultiClient:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSupportsMultiClient:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub NativeDataFormat: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiEndpointNativeDataFormat,
    ) -> windows_core::HRESULT,
    pub SetNativeDataFormat: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiEndpointNativeDataFormat,
    ) -> windows_core::HRESULT,
    pub TransportId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub SetTransportId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub TransportCode: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetTransportCode: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DriverDeviceInterfaceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetDriverDeviceInterfaceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointTransportSuppliedInfoFactory,
    IMidiEndpointTransportSuppliedInfoFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0040014000
);
impl windows_core::RuntimeType for IMidiEndpointTransportSuppliedInfoFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointTransportSuppliedInfoFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        u16,
        u16,
        *mut core::ffi::c_void,
        bool,
        MidiEndpointNativeDataFormat,
        windows_core::GUID,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointUserSuppliedInfo,
    IMidiEndpointUserSuppliedInfo_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040015000
);
impl windows_core::RuntimeType for IMidiEndpointUserSuppliedInfo {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointUserSuppliedInfo_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsReadOnly:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Description: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetDescription: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ImageFileName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetImageFileName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub RequiresNoteOffTranslation:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetRequiresNoteOffTranslation:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub RecommendedControlChangeAutomationIntervalMilliseconds:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub SetRecommendedControlChangeAutomationIntervalMilliseconds:
        unsafe extern "system" fn(*mut core::ffi::c_void, u16) -> windows_core::HRESULT,
    pub SupportsMidiPolyphonicExpression:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSupportsMidiPolyphonicExpression:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub CustomMidiOutgoingLatencyTicks:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut i64) -> windows_core::HRESULT,
    pub SetCustomMidiOutgoingLatencyTicks:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
    pub UseCustomMidiOutgoingLatencyTicksForScheduling:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetUseCustomMidiOutgoingLatencyTicksForScheduling:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub CalculatedMidiOutgoingLatencyTicks:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut i64) -> windows_core::HRESULT,
    pub SetCalculatedMidiOutgoingLatencyTicks:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiEndpointUserSuppliedInfoFactory,
    IMidiEndpointUserSuppliedInfoFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0040015000
);
impl windows_core::RuntimeType for IMidiEndpointUserSuppliedInfoFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiEndpointUserSuppliedInfoFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        bool,
        u16,
        bool,
        i64,
        bool,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiFunctionBlock,
    IMidiFunctionBlock_Vtbl,
    0x8087b303_0519_c0de_31d1_dd004000f000
);
impl windows_core::RuntimeType for IMidiFunctionBlock {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiFunctionBlock_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsReadOnly:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub Number: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetNumber: unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub IsActive:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetIsActive:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub Direction: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiFunctionBlockDirection,
    ) -> windows_core::HRESULT,
    pub SetDirection: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiFunctionBlockDirection,
    ) -> windows_core::HRESULT,
    pub UIHint: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiFunctionBlockUIHint,
    ) -> windows_core::HRESULT,
    pub SetUIHint: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiFunctionBlockUIHint,
    ) -> windows_core::HRESULT,
    pub RepresentsMidi10Connection: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiFunctionBlockRepresentsMidi10Connection,
    ) -> windows_core::HRESULT,
    pub SetRepresentsMidi10Connection: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        MidiFunctionBlockRepresentsMidi10Connection,
    ) -> windows_core::HRESULT,
    pub FirstGroup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetFirstGroup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GroupCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetGroupCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
    pub IncludesGroup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub MidiCIMessageVersionFormat:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetMidiCIMessageVersionFormat:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
    pub MaxSystemExclusive8Streams:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetMaxSystemExclusive8Streams:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiFunctionBlockStatics,
    IMidiFunctionBlockStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee004000f000
);
impl windows_core::RuntimeType for IMidiFunctionBlockStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiFunctionBlockStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub ShortLabel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ShortLabelPlural: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LongLabel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LongLabelPlural: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiGroup,
    IMidiGroup_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010002000
);
impl windows_core::RuntimeType for IMidiGroup {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiGroup_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Index: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub SetIndex: unsafe extern "system" fn(*mut core::ffi::c_void, u8) -> windows_core::HRESULT,
    pub DisplayValue:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiGroupFactory,
    IMidiGroupFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0010002000
);
impl windows_core::RuntimeType for IMidiGroupFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiGroupFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u8,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiGroupStatics,
    IMidiGroupStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010002000
);
impl windows_core::RuntimeType for IMidiGroupStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiGroupStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub ShortLabel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ShortLabelPlural: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LongLabel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LongLabelPlural: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub IsValidIndex:
        unsafe extern "system" fn(*mut core::ffi::c_void, u8, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiGroupTerminalBlock,
    IMidiGroupTerminalBlock_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0040010000
);
impl windows_core::RuntimeType for IMidiGroupTerminalBlock {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiGroupTerminalBlock_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Number: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Direction: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiGroupTerminalBlockDirection,
    ) -> windows_core::HRESULT,
    pub Protocol: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiGroupTerminalBlockProtocol,
    ) -> windows_core::HRESULT,
    pub FirstGroup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GroupCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u8) -> windows_core::HRESULT,
    pub IncludesGroup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub MaxDeviceInputBandwidthIn4KBitsPerSecondUnits:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub MaxDeviceOutputBandwidthIn4KBitsPerSecondUnits:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub CalculatedMaxDeviceInputBandwidthBitsPerSecond:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub CalculatedMaxDeviceOutputBandwidthBitsPerSecond:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub AsEquivalentFunctionBlock: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiGroupTerminalBlockStatics,
    IMidiGroupTerminalBlockStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0040010000
);
impl windows_core::RuntimeType for IMidiGroupTerminalBlockStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiGroupTerminalBlockStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub ShortLabel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ShortLabelPlural: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LongLabel: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub LongLabelPlural: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage128,
    IMidiMessage128_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010005128
);
impl windows_core::RuntimeType for IMidiMessage128 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage128_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Word0: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord0: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
    pub Word1: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord1: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
    pub Word2: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord2: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
    pub Word3: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord3: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage128Factory,
    IMidiMessage128Factory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0010005128
);
impl windows_core::RuntimeType for IMidiMessage128Factory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage128Factory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        u32,
        u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance3: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        *const u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage128Statics,
    IMidiMessage128Statics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010005128
);
impl windows_core::RuntimeType for IMidiMessage128Statics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage128Statics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateFromStruct: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        MidiMessageStruct,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage32,
    IMidiMessage32_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010005032
);
impl windows_core::RuntimeType for IMidiMessage32 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage32_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Word0: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord0: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage32Factory,
    IMidiMessage32Factory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0010005032
);
impl windows_core::RuntimeType for IMidiMessage32Factory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage32Factory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage32Statics,
    IMidiMessage32Statics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010005032
);
impl windows_core::RuntimeType for IMidiMessage32Statics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage32Statics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateFromStruct: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        MidiMessageStruct,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage64,
    IMidiMessage64_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010005064
);
impl windows_core::RuntimeType for IMidiMessage64 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage64_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Word0: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord0: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
    pub Word1: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord1: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage64Factory,
    IMidiMessage64Factory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0010005064
);
impl windows_core::RuntimeType for IMidiMessage64Factory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage64Factory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance3: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        *const u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage64Statics,
    IMidiMessage64Statics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010005064
);
impl windows_core::RuntimeType for IMidiMessage64Statics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage64Statics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateFromStruct: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        MidiMessageStruct,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage96,
    IMidiMessage96_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010005096
);
impl windows_core::RuntimeType for IMidiMessage96 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage96_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Word0: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord0: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
    pub Word1: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord1: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
    pub Word2: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub SetWord2: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage96Factory,
    IMidiMessage96Factory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff0010005096
);
impl windows_core::RuntimeType for IMidiMessage96Factory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage96Factory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        u32,
        u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance3: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        u32,
        *const u32,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessage96Statics,
    IMidiMessage96Statics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010005096
);
impl windows_core::RuntimeType for IMidiMessage96Statics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessage96Statics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateFromStruct: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u64,
        MidiMessageStruct,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessageReceivedEventArgs,
    IMidiMessageReceivedEventArgs_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010008000
);
impl windows_core::RuntimeType for IMidiMessageReceivedEventArgs {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessageReceivedEventArgs_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Timestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub PacketType: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiPacketType,
    ) -> windows_core::HRESULT,
    pub MessageType: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiMessageType,
    ) -> windows_core::HRESULT,
    pub PeekFirstWord:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub GetMessagePacket: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FillWords: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut u32,
        *mut u32,
        *mut u32,
        *mut u32,
        *mut u8,
    ) -> windows_core::HRESULT,
    pub FillMessageStruct: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiMessageStruct,
        *mut u8,
    ) -> windows_core::HRESULT,
    pub FillMessage32: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub FillMessage64: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub FillMessage96: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub FillMessage128: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub FillWordArray: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u32,
        u32,
        *mut u32,
        *mut u8,
    ) -> windows_core::HRESULT,
    pub FillByteArray: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u32,
        u32,
        *mut u8,
        *mut u8,
    ) -> windows_core::HRESULT,
    pub FillBuffer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u32,
        *mut core::ffi::c_void,
        *mut u8,
    ) -> windows_core::HRESULT,
    pub AppendWordsToList: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut u8,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiMessageReceivedEventSource,
    IMidiMessageReceivedEventSource_Vtbl,
    0x8087b303_0519_c0de_31d1_cc001000f050
);
impl windows_core::RuntimeType for IMidiMessageReceivedEventSource {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
windows_core::imp::interface_hierarchy!(
    IMidiMessageReceivedEventSource,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl IMidiMessageReceivedEventSource {
    pub fn MessageReceived<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    IMidiMessageReceivedEventSource,
                    MidiMessageReceivedEventArgs,
                >,
            >,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).MessageReceived)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveMessageReceived(&self, token: i64) -> windows_core::Result<()> {
        let this = self;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveMessageReceived)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn GetEndpointConnectionSource(&self) -> Option<IMidiEndpointConnectionSource> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetEndpointConnectionSource)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
}
impl windows_core::RuntimeName for IMidiMessageReceivedEventSource {
    const NAME: &'static str = "Windows.Devices.Midi2.IMidiMessageReceivedEventSource";
}
pub trait IMidiMessageReceivedEventSource_Impl: windows_core::IUnknownImpl {
    fn MessageReceived(
        &self,
        handler: windows_core::Ref<
            windows::Foundation::TypedEventHandler<
                IMidiMessageReceivedEventSource,
                MidiMessageReceivedEventArgs,
            >,
        >,
    ) -> windows_core::Result<i64>;
    fn RemoveMessageReceived(&self, token: i64) -> windows_core::Result<()>;
    fn GetEndpointConnectionSource(&self) -> Option<IMidiEndpointConnectionSource>;
}
impl IMidiMessageReceivedEventSource_Vtbl {
    pub const fn new<Identity: IMidiMessageReceivedEventSource_Impl, const OFFSET: isize>() -> Self
    {
        unsafe extern "system" fn MessageReceived<
            Identity: IMidiMessageReceivedEventSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            handler: *mut core::ffi::c_void,
            result__: *mut i64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                match IMidiMessageReceivedEventSource_Impl::MessageReceived(
                    this,
                    core::mem::transmute_copy(&handler),
                ) {
                    Ok(ok__) => {
                        result__.write(core::mem::transmute_copy(&ok__));
                        windows_core::HRESULT(0)
                    }
                    Err(err) => err.into(),
                }
            }
        }
        unsafe extern "system" fn RemoveMessageReceived<
            Identity: IMidiMessageReceivedEventSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            token: i64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiMessageReceivedEventSource_Impl::RemoveMessageReceived(this, token).into()
            }
        }
        unsafe extern "system" fn GetEndpointConnectionSource<
            Identity: IMidiMessageReceivedEventSource_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiMessageReceivedEventSource_Impl::GetEndpointConnectionSource(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        Self {
            base__: windows_core::IInspectable_Vtbl::new::<
                Identity,
                IMidiMessageReceivedEventSource,
                OFFSET,
            >(),
            MessageReceived: MessageReceived::<Identity, OFFSET>,
            RemoveMessageReceived: RemoveMessageReceived::<Identity, OFFSET>,
            GetEndpointConnectionSource: GetEndpointConnectionSource::<Identity, OFFSET>,
        }
    }
    pub fn matches(iid: &windows_core::GUID) -> bool {
        iid == &<IMidiMessageReceivedEventSource as windows_core::Interface>::IID
    }
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiMessageReceivedEventSource_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub MessageReceived: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut i64,
    ) -> windows_core::HRESULT,
    pub RemoveMessageReceived:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
    pub GetEndpointConnectionSource: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiParentDeviceInformation,
    IMidiParentDeviceInformation_Vtbl,
    0x8087b303_0519_c0de_31d1_dd004001f000
);
impl windows_core::RuntimeType for IMidiParentDeviceInformation {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiParentDeviceInformation_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Id: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ContainerId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub ParentDeviceInstanceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub RelatedParentMediaDriverDeviceInstanceId:
        unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT,
    pub DriverInfPath: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DriverKey: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DriverProvider: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ServiceName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DriverVersion: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub EnumeratorName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub UsbVendorId:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub UsbProductId:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u16) -> windows_core::HRESULT,
    pub UsbSerialNumber: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub ReportedDeviceIdsHash:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiServicePingResponse,
    IMidiServicePingResponse_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0030002000
);
impl windows_core::RuntimeType for IMidiServicePingResponse {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiServicePingResponse_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub SourceId:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub Index: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub ClientSendMidiTimestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub ServiceReportedMidiTimestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub ClientReceiveMidiTimestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub ClientDeltaTimestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiServicePingResponseSummary,
    IMidiServicePingResponseSummary_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0030003000
);
impl windows_core::RuntimeType for IMidiServicePingResponseSummary {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiServicePingResponseSummary_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Success:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub FailureReason: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub TotalPingRoundTripMidiClock:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub AveragePingRoundTripMidiClock:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub Responses: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiServiceTransportPluginConfig,
    IMidiServiceTransportPluginConfig_Vtbl,
    0x8087b303_0519_c0de_31d1_cc0060006000
);
impl windows_core::RuntimeType for IMidiServiceTransportPluginConfig {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
windows_core::imp::interface_hierarchy!(
    IMidiServiceTransportPluginConfig,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl IMidiServiceTransportPluginConfig {
    pub fn TransportId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TransportId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ConfigJson(&self) -> Option<windows::Data::Json::JsonObject> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConfigJson)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
}
impl windows_core::RuntimeName for IMidiServiceTransportPluginConfig {
    const NAME: &'static str =
        "Windows.Devices.Midi2.ServiceConfig.IMidiServiceTransportPluginConfig";
}
pub trait IMidiServiceTransportPluginConfig_Impl: windows_core::IUnknownImpl {
    fn TransportId(&self) -> windows_core::GUID;
    fn ConfigJson(&self) -> Option<windows::Data::Json::JsonObject>;
}
impl IMidiServiceTransportPluginConfig_Vtbl {
    pub const fn new<Identity: IMidiServiceTransportPluginConfig_Impl, const OFFSET: isize>() -> Self
    {
        unsafe extern "system" fn TransportId<
            Identity: IMidiServiceTransportPluginConfig_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut windows_core::GUID,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiServiceTransportPluginConfig_Impl::TransportId(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn ConfigJson<
            Identity: IMidiServiceTransportPluginConfig_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiServiceTransportPluginConfig_Impl::ConfigJson(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        Self {
            base__: windows_core::IInspectable_Vtbl::new::<
                Identity,
                IMidiServiceTransportPluginConfig,
                OFFSET,
            >(),
            TransportId: TransportId::<Identity, OFFSET>,
            ConfigJson: ConfigJson::<Identity, OFFSET>,
        }
    }
    pub fn matches(iid: &windows_core::GUID) -> bool {
        iid == &<IMidiServiceTransportPluginConfig as windows_core::Interface>::IID
    }
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiServiceTransportPluginConfig_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub TransportId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub ConfigJson: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiSession,
    IMidiSession_Vtbl,
    0x8087b303_0519_c0de_31d1_dd0010009000
);
impl windows_core::RuntimeType for IMidiSession {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiSession_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub SessionId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub IsOpen:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub Connections: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateEndpointConnection: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateEndpointConnection2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DisconnectEndpointConnection: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub UpdateName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiSessionStatics,
    IMidiSessionStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee0010009000
);
impl windows_core::RuntimeType for IMidiSessionStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiSessionStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Create: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiStreamConfigRequestReceivedEventArgs,
    IMidiStreamConfigRequestReceivedEventArgs_Vtbl,
    0x8087b303_0519_c0de_31d1_dd00f0401000
);
impl windows_core::RuntimeType for IMidiStreamConfigRequestReceivedEventArgs {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiStreamConfigRequestReceivedEventArgs_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Timestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub PreferredMidiProtocol: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiProtocol,
    ) -> windows_core::HRESULT,
    pub RequestEndpointTransmitJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub RequestEndpointReceiveJitterReductionTimestamps:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiUniversalPacket,
    IMidiUniversalPacket_Vtbl,
    0x8087b303_0519_c0de_31d1_cc001000f010
);
impl windows_core::RuntimeType for IMidiUniversalPacket {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
windows_core::imp::interface_hierarchy!(
    IMidiUniversalPacket,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl IMidiUniversalPacket {
    pub fn Timestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetTimestamp(&self, value: u64) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTimestamp)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn MessageType(&self) -> MidiMessageType {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMessageType(&self, value: MidiMessageType) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMessageType)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PacketType(&self) -> MidiPacketType {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PacketType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PeekFirstWord(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PeekFirstWord)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetAllWords(&self) -> Option<windows_collections::IVector<u32>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetAllWords)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AppendAllMessageWordsToList<P0>(&self, targetlist: P0) -> u8
    where
        P0: windows_core::Param<windows_collections::IVector<u32>>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AppendAllMessageWordsToList)(
                windows_core::Interface::as_raw(this),
                targetlist.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillBuffer<P1>(&self, byteoffset: u32, buffer: P1) -> u8
    where
        P1: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillBuffer)(
                windows_core::Interface::as_raw(this),
                byteoffset,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
}
impl windows_core::RuntimeName for IMidiUniversalPacket {
    const NAME: &'static str = "Windows.Devices.Midi2.IMidiUniversalPacket";
}
pub trait IMidiUniversalPacket_Impl: windows_core::IUnknownImpl {
    fn Timestamp(&self) -> u64;
    fn SetTimestamp(&self, value: u64);
    fn MessageType(&self) -> MidiMessageType;
    fn SetMessageType(&self, value: MidiMessageType);
    fn PacketType(&self) -> MidiPacketType;
    fn PeekFirstWord(&self) -> u32;
    fn GetAllWords(&self) -> Option<windows_collections::IVector<u32>>;
    fn AppendAllMessageWordsToList(
        &self,
        targetList: windows_core::Ref<windows_collections::IVector<u32>>,
    ) -> u8;
    fn FillBuffer(
        &self,
        byteOffset: u32,
        buffer: windows_core::Ref<windows::Foundation::IMemoryBuffer>,
    ) -> u8;
}
impl IMidiUniversalPacket_Vtbl {
    pub const fn new<Identity: IMidiUniversalPacket_Impl, const OFFSET: isize>() -> Self {
        unsafe extern "system" fn Timestamp<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut u64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::Timestamp(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn SetTimestamp<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            value: u64,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiUniversalPacket_Impl::SetTimestamp(this, value);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn MessageType<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut MidiMessageType,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::MessageType(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn SetMessageType<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            value: MidiMessageType,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                IMidiUniversalPacket_Impl::SetMessageType(this, value);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn PacketType<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut MidiPacketType,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::PacketType(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn PeekFirstWord<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut u32,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::PeekFirstWord(this);
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn GetAllWords<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            result__: *mut *mut core::ffi::c_void,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::GetAllWords(this);
                result__.write(core::mem::transmute_copy(&ok__));
                core::mem::forget(ok__);
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn AppendAllMessageWordsToList<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            targetlist: *mut core::ffi::c_void,
            result__: *mut u8,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::AppendAllMessageWordsToList(
                    this,
                    core::mem::transmute_copy(&targetlist),
                );
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        unsafe extern "system" fn FillBuffer<
            Identity: IMidiUniversalPacket_Impl,
            const OFFSET: isize,
        >(
            this: *mut core::ffi::c_void,
            byteoffset: u32,
            buffer: *mut core::ffi::c_void,
            result__: *mut u8,
        ) -> windows_core::HRESULT {
            unsafe {
                let this: &Identity =
                    &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                let ok__ = IMidiUniversalPacket_Impl::FillBuffer(
                    this,
                    byteoffset,
                    core::mem::transmute_copy(&buffer),
                );
                result__.write(core::mem::transmute_copy(&ok__));
                windows_core::HRESULT(0)
            }
        }
        Self {
            base__: windows_core::IInspectable_Vtbl::new::<Identity, IMidiUniversalPacket, OFFSET>(
            ),
            Timestamp: Timestamp::<Identity, OFFSET>,
            SetTimestamp: SetTimestamp::<Identity, OFFSET>,
            MessageType: MessageType::<Identity, OFFSET>,
            SetMessageType: SetMessageType::<Identity, OFFSET>,
            PacketType: PacketType::<Identity, OFFSET>,
            PeekFirstWord: PeekFirstWord::<Identity, OFFSET>,
            GetAllWords: GetAllWords::<Identity, OFFSET>,
            AppendAllMessageWordsToList: AppendAllMessageWordsToList::<Identity, OFFSET>,
            FillBuffer: FillBuffer::<Identity, OFFSET>,
        }
    }
    pub fn matches(iid: &windows_core::GUID) -> bool {
        iid == &<IMidiUniversalPacket as windows_core::Interface>::IID
    }
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiUniversalPacket_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Timestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u64) -> windows_core::HRESULT,
    pub SetTimestamp:
        unsafe extern "system" fn(*mut core::ffi::c_void, u64) -> windows_core::HRESULT,
    pub MessageType: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiMessageType,
    ) -> windows_core::HRESULT,
    pub SetMessageType:
        unsafe extern "system" fn(*mut core::ffi::c_void, MidiMessageType) -> windows_core::HRESULT,
    pub PacketType: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut MidiPacketType,
    ) -> windows_core::HRESULT,
    pub PeekFirstWord:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> windows_core::HRESULT,
    pub GetAllWords: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub AppendAllMessageWordsToList: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut u8,
    ) -> windows_core::HRESULT,
    pub FillBuffer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        u32,
        *mut core::ffi::c_void,
        *mut u8,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiVirtualDevice,
    IMidiVirtualDevice_Vtbl,
    0x8087b303_0519_c0de_31d1_dd00f0402000
);
impl windows_core::RuntimeType for IMidiVirtualDevice {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiVirtualDevice_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub DeviceEndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub AssociationId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub FunctionBlocks: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub UpdateFunctionBlock: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub UpdateEndpointName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut bool,
    ) -> windows_core::HRESULT,
    pub IsClientEndpointInUse:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub CapabilityInquiry: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SuppressHandledMessages:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetSuppressHandledMessages:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub StreamConfigRequestReceived: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut i64,
    ) -> windows_core::HRESULT,
    pub RemoveStreamConfigRequestReceived:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
    pub ClientEndpointInUseChanged: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut i64,
    ) -> windows_core::HRESULT,
    pub RemoveClientEndpointInUseChanged:
        unsafe extern "system" fn(*mut core::ffi::c_void, i64) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiVirtualDeviceClientEndpointInUseChangedEventArgs,
    IMidiVirtualDeviceClientEndpointInUseChangedEventArgs_Vtbl,
    0x8087b303_0519_c0de_31d1_dd00f0405000
);
impl windows_core::RuntimeType for IMidiVirtualDeviceClientEndpointInUseChangedEventArgs {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiVirtualDeviceClientEndpointInUseChangedEventArgs_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsClientEndpointInUse:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiVirtualDeviceCreationConfig,
    IMidiVirtualDeviceCreationConfig_Vtbl,
    0x8087b303_0519_c0de_31d1_dd00f0403000
);
impl windows_core::RuntimeType for IMidiVirtualDeviceCreationConfig {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiVirtualDeviceCreationConfig_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub Name: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetName: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Description: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetDescription: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub Manufacturer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetManufacturer: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateOnlyUmpEndpoints:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub SetCreateOnlyUmpEndpoints:
        unsafe extern "system" fn(*mut core::ffi::c_void, bool) -> windows_core::HRESULT,
    pub AssociationId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub DeclaredDeviceIdentity: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetDeclaredDeviceIdentity: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeclaredEndpointInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetDeclaredEndpointInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub UserSuppliedInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetUserSuppliedInfo: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FunctionBlocks: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiVirtualDeviceCreationConfigFactory,
    IMidiVirtualDeviceCreationConfigFactory_Vtbl,
    0x8087b303_0519_c0de_31d1_ff00f0403000
);
impl windows_core::RuntimeType for IMidiVirtualDeviceCreationConfigFactory {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiVirtualDeviceCreationConfigFactory_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub CreateInstance: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance2: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub CreateInstance3: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IMidiVirtualDeviceManagerStatics,
    IMidiVirtualDeviceManagerStatics_Vtbl,
    0x8087b303_0519_c0de_31d1_ee00f0404000
);
impl windows_core::RuntimeType for IMidiVirtualDeviceManagerStatics {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_interface::<Self>();
}
#[repr(C)]
#[doc(hidden)]
pub struct IMidiVirtualDeviceManagerStatics_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    pub IsTransportAvailable:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut bool) -> windows_core::HRESULT,
    pub TransportId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::GUID,
    ) -> windows_core::HRESULT,
    pub CreateVirtualDevice: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetAssociatedClientEndpointDeviceId: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        windows_core::GUID,
        *mut *mut core::ffi::c_void,
    )
        -> windows_core::HRESULT,
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Midi1PortFlow(pub i32);
impl Midi1PortFlow {
    pub const MidiMessageSource: Self = Self(0i32);
    pub const MidiMessageDestination: Self = Self(1i32);
}
impl windows_core::TypeKind for Midi1PortFlow {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for Midi1PortFlow {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.Midi1PortFlow;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Midi1PortNameTableEntry(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    Midi1PortNameTableEntry,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl Midi1PortNameTableEntry {
    pub fn Group(&self) -> Option<MidiGroup> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Group)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Flow(&self) -> Midi1PortFlow {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Flow)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn CustomName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CustomName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn LegacyCompatibleName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LegacyCompatibleName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn NewStyleName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).NewStyleName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
}
impl windows_core::RuntimeType for Midi1PortNameTableEntry {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidi1PortNameTableEntry>();
}
unsafe impl windows_core::Interface for Midi1PortNameTableEntry {
    type Vtable = <IMidi1PortNameTableEntry as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidi1PortNameTableEntry as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for Midi1PortNameTableEntry {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.Midi1PortNameTableEntry";
}
unsafe impl Send for Midi1PortNameTableEntry {}
unsafe impl Sync for Midi1PortNameTableEntry {}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Midi1PortNamingApproach(pub i32);
impl Midi1PortNamingApproach {
    pub const Default: Self = Self(0i32);
    pub const UseClassicCompatible: Self = Self(1i32);
    pub const UseNewStyle: Self = Self(2i32);
    pub const UseAutomatic: Self = Self(3i32);
}
impl windows_core::TypeKind for Midi1PortNamingApproach {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for Midi1PortNamingApproach {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.Midi1PortNamingApproach;i4)",
    );
}
pub struct MidiApi;
impl MidiApi {
    pub fn EnsureServiceAvailable() -> windows_core::Result<bool> {
        Self::IMidiApiStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).EnsureServiceAvailable)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn GetCurrentlySelectedApiMode() -> windows_core::Result<MidiApiMode> {
        Self::IMidiApiStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetCurrentlySelectedApiMode)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn IsSystemProvided() -> windows_core::Result<bool> {
        Self::IMidiApiStatics2(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsSystemProvided)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    fn IMidiApiStatics<R, F: FnOnce(&IMidiApiStatics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiApi, IMidiApiStatics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    fn IMidiApiStatics2<R, F: FnOnce(&IMidiApiStatics2) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiApi, IMidiApiStatics2> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeName for MidiApi {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiApi";
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiApiMode(pub i32);
impl MidiApiMode {
    pub const FullWindowsMidiServicesMode: Self = Self(0i32);
    pub const LegacyMode: Self = Self(1i32);
    pub const HybridLegacyMode: Self = Self(2i32);
}
impl windows_core::TypeKind for MidiApiMode {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiApiMode {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::from_slice(b"enum(Windows.Devices.Midi2.MidiApiMode;i4)");
}
pub struct MidiClock;
impl MidiClock {
    pub fn Now() -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Now)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn TimestampConstantSendImmediately() -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .TimestampConstantSendImmediately)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn TimestampConstantMessageQueueMaximumFutureTicks() -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .TimestampConstantMessageQueueMaximumFutureTicks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn TimestampFrequency() -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TimestampFrequency)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn ConvertTimestampTicksToNanoseconds(timestampvalue: u64) -> windows_core::Result<f64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .ConvertTimestampTicksToNanoseconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn ConvertTimestampTicksToMicroseconds(timestampvalue: u64) -> windows_core::Result<f64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .ConvertTimestampTicksToMicroseconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn ConvertTimestampTicksToMilliseconds(timestampvalue: u64) -> windows_core::Result<f64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .ConvertTimestampTicksToMilliseconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn ConvertTimestampTicksToSeconds(timestampvalue: u64) -> windows_core::Result<f64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConvertTimestampTicksToSeconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn OffsetTimestampByTicks(timestampvalue: u64, offsetticks: i64) -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).OffsetTimestampByTicks)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                offsetticks,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn OffsetTimestampByMicroseconds(timestampvalue: u64, offsetmicroseconds: i64) -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).OffsetTimestampByMicroseconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                offsetmicroseconds,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn OffsetTimestampByMilliseconds(timestampvalue: u64, offsetmilliseconds: i64) -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).OffsetTimestampByMilliseconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                offsetmilliseconds,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn OffsetTimestampBySeconds(timestampvalue: u64, offsetseconds: i64) -> windows_core::Result<u64> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).OffsetTimestampBySeconds)(
                windows_core::Interface::as_raw(this),
                timestampvalue,
                offsetseconds,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn GetCurrentSystemTimerInfo() -> windows_core::Result<MidiSystemTimerSettings> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetCurrentSystemTimerInfo)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn BeginLowLatencySystemTimerPeriod() -> windows_core::Result<bool> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .BeginLowLatencySystemTimerPeriod)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn EndLowLatencySystemTimerPeriod() -> windows_core::Result<bool> {
        Self::IMidiClockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).EndLowLatencySystemTimerPeriod)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    fn IMidiClockStatics<R, F: FnOnce(&IMidiClockStatics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiClock, IMidiClockStatics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeName for MidiClock {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiClock";
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiDeclaredDeviceIdentity(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiDeclaredDeviceIdentity,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiDeclaredDeviceIdentity {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiDeclaredDeviceIdentity,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn IsReadOnly(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsReadOnly)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SystemExclusiveId(&self) -> windows_core::Array<u8> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::MaybeUninit::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SystemExclusiveId)(
                windows_core::Interface::as_raw(this),
                windows_core::Array::<u8>::set_abi_len(core::mem::transmute(&mut result__)),
                result__.as_mut_ptr() as *mut _ as _,
            );
            debug_assert!(hresult__.0 == 0);
            result__.assume_init()
        }
    }
    pub fn SetSystemExclusiveId(&self, byte1: u8, byte2: u8, byte3: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSystemExclusiveId)(
                windows_core::Interface::as_raw(this),
                byte1,
                byte2,
                byte3,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DeviceFamilyLsb(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceFamilyLsb)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn DeviceFamilyMsb(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceFamilyMsb)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetDeviceFamily(&self, devicefamilylsb: u8, devicefamilymsb: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDeviceFamily)(
                windows_core::Interface::as_raw(this),
                devicefamilylsb,
                devicefamilymsb,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DeviceFamilyModelNumberLsb(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceFamilyModelNumberLsb)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn DeviceFamilyModelNumberMsb(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceFamilyModelNumberMsb)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetDeviceFamilyModelNumber(
        &self,
        devicefamilymodelnumberlsb: u8,
        devicefamilymodelnumbermsb: u8,
    ) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDeviceFamilyModelNumber)(
                windows_core::Interface::as_raw(this),
                devicefamilymodelnumberlsb,
                devicefamilymodelnumbermsb,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SoftwareRevisionLevel(&self) -> windows_core::Array<u8> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::MaybeUninit::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SoftwareRevisionLevel)(
                windows_core::Interface::as_raw(this),
                windows_core::Array::<u8>::set_abi_len(core::mem::transmute(&mut result__)),
                result__.as_mut_ptr() as *mut _ as _,
            );
            debug_assert!(hresult__.0 == 0);
            result__.assume_init()
        }
    }
    pub fn SetSoftwareRevisionLevel(&self, byte1: u8, byte2: u8, byte3: u8, byte4: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSoftwareRevisionLevel)(
                windows_core::Interface::as_raw(this),
                byte1,
                byte2,
                byte3,
                byte4,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CreateInstance(
        sysexidbyte1: u8,
        sysexidbyte2: u8,
        sysexidbyte3: u8,
        devicefamilylsb: u8,
        devicefamilymsb: u8,
        devicefamilymodelnumberlsb: u8,
        devicefamilymodelnumbermsb: u8,
        softwarerevisionlevelbyte1: u8,
        softwarerevisionlevelbyte2: u8,
        softwarerevisionlevelbyte3: u8,
        softwarerevisionlevelbyte4: u8,
    ) -> windows_core::Result<MidiDeclaredDeviceIdentity> {
        Self::IMidiDeclaredDeviceIdentityFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                sysexidbyte1,
                sysexidbyte2,
                sysexidbyte3,
                devicefamilylsb,
                devicefamilymsb,
                devicefamilymodelnumberlsb,
                devicefamilymodelnumbermsb,
                softwarerevisionlevelbyte1,
                softwarerevisionlevelbyte2,
                softwarerevisionlevelbyte3,
                softwarerevisionlevelbyte4,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiDeclaredDeviceIdentityFactory<
        R,
        F: FnOnce(&IMidiDeclaredDeviceIdentityFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiDeclaredDeviceIdentity,
            IMidiDeclaredDeviceIdentityFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiDeclaredDeviceIdentity {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiDeclaredDeviceIdentity>();
}
unsafe impl windows_core::Interface for MidiDeclaredDeviceIdentity {
    type Vtable = <IMidiDeclaredDeviceIdentity as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiDeclaredDeviceIdentity as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiDeclaredDeviceIdentity {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiDeclaredDeviceIdentity";
}
unsafe impl Send for MidiDeclaredDeviceIdentity {}
unsafe impl Sync for MidiDeclaredDeviceIdentity {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiDeclaredEndpointInfo(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiDeclaredEndpointInfo,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiDeclaredEndpointInfo {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiDeclaredEndpointInfo,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn IsReadOnly(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsReadOnly)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ProductInstanceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ProductInstanceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetProductInstanceId(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetProductInstanceId)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SupportsMidi10Protocol(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SupportsMidi10Protocol)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSupportsMidi10Protocol(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSupportsMidi10Protocol)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SupportsMidi20Protocol(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SupportsMidi20Protocol)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSupportsMidi20Protocol(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSupportsMidi20Protocol)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SupportsReceivingJitterReductionTimestamps(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .SupportsReceivingJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSupportsReceivingJitterReductionTimestamps(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetSupportsReceivingJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SupportsSendingJitterReductionTimestamps(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .SupportsSendingJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSupportsSendingJitterReductionTimestamps(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetSupportsSendingJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn HasStaticFunctionBlocks(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).HasStaticFunctionBlocks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetHasStaticFunctionBlocks(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetHasStaticFunctionBlocks)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DeclaredFunctionBlockCount(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeclaredFunctionBlockCount)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetDeclaredFunctionBlockCount(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDeclaredFunctionBlockCount)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SpecificationVersionMajor(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SpecificationVersionMajor)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSpecificationVersionMajor(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSpecificationVersionMajor)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SpecificationVersionMinor(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SpecificationVersionMinor)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSpecificationVersionMinor(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSpecificationVersionMinor)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CreateInstance(
        name: &windows_core::HSTRING,
        productinstanceid: &windows_core::HSTRING,
        supportsmidi10protocol: bool,
        supportsmidi20protocol: bool,
        supportsreceivingjitterreductiontimestamps: bool,
        supportssendingjitterreductiontimestamps: bool,
        hasstaticfunctionblocks: bool,
        declaredfunctionblockcount: u8,
        specificationversionmajor: u8,
        specificationversionminor: u8,
    ) -> windows_core::Result<MidiDeclaredEndpointInfo> {
        Self::IMidiDeclaredEndpointInfoFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                core::mem::transmute_copy(productinstanceid),
                supportsmidi10protocol,
                supportsmidi20protocol,
                supportsreceivingjitterreductiontimestamps,
                supportssendingjitterreductiontimestamps,
                hasstaticfunctionblocks,
                declaredfunctionblockcount,
                specificationversionmajor,
                specificationversionminor,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiDeclaredEndpointInfoFactory<
        R,
        F: FnOnce(&IMidiDeclaredEndpointInfoFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiDeclaredEndpointInfo,
            IMidiDeclaredEndpointInfoFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiDeclaredEndpointInfo {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiDeclaredEndpointInfo>();
}
unsafe impl windows_core::Interface for MidiDeclaredEndpointInfo {
    type Vtable = <IMidiDeclaredEndpointInfo as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiDeclaredEndpointInfo as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiDeclaredEndpointInfo {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiDeclaredEndpointInfo";
}
unsafe impl Send for MidiDeclaredEndpointInfo {}
unsafe impl Sync for MidiDeclaredEndpointInfo {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiDeclaredStreamConfiguration(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiDeclaredStreamConfiguration,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiDeclaredStreamConfiguration {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiDeclaredStreamConfiguration,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn IsReadOnly(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsReadOnly)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Protocol(&self) -> MidiProtocol {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Protocol)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetProtocol(&self, value: MidiProtocol) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetProtocol)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ReceiveJitterReductionTimestamps(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .ReceiveJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetReceiveJitterReductionTimestamps(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetReceiveJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this), value
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SendJitterReductionTimestamps(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSendJitterReductionTimestamps(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetSendJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this), value
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CreateInstance(
        protocol: MidiProtocol,
        receivejitterreductiontimestamps: bool,
        sendjitterreductiontimestamps: bool,
    ) -> windows_core::Result<MidiDeclaredStreamConfiguration> {
        Self::IMidiDeclaredStreamConfigurationFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                protocol,
                receivejitterreductiontimestamps,
                sendjitterreductiontimestamps,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiDeclaredStreamConfigurationFactory<
        R,
        F: FnOnce(&IMidiDeclaredStreamConfigurationFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiDeclaredStreamConfiguration,
            IMidiDeclaredStreamConfigurationFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiDeclaredStreamConfiguration {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiDeclaredStreamConfiguration>();
}
unsafe impl windows_core::Interface for MidiDeclaredStreamConfiguration {
    type Vtable = <IMidiDeclaredStreamConfiguration as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiDeclaredStreamConfiguration as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiDeclaredStreamConfiguration {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiDeclaredStreamConfiguration";
}
unsafe impl Send for MidiDeclaredStreamConfiguration {}
unsafe impl Sync for MidiDeclaredStreamConfiguration {}
pub struct MidiDiagnostics;
impl MidiDiagnostics {
    pub fn DiagnosticsLoopbackAEndpointDeviceId() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiDiagnosticsStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .DiagnosticsLoopbackAEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn DiagnosticsLoopbackBEndpointDeviceId() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiDiagnosticsStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .DiagnosticsLoopbackBEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn PingService(pingcount: u8) -> windows_core::Result<Option<MidiServicePingResponseSummary>> {
        Self::IMidiDiagnosticsStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PingService)(
                windows_core::Interface::as_raw(this),
                pingcount,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn PingService2(
        pingcount: u8,
        timeoutmilliseconds: u32,
    ) -> windows_core::Result<Option<MidiServicePingResponseSummary>> {
        Self::IMidiDiagnosticsStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PingService2)(
                windows_core::Interface::as_raw(this),
                pingcount,
                timeoutmilliseconds,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    fn IMidiDiagnosticsStatics<
        R,
        F: FnOnce(&IMidiDiagnosticsStatics) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiDiagnostics, IMidiDiagnosticsStatics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeName for MidiDiagnostics {
    const NAME: &'static str = "Windows.Devices.Midi2.Diagnostics.MidiDiagnostics";
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiEndpointConnection(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiEndpointConnection,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiEndpointConnection,
    IMidiEndpointConnectionSource,
    IMidiMessageReceivedEventSource,
    windows::Foundation::IStringable
);
impl MidiEndpointConnection {
    pub fn LogMessageDataValidationErrorDetails(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .LogMessageDataValidationErrorDetails)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetLogMessageDataValidationErrorDetails(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetLogMessageDataValidationErrorDetails)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Open(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Open)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn MessageProcessingPlugins(
        &self,
    ) -> Option<windows_collections::IVectorView<IMidiEndpointMessageProcessingPlugin>>
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageProcessingPlugins)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AddMessageProcessingPlugin<P0>(&self, plugin: P0) -> MidiMessageProcessingPluginAddResult
    where
        P0: windows_core::Param<IMidiEndpointMessageProcessingPlugin>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AddMessageProcessingPlugin)(
                windows_core::Interface::as_raw(this),
                plugin.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn RemoveMessageProcessingPlugin(&self, id: windows_core::GUID) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).RemoveMessageProcessingPlugin)(
                windows_core::Interface::as_raw(this),
                id,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SendSingleMessagePacket<P0>(&self, message: P0) -> MidiSendMessageResults
    where
        P0: windows_core::Param<IMidiUniversalPacket>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessagePacket)(
                windows_core::Interface::as_raw(this),
                message.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageStruct(
        &self,
        timestamp: u64,
        wordcount: u8,
        message: MidiMessageStruct,
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageStruct)(
                windows_core::Interface::as_raw(this),
                timestamp,
                wordcount,
                &message,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageWordArray(
        &self,
        timestamp: u64,
        startindex: u32,
        wordcount: u8,
        words: &[u32],
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageWordArray)(
                windows_core::Interface::as_raw(this),
                timestamp,
                startindex,
                wordcount,
                words.len().try_into().unwrap(),
                words.as_ptr(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageWords(&self, timestamp: u64, word0: u32) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageWords)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageWords2(
        &self,
        timestamp: u64,
        word0: u32,
        word1: u32,
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageWords2)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                word1,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageWords3(
        &self,
        timestamp: u64,
        word0: u32,
        word1: u32,
        word2: u32,
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageWords3)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                word1,
                word2,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageWords4(
        &self,
        timestamp: u64,
        word0: u32,
        word1: u32,
        word2: u32,
        word3: u32,
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageWords4)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                word1,
                word2,
                word3,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendSingleMessageBuffer<P3>(
        &self,
        timestamp: u64,
        byteoffset: u32,
        bytecount: u8,
        buffer: P3,
    ) -> MidiSendMessageResults
    where
        P3: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendSingleMessageBuffer)(
                windows_core::Interface::as_raw(this),
                timestamp,
                byteoffset,
                bytecount,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendMultipleMessagesWordList<P1>(
        &self,
        timestamp: u64,
        words: P1,
    ) -> MidiSendMessageResults
    where
        P1: windows_core::Param<windows_collections::IIterable<u32>>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMultipleMessagesWordList)(
                windows_core::Interface::as_raw(this),
                timestamp,
                words.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendMultipleMessagesWordArray(
        &self,
        timestamp: u64,
        startindex: u32,
        wordcount: u32,
        words: &[u32],
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMultipleMessagesWordArray)(
                windows_core::Interface::as_raw(this),
                timestamp,
                startindex,
                wordcount,
                words.len().try_into().unwrap(),
                words.as_ptr(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendMultipleMessagesPacketList<P0>(&self, messages: P0) -> MidiSendMessageResults
    where
        P0: windows_core::Param<windows_collections::IIterable<IMidiUniversalPacket>>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMultipleMessagesPacketList)(
                windows_core::Interface::as_raw(this),
                messages.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendMultipleMessagesStructList<P1>(
        &self,
        timestamp: u64,
        messages: P1,
    ) -> MidiSendMessageResults
    where
        P1: windows_core::Param<windows_collections::IIterable<MidiMessageStruct>>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMultipleMessagesStructList)(
                windows_core::Interface::as_raw(this),
                timestamp,
                messages.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendMultipleMessagesStructArray(
        &self,
        timestamp: u64,
        startindex: u32,
        messagecount: u32,
        messages: &[MidiMessageStruct],
    ) -> MidiSendMessageResults {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMultipleMessagesStructArray)(
                windows_core::Interface::as_raw(this),
                timestamp,
                startindex,
                messagecount,
                messages.len().try_into().unwrap(),
                messages.as_ptr(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SendMultipleMessagesBuffer<P3>(
        &self,
        timestamp: u64,
        byteoffset: u32,
        bytecount: u32,
        buffer: P3,
    ) -> MidiSendMessageResults
    where
        P3: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMultipleMessagesBuffer)(
                windows_core::Interface::as_raw(this),
                timestamp,
                byteoffset,
                bytecount,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetSupportedMaxMidiWordsPerTransmission(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .GetSupportedMaxMidiWordsPerTransmission)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn EndpointDeviceDisconnected<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    IMidiEndpointConnectionSource,
                    windows_core::IInspectable,
                >,
            >,
    {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).EndpointDeviceDisconnected)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveEndpointDeviceDisconnected(&self, token: i64) -> windows_core::Result<()> {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self)?;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveEndpointDeviceDisconnected)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn EndpointDeviceReconnected<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    IMidiEndpointConnectionSource,
                    windows_core::IInspectable,
                >,
            >,
    {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).EndpointDeviceReconnected)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveEndpointDeviceReconnected(&self, token: i64) -> windows_core::Result<()> {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self)?;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveEndpointDeviceReconnected)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn Tag(&self) -> Option<windows_core::IInspectable> {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Tag)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetTag<P0>(&self, value: P0)
    where
        P0: windows_core::Param<windows_core::IInspectable>,
    {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTag)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ConnectionId(&self) -> windows_core::GUID {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConnectionId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ConnectedEndpointDeviceId(&self) -> windows_core::HSTRING {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConnectedEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Settings(&self) -> Option<MidiEndpointConnectionSettings> {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Settings)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn IsOpen(&self) -> bool {
        let this = &windows_core::Interface::cast::<IMidiEndpointConnectionSource>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsOpen)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetDeviceSelector() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiEndpointConnectionStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetDeviceSelector)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn SendMessageSucceeded(sendresult: MidiSendMessageResults) -> windows_core::Result<bool> {
        Self::IMidiEndpointConnectionStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMessageSucceeded)(
                windows_core::Interface::as_raw(this),
                sendresult,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn SendMessageFailed(sendresult: MidiSendMessageResults) -> windows_core::Result<bool> {
        Self::IMidiEndpointConnectionStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SendMessageFailed)(
                windows_core::Interface::as_raw(this),
                sendresult,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn MessageReceived<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    IMidiMessageReceivedEventSource,
                    MidiMessageReceivedEventArgs,
                >,
            >,
    {
        let this = &windows_core::Interface::cast::<IMidiMessageReceivedEventSource>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).MessageReceived)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveMessageReceived(&self, token: i64) -> windows_core::Result<()> {
        let this = &windows_core::Interface::cast::<IMidiMessageReceivedEventSource>(self)?;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveMessageReceived)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn GetEndpointConnectionSource(&self) -> Option<IMidiEndpointConnectionSource> {
        let this = &windows_core::Interface::cast::<IMidiMessageReceivedEventSource>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetEndpointConnectionSource)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiEndpointConnectionStatics<
        R,
        F: FnOnce(&IMidiEndpointConnectionStatics) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointConnection,
            IMidiEndpointConnectionStatics,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiEndpointConnection {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiEndpointConnection>();
}
unsafe impl windows_core::Interface for MidiEndpointConnection {
    type Vtable = <IMidiEndpointConnection as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiEndpointConnection as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiEndpointConnection {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiEndpointConnection";
}
unsafe impl Send for MidiEndpointConnection {}
unsafe impl Sync for MidiEndpointConnection {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiEndpointConnectionSettings(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiEndpointConnectionSettings,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiEndpointConnectionSettings {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointConnectionSettings,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn WaitForEndpointReceiptOnSend(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).WaitForEndpointReceiptOnSend)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn AutoReconnect(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AutoReconnect)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn CreateInstance(
        waitforendpointreceiptonsend: bool,
    ) -> windows_core::Result<MidiEndpointConnectionSettings> {
        Self::IMidiEndpointConnectionSettingsFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                waitforendpointreceiptonsend,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance2(
        waitforendpointreceiptonsend: bool,
        autoreconnect: bool,
    ) -> windows_core::Result<MidiEndpointConnectionSettings> {
        Self::IMidiEndpointConnectionSettingsFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance2)(
                windows_core::Interface::as_raw(this),
                waitforendpointreceiptonsend,
                autoreconnect,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiEndpointConnectionSettingsFactory<
        R,
        F: FnOnce(&IMidiEndpointConnectionSettingsFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointConnectionSettings,
            IMidiEndpointConnectionSettingsFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiEndpointConnectionSettings {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiEndpointConnectionSettings>();
}
unsafe impl windows_core::Interface for MidiEndpointConnectionSettings {
    type Vtable = <IMidiEndpointConnectionSettings as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiEndpointConnectionSettings as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiEndpointConnectionSettings {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiEndpointConnectionSettings";
}
unsafe impl Send for MidiEndpointConnectionSettings {}
unsafe impl Sync for MidiEndpointConnectionSettings {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiEndpointDeviceInformation(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiEndpointDeviceInformation,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiEndpointDeviceInformation,
    windows::Foundation::IStringable
);
impl MidiEndpointDeviceInformation {
    pub fn EndpointDeviceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).EndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ContainerId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ContainerId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn DeviceInstanceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceInstanceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn EndpointPurpose(&self) -> MidiEndpointDevicePurpose {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).EndpointPurpose)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetDeclaredEndpointInfo(&self) -> Option<MidiDeclaredEndpointInfo> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetDeclaredEndpointInfo)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DeclaredEndpointInfoLastUpdateTime(&self) -> windows::Foundation::DateTime {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .DeclaredEndpointInfoLastUpdateTime)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetDeclaredDeviceIdentity(&self) -> Option<MidiDeclaredDeviceIdentity> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetDeclaredDeviceIdentity)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DeclaredDeviceIdentityLastUpdateTime(&self) -> windows::Foundation::DateTime {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .DeclaredDeviceIdentityLastUpdateTime)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetDeclaredStreamConfiguration(&self) -> Option<MidiDeclaredStreamConfiguration> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetDeclaredStreamConfiguration)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DeclaredStreamConfigurationLastUpdateTime(&self) -> windows::Foundation::DateTime {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .DeclaredStreamConfigurationLastUpdateTime)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetDeclaredFunctionBlocks(
        &self,
    ) -> Option<windows_collections::IVectorView<MidiFunctionBlock>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetDeclaredFunctionBlocks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DeclaredFunctionBlocksLastUpdateTime(&self) -> windows::Foundation::DateTime {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .DeclaredFunctionBlocksLastUpdateTime)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetGroupTerminalBlocks(
        &self,
    ) -> Option<windows_collections::IVectorView<MidiGroupTerminalBlock>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetGroupTerminalBlocks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn GetUserSuppliedInfo(&self) -> Option<MidiEndpointUserSuppliedInfo> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetUserSuppliedInfo)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn GetTransportSuppliedInfo(&self) -> Option<MidiEndpointTransportSuppliedInfo> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetTransportSuppliedInfo)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ParentDeviceInstanceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ParentDeviceInstanceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn GetParentDeviceInformation(&self) -> Option<MidiParentDeviceInformation> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetParentDeviceInformation)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn GetContainerDeviceInformation(
        &self,
    ) -> Option<windows::Devices::Enumeration::DeviceInformation> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetContainerDeviceInformation)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Properties(
        &self,
    ) -> Option<
        windows_collections::IMapView<
            windows_core::HSTRING,
            windows_core::IInspectable,
        >,
    > {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Properties)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn GetNameTable(
        &self,
    ) -> Option<windows_collections::IVectorView<Midi1PortNameTableEntry>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetNameTable)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Midi1PortNamingApproach(&self) -> Midi1PortNamingApproach {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Midi1PortNamingApproach)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn IsMuted(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsMuted)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn IsEndpointDiscoveryComplete(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsEndpointDiscoveryComplete)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn CreateFromEndpointDeviceId(
        endpointdeviceid: &windows_core::HSTRING,
    ) -> windows_core::Result<Option<MidiEndpointDeviceInformation>> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateFromEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(endpointdeviceid),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn FindAll()
    -> windows_core::Result<Option<windows_collections::IVectorView<MidiEndpointDeviceInformation>>> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FindAll)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn FindAll2(
        sortorder: MidiEndpointDeviceInformationSortOrder,
    ) -> windows_core::Result<Option<windows_collections::IVectorView<MidiEndpointDeviceInformation>>> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FindAll2)(
                windows_core::Interface::as_raw(this),
                sortorder,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn FindAll3(
        sortorder: MidiEndpointDeviceInformationSortOrder,
        endpointtypestoinclude: MidiEndpointDeviceInformationFilters,
    ) -> windows_core::Result<Option<windows_collections::IVectorView<MidiEndpointDeviceInformation>>> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FindAll3)(
                windows_core::Interface::as_raw(this),
                sortorder,
                endpointtypestoinclude,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn FindAllForContainer(
        containerid: windows_core::GUID,
    ) -> windows_core::Result<Option<windows_collections::IVectorView<MidiEndpointDeviceInformation>>> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FindAllForContainer)(
                windows_core::Interface::as_raw(this),
                containerid,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn EndpointInterfaceClass() -> windows_core::Result<windows_core::GUID> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).EndpointInterfaceClass)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn GetAdditionalPropertiesList()
    -> windows_core::Result<Option<windows_collections::IVectorView<windows_core::HSTRING>>> {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetAdditionalPropertiesList)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn DeviceMatchesFilter<P0>(
        deviceinformation: P0,
        endpointtypestoinclude: MidiEndpointDeviceInformationFilters,
    ) -> windows_core::Result<bool>
    where
        P0: windows_core::Param<MidiEndpointDeviceInformation>,
    {
        Self::IMidiEndpointDeviceInformationStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceMatchesFilter)(
                windows_core::Interface::as_raw(this),
                deviceinformation.param().abi(),
                endpointtypestoinclude,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiEndpointDeviceInformationStatics<
        R,
        F: FnOnce(&IMidiEndpointDeviceInformationStatics) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointDeviceInformation,
            IMidiEndpointDeviceInformationStatics,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiEndpointDeviceInformation {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiEndpointDeviceInformation>();
}
unsafe impl windows_core::Interface for MidiEndpointDeviceInformation {
    type Vtable = <IMidiEndpointDeviceInformation as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiEndpointDeviceInformation as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiEndpointDeviceInformation {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiEndpointDeviceInformation";
}
unsafe impl Send for MidiEndpointDeviceInformation {}
unsafe impl Sync for MidiEndpointDeviceInformation {}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiEndpointDeviceInformationFilters(pub u32);
impl MidiEndpointDeviceInformationFilters {
    pub const StandardNativeUniversalMidiPacketFormat: Self = Self(1u32);
    pub const StandardNativeMidi1ByteFormat: Self = Self(2u32);
    pub const VirtualDeviceResponder: Self = Self(256u32);
    pub const DiagnosticLoopback: Self = Self(65536u32);
    pub const DiagnosticPing: Self = Self(131072u32);
    pub const AllStandardEndpoints: Self = Self(3u32);
}
impl windows_core::TypeKind for MidiEndpointDeviceInformationFilters {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiEndpointDeviceInformationFilters {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiEndpointDeviceInformationFilters;u4)",
    );
}
impl MidiEndpointDeviceInformationFilters {
    pub const fn contains(&self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}
impl core::ops::BitOr for MidiEndpointDeviceInformationFilters {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}
impl core::ops::BitAnd for MidiEndpointDeviceInformationFilters {
    type Output = Self;
    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}
impl core::ops::BitOrAssign for MidiEndpointDeviceInformationFilters {
    fn bitor_assign(&mut self, other: Self) {
        self.0.bitor_assign(other.0)
    }
}
impl core::ops::BitAndAssign for MidiEndpointDeviceInformationFilters {
    fn bitand_assign(&mut self, other: Self) {
        self.0.bitand_assign(other.0)
    }
}
impl core::ops::Not for MidiEndpointDeviceInformationFilters {
    type Output = Self;
    fn not(self) -> Self {
        Self(self.0.not())
    }
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiEndpointDeviceInformationSortOrder(pub i32);
impl MidiEndpointDeviceInformationSortOrder {
    pub const None: Self = Self(0i32);
    pub const Name: Self = Self(1i32);
    pub const EndpointDeviceId: Self = Self(2i32);
    pub const DeviceInstanceId: Self = Self(3i32);
    pub const ContainerThenName: Self = Self(11i32);
    pub const ContainerThenEndpointDeviceId: Self = Self(12i32);
    pub const ContainerThenDeviceInstanceId: Self = Self(13i32);
    pub const TransportCodeThenName: Self = Self(21i32);
    pub const TransportCodeThenEndpointDeviceId: Self = Self(22i32);
    pub const TransportCodeThenDeviceInstanceId: Self = Self(23i32);
}
impl windows_core::TypeKind for MidiEndpointDeviceInformationSortOrder {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiEndpointDeviceInformationSortOrder {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiEndpointDeviceInformationSortOrder;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiEndpointDevicePurpose(pub i32);
impl MidiEndpointDevicePurpose {
    pub const NormalMessageEndpoint: Self = Self(0i32);
    pub const VirtualDeviceResponder: Self = Self(100i32);
    pub const InBoxGeneralMidiSynth: Self = Self(400i32);
    pub const DiagnosticLoopback: Self = Self(500i32);
    pub const DiagnosticPing: Self = Self(510i32);
}
impl windows_core::TypeKind for MidiEndpointDevicePurpose {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiEndpointDevicePurpose {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiEndpointDevicePurpose;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiEndpointNativeDataFormat(pub i32);
impl MidiEndpointNativeDataFormat {
    pub const Unknown: Self = Self(0i32);
    pub const Midi1ByteFormat: Self = Self(1i32);
    pub const UniversalMidiPacketFormat: Self = Self(2i32);
}
impl windows_core::TypeKind for MidiEndpointNativeDataFormat {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiEndpointNativeDataFormat {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiEndpointNativeDataFormat;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiEndpointTransportSuppliedInfo(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiEndpointTransportSuppliedInfo,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiEndpointTransportSuppliedInfo {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointTransportSuppliedInfo,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn IsReadOnly(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsReadOnly)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Description(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Description)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetDescription(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDescription)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SerialNumber(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SerialNumber)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetSerialNumber(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSerialNumber)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn VendorId(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).VendorId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetVendorId(&self, value: u16) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetVendorId)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ProductId(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ProductId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetProductId(&self, value: u16) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetProductId)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ManufacturerName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ManufacturerName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetManufacturerName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetManufacturerName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SupportsMultiClient(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SupportsMultiClient)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSupportsMultiClient(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSupportsMultiClient)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn NativeDataFormat(&self) -> MidiEndpointNativeDataFormat {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).NativeDataFormat)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetNativeDataFormat(&self, value: MidiEndpointNativeDataFormat) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetNativeDataFormat)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn TransportId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TransportId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetTransportId(&self, value: windows_core::GUID) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTransportId)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn TransportCode(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TransportCode)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetTransportCode(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTransportCode)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DriverDeviceInterfaceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DriverDeviceInterfaceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetDriverDeviceInterfaceId(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDriverDeviceInterfaceId)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CreateInstance(
        name: &windows_core::HSTRING,
        description: &windows_core::HSTRING,
        serialnumber: &windows_core::HSTRING,
        vendorid: u16,
        productid: u16,
        manufacturername: &windows_core::HSTRING,
        supportsmulticlient: bool,
        nativedataformat: MidiEndpointNativeDataFormat,
        transportid: windows_core::GUID,
        transportcode: &windows_core::HSTRING,
        driverdeviceinterfaceid: &windows_core::HSTRING,
    ) -> windows_core::Result<MidiEndpointTransportSuppliedInfo> {
        Self::IMidiEndpointTransportSuppliedInfoFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                core::mem::transmute_copy(description),
                core::mem::transmute_copy(serialnumber),
                vendorid,
                productid,
                core::mem::transmute_copy(manufacturername),
                supportsmulticlient,
                nativedataformat,
                transportid,
                core::mem::transmute_copy(transportcode),
                core::mem::transmute_copy(driverdeviceinterfaceid),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiEndpointTransportSuppliedInfoFactory<
        R,
        F: FnOnce(&IMidiEndpointTransportSuppliedInfoFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointTransportSuppliedInfo,
            IMidiEndpointTransportSuppliedInfoFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiEndpointTransportSuppliedInfo {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiEndpointTransportSuppliedInfo>();
}
unsafe impl windows_core::Interface for MidiEndpointTransportSuppliedInfo {
    type Vtable = <IMidiEndpointTransportSuppliedInfo as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiEndpointTransportSuppliedInfo as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiEndpointTransportSuppliedInfo {
    const NAME: &'static str =
        "Windows.Devices.Midi2.Enumeration.MidiEndpointTransportSuppliedInfo";
}
unsafe impl Send for MidiEndpointTransportSuppliedInfo {}
unsafe impl Sync for MidiEndpointTransportSuppliedInfo {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiEndpointUserSuppliedInfo(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiEndpointUserSuppliedInfo,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiEndpointUserSuppliedInfo {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointUserSuppliedInfo,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn IsReadOnly(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsReadOnly)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Description(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Description)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetDescription(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDescription)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ImageFileName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ImageFileName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetImageFileName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetImageFileName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn RequiresNoteOffTranslation(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).RequiresNoteOffTranslation)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetRequiresNoteOffTranslation(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetRequiresNoteOffTranslation)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn RecommendedControlChangeAutomationIntervalMilliseconds(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .RecommendedControlChangeAutomationIntervalMilliseconds)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetRecommendedControlChangeAutomationIntervalMilliseconds(&self, value: u16) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetRecommendedControlChangeAutomationIntervalMilliseconds)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn SupportsMidiPolyphonicExpression(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .SupportsMidiPolyphonicExpression)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSupportsMidiPolyphonicExpression(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetSupportsMidiPolyphonicExpression)(
                windows_core::Interface::as_raw(this), value
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CustomMidiOutgoingLatencyTicks(&self) -> i64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CustomMidiOutgoingLatencyTicks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetCustomMidiOutgoingLatencyTicks(&self, value: i64) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetCustomMidiOutgoingLatencyTicks)(
                windows_core::Interface::as_raw(this), value
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn UseCustomMidiOutgoingLatencyTicksForScheduling(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .UseCustomMidiOutgoingLatencyTicksForScheduling)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetUseCustomMidiOutgoingLatencyTicksForScheduling(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetUseCustomMidiOutgoingLatencyTicksForScheduling)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CalculatedMidiOutgoingLatencyTicks(&self) -> i64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .CalculatedMidiOutgoingLatencyTicks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetCalculatedMidiOutgoingLatencyTicks(&self, value: i64) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this)
                .SetCalculatedMidiOutgoingLatencyTicks)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CreateInstance(
        name: &windows_core::HSTRING,
        imagefilename: &windows_core::HSTRING,
        requiresnoteofftranslation: bool,
        recommendedcontrolchangeautomationintervalmilliseconds: u16,
        supportsmidipolyphonicexpression: bool,
        custommidioutgoinglatencyticks: i64,
        usecustommidioutgoinglatencyticksforscheduling: bool,
    ) -> windows_core::Result<MidiEndpointUserSuppliedInfo> {
        Self::IMidiEndpointUserSuppliedInfoFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                core::mem::transmute_copy(imagefilename),
                requiresnoteofftranslation,
                recommendedcontrolchangeautomationintervalmilliseconds,
                supportsmidipolyphonicexpression,
                custommidioutgoinglatencyticks,
                usecustommidioutgoinglatencyticksforscheduling,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiEndpointUserSuppliedInfoFactory<
        R,
        F: FnOnce(&IMidiEndpointUserSuppliedInfoFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiEndpointUserSuppliedInfo,
            IMidiEndpointUserSuppliedInfoFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiEndpointUserSuppliedInfo {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiEndpointUserSuppliedInfo>();
}
unsafe impl windows_core::Interface for MidiEndpointUserSuppliedInfo {
    type Vtable = <IMidiEndpointUserSuppliedInfo as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiEndpointUserSuppliedInfo as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiEndpointUserSuppliedInfo {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiEndpointUserSuppliedInfo";
}
unsafe impl Send for MidiEndpointUserSuppliedInfo {}
unsafe impl Sync for MidiEndpointUserSuppliedInfo {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiFunctionBlock(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiFunctionBlock,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(MidiFunctionBlock, windows::Foundation::IStringable);
impl MidiFunctionBlock {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiFunctionBlock,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn IsReadOnly(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsReadOnly)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Number(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Number)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetNumber(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetNumber)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn IsActive(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsActive)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetIsActive(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetIsActive)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Direction(&self) -> MidiFunctionBlockDirection {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Direction)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetDirection(&self, value: MidiFunctionBlockDirection) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDirection)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn UIHint(&self) -> MidiFunctionBlockUIHint {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UIHint)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetUIHint(&self, value: MidiFunctionBlockUIHint) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetUIHint)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn RepresentsMidi10Connection(&self) -> MidiFunctionBlockRepresentsMidi10Connection {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).RepresentsMidi10Connection)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetRepresentsMidi10Connection(
        &self,
        value: MidiFunctionBlockRepresentsMidi10Connection,
    ) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetRepresentsMidi10Connection)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn FirstGroup(&self) -> Option<MidiGroup> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FirstGroup)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetFirstGroup<P0>(&self, value: P0)
    where
        P0: windows_core::Param<MidiGroup>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetFirstGroup)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn GroupCount(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GroupCount)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetGroupCount(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetGroupCount)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn IncludesGroup<P0>(&self, group: P0) -> bool
    where
        P0: windows_core::Param<MidiGroup>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IncludesGroup)(
                windows_core::Interface::as_raw(this),
                group.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn MidiCIMessageVersionFormat(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MidiCIMessageVersionFormat)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMidiCIMessageVersionFormat(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMidiCIMessageVersionFormat)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn MaxSystemExclusive8Streams(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MaxSystemExclusive8Streams)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMaxSystemExclusive8Streams(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMaxSystemExclusive8Streams)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ShortLabel() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiFunctionBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ShortLabel)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn ShortLabelPlural() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiFunctionBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ShortLabelPlural)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn LongLabel() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiFunctionBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LongLabel)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn LongLabelPlural() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiFunctionBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LongLabelPlural)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiFunctionBlockStatics<
        R,
        F: FnOnce(&IMidiFunctionBlockStatics) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiFunctionBlock,
            IMidiFunctionBlockStatics,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiFunctionBlock {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiFunctionBlock>();
}
unsafe impl windows_core::Interface for MidiFunctionBlock {
    type Vtable = <IMidiFunctionBlock as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiFunctionBlock as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiFunctionBlock {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiFunctionBlock";
}
unsafe impl Send for MidiFunctionBlock {}
unsafe impl Sync for MidiFunctionBlock {}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiFunctionBlockDirection(pub i32);
impl MidiFunctionBlockDirection {
    pub const Undefined: Self = Self(0i32);
    pub const BlockInput: Self = Self(1i32);
    pub const BlockOutput: Self = Self(2i32);
    pub const Bidirectional: Self = Self(3i32);
}
impl windows_core::TypeKind for MidiFunctionBlockDirection {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiFunctionBlockDirection {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiFunctionBlockDirection;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiFunctionBlockRepresentsMidi10Connection(pub i32);
impl MidiFunctionBlockRepresentsMidi10Connection {
    pub const Not10: Self = Self(0i32);
    pub const YesBandwidthUnrestricted: Self = Self(1i32);
    pub const YesBandwidthRestricted: Self = Self(2i32);
    pub const Reserved: Self = Self(3i32);
}
impl windows_core::TypeKind for MidiFunctionBlockRepresentsMidi10Connection {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiFunctionBlockRepresentsMidi10Connection {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiFunctionBlockRepresentsMidi10Connection;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiFunctionBlockUIHint(pub i32);
impl MidiFunctionBlockUIHint {
    pub const Unknown: Self = Self(0i32);
    pub const Receiver: Self = Self(1i32);
    pub const Sender: Self = Self(2i32);
    pub const Bidirectional: Self = Self(3i32);
}
impl windows_core::TypeKind for MidiFunctionBlockUIHint {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiFunctionBlockUIHint {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiFunctionBlockUIHint;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiGroup(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiGroup,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(MidiGroup, windows::Foundation::IStringable);
impl MidiGroup {
    pub fn new() -> windows_core::Result<Self> {
        Self::IActivationFactory(|f| f.ActivateInstance::<Self>())
    }
    fn IActivationFactory<
        R,
        F: FnOnce(&windows_core::imp::IGenericFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiGroup,
            windows_core::imp::IGenericFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    pub fn Index(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Index)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetIndex(&self, value: u8) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetIndex)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DisplayValue(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DisplayValue)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn CreateInstance(index: u8) -> windows_core::Result<MidiGroup> {
        Self::IMidiGroupFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                index,
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn ShortLabel() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ShortLabel)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn ShortLabelPlural() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ShortLabelPlural)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn LongLabel() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LongLabel)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn LongLabelPlural() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LongLabelPlural)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn IsValidIndex(index: u8) -> windows_core::Result<bool> {
        Self::IMidiGroupStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsValidIndex)(
                windows_core::Interface::as_raw(this),
                index,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiGroupFactory<R, F: FnOnce(&IMidiGroupFactory) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiGroup, IMidiGroupFactory> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    fn IMidiGroupStatics<R, F: FnOnce(&IMidiGroupStatics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiGroup, IMidiGroupStatics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiGroup {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiGroup>();
}
unsafe impl windows_core::Interface for MidiGroup {
    type Vtable = <IMidiGroup as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiGroup as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiGroup {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiGroup";
}
unsafe impl Send for MidiGroup {}
unsafe impl Sync for MidiGroup {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiGroupTerminalBlock(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiGroupTerminalBlock,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(MidiGroupTerminalBlock, windows::Foundation::IStringable);
impl MidiGroupTerminalBlock {
    pub fn Number(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Number)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Direction(&self) -> MidiGroupTerminalBlockDirection {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Direction)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Protocol(&self) -> MidiGroupTerminalBlockProtocol {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Protocol)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FirstGroup(&self) -> Option<MidiGroup> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FirstGroup)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn GroupCount(&self) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GroupCount)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn IncludesGroup<P0>(&self, group: P0) -> bool
    where
        P0: windows_core::Param<MidiGroup>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IncludesGroup)(
                windows_core::Interface::as_raw(this),
                group.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn MaxDeviceInputBandwidthIn4KBitsPerSecondUnits(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .MaxDeviceInputBandwidthIn4KBitsPerSecondUnits)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn MaxDeviceOutputBandwidthIn4KBitsPerSecondUnits(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .MaxDeviceOutputBandwidthIn4KBitsPerSecondUnits)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn CalculatedMaxDeviceInputBandwidthBitsPerSecond(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .CalculatedMaxDeviceInputBandwidthBitsPerSecond)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn CalculatedMaxDeviceOutputBandwidthBitsPerSecond(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .CalculatedMaxDeviceOutputBandwidthBitsPerSecond)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn AsEquivalentFunctionBlock(&self) -> Option<MidiFunctionBlock> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AsEquivalentFunctionBlock)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ShortLabel() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupTerminalBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ShortLabel)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn ShortLabelPlural() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupTerminalBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ShortLabelPlural)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn LongLabel() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupTerminalBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LongLabel)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn LongLabelPlural() -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiGroupTerminalBlockStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).LongLabelPlural)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiGroupTerminalBlockStatics<
        R,
        F: FnOnce(&IMidiGroupTerminalBlockStatics) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiGroupTerminalBlock,
            IMidiGroupTerminalBlockStatics,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiGroupTerminalBlock {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiGroupTerminalBlock>();
}
unsafe impl windows_core::Interface for MidiGroupTerminalBlock {
    type Vtable = <IMidiGroupTerminalBlock as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiGroupTerminalBlock as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiGroupTerminalBlock {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiGroupTerminalBlock";
}
unsafe impl Send for MidiGroupTerminalBlock {}
unsafe impl Sync for MidiGroupTerminalBlock {}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiGroupTerminalBlockDirection(pub i32);
impl MidiGroupTerminalBlockDirection {
    pub const Bidirectional: Self = Self(0i32);
    pub const BlockInput: Self = Self(1i32);
    pub const BlockOutput: Self = Self(2i32);
}
impl windows_core::TypeKind for MidiGroupTerminalBlockDirection {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiGroupTerminalBlockDirection {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiGroupTerminalBlockDirection;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiGroupTerminalBlockProtocol(pub i32);
impl MidiGroupTerminalBlockProtocol {
    pub const Unknown: Self = Self(0i32);
    pub const Midi1Message64: Self = Self(1i32);
    pub const Midi1Message64WithJitterReduction: Self = Self(2i32);
    pub const Midi1Message128: Self = Self(3i32);
    pub const Midi1Message128WithJitterReduction: Self = Self(4i32);
    pub const Midi2: Self = Self(17i32);
    pub const Midi2WithJitterReduction: Self = Self(18i32);
}
impl windows_core::TypeKind for MidiGroupTerminalBlockProtocol {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiGroupTerminalBlockProtocol {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiGroupTerminalBlockProtocol;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiMessage128(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiMessage128,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiMessage128,
    IMidiUniversalPacket,
    windows::Foundation::IStringable
);
impl MidiMessage128 {
    pub fn Word0(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word0)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord0(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord0)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Word1(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word1)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord1(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord1)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Word2(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word2)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord2(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord2)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Word3(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word3)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord3(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord3)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn new() -> windows_core::Result<MidiMessage128> {
        Self::IMidiMessage128Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance2(
        timestamp: u64,
        word0: u32,
        word1: u32,
        word2: u32,
        word3: u32,
    ) -> windows_core::Result<MidiMessage128> {
        Self::IMidiMessage128Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance2)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                word1,
                word2,
                word3,
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance3(timestamp: u64, words: &[u32]) -> windows_core::Result<MidiMessage128> {
        Self::IMidiMessage128Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance3)(
                windows_core::Interface::as_raw(this),
                timestamp,
                words.len().try_into().unwrap(),
                words.as_ptr(),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateFromStruct(timestamp: u64, message: MidiMessageStruct) -> windows_core::Result<Option<MidiMessage128>> {
        Self::IMidiMessage128Statics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateFromStruct)(
                windows_core::Interface::as_raw(this),
                timestamp,
                message,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn Timestamp(&self) -> u64 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetTimestamp(&self, value: u64) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTimestamp)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn MessageType(&self) -> MidiMessageType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMessageType(&self, value: MidiMessageType) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMessageType)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PacketType(&self) -> MidiPacketType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PacketType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PeekFirstWord(&self) -> u32 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PeekFirstWord)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetAllWords(&self) -> Option<windows_collections::IVector<u32>> {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetAllWords)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AppendAllMessageWordsToList<P0>(&self, targetlist: P0) -> u8
    where
        P0: windows_core::Param<windows_collections::IVector<u32>>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AppendAllMessageWordsToList)(
                windows_core::Interface::as_raw(this),
                targetlist.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillBuffer<P1>(&self, byteoffset: u32, buffer: P1) -> u8
    where
        P1: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillBuffer)(
                windows_core::Interface::as_raw(this),
                byteoffset,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiMessage128Factory<R, F: FnOnce(&IMidiMessage128Factory) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage128, IMidiMessage128Factory> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    fn IMidiMessage128Statics<R, F: FnOnce(&IMidiMessage128Statics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage128, IMidiMessage128Statics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiMessage128 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiMessage128>();
}
unsafe impl windows_core::Interface for MidiMessage128 {
    type Vtable = <IMidiMessage128 as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiMessage128 as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiMessage128 {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiMessage128";
}
unsafe impl Send for MidiMessage128 {}
unsafe impl Sync for MidiMessage128 {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiMessage32(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiMessage32,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiMessage32,
    IMidiUniversalPacket,
    windows::Foundation::IStringable
);
impl MidiMessage32 {
    pub fn Word0(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word0)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord0(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord0)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn new() -> windows_core::Result<MidiMessage32> {
        Self::IMidiMessage32Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance2(timestamp: u64, word0: u32) -> windows_core::Result<MidiMessage32> {
        Self::IMidiMessage32Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance2)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateFromStruct(timestamp: u64, message: MidiMessageStruct) -> windows_core::Result<Option<MidiMessage32>> {
        Self::IMidiMessage32Statics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateFromStruct)(
                windows_core::Interface::as_raw(this),
                timestamp,
                message,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn Timestamp(&self) -> u64 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetTimestamp(&self, value: u64) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTimestamp)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn MessageType(&self) -> MidiMessageType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMessageType(&self, value: MidiMessageType) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMessageType)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PacketType(&self) -> MidiPacketType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PacketType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PeekFirstWord(&self) -> u32 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PeekFirstWord)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetAllWords(&self) -> Option<windows_collections::IVector<u32>> {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetAllWords)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AppendAllMessageWordsToList<P0>(&self, targetlist: P0) -> u8
    where
        P0: windows_core::Param<windows_collections::IVector<u32>>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AppendAllMessageWordsToList)(
                windows_core::Interface::as_raw(this),
                targetlist.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillBuffer<P1>(&self, byteoffset: u32, buffer: P1) -> u8
    where
        P1: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillBuffer)(
                windows_core::Interface::as_raw(this),
                byteoffset,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiMessage32Factory<R, F: FnOnce(&IMidiMessage32Factory) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage32, IMidiMessage32Factory> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    fn IMidiMessage32Statics<R, F: FnOnce(&IMidiMessage32Statics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage32, IMidiMessage32Statics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiMessage32 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiMessage32>();
}
unsafe impl windows_core::Interface for MidiMessage32 {
    type Vtable = <IMidiMessage32 as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiMessage32 as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiMessage32 {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiMessage32";
}
unsafe impl Send for MidiMessage32 {}
unsafe impl Sync for MidiMessage32 {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiMessage64(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiMessage64,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiMessage64,
    IMidiUniversalPacket,
    windows::Foundation::IStringable
);
impl MidiMessage64 {
    pub fn Word0(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word0)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord0(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord0)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Word1(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word1)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord1(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord1)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn new() -> windows_core::Result<MidiMessage64> {
        Self::IMidiMessage64Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance2(
        timestamp: u64,
        word0: u32,
        word1: u32,
    ) -> windows_core::Result<MidiMessage64> {
        Self::IMidiMessage64Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance2)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                word1,
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance3(timestamp: u64, words: &[u32]) -> windows_core::Result<MidiMessage64> {
        Self::IMidiMessage64Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance3)(
                windows_core::Interface::as_raw(this),
                timestamp,
                words.len().try_into().unwrap(),
                words.as_ptr(),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateFromStruct(timestamp: u64, message: MidiMessageStruct) -> windows_core::Result<Option<MidiMessage64>> {
        Self::IMidiMessage64Statics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateFromStruct)(
                windows_core::Interface::as_raw(this),
                timestamp,
                message,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn Timestamp(&self) -> u64 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetTimestamp(&self, value: u64) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTimestamp)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn MessageType(&self) -> MidiMessageType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMessageType(&self, value: MidiMessageType) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMessageType)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PacketType(&self) -> MidiPacketType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PacketType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PeekFirstWord(&self) -> u32 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PeekFirstWord)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetAllWords(&self) -> Option<windows_collections::IVector<u32>> {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetAllWords)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AppendAllMessageWordsToList<P0>(&self, targetlist: P0) -> u8
    where
        P0: windows_core::Param<windows_collections::IVector<u32>>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AppendAllMessageWordsToList)(
                windows_core::Interface::as_raw(this),
                targetlist.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillBuffer<P1>(&self, byteoffset: u32, buffer: P1) -> u8
    where
        P1: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillBuffer)(
                windows_core::Interface::as_raw(this),
                byteoffset,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiMessage64Factory<R, F: FnOnce(&IMidiMessage64Factory) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage64, IMidiMessage64Factory> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    fn IMidiMessage64Statics<R, F: FnOnce(&IMidiMessage64Statics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage64, IMidiMessage64Statics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiMessage64 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiMessage64>();
}
unsafe impl windows_core::Interface for MidiMessage64 {
    type Vtable = <IMidiMessage64 as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiMessage64 as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiMessage64 {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiMessage64";
}
unsafe impl Send for MidiMessage64 {}
unsafe impl Sync for MidiMessage64 {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiMessage96(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiMessage96,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiMessage96,
    IMidiUniversalPacket,
    windows::Foundation::IStringable
);
impl MidiMessage96 {
    pub fn Word0(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word0)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord0(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord0)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Word1(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word1)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord1(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord1)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Word2(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Word2)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetWord2(&self, value: u32) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetWord2)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn new() -> windows_core::Result<MidiMessage96> {
        Self::IMidiMessage96Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance2(
        timestamp: u64,
        word0: u32,
        word1: u32,
        word2: u32,
    ) -> windows_core::Result<MidiMessage96> {
        Self::IMidiMessage96Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance2)(
                windows_core::Interface::as_raw(this),
                timestamp,
                word0,
                word1,
                word2,
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance3(timestamp: u64, words: &[u32]) -> windows_core::Result<MidiMessage96> {
        Self::IMidiMessage96Factory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance3)(
                windows_core::Interface::as_raw(this),
                timestamp,
                words.len().try_into().unwrap(),
                words.as_ptr(),
                core::ptr::null_mut(),
                &mut core::ptr::null_mut(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateFromStruct(timestamp: u64, message: MidiMessageStruct) -> windows_core::Result<Option<MidiMessage96>> {
        Self::IMidiMessage96Statics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateFromStruct)(
                windows_core::Interface::as_raw(this),
                timestamp,
                message,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn Timestamp(&self) -> u64 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetTimestamp(&self, value: u64) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetTimestamp)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn MessageType(&self) -> MidiMessageType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetMessageType(&self, value: MidiMessageType) {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetMessageType)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PacketType(&self) -> MidiPacketType {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PacketType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PeekFirstWord(&self) -> u32 {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PeekFirstWord)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetAllWords(&self) -> Option<windows_collections::IVector<u32>> {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetAllWords)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AppendAllMessageWordsToList<P0>(&self, targetlist: P0) -> u8
    where
        P0: windows_core::Param<windows_collections::IVector<u32>>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AppendAllMessageWordsToList)(
                windows_core::Interface::as_raw(this),
                targetlist.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillBuffer<P1>(&self, byteoffset: u32, buffer: P1) -> u8
    where
        P1: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = &windows_core::Interface::cast::<IMidiUniversalPacket>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillBuffer)(
                windows_core::Interface::as_raw(this),
                byteoffset,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiMessage96Factory<R, F: FnOnce(&IMidiMessage96Factory) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage96, IMidiMessage96Factory> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
    fn IMidiMessage96Statics<R, F: FnOnce(&IMidiMessage96Statics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiMessage96, IMidiMessage96Statics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiMessage96 {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiMessage96>();
}
unsafe impl windows_core::Interface for MidiMessage96 {
    type Vtable = <IMidiMessage96 as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiMessage96 as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiMessage96 {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiMessage96";
}
unsafe impl Send for MidiMessage96 {}
unsafe impl Sync for MidiMessage96 {}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiMessageProcessingPluginAddResult(pub i32);
impl MidiMessageProcessingPluginAddResult {
    pub const Succeeded: Self = Self(0i32);
    pub const FailedPluginIsNull: Self = Self(1i32);
    pub const FailedRawCallbackRegistered: Self = Self(2i32);
    pub const FailedPluginAlreadyAdded: Self = Self(3i32);
    pub const FailedPluginInitializationError: Self = Self(4i32);
}
impl windows_core::TypeKind for MidiMessageProcessingPluginAddResult {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiMessageProcessingPluginAddResult {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.MidiMessageProcessingPluginAddResult;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiMessageReceivedEventArgs(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiMessageReceivedEventArgs,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiMessageReceivedEventArgs {
    pub fn Timestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PacketType(&self) -> MidiPacketType {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PacketType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn MessageType(&self) -> MidiMessageType {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).MessageType)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PeekFirstWord(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PeekFirstWord)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn GetMessagePacket(&self) -> Option<IMidiUniversalPacket> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).GetMessagePacket)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn FillWords(
        &self,
        word0: &mut u32,
        word1: &mut u32,
        word2: &mut u32,
        word3: &mut u32,
    ) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillWords)(
                windows_core::Interface::as_raw(this),
                word0,
                word1,
                word2,
                word3,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillMessageStruct(&self, message: &mut MidiMessageStruct) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillMessageStruct)(
                windows_core::Interface::as_raw(this),
                message,
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillMessage32<P0>(&self, message: P0) -> bool
    where
        P0: windows_core::Param<MidiMessage32>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillMessage32)(
                windows_core::Interface::as_raw(this),
                message.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillMessage64<P0>(&self, message: P0) -> bool
    where
        P0: windows_core::Param<MidiMessage64>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillMessage64)(
                windows_core::Interface::as_raw(this),
                message.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillMessage96<P0>(&self, message: P0) -> bool
    where
        P0: windows_core::Param<MidiMessage96>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillMessage96)(
                windows_core::Interface::as_raw(this),
                message.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillMessage128<P0>(&self, message: P0) -> bool
    where
        P0: windows_core::Param<MidiMessage128>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillMessage128)(
                windows_core::Interface::as_raw(this),
                message.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillWordArray(&self, startindex: u32, words: &mut [u32]) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillWordArray)(
                windows_core::Interface::as_raw(this),
                startindex,
                words.len().try_into().unwrap(),
                words.as_mut_ptr(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillByteArray(&self, startindex: u32, bytes: &mut [u8]) -> u8 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillByteArray)(
                windows_core::Interface::as_raw(this),
                startindex,
                bytes.len().try_into().unwrap(),
                bytes.as_mut_ptr(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FillBuffer<P1>(&self, byteoffset: u32, buffer: P1) -> u8
    where
        P1: windows_core::Param<windows::Foundation::IMemoryBuffer>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FillBuffer)(
                windows_core::Interface::as_raw(this),
                byteoffset,
                buffer.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn AppendWordsToList<P0>(&self, wordlist: P0) -> u8
    where
        P0: windows_core::Param<windows_collections::IVector<u32>>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AppendWordsToList)(
                windows_core::Interface::as_raw(this),
                wordlist.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
}
impl windows_core::RuntimeType for MidiMessageReceivedEventArgs {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiMessageReceivedEventArgs>();
}
unsafe impl windows_core::Interface for MidiMessageReceivedEventArgs {
    type Vtable = <IMidiMessageReceivedEventArgs as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiMessageReceivedEventArgs as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiMessageReceivedEventArgs {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiMessageReceivedEventArgs";
}
unsafe impl Send for MidiMessageReceivedEventArgs {}
unsafe impl Sync for MidiMessageReceivedEventArgs {}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MidiMessageStruct {
    pub Word0: u32,
    pub Word1: u32,
    pub Word2: u32,
    pub Word3: u32,
}
impl windows_core::TypeKind for MidiMessageStruct {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiMessageStruct {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"struct(Windows.Devices.Midi2.MidiMessageStruct;u4;u4;u4;u4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiMessageType(pub i32);
impl MidiMessageType {
    pub const UtilityMessage32: Self = Self(0i32);
    pub const SystemCommon32: Self = Self(1i32);
    pub const Midi1ChannelVoice32: Self = Self(2i32);
    pub const DataMessage64: Self = Self(3i32);
    pub const Midi2ChannelVoice64: Self = Self(4i32);
    pub const DataMessage128: Self = Self(5i32);
    pub const FutureReserved632: Self = Self(6i32);
    pub const FutureReserved732: Self = Self(7i32);
    pub const FutureReserved864: Self = Self(8i32);
    pub const FutureReserved964: Self = Self(9i32);
    pub const FutureReservedA64: Self = Self(10i32);
    pub const FutureReservedB96: Self = Self(11i32);
    pub const FutureReservedC96: Self = Self(12i32);
    pub const FlexData128: Self = Self(13i32);
    pub const FutureReservedE128: Self = Self(14i32);
    pub const Stream128: Self = Self(15i32);
}
impl windows_core::TypeKind for MidiMessageType {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiMessageType {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.MidiMessageType;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiPacketType(pub i32);
impl MidiPacketType {
    pub const UnknownOrInvalid: Self = Self(0i32);
    pub const UniversalMidiPacket32: Self = Self(1i32);
    pub const UniversalMidiPacket64: Self = Self(2i32);
    pub const UniversalMidiPacket96: Self = Self(3i32);
    pub const UniversalMidiPacket128: Self = Self(4i32);
}
impl windows_core::TypeKind for MidiPacketType {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiPacketType {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.MidiPacketType;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiParentDeviceInformation(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiParentDeviceInformation,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiParentDeviceInformation,
    windows::Foundation::IStringable
);
impl MidiParentDeviceInformation {
    pub fn Id(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Id)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ContainerId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ContainerId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ParentDeviceInstanceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ParentDeviceInstanceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn RelatedParentMediaDriverDeviceInstanceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .RelatedParentMediaDriverDeviceInstanceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DriverInfPath(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DriverInfPath)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DriverKey(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DriverKey)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DriverProvider(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DriverProvider)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ServiceName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ServiceName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DriverVersion(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DriverVersion)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn EnumeratorName(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).EnumeratorName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn UsbVendorId(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UsbVendorId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn UsbProductId(&self) -> u16 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UsbProductId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn UsbSerialNumber(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UsbSerialNumber)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn ReportedDeviceIdsHash(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ReportedDeviceIdsHash)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
}
impl windows_core::RuntimeType for MidiParentDeviceInformation {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiParentDeviceInformation>();
}
unsafe impl windows_core::Interface for MidiParentDeviceInformation {
    type Vtable = <IMidiParentDeviceInformation as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiParentDeviceInformation as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiParentDeviceInformation {
    const NAME: &'static str = "Windows.Devices.Midi2.Enumeration.MidiParentDeviceInformation";
}
unsafe impl Send for MidiParentDeviceInformation {}
unsafe impl Sync for MidiParentDeviceInformation {}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiProtocol(pub i32);
impl MidiProtocol {
    pub const Default: Self = Self(0i32);
    pub const Midi1: Self = Self(1i32);
    pub const Midi2: Self = Self(2i32);
}
impl windows_core::TypeKind for MidiProtocol {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiProtocol {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.Enumeration.MidiProtocol;i4)",
    );
}
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MidiSendMessageResults(pub u32);
impl MidiSendMessageResults {
    pub const Succeeded: Self = Self(2147483648u32);
    pub const Failed: Self = Self(268435456u32);
    pub const BufferFull: Self = Self(65536u32);
    pub const EndpointConnectionClosedOrInvalid: Self = Self(262144u32);
    pub const InvalidMessageTypeForWordCount: Self = Self(1048576u32);
    pub const InvalidMessageOther: Self = Self(2097152u32);
    pub const DataIndexOutOfRange: Self = Self(4194304u32);
    pub const TimestampOutOfRange: Self = Self(8388608u32);
    pub const TransmissionWordCountExceeded: Self = Self(16777216u32);
}
impl windows_core::TypeKind for MidiSendMessageResults {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiSendMessageResults {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"enum(Windows.Devices.Midi2.MidiSendMessageResults;u4)",
    );
}
impl MidiSendMessageResults {
    pub const fn contains(&self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}
impl core::ops::BitOr for MidiSendMessageResults {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}
impl core::ops::BitAnd for MidiSendMessageResults {
    type Output = Self;
    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}
impl core::ops::BitOrAssign for MidiSendMessageResults {
    fn bitor_assign(&mut self, other: Self) {
        self.0.bitor_assign(other.0)
    }
}
impl core::ops::BitAndAssign for MidiSendMessageResults {
    fn bitand_assign(&mut self, other: Self) {
        self.0.bitand_assign(other.0)
    }
}
impl core::ops::Not for MidiSendMessageResults {
    type Output = Self;
    fn not(self) -> Self {
        Self(self.0.not())
    }
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiServicePingResponse(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiServicePingResponse,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiServicePingResponse {
    pub fn SourceId(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SourceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Index(&self) -> u32 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Index)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ClientSendMidiTimestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ClientSendMidiTimestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ServiceReportedMidiTimestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ServiceReportedMidiTimestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ClientReceiveMidiTimestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ClientReceiveMidiTimestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ClientDeltaTimestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ClientDeltaTimestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
}
impl windows_core::RuntimeType for MidiServicePingResponse {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiServicePingResponse>();
}
unsafe impl windows_core::Interface for MidiServicePingResponse {
    type Vtable = <IMidiServicePingResponse as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiServicePingResponse as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiServicePingResponse {
    const NAME: &'static str = "Windows.Devices.Midi2.Diagnostics.MidiServicePingResponse";
}
unsafe impl Send for MidiServicePingResponse {}
unsafe impl Sync for MidiServicePingResponse {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiServicePingResponseSummary(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiServicePingResponseSummary,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiServicePingResponseSummary {
    pub fn Success(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Success)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FailureReason(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FailureReason)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn TotalPingRoundTripMidiClock(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TotalPingRoundTripMidiClock)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn AveragePingRoundTripMidiClock(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AveragePingRoundTripMidiClock)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Responses(
        &self,
    ) -> Option<windows_collections::IVectorView<MidiServicePingResponse>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Responses)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
}
impl windows_core::RuntimeType for MidiServicePingResponseSummary {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiServicePingResponseSummary>();
}
unsafe impl windows_core::Interface for MidiServicePingResponseSummary {
    type Vtable = <IMidiServicePingResponseSummary as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiServicePingResponseSummary as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiServicePingResponseSummary {
    const NAME: &'static str = "Windows.Devices.Midi2.Diagnostics.MidiServicePingResponseSummary";
}
unsafe impl Send for MidiServicePingResponseSummary {}
unsafe impl Sync for MidiServicePingResponseSummary {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiSession(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiSession,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiSession,
    windows::Foundation::IClosable,
    windows::Foundation::IStringable
);
impl MidiSession {
    pub fn Close(&self) -> windows_core::Result<()> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IClosable>(self)?;
        unsafe {
            (windows_core::Interface::vtable(this).Close)(windows_core::Interface::as_raw(this))
                .ok()
        }
    }
    pub fn SessionId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SessionId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn IsOpen(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsOpen)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Connections(
        &self,
    ) -> Option<
        windows_collections::IMapView<windows_core::GUID, MidiEndpointConnection>,
    > {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Connections)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn CreateEndpointConnection(
        &self,
        endpointdeviceid: &windows_core::HSTRING,
    ) -> Option<MidiEndpointConnection> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateEndpointConnection)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(endpointdeviceid),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn CreateEndpointConnection2<P1>(
        &self,
        endpointdeviceid: &windows_core::HSTRING,
        settings: P1,
    ) -> Option<MidiEndpointConnection>
    where
        P1: windows_core::Param<MidiEndpointConnectionSettings>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateEndpointConnection2)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(endpointdeviceid),
                settings.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn DisconnectEndpointConnection(&self, endpointconnectionid: windows_core::GUID) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).DisconnectEndpointConnection)(
                windows_core::Interface::as_raw(this),
                endpointconnectionid,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn UpdateName(&self, newname: &windows_core::HSTRING) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UpdateName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(newname),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn Create(sessionname: &windows_core::HSTRING) -> windows_core::Result<Option<MidiSession>> {
        Self::IMidiSessionStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Create)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(sessionname),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn ToString(&self) -> windows_core::Result<windows_core::HSTRING> {
        let this = &windows_core::Interface::cast::<windows::Foundation::IStringable>(self)?;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ToString)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            )
            .map(|| core::mem::transmute(result__))
        }
    }
    fn IMidiSessionStatics<R, F: FnOnce(&IMidiSessionStatics) -> windows_core::Result<R>>(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<MidiSession, IMidiSessionStatics> =
            windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiSession {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiSession>();
}
unsafe impl windows_core::Interface for MidiSession {
    type Vtable = <IMidiSession as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiSession as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiSession {
    const NAME: &'static str = "Windows.Devices.Midi2.MidiSession";
}
unsafe impl Send for MidiSession {}
unsafe impl Sync for MidiSession {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiStreamConfigRequestReceivedEventArgs(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiStreamConfigRequestReceivedEventArgs,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiStreamConfigRequestReceivedEventArgs {
    pub fn Timestamp(&self) -> u64 {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Timestamp)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PreferredMidiProtocol(&self) -> MidiProtocol {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PreferredMidiProtocol)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn RequestEndpointTransmitJitterReductionTimestamps(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .RequestEndpointTransmitJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn RequestEndpointReceiveJitterReductionTimestamps(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .RequestEndpointReceiveJitterReductionTimestamps)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
}
impl windows_core::RuntimeType for MidiStreamConfigRequestReceivedEventArgs {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::for_class::<
        Self,
        IMidiStreamConfigRequestReceivedEventArgs,
    >();
}
unsafe impl windows_core::Interface for MidiStreamConfigRequestReceivedEventArgs {
    type Vtable = <IMidiStreamConfigRequestReceivedEventArgs as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiStreamConfigRequestReceivedEventArgs as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiStreamConfigRequestReceivedEventArgs {
    const NAME: &'static str =
        "Windows.Devices.Midi2.Transports.Virtual.MidiStreamConfigRequestReceivedEventArgs";
}
unsafe impl Send for MidiStreamConfigRequestReceivedEventArgs {}
unsafe impl Sync for MidiStreamConfigRequestReceivedEventArgs {}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MidiSystemTimerSettings {
    pub CurrentIntervalTicks: u64,
    pub MinimumIntervalTicks: u64,
    pub MaximumIntervalTicks: u64,
}
impl windows_core::TypeKind for MidiSystemTimerSettings {
    type TypeKind = windows_core::CopyType;
}
impl windows_core::RuntimeType for MidiSystemTimerSettings {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::from_slice(
        b"struct(Windows.Devices.Midi2.MidiSystemTimerSettings;u8;u8;u8)",
    );
}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiVirtualDevice(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiVirtualDevice,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(MidiVirtualDevice, IMidiEndpointMessageProcessingPlugin);
impl MidiVirtualDevice {
    pub fn PluginId(&self) -> windows_core::GUID {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PluginId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn PluginName(&self) -> windows_core::HSTRING {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PluginName)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetPluginName(&self, value: &windows_core::HSTRING) {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetPluginName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn PluginTag(&self) -> Option<windows_core::IInspectable> {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).PluginTag)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetPluginTag<P0>(&self, value: P0)
    where
        P0: windows_core::Param<windows_core::IInspectable>,
    {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetPluginTag)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn IsEnabled(&self) -> bool {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsEnabled)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetIsEnabled(&self, value: bool) {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetIsEnabled)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Initialize<P0>(&self, endpointconnection: P0)
    where
        P0: windows_core::Param<IMidiEndpointConnectionSource>,
    {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).Initialize)(
                windows_core::Interface::as_raw(this),
                endpointconnection.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn OnEndpointConnectionOpened(&self) {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).OnEndpointConnectionOpened)(
                windows_core::Interface::as_raw(this),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn ProcessIncomingMessage<P0>(
        &self,
        args: P0,
        skipfurtherlisteners: &mut bool,
        skipmainmessagereceivedevent: &mut bool,
    ) where
        P0: windows_core::Param<MidiMessageReceivedEventArgs>,
    {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).ProcessIncomingMessage)(
                windows_core::Interface::as_raw(this),
                args.param().abi(),
                skipfurtherlisteners,
                skipmainmessagereceivedevent,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Cleanup(&self) {
        let this =
            &windows_core::Interface::cast::<IMidiEndpointMessageProcessingPlugin>(self).unwrap();
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).Cleanup)(
                windows_core::Interface::as_raw(this),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DeviceEndpointDeviceId(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeviceEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn AssociationId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AssociationId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn FunctionBlocks(
        &self,
    ) -> Option<windows_collections::IMapView<u8, MidiFunctionBlock>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FunctionBlocks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn UpdateFunctionBlock<P0>(&self, block: P0) -> bool
    where
        P0: windows_core::Param<MidiFunctionBlock>,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UpdateFunctionBlock)(
                windows_core::Interface::as_raw(this),
                block.param().abi(),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn UpdateEndpointName(&self, name: &windows_core::HSTRING) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UpdateEndpointName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn IsClientEndpointInUse(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsClientEndpointInUse)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SuppressHandledMessages(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).SuppressHandledMessages)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetSuppressHandledMessages(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetSuppressHandledMessages)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn StreamConfigRequestReceived<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    MidiVirtualDevice,
                    MidiStreamConfigRequestReceivedEventArgs,
                >,
            >,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).StreamConfigRequestReceived)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveStreamConfigRequestReceived(&self, token: i64) -> windows_core::Result<()> {
        let this = self;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveStreamConfigRequestReceived)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
    pub fn ClientEndpointInUseChanged<P0>(&self, handler: P0) -> windows_core::Result<i64>
    where
        P0: windows_core::Param<
                windows::Foundation::TypedEventHandler<
                    MidiVirtualDevice,
                    MidiVirtualDeviceClientEndpointInUseChangedEventArgs,
                >,
            >,
    {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).ClientEndpointInUseChanged)(
                windows_core::Interface::as_raw(this),
                handler.param().abi(),
                &mut result__,
            )
            .map(|| result__)
        }
    }
    pub fn RemoveClientEndpointInUseChanged(&self, token: i64) -> windows_core::Result<()> {
        let this = self;
        unsafe {
            (windows_core::Interface::vtable(this).RemoveClientEndpointInUseChanged)(
                windows_core::Interface::as_raw(this),
                token,
            )
            .ok()
        }
    }
}
impl windows_core::RuntimeType for MidiVirtualDevice {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiVirtualDevice>();
}
unsafe impl windows_core::Interface for MidiVirtualDevice {
    type Vtable = <IMidiVirtualDevice as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID = <IMidiVirtualDevice as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiVirtualDevice {
    const NAME: &'static str = "Windows.Devices.Midi2.Transports.Virtual.MidiVirtualDevice";
}
unsafe impl Send for MidiVirtualDevice {}
unsafe impl Sync for MidiVirtualDevice {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiVirtualDeviceClientEndpointInUseChangedEventArgs(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiVirtualDeviceClientEndpointInUseChangedEventArgs,
    windows_core::IUnknown,
    windows_core::IInspectable
);
impl MidiVirtualDeviceClientEndpointInUseChangedEventArgs {
    pub fn IsClientEndpointInUse(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsClientEndpointInUse)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
}
impl windows_core::RuntimeType for MidiVirtualDeviceClientEndpointInUseChangedEventArgs {
    const SIGNATURE: windows_core::imp::ConstBuffer = windows_core::imp::ConstBuffer::for_class::<
        Self,
        IMidiVirtualDeviceClientEndpointInUseChangedEventArgs,
    >();
}
unsafe impl windows_core::Interface for MidiVirtualDeviceClientEndpointInUseChangedEventArgs {
    type Vtable =
        <IMidiVirtualDeviceClientEndpointInUseChangedEventArgs as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiVirtualDeviceClientEndpointInUseChangedEventArgs as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiVirtualDeviceClientEndpointInUseChangedEventArgs {
    const NAME: &'static str = "Windows.Devices.Midi2.Transports.Virtual.MidiVirtualDeviceClientEndpointInUseChangedEventArgs";
}
unsafe impl Send for MidiVirtualDeviceClientEndpointInUseChangedEventArgs {}
unsafe impl Sync for MidiVirtualDeviceClientEndpointInUseChangedEventArgs {}
#[repr(transparent)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MidiVirtualDeviceCreationConfig(windows_core::IUnknown);
windows_core::imp::interface_hierarchy!(
    MidiVirtualDeviceCreationConfig,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::required_hierarchy!(
    MidiVirtualDeviceCreationConfig,
    IMidiServiceTransportPluginConfig
);
impl MidiVirtualDeviceCreationConfig {
    pub fn TransportId(&self) -> windows_core::GUID {
        let this =
            &windows_core::Interface::cast::<IMidiServiceTransportPluginConfig>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TransportId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn ConfigJson(&self) -> Option<windows::Data::Json::JsonObject> {
        let this =
            &windows_core::Interface::cast::<IMidiServiceTransportPluginConfig>(self).unwrap();
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).ConfigJson)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn Name(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Name)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetName(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetName)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Description(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Description)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetDescription(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDescription)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn Manufacturer(&self) -> windows_core::HSTRING {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).Manufacturer)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetManufacturer(&self, value: &windows_core::HSTRING) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetManufacturer)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(value),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn CreateOnlyUmpEndpoints(&self) -> bool {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateOnlyUmpEndpoints)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn SetCreateOnlyUmpEndpoints(&self, value: bool) {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetCreateOnlyUmpEndpoints)(
                windows_core::Interface::as_raw(this),
                value,
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn AssociationId(&self) -> windows_core::GUID {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).AssociationId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            result__
        }
    }
    pub fn DeclaredDeviceIdentity(&self) -> Option<MidiDeclaredDeviceIdentity> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeclaredDeviceIdentity)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetDeclaredDeviceIdentity<P0>(&self, value: P0)
    where
        P0: windows_core::Param<MidiDeclaredDeviceIdentity>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDeclaredDeviceIdentity)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn DeclaredEndpointInfo(&self) -> Option<MidiDeclaredEndpointInfo> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).DeclaredEndpointInfo)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetDeclaredEndpointInfo<P0>(&self, value: P0)
    where
        P0: windows_core::Param<MidiDeclaredEndpointInfo>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetDeclaredEndpointInfo)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn UserSuppliedInfo(&self) -> Option<MidiEndpointUserSuppliedInfo> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).UserSuppliedInfo)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn SetUserSuppliedInfo<P0>(&self, value: P0)
    where
        P0: windows_core::Param<MidiEndpointUserSuppliedInfo>,
    {
        let this = self;
        unsafe {
            let hresult__ = (windows_core::Interface::vtable(this).SetUserSuppliedInfo)(
                windows_core::Interface::as_raw(this),
                value.param().abi(),
            );
            debug_assert!(hresult__.0 == 0);
        }
    }
    pub fn FunctionBlocks(
        &self,
    ) -> Option<windows_collections::IVector<MidiFunctionBlock>> {
        let this = self;
        unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).FunctionBlocks)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            debug_assert!(hresult__.0 == 0);
            core::mem::transmute(result__)
        }
    }
    pub fn CreateInstance<P3>(
        name: &windows_core::HSTRING,
        description: &windows_core::HSTRING,
        manufacturer: &windows_core::HSTRING,
        declaredendpointinfo: P3,
    ) -> windows_core::Result<MidiVirtualDeviceCreationConfig>
    where
        P3: windows_core::Param<MidiDeclaredEndpointInfo>,
    {
        Self::IMidiVirtualDeviceCreationConfigFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                core::mem::transmute_copy(description),
                core::mem::transmute_copy(manufacturer),
                declaredendpointinfo.param().abi(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance2<P3, P4>(
        name: &windows_core::HSTRING,
        description: &windows_core::HSTRING,
        manufacturer: &windows_core::HSTRING,
        declaredendpointinfo: P3,
        declareddeviceidentity: P4,
    ) -> windows_core::Result<MidiVirtualDeviceCreationConfig>
    where
        P3: windows_core::Param<MidiDeclaredEndpointInfo>,
        P4: windows_core::Param<MidiDeclaredDeviceIdentity>,
    {
        Self::IMidiVirtualDeviceCreationConfigFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance2)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                core::mem::transmute_copy(description),
                core::mem::transmute_copy(manufacturer),
                declaredendpointinfo.param().abi(),
                declareddeviceidentity.param().abi(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    pub fn CreateInstance3<P3, P4, P5>(
        name: &windows_core::HSTRING,
        description: &windows_core::HSTRING,
        manufacturer: &windows_core::HSTRING,
        declaredendpointinfo: P3,
        declareddeviceidentity: P4,
        usersuppliedinfo: P5,
    ) -> windows_core::Result<MidiVirtualDeviceCreationConfig>
    where
        P3: windows_core::Param<MidiDeclaredEndpointInfo>,
        P4: windows_core::Param<MidiDeclaredDeviceIdentity>,
        P5: windows_core::Param<MidiEndpointUserSuppliedInfo>,
    {
        Self::IMidiVirtualDeviceCreationConfigFactory(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            (windows_core::Interface::vtable(this).CreateInstance3)(
                windows_core::Interface::as_raw(this),
                core::mem::transmute_copy(name),
                core::mem::transmute_copy(description),
                core::mem::transmute_copy(manufacturer),
                declaredendpointinfo.param().abi(),
                declareddeviceidentity.param().abi(),
                usersuppliedinfo.param().abi(),
                &mut result__,
            )
            .and_then(|| windows_core::Type::from_abi(result__))
        })
    }
    fn IMidiVirtualDeviceCreationConfigFactory<
        R,
        F: FnOnce(&IMidiVirtualDeviceCreationConfigFactory) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiVirtualDeviceCreationConfig,
            IMidiVirtualDeviceCreationConfigFactory,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeType for MidiVirtualDeviceCreationConfig {
    const SIGNATURE: windows_core::imp::ConstBuffer =
        windows_core::imp::ConstBuffer::for_class::<Self, IMidiVirtualDeviceCreationConfig>();
}
unsafe impl windows_core::Interface for MidiVirtualDeviceCreationConfig {
    type Vtable = <IMidiVirtualDeviceCreationConfig as windows_core::Interface>::Vtable;
    const IID: windows_core::GUID =
        <IMidiVirtualDeviceCreationConfig as windows_core::Interface>::IID;
}
impl windows_core::RuntimeName for MidiVirtualDeviceCreationConfig {
    const NAME: &'static str =
        "Windows.Devices.Midi2.Transports.Virtual.MidiVirtualDeviceCreationConfig";
}
unsafe impl Send for MidiVirtualDeviceCreationConfig {}
unsafe impl Sync for MidiVirtualDeviceCreationConfig {}
pub struct MidiVirtualDeviceManager;
impl MidiVirtualDeviceManager {
    pub fn IsTransportAvailable() -> windows_core::Result<bool> {
        Self::IMidiVirtualDeviceManagerStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).IsTransportAvailable)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn TransportId() -> windows_core::Result<windows_core::GUID> {
        Self::IMidiVirtualDeviceManagerStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).TransportId)(
                windows_core::Interface::as_raw(this),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(result__)
        })
    }
    pub fn CreateVirtualDevice<P0>(creationconfig: P0) -> windows_core::Result<Option<MidiVirtualDevice>>
    where
        P0: windows_core::Param<MidiVirtualDeviceCreationConfig>,
    {
        Self::IMidiVirtualDeviceManagerStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this).CreateVirtualDevice)(
                windows_core::Interface::as_raw(this),
                creationconfig.param().abi(),
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    pub fn GetAssociatedClientEndpointDeviceId(
        associationid: windows_core::GUID,
    ) -> windows_core::Result<windows_core::HSTRING> {
        Self::IMidiVirtualDeviceManagerStatics(|this| unsafe {
            let mut result__ = core::mem::zeroed();
            let hresult__ = (windows_core::Interface::vtable(this)
                .GetAssociatedClientEndpointDeviceId)(
                windows_core::Interface::as_raw(this),
                associationid,
                &mut result__,
            );
            hresult__.ok()?;
            Ok(core::mem::transmute(result__))
        })
    }
    fn IMidiVirtualDeviceManagerStatics<
        R,
        F: FnOnce(&IMidiVirtualDeviceManagerStatics) -> windows_core::Result<R>,
    >(
        callback: F,
    ) -> windows_core::Result<R> {
        static SHARED: windows_core::imp::FactoryCache<
            MidiVirtualDeviceManager,
            IMidiVirtualDeviceManagerStatics,
        > = windows_core::imp::FactoryCache::new();
        SHARED.call(callback)
    }
}
impl windows_core::RuntimeName for MidiVirtualDeviceManager {
    const NAME: &'static str = "Windows.Devices.Midi2.Transports.Virtual.MidiVirtualDeviceManager";
}
