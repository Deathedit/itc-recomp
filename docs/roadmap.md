# Roadmap

Plan: `docs/plans/abi.md` (contract), the approved plan's milestones:

- [x] Step 0: workspace, shell.nix, abi (frozen), xex crate, itc-dump, guest-stub
- [x] Stream A (recompiler): M1 decoder → M3 compile-time spike → M2 analyse → M4 full recomp (0 untranslated) → M5 semantic tests (see notes.md "Recompiler")
- [x] Stream B (runtime): R1 memory/heaps/loader → R2 guest thread → R3 sync → R4 VFS → R5 PM4 + swapchain (47 tests; `docs/plans/runtime.md`)
- [ ] Integration: I1 CRT init/main → I2 Vd* + PM4 → I3 first XE_SWAP → I4 frame presented (clear colour)
