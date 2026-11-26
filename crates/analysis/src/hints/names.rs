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

/// EE device registers by physical address, sorted.
const DEVICE_REGISTERS: &[(u32, &str)] = &[
    (0x1000_0000, "T0_COUNT"),
    (0x1000_0010, "T0_MODE"),
    (0x1000_0020, "T0_COMP"),
    (0x1000_0030, "T0_HOLD"),
    (0x1000_0800, "T1_COUNT"),
    (0x1000_0810, "T1_MODE"),
    (0x1000_0820, "T1_COMP"),
    (0x1000_0830, "T1_HOLD"),
    (0x1000_1000, "T2_COUNT"),
    (0x1000_1010, "T2_MODE"),
    (0x1000_1020, "T2_COMP"),
    (0x1000_1800, "T3_COUNT"),
    (0x1000_1810, "T3_MODE"),
    (0x1000_1820, "T3_COMP"),
    (0x1000_3000, "GIF_CTRL"),
    (0x1000_3010, "GIF_MODE"),
    (0x1000_3020, "GIF_STAT"),
    (0x1000_3040, "GIF_TAG0"),
    (0x1000_3050, "GIF_TAG1"),
    (0x1000_3060, "GIF_TAG2"),
    (0x1000_3070, "GIF_TAG3"),
    (0x1000_3080, "GIF_CNT"),
    (0x1000_3090, "GIF_P3CNT"),
    (0x1000_30a0, "GIF_P3TAG"),
    (0x1000_3800, "VIF0_STAT"),
    (0x1000_3810, "VIF0_FBRST"),
    (0x1000_3820, "VIF0_ERR"),
    (0x1000_3830, "VIF0_MARK"),
    (0x1000_3840, "VIF0_CYCLE"),
    (0x1000_3850, "VIF0_MODE"),
    (0x1000_3860, "VIF0_NUM"),
    (0x1000_3870, "VIF0_MASK"),
    (0x1000_3880, "VIF0_CODE"),
    (0x1000_3890, "VIF0_ITOPS"),
    (0x1000_38d0, "VIF0_ITOP"),
    (0x1000_3c00, "VIF1_STAT"),
    (0x1000_3c10, "VIF1_FBRST"),
    (0x1000_3c20, "VIF1_ERR"),
    (0x1000_3c30, "VIF1_MARK"),
    (0x1000_3c40, "VIF1_CYCLE"),
    (0x1000_3c50, "VIF1_MODE"),
    (0x1000_3c60, "VIF1_NUM"),
    (0x1000_3c70, "VIF1_MASK"),
    (0x1000_3c80, "VIF1_CODE"),
    (0x1000_3c90, "VIF1_ITOPS"),
    (0x1000_3cc0, "VIF1_BASE"),
    (0x1000_3cd0, "VIF1_OFST"),
    (0x1000_3ce0, "VIF1_TOPS"),
    (0x1000_3cf0, "VIF1_ITOP"),
    (0x1000_3d00, "VIF1_TOP"),
    (0x1000_8000, "D0_CHCR"),
    (0x1000_9000, "D1_CHCR"),
    (0x1000_a000, "D2_CHCR"),
    (0x1000_b000, "D3_CHCR"),
    (0x1000_b400, "D4_CHCR"),
    (0x1000_c000, "D5_CHCR"),
    (0x1000_c400, "D6_CHCR"),
    (0x1000_c800, "D7_CHCR"),
    (0x1000_d000, "D8_CHCR"),
    (0x1000_d400, "D9_CHCR"),
    (0x1000_e000, "D_CTRL"),
    (0x1000_e010, "D_STAT"),
    (0x1000_e020, "D_PCR"),
    (0x1000_e030, "D_SQWC"),
    (0x1000_e040, "D_RBSR"),
    (0x1000_e050, "D_RBOR"),
    (0x1000_e060, "D_STADR"),
    (0x1000_f000, "INTC_STAT"),
    (0x1000_f010, "INTC_MASK"),
    (0x1000_f200, "SIF_MSCOM"),
    (0x1000_f210, "SIF_SMCOM"),
    (0x1000_f220, "SIF_MSFLAG"),
    (0x1000_f230, "SIF_SMFLAG"),
    (0x1000_f240, "SIF_BD6"),
    (0x1000_f250, "SIF_F250"),
    (0x1000_f260, "SIF_F260"),
    (0x1200_0000, "GS_PMODE"),
    (0x1200_0010, "GS_SMODE1"),
    (0x1200_0020, "GS_SMODE2"),
    (0x1200_0030, "GS_SRFSH"),
    (0x1200_0040, "GS_SYNCH1"),
    (0x1200_0050, "GS_SYNCH2"),
    (0x1200_0060, "GS_SYNCV"),
    (0x1200_0070, "GS_DISPFB1"),
    (0x1200_0080, "GS_DISPLAY1"),
    (0x1200_0090, "GS_DISPFB2"),
    (0x1200_00a0, "GS_DISPLAY2"),
    (0x1200_00b0, "GS_EXTBUF"),
    (0x1200_00c0, "GS_EXTDATA"),
    (0x1200_00d0, "GS_EXTWRITE"),
    (0x1200_00e0, "GS_BGCOLOR"),
    (0x1200_1000, "GS_CSR"),
    (0x1200_1010, "GS_IMR"),
    (0x1200_1040, "GS_BUSDIR"),
    (0x1200_1080, "GS_SIGLBLID"),
];

/// The device register at EE `address`: physical, or through the KSEG0
/// and KSEG1 windows code reaches them by.
pub(super) fn device_register(address: u32) -> Option<&'static str> {
    let physical =
        if address & 0xc000_0000 == 0x8000_0000 { address & 0x1fff_ffff } else { address };
    DEVICE_REGISTERS
        .binary_search_by_key(&physical, |&(at, _)| at)
        .ok()
        .map(|i| DEVICE_REGISTERS[i].1)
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
    fn device_registers_are_sorted() {
        assert!(DEVICE_REGISTERS.windows(2).all(|w| w[0].0 < w[1].0));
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
