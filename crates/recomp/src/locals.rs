//! Guest registers in Rust locals (stage 1 of "registers in locals").
//!
//! The emitter writes every register access as a `ctx` field (`ctx.r[3]`).
//! `ctx` escapes into every call and guest memory is reached through
//! integer-to-pointer casts, so LLVM keeps reloading and storing those
//! fields around memory accesses. This pass rewrites one emitted function
//! body so that the registers it uses live in locals (`_r3`, `_f1`, `_v64`,
//! `_cr6`, `_lr`, `_ctr`, `_so`, `_ca`), loaded from `ctx` on entry and synced
//! only where something else can see `ctx`:
//!
//! - before a call (`sub_X(ctx)`, `call_indirect(ctx, ..)`,
//!   `abi::insn_hook(ctx, ..)`, `unresolved(ctx, ..)`), the locals the function
//!   writes are stored back; after it, every local is reloaded (the callee
//!   may change any register: no reliance on the ABI's nonvolatile ones);
//!   nothing after a call that is followed by `return;` or doesn't return;
//! - before every other `return;`, and at the end of a body that falls off
//!   its end, the written locals are stored back;
//! - `trap(ctx, ..)` panics and reads `ctx` only for its message: no sync.
//!
//! Functions that pass `ctx` anywhere else (mfcr, lwarx, stwcx, mtmsrd,
//! xer_set, mtcrf, setjmp frames) are left as they are: `None`.
//!
//! By default (`register_locals = "leaf"`) only functions without calls are
//! rewritten: there the syncs are the entry loads and the stores at return,
//! and guest-main spends about 11% less CPU per frame. With calls as well
//! (`"all"`) the stores and reloads at every call cost more than they save
//! (guest-main about 5% slower) and the binary grows by 30%.
//!
//! Locals make the context stale between syncs: a fault's back chain,
//! `ITC_SAMPLE` and thread dumps see registers as of the last call or return.
//! The build passes `-disable-early-taildup` to LLVM (`.cargo/config.toml`):
//! early tail duplication lost a value on one path of a localized function's
//! dispatch loop (sub_823BB048, wrong at opt-level 2 only).

use std::collections::BTreeSet;

/// A register kept in a local, in sorted order for the prologue.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Reg {
    R(u8),
    F(u8),
    V(u8),
    Cr(u8),
    Lr,
    Ctr,
    So,
    Ca,
}

impl Reg {
    fn local(self) -> String {
        match self {
            Reg::R(n) => format!("_r{n}"),
            Reg::F(n) => format!("_f{n}"),
            Reg::V(n) => format!("_v{n}"),
            Reg::Cr(n) => format!("_cr{n}"),
            Reg::Lr => "_lr".into(),
            Reg::Ctr => "_ctr".into(),
            Reg::So => "_so".into(),
            Reg::Ca => "_ca".into(),
        }
    }
    fn field(self) -> String {
        match self {
            Reg::R(n) => format!("ctx.r[{n}]"),
            Reg::F(n) => format!("ctx.f[{n}]"),
            Reg::V(n) => format!("ctx.v[{n}]"),
            Reg::Cr(n) => format!("ctx.cr[{n}]"),
            Reg::Lr => "ctx.lr".into(),
            Reg::Ctr => "ctx.ctr".into(),
            Reg::So => "ctx.xer.so".into(),
            Reg::Ca => "ctx.xer.ca".into(),
        }
    }
}

/// Calls that take the whole context and that the pass syncs around.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CallKind {
    /// Flush before, reload after (unless `return;` follows).
    Normal,
    /// Doesn't return: flush before only.
    NoReturn,
    /// `trap`: nothing.
    Trap,
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// `ctx` at `i` as a whole identifier.
fn ctx_at(b: &[u8], i: usize) -> bool {
    b[i..].starts_with(b"ctx") && (i == 0 || !is_ident(b[i - 1])) && b.get(i + 3).is_none_or(|&c| !is_ident(c))
}

