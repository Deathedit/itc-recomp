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

## Recompiler (Stream A, 2026-12-01)
`itc-recomp config/itc.toml` (crates/ppc, crates/analyse, crates/recomp) writes generated/guest-00..46,
guest-big, guest-index, report.txt, symbols.tsv, shards.txt and config/switch_tables.toml. Analysis ~100 ms,
emission ~230 ms; output is deterministic and files are written only when their bytes change.

- **M1 decoder** (`itc-dis <xex> hist|dis|sections`): 1,412,113 words in code, 12,543 zero, 752 import-thunk
  words (188 thunks at 0x825DB4A4..0x825DC1C0, inside .text), 267 opcodes used, **0 unknown**.
  VMX/VMX128 operands of all 27,887 vector instructions match XenonRecomp's libopcodes.
  The seven `.embsec_` sections are real code (85 .pdata functions).
- **M2 analysis**: 16,249 functions, 1,411,934 instructions: 11,724 from .pdata (11,730 entries; 6 skipped as
  helpers or zero-size), 4,510 call/tail/gap targets (leaf functions and vtable thunks
  without .pdata), 15 funclet entries (`bl` into the middle of a function: a separate function to the
  parent's end, overlapping it). Non-zero words outside functions/helpers/thunks: 0.
  - Helpers (inlined at every call, recorded and checked in itc.toml): __savegprlr_14 825A6E50,
    __restgprlr_14 825A6EA0, __savefpr_14 825A78E0, __restfpr_14 825A792C, __savevmx_14 825A7980,
    __savevmx_64 825A7A14, __restvmx_14 825A7C18, __restvmx_64 825A7CAC.
  - setjmp 825AC4B0, longjmp 825AC390; 4 setjmp sites (8236549C, 82365774, 8240BE08, 8240C3D0).
    jmp_buf: f14-31 at 0, r1 0x90, r13-31 0x98, cr 0x130, lr 0x134.
  - Jump tables: 327 (304 bounded by a compare, 2 by a mask, 1 inline, 19 "byte range" = every
    B + (byte << s) inside the function, 1 config override). 233 bctr are indirect calls (function
    pointers, incl. arrays of function pointers in .data). Unresolved table-like bctr: 0.
    Unresolved call/branch targets: 0. Label checker failures: 0. 39 functions end in a no-return call.
  - Data in .text: one word (825B8AF4) in `invalid_instructions`.
- **M4**: 0 untranslated instructions. Shards: 47 x ~30k instructions + guest-big (5 functions over
  4,000 instructions, 31k instructions); 114 MB of Rust.
- **M3 build cost** (16-thread host, `-j 10`, rustc 1.98.1, x86-64-v3, lld). Max RSS = the largest single
  rustc; with -j 10 up to ten run at once.

  | build | wall | CPU | max RSS (one rustc) |
  |---|---|---|---|
  | release, all guest crates (`-p guest-index`, opt 2, cgu 4) | 38 s | 340 s | 0.7 GiB |
  | dev, all guest crates (opt 1) | 36 s | 330 s | 0.75 GiB |
  | one typical shard (guest-00), dev / release | 4.6 / 4.7 s | | 0.41 / 0.46 GiB |
  | slowest shard (guest-41: one 265-arm function), dev / release | 12 / 13 s | | 0.58 GiB |
  | guest-big (opt 1) | 5.5 s | | 0.7 GiB |
  | guest-index | 0.5 s | | |

  Shard times: min 3.6 s, mean 7.3 s, max 19 s (inside a full build). Release opt-level 3 costs the same as 2
  (35 s): the front end dominates. Opt-level is applied through generated per-crate profile sections in the
  root Cargo.toml (Cargo has no glob for package names). Cross-shard calls are `extern "C-unwind"`
  declarations resolved by the final link: a test binary depending on guest-index linked with lld in dev and
  release (35 MB) and read all 16,235 function pointers.
- **M5** `cargo test -p itc-recomp --test semantics`: guest functions assembled from hand-encoded words go
  through the real analysis + emitter and run against mapped guest memory; 62 checks pass (rlwinm/rlwimi/
  rldicl/srawi, carry/overflow, compares, CR logic, mfcr/mtcrf, fctiw/fctiwz in all four rounding modes,
  frsp/fadds/fused fmadd, lwarx/stwcx., vperm/vsldoi/splats/vpermwi128/vrlimi128/vmrghw, lvsl/lvlx/lvrx,
  vpkd3d128/vupkd3d128, setjmp/longjmp).
- Semantics notes: CA from 32-bit sums and record forms on the low word (Xenia); VMX float ops are not
  flushed to zero (VSCR NJ not modelled); vmsum3/4fp128 are exact-then-rounded (Xenia DOT_PRODUCT);
  vmaddfp is fused. lwarx/stwcx. = reservation value + compare-exchange (an ABA store is not detected).
- For the runtime: C++ EH (RtlUnwind is imported) is not handled by the recompiler; candidates to hook are
  the context restore at ~0x825B8A00 (ends `mtlr r3 ... blr`) and the funclet caller 0x825A6EF4
  (`mtctr r4; mr r12,r5; bctr`).
