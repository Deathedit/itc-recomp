# Findings: Import Tuner Challenge (Xbox 360), all-Rust recomp

## default.xex (itc-dump, 2026-12-01)
- XEX2, module flags 0x1 (title), original name `TXR.pe`, title id 555307EE, media 1E9F4315, version 1, disc 1/1.
- Encrypted, retail key; basic compression (no LZX). Image fnv1a `3ef5210bacfc98d2`.
- Base 0x82000000, image 0x9B0000, entry **0x82296C80**, stack 0x40000, image flags 0x8, system flags 0x600, no export table.
- Pages: 0x82000000 RO 0x90000 | 0x82090000 **code 0x570000** | 0x82600000 data 0x380000 | 0x82980000 RO 0x30000 (64 KiB pages).
- PE sections: .rdata 0x82000600, .pdata 0x82077400 (+0x17000), .text 0x82090000 (+0x54C200),
  seven `.embsec_` executable sections 0x825DC200–0x825FC200 (check: code or embedded data?),
  .data 0x82600000, .XEXID, .idata 0x82980000, .XBLD, .reloc.
- .pdata: 11,730 functions covering 0x50C0D4 bytes.
- TLS: 64 slots, **no raw data** (so TLS+0x10 = 0xFFFFFFFF, as in MX).
- Static libs all XDK 2.0.3215 (X3DAUD/XACT/D3D9 qfe 1): XAPILIB D3D9 D3DX9 XGRAPHC XBOXKRNL XNET XAUD X3DAUD XMEDIA XONLINE XHV XMP LIBCPMT XACT.
- Imports: xam.xex 63 functions; xboxkrnl.exe 125 functions + 10 variables; all ordinals named by Xenia's tables.
  Notable: RtlRaiseException, RtlUnwind, RtlCaptureContext (C++ exceptions/SEH likely used),
  VdSwap, VdInitializeRingBuffer, VdEnableRingBufferRPtrWriteBack, VdIsHSIOTrainingSucceeded,
  VdRetrainEDRAM(Worker), VdInitializeScalerCommandBuffer, VdGetSystemCommandBuffer, KeLockL2/KeUnlockL2.

## Runtime (stream B, 2026-12-01)
- Plan and layout: `docs/plans/runtime.md`. 47 unit tests (`cargo test -p itc-runtime`).
- `itc --dump-imports`: 198 imports bind; the 18 stubs left are Winsock/XNet (no network),
  RtlCaptureContext, RtlUnwind and __C_specific_handler.
- **SEH is not implemented.** RtlRaiseException logs and stops the run. If the game throws C++
  exceptions (it imports all three), unwinding needs a runtime design (hooks on the CRT's
  `__CxxThrowException`, or `.pdata`-driven unwinding).
- Critical sections are used as XAPI lays them out (big-endian): LockCount +0x10 (-1 = free),
  RecursionCount +0x14, OwningThread +0x18 = the owner's KTHREAD. If the XDK inlines the
  uncontended path of EnterCriticalSection (an interlocked increment of LockCount), the runtime
  must stay compatible with it. Watch for hangs in RtlEnterCriticalSection.
- Timebase 49.875 MHz: `mftb` in the recompiled code must use the same rate.
- Guesses for XDK 2.0.3215, to check against the first real calls (`[vd]` lines log each Vd
  import's r3–r10 once):
  - VdSwap (pointer vs value width/height)
  - VdGetSystemCommandBuffer
  - VdInitializeScalerCommandBuffer (dest/count on the stack)
  - XamUserGetXUID (with or without the type argument)
  - XamShowDeviceSelectorUI
- XamUserReadProfileSettings answers every setting with source 0 (default), so the game uses its
  own defaults.
- Content packages are folders, `USER/content/<type:08X>/<file name>`. A package is mounted as
  `<root>:` until XamContentClose. Saves go there, `cache:` goes to `USER/`.
- The GPU skips draws, so the first frames show only clears: resolves fill their destination with
  RB_COLOR_CLEAR. A black or flat-colour window with "draws skipped: N" in `itc.log` is the
  expected I4 result.
- Interrupt callbacks run on host threads: the vblank thread (source 0, cpu 2) and the CP thread
  for PM4 INTERRUPT (source 1). Each writes the cpu number to PCR+0x10C before the call.
- Window keys:
  - arrows: d-pad
  - Enter: Start; Backspace: Back
  - Space/Z: A; X/Esc: B; C: X; V: Y
  - Q/E: shoulders
  - WASD: left stick; IJKL: right stick
  - LShift: right trigger; LCtrl: left trigger

## C++ exceptions / SEH (checked 2026-12-01)
- Only 5 RTTI type descriptors (`.?AV`) in the image; the `lis rX,0xE06D` ('msc' exception code) sites are all in
  the CRT/library range (0x825ADB98, 0x825B4CE8, 0x825B514C, 0x825B53EC, 0x825B5C1C, 0x825B5FFC).
  So C++ throws exist only as library support (bad_alloc etc.); game code doesn't appear to use them.
- Thunks: RtlRaiseException 0x825DB964, RtlUnwind 0x825DBF64, RtlCaptureContext 0x825DBF74,
  __C_specific_handler 0x825DB844 (SEH, only reached on a raised exception).
- Decision: the runtime logs and stops on RtlRaiseException (as now). Revisit only if a run hits it.