/// The register field starting at `i` (`ctx.r[3]`...): the register and
/// the length of the text.
fn reg_at(b: &[u8], i: usize) -> Option<(Reg, usize)> {
    let rest = &b[i + 3..];
    let indexed = |prefix: &[u8], mk: fn(u8) -> Reg| -> Option<(Reg, usize)> {
        let r = rest.strip_prefix(prefix)?;
        let digits = r.iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 || r.get(digits) != Some(&b']') {
            return None;
        }
        let n: u8 = std::str::from_utf8(&r[..digits]).ok()?.parse().ok()?;
        Some((mk(n), 3 + prefix.len() + digits + 1))
    };
    let named = |name: &[u8], reg: Reg| -> Option<(Reg, usize)> {
        let r = rest.strip_prefix(name)?;
        r.first().is_none_or(|&c| !is_ident(c)).then_some((reg, 3 + name.len()))
    };
    indexed(b".r[", Reg::R)
        .or_else(|| indexed(b".f[", Reg::F))
        .or_else(|| indexed(b".v[", Reg::V))
        .or_else(|| indexed(b".cr[", Reg::Cr))
        .or_else(|| named(b".lr", Reg::Lr))
        .or_else(|| named(b".ctr", Reg::Ctr))
        .or_else(|| named(b".xer.so", Reg::So))
        .or_else(|| named(b".xer.ca", Reg::Ca))
}

/// Context fields that stay in `ctx` (not registers the pass renames, and
/// never touched as a whole by the renamed ones).
fn other_field_at(b: &[u8], i: usize) -> bool {
    let rest = &b[i + 3..];
    [&b".msr"[..], b".fpscr", b".reserve_addr", b".reserve_val", b".host"]
        .iter()
        .any(|f| rest.strip_prefix(*f).is_some_and(|r| r.first().is_none_or(|&c| !is_ident(c))))
}

/// The call whose argument list starts with the `ctx` at `i`: its kind and
/// where its name starts. None: not a call the pass knows.
fn call_before(b: &[u8], i: usize) -> Option<(CallKind, usize)> {
    if i == 0 || b[i - 1] != b'(' {
        return None;
    }
    let end = i - 1;
    let mut start = end;
    while start > 0 && (is_ident(b[start - 1]) || b[start - 1] == b':') {
        start -= 1;
    }
    let name = std::str::from_utf8(&b[start..end]).ok()?;
    let kind = match name {
        "call_indirect" | "abi::insn_hook" => CallKind::Normal,
        "unresolved" => CallKind::NoReturn,
        "trap" => CallKind::Trap,
        n if n.strip_prefix("sub_").is_some_and(|h| h.len() == 8 && h.bytes().all(|c| c.is_ascii_hexdigit())) => CallKind::Normal,
        _ => return None,
    };
    Some((kind, start))
}

