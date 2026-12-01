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
