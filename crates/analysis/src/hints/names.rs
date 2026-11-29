//! Names hints print: EE kernel syscalls, device registers and COP0
//! registers.

/// The EE kernel's syscalls by number, as PCSX2 names them
/// (`R5900::bios`). `RFU` entries are reserved slots.
const SYSCALLS: [&str; 128] = [
    // 0x00
    "RFU000_FullReset",
    "ResetEE",
    "SetGsCrt",
    "RFU003",
    "Exit",
    "RFU005",
    "LoadExecPS2",
    "ExecPS2",
    "RFU008",
    "RFU009",
    "AddSbusIntcHandler",
    "RemoveSbusIntcHandler",
    "Interrupt2Iop",
    "SetVTLBRefillHandler",
    "SetVCommonHandler",
    "SetVInterruptHandler",
    // 0x10
    "AddIntcHandler",
    "RemoveIntcHandler",
    "AddDmacHandler",
    "RemoveDmacHandler",
    "_EnableIntc",
    "_DisableIntc",
    "_EnableDmac",
    "_DisableDmac",
    "_SetAlarm",
    "_ReleaseAlarm",
    "_iEnableIntc",
    "_iDisableIntc",
    "_iEnableDmac",
    "_iDisableDmac",
    "_iSetAlarm",
    "_iReleaseAlarm",
    // 0x20
    "CreateThread",
    "DeleteThread",
    "StartThread",
    "ExitThread",
    "ExitDeleteThread",
    "TerminateThread",
    "iTerminateThread",
    "DisableDispatchThread",
    "EnableDispatchThread",
    "ChangeThreadPriority",
    "iChangeThreadPriority",
    "RotateThreadReadyQueue",
    "iRotateThreadReadyQueue",
    "ReleaseWaitThread",
    "iReleaseWaitThread",
    "GetThreadId",
    // 0x30
    "ReferThreadStatus",
    "iReferThreadStatus",
    "SleepThread",
    "WakeupThread",
    "_iWakeupThread",
    "CancelWakeupThread",
    "iCancelWakeupThread",
    "SuspendThread",
    "iSuspendThread",
    "ResumeThread",
    "iResumeThread",
    "JoinThread",
    "RFU060",
    "RFU061",
    "EndOfHeap",
    "RFU063",
    // 0x40
    "CreateSema",
    "DeleteSema",
    "SignalSema",
    "iSignalSema",
    "WaitSema",
    "PollSema",
    "iPollSema",
    "ReferSemaStatus",
    "iReferSemaStatus",
    "RFU073",
    "SetOsdConfigParam",
    "GetOsdConfigParam",
    "GetGsHParam",
    "GetGsVParam",
    "SetGsHParam",
    "SetGsVParam",
    // 0x50
    "RFU080_CreateEventFlag",
    "RFU081_DeleteEventFlag",
    "RFU082_SetEventFlag",
    "RFU083_iSetEventFlag",
    "RFU084_ClearEventFlag",
    "RFU085_iClearEventFlag",
    "RFU086_WaitEventFlag",
    "RFU087_PollEventFlag",
    "RFU088_iPollEventFlag",
    "RFU089_ReferEventFlagStatus",
    "RFU090_iReferEventFlagStatus",
    "RFU091_GetEntryAddress",
    "EnableIntcHandler_iEnableIntcHandler",
    "DisableIntcHandler_iDisableIntcHandler",
    "EnableDmacHandler_iEnableDmacHandler",
    "DisableDmacHandler_iDisableDmacHandler",
    // 0x60
    "KSeg0",
    "EnableCache",
    "DisableCache",
    "GetCop0",
    "FlushCache",
    "RFU101",
    "CpuConfig",
    "iGetCop0",
    "iFlushCache",
    "RFU105",
    "iCpuConfig",
    "sceSifStopDma",
    "SetCPUTimerHandler",
    "SetCPUTimer",
    "SetOsdConfigParam2",
    "GetOsdConfigParam2",
    // 0x70
    "GsGetIMR_iGsGetIMR",
    "GsGetIMR_iGsPutIMR",
    "SetPgifHandler",
    "SetVSyncFlag",
    "RFU116",
    "print",
    "sceSifDmaStat_isceSifDmaStat",
    "sceSifSetDma_isceSifSetDma",
    "sceSifSetDChain_isceSifSetDChain",
    "sceSifSetReg",
    "sceSifGetReg",
    "ExecOSD",
    "Deci2Call",
    "PSMode",
    "MachineType",
    "GetMemorySize",
];

/// The name of EE syscall `number`.
pub(super) fn syscall(number: u32) -> Option<&'static str> {
    SYSCALLS.get(number as usize).copied()
}

/// The device register at EE `address`: physical, or through the KSEG0
/// and KSEG1 windows code reaches them by.
pub(super) fn device_register(address: u32) -> Option<&'static str> {
    crate::hardware::register_at(address).map(|r| r.name)
}

/// COP0 register names as hints print them.
const COP0: [&str; 32] = [
    "Index",
    "Random",
    "EntryLo0",
    "EntryLo1",
    "Context",
    "PageMask",
    "Wired",
    "Reserved7",
    "BadVAddr",
    "Count",
    "EntryHi",
    "Compare",
    "Status",
    "Cause",
    "EPC",
    "PRId",
    "Config",
    "Reserved17",
    "Reserved18",
    "Reserved19",
    "Reserved20",
    "Reserved21",
    "Reserved22",
    "BadPAddr",
    "Debug",
    "Perf",
    "Reserved26",
    "Reserved27",
    "TagLo",
    "TagHi",
    "ErrorEPC",
    "Reserved31",
];

/// The name of COP0 register `index` (0..32).
pub(super) fn cop0(index: u32) -> &'static str {
    COP0[index as usize & 31]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_registers() {
        assert_eq!(device_register(0x1000_f000), Some("INTC_STAT"));
        assert_eq!(device_register(0xb200_1000), Some("GS_CSR"), "through KSEG1");
        assert_eq!(device_register(0x1000_f004), None);
    }

    #[test]
    fn syscalls() {
        assert_eq!(syscall(0x3c), Some("RFU060"));
        assert_eq!(syscall(0x02), Some("SetGsCrt"));
        assert_eq!(syscall(0x80), None);
    }
}