/// The index just past the `;` ending the call statement whose argument
/// list opens at `open` (the `(`).
fn statement_end(b: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut k = open;
    while k < b.len() {
        match b[k] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return (b.get(k + 1) == Some(&b';')).then_some(k + 2);
                }
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// Whether the local ending at `j` (just past the register text) is
/// written: assigned (`=`, `op=`, also through `.field` or `[..]`) or
/// borrowed mutably.
fn written_after(b: &[u8], start: usize, j: usize) -> bool {
    if b[..start].ends_with(b"&mut ") {
        return true;
    }
    let mut k = j;
    // `.field` / `.0` / `[..]` suffixes (not method calls).
    loop {
        if b.get(k) == Some(&b'.') {
            let n = b[k + 1..].iter().take_while(|&&c| is_ident(c)).count();
            if n == 0 || b.get(k + 1 + n) == Some(&b'(') {
                break;
            }
            k += 1 + n;
        } else if b.get(k) == Some(&b'[') {
            let Some(close) = b[k..].iter().position(|&c| c == b']') else { break };
            k += close + 1;
        } else {
            break;
        }
    }
    while b.get(k) == Some(&b' ') {
        k += 1;
    }
    let rest = &b[k.min(b.len())..];
    if assigns(rest) {
        return true;
    }
    if ["+=", "-=", "*=", "/=", "%=", "|=", "&=", "^=", "<<=", ">>="].iter().any(|op| rest.starts_with(op.as_bytes())) {
        return true;
    }
    // An element of a tuple that is assigned: `(_r3, _ca) = addc32(..)`.
    let mut p = start;
    while p > 0 && b[p - 1] == b' ' {
        p -= 1;
    }
    if p == 0 || !matches!(b[p - 1], b'(' | b',') {
        return false;
    }
    let mut depth = 0i32;
    let mut k = j;
    while k < b.len() {
        match b[k] {
            b'(' => depth += 1,
            b')' if depth == 0 => {
                let mut m = k + 1;
                while b.get(m) == Some(&b' ') {
                    m += 1;
                }
                return assigns(&b[m.min(b.len())..]);
            }
            b')' => depth -= 1,
            b';' | b'{' | b'}' | b'\n' => return false,
            _ => {}
        }
        k += 1;
    }
    false
}

/// `rest` starts with a plain assignment (`=`, not `==` or `=>`).
fn assigns(rest: &[u8]) -> bool {
    rest.starts_with(b"=") && !rest.starts_with(b"==") && !rest.starts_with(b"=>")
}

/// The body with registers in locals, and the prologue to put before it.
/// None: leave the function as it is.
/// `leaf_only`: only if the function makes no calls (traps aside).
pub fn localize(body: &str, leaf_only: bool) -> Option<String> {
    let b = body.as_bytes();
    // Pass 1: the registers used and written, and that every whole-`ctx`
    // use is a known call.
    let mut used = BTreeSet::new();
    let mut written = BTreeSet::new();
    let mut i = 0;
    while i < b.len() {
        if ctx_at(b, i) {
            if let Some((r, len)) = reg_at(b, i) {
                used.insert(r);
                if written_after(b, i, i + len) {
                    written.insert(r);
                }
                i += len;
                continue;
            }
            if other_field_at(b, i) {
                i += 3;
                continue;
            }
            let (kind, _) = call_before(b, i)?;
            if leaf_only && kind != CallKind::Trap {
                return None;
            }
            i += 3;
            continue;
        }
        i += 1;
    }
    if used.is_empty() {
        return None;
    }
    let flush: String = written.iter().map(|r| format!("{} = {}; ", r.field(), r.local())).collect();
    let reload: String = used.iter().map(|r| format!("{} = {}; ", r.local(), r.field())).collect();

    // Pass 2: rename and insert the syncs.
    let mut out = String::with_capacity(body.len() + body.len() / 4);
    let mut i = 0;
    // Where the last copied byte ended: text is copied in runs.
    let mut copied = 0;
    // `return;` right after a call: already synced (and must not store
    // locals the callee's results have made stale).
    let mut skip_return_at: Option<usize> = None;
    while i < b.len() {
        if ctx_at(b, i) {
            if let Some((r, len)) = reg_at(b, i) {
                out.push_str(&body[copied..i]);
                out.push_str(&r.local());
                i += len;
                copied = i;
                continue;
            }
            if let Some((kind, start)) = call_before(b, i) {
                let open = i - 1;
                let end = statement_end(b, open)?;
                // The call's text up to the `ctx`: before it, the flush.
                // `start` is at or after `copied` (a call name is never
                // inside a renamed token).
                debug_assert!(start >= copied);
                out.push_str(&body[copied..start]);
                if kind != CallKind::Trap {
                    out.push_str(&flush);
                }
                // The call itself, with its register arguments renamed.
                out.push_str(&localize_args(&body[start..end]));
                let mut k = end;
                while b.get(k) == Some(&b' ') {
                    k += 1;
                }
                let returns = b[k..].starts_with(b"return;");
                if returns {
                    skip_return_at = Some(k);
                }
                if kind == CallKind::Normal && !returns {
                    out.push(' ');
                    out.push_str(reload.trim_end());
                }
                i = end;
                copied = end;
                continue;
            }
            i += 3;
            continue;
        }
        if b[i..].starts_with(b"return;") && (i == 0 || !is_ident(b[i - 1])) {
            out.push_str(&body[copied..i]);
            if skip_return_at != Some(i) {
                out.push_str(&flush);
            }
            out.push_str("return;");
            i += 7;
            copied = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&body[copied..]);
    // A straight body that falls off its end returns there.
    if !body.starts_with("loop {") && !flush.is_empty() {
        out.push_str(flush.trim_end());
        out.push('\n');
    }
    let prologue: String = used.iter().map(|r| format!("let mut {} = {};\n", r.local(), r.field())).collect();
    Some(prologue + &out)
}

/// Renames the register fields inside a call's text (its arguments).
fn localize_args(call: &str) -> String {
    let b = call.as_bytes();
    let mut out = String::with_capacity(call.len());
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        if ctx_at(b, i)
            && let Some((r, len)) = reg_at(b, i)
        {
            out.push_str(&call[copied..i]);
            out.push_str(&r.local());
            i += len;
            copied = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&call[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::localize;

    #[test]
    fn straight_body() {
        let body = "ctx.r[3] = ctx.r[4].wrapping_add(1u64);\nctx.cr[6] = cmpu(ctx.r[3], 0, ctx.xer.so);\nreturn;\n";
        let got = localize(body, false).unwrap();
        assert!(got.starts_with("let mut _r3 = ctx.r[3];\nlet mut _r4 = ctx.r[4];\nlet mut _cr6 = ctx.cr[6];\nlet mut _so = ctx.xer.so;\n"), "{got}");
        assert!(got.contains("_r3 = _r4.wrapping_add(1u64);"));
        assert!(got.contains("_cr6 = cmpu(_r3, 0, _so);"));
        // Only written registers are stored back, before the return.
        assert!(got.contains("ctx.r[3] = _r3; ctx.cr[6] = _cr6; return;"), "{got}");
        assert!(!got.contains("ctx.r[4] = _r4"));
    }

    #[test]
    fn calls_sync() {
        let body = "ctx.lr = 0x82000010;\nsub_82001000(ctx);\nctx.r[3] = ctx.r[3].wrapping_add(1u64);\nreturn;\n";
        let got = localize(body, false).unwrap();
        assert!(got.contains("ctx.r[3] = _r3; ctx.lr = _lr; sub_82001000(ctx); _r3 = ctx.r[3]; _lr = ctx.lr;"), "{got}");
    }

    #[test]
    fn tail_call_no_reload_or_second_flush() {
        let body = "ctx.r[3] = 1u64;\nsub_82001000(ctx); return;\n";
        let got = localize(body, false).unwrap();
        assert!(got.contains("ctx.r[3] = _r3; sub_82001000(ctx); return;"), "{got}");
        assert!(!got.contains("return;ctx"));
        assert_eq!(got.matches("ctx.r[3] = _r3;").count(), 2, "{got}"); // the call's flush and the end-of-body one
    }

    #[test]
    fn indirect_in_match_arm_and_if() {
        let body = "loop {\nmatch l {\n0 => {\nif ctx.cr[0].eq != 0 { ctx.lr = 4u64; sub_82001000(ctx); }\nmatch ctx.ctr as u32 {\n_ => { call_indirect(ctx, ctx.ctr as u32); return; }\n}\n}\n_ => unreachable\n}\n}\n";
        let got = localize(body, false).unwrap();
        assert!(got.contains("{ ctx.lr = _lr; ctx.ctr = _ctr; call_indirect(ctx, _ctr as u32); return; }") || got.contains("{ ctx.lr = _lr; call_indirect(ctx, _ctr as u32); return; }"), "{got}");
        assert!(got.contains("if _cr0.eq != 0 { _lr = 4u64; ctx.lr = _lr; sub_82001000(ctx); _cr0 = ctx.cr[0]; _lr = ctx.lr; _ctr = ctx.ctr; }"), "{got}");
        // Looped bodies get no flush at their end.
        assert!(got.trim_end().ends_with('}'));
    }

    #[test]
    fn field_writes_count() {
        let body = "ctx.cr[2].eq = ctx.cr[1].gt;\nreturn;\n";
        let got = localize(body, false).unwrap();
        assert!(got.contains("ctx.cr[2] = _cr2; return;"), "{got}");
        assert!(!got.contains("ctx.cr[1] = _cr1"));
        // Comparisons aren't writes.
        let got = localize("if ctx.r[3] == 0u64 { return; }\n", false).unwrap();
        assert!(!got.contains("ctx.r[3] = _r3"), "{got}");
    }

    #[test]
    fn tuple_assignments_are_writes() {
        let got = localize("(ctx.r[10], ctx.xer.ca) = sraw(ctx.r[11], 4);\nreturn;\n", false).unwrap();
        assert!(got.contains("ctx.r[10] = _r10; ctx.xer.ca = _ca; return;"), "{got}");
        assert!(!got.contains("ctx.r[11] = _r11"), "{got}");
        // Arguments of a call are not.
        let got = localize("ctx.r[3] = foo(ctx.r[4], (ctx.r[5], 1).0);\nreturn;\n", false).unwrap();
        assert!(!got.contains("ctx.r[4] = _r4") && !got.contains("ctx.r[5] = _r5"), "{got}");
    }

    #[test]
    fn leaf_only() {
        assert!(localize("ctx.r[3] = 1u64;\nsub_82001000(ctx); return;\n", true).is_none());
        assert!(localize("ctx.r[3] = 1u64;\ncall_indirect(ctx, ctx.ctr as u32); return;\n", true).is_none());
        // A trap doesn't count as a call.
        let got = localize("if trap_cond(4, ctx.r[3] as i32 as i64, 0) { trap(ctx, 0x82000000); }\nctx.r[3] = 1u64;\nreturn;\n", true).unwrap();
        assert!(got.contains("ctx.r[3] = _r3; return;"), "{got}");
    }

    #[test]
    fn trap_and_unresolved() {
        let body = "if trap_cond(4, ctx.r[3] as i32 as i64, 0) { trap(ctx, 0x82000000); }\nctx.r[4] = 0u64;\nunresolved(ctx, 0x82000004, 0x82000008); // no-return call\n";
        let got = localize(body, false).unwrap();
        assert!(got.contains("{ trap(ctx, 0x82000000); }"), "{got}");
        assert!(got.contains("ctx.r[4] = _r4; unresolved(ctx, 0x82000004, 0x82000008);"), "{got}");
        assert!(!got.contains("unresolved(ctx, 0x82000004, 0x82000008); _r"));
    }

    #[test]
    fn other_whole_ctx_uses_are_left_alone() {
        assert!(localize("ctx.r[3] = mfcr(ctx);\nreturn;\n", false).is_none());
        assert!(localize("stwcx(ctx, (ctx.r[3] as u32), ctx.r[4]);\nreturn;\n", false).is_none());
        // msr and fpscr stay in ctx and don't block the pass.
        let got = localize("ctx.r[3] = ctx.msr;\nfoo(&mut ctx.fpscr);\nreturn;\n", false).unwrap();
        assert!(got.contains("_r3 = ctx.msr;") && got.contains("&mut ctx.fpscr"), "{got}");
    }
}
