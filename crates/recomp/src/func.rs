//! One guest function to one Rust function: blocks, branches, calls.
//!
//! A function without internal branches is straight code. Otherwise:
//! `let mut l: u32 = 0; loop { match l { 0 => {...} 1 => {...} } }`, with an
//! arm per label (branch target); fallthrough-only blocks merge into the arm
//! before. A function with `setjmp` call sites runs its body inside
//! `catch_unwind` (abi::sj).

use crate::emit::Ctx;
use analyse::{Analysis, Function, HelperKind};
use ppc::{Insn, Op};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub fn sym(addr: u32) -> String {
    format!("sub_{addr:08X}")
}

pub struct Emitter<'a> {
    pub an: &'a Analysis,
    pub hooks: &'a BTreeSet<u32>,
    pub untranslated: BTreeMap<String, usize>,
    /// Calls/branches the recompiler couldn't resolve: (site, target).
    pub unresolved: Vec<(u32, u32)>,
    /// Functions ending in a call that never returns: (call, end).
    pub noreturn: Vec<(u32, u32)>,
    /// Spike mode: every non-branch instruction becomes a trivial statement.
    pub trivial: bool,
    /// Instructions followed by `abi::insn_hook(ctx, addr)` (the frame-rate
    /// patch sites of config/framerate.toml). Only non-branch instructions.
    pub insn_hooks: BTreeSet<u32>,
    /// Registers in locals (`locals.rs`), for functions whose address is
    /// in `locals_range` (`--locals-range`, for bisecting; else all).
    pub register_locals: analyse::config::RegisterLocals,
    pub locals_range: (u32, u32),
}

/// What a function needs from outside its own body.
#[derive(Default)]
pub struct FnOut {
    pub code: String,
    /// Guest functions it calls directly (by address).
    pub calls: BTreeSet<u32>,
}

struct St<'b> {
    f: &'b Function,
    arms: BTreeMap<u32, usize>,
    looped: bool,
    sj: bool,
    out: String,
    calls: BTreeSet<u32>,
}

impl St<'_> {
    fn line(&mut self, s: &str) {
        self.out.push_str(s);
        self.out.push('\n');
    }
    fn goto(&self, t: u32) -> String {
        let k = self.arms[&t];
        format!("l = {k}; continue;")
    }
}

impl<'a> Emitter<'a> {
    pub fn new(an: &'a Analysis, hooks: &'a BTreeSet<u32>) -> Self {
        Emitter {
            an,
            hooks,
            untranslated: BTreeMap::new(),
            unresolved: Vec::new(),
            noreturn: Vec::new(),
            trivial: false,
            insn_hooks: BTreeSet::new(),
            register_locals: analyse::config::RegisterLocals::Off,
            locals_range: (0, u32::MAX),
        }
    }

    pub fn function(&mut self, f: &Function) -> FnOut {
        let an = self.an;
        let has_internal = (f.addr..f.end).step_by(4).any(|p| {
            an.insn(p).is_some_and(|i| match i.op {
                Op::B | Op::Bc if !i.lk() => f.contains(i.target(p)),
                Op::Bcctr if !i.lk() => an.jump_tables.get(&p).is_some_and(|j| j.targets.iter().any(|&t| f.contains(t))),
                _ => false,
            })
        });
        let sj = an.setjmp_sites.iter().any(|&s| f.contains(s));
        let looped = has_internal || sj;
        let arms: BTreeMap<u32, usize> = f.labels.iter().enumerate().map(|(k, &a)| (a, k)).collect();
        let mut st = St { f, arms, looped, sj, out: String::new(), calls: BTreeSet::new() };
        let name = if self.hooks.contains(&f.addr) { format!("orig_{}", sym(f.addr)) } else { sym(f.addr) };

        let mut body = String::new();
        if Some(f.addr) == an.longjmp {
            // longjmp(buf, val): unwind to the setjmp that filled buf.
            body.push_str("abi::guest_longjmp(ctx.r[3] as u32, ctx.r[4] as u32);\n");
        } else {
            let labels: Vec<u32> = f.labels.iter().copied().collect();
            let mut p = f.addr;
            if looped {
                st.line("loop {");
                st.line("match l {");
            }
            for (k, &start) in labels.iter().enumerate() {
                let end = labels.get(k + 1).copied().unwrap_or(f.end);
                if looped {
                    st.line(&format!("{k} => {{"));
                }
                debug_assert_eq!(p, start);
                let mut terminated = false;
                while p < end {
                    terminated = self.insn(&mut st, p);
                    p += 4;
                }
                if !terminated {
                    if end < f.end {
                        let g = st.goto(end);
                        st.line(&g);
                    } else if self.an.function_at(end).is_none()
                        && self.an.image.word(end - 4).and_then(ppc::decode).is_some_and(|i| i.op == Op::B && i.lk())
                    {
                        // A call that doesn't return (abort, throw) ends the function.
                        self.noreturn.push((end - 4, end));
                        st.line(&format!("unresolved(ctx, 0x{:08X}, 0x{end:08X}); // no-return call", end - 4));
                    } else {
                        // Falls off the end: into the next function.
                        self.tail(&mut st, end - 4, end);
                    }
                }
                if looped {
                    st.line("}");
                }
            }
            if looped {
                st.line("_ => unsafe { core::hint::unreachable_unchecked() }");
                st.line("}");
                st.line("}");
            }
            body = std::mem::take(&mut st.out);
            use analyse::config::RegisterLocals;
            if self.register_locals != RegisterLocals::Off
                && !sj
                && (self.locals_range.0..=self.locals_range.1).contains(&f.addr)
                && let Some(b) = crate::locals::localize(&body, self.register_locals == RegisterLocals::Leaf)
            {
                body = b;
            }
        }

        let mut code = String::new();
        writeln!(code, "#[unsafe(no_mangle)]").unwrap();
        if sj {
            writeln!(code, "pub unsafe extern \"C-unwind\" fn {name}(ctx: &mut PpcContext) {{").unwrap();
            writeln!(code, "let mut sj = abi::sj::Frame::new();").unwrap();
            writeln!(code, "let mut l: u32 = 0;").unwrap();
            writeln!(code, "loop {{").unwrap();
            writeln!(
                code,
                "match std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| unsafe {{ body_{name}(ctx, l, &mut sj) }})) {{"
            )
            .unwrap();
            writeln!(code, "Ok(()) => return,").unwrap();
            writeln!(code, "Err(p) => l = sj.catch(ctx, p),").unwrap();
            writeln!(code, "}}\n}}\n}}").unwrap();
            writeln!(code, "unsafe fn body_{name}(ctx: &mut PpcContext, l0: u32, sj: &mut abi::sj::Frame) {{").unwrap();
            writeln!(code, "let mut l: u32 = l0;").unwrap();
        } else {
            writeln!(code, "pub unsafe extern \"C-unwind\" fn {name}(ctx: &mut PpcContext) {{").unwrap();
            if looped {
                writeln!(code, "let mut l: u32 = 0;").unwrap();
            }
        }
        code.push_str(&body);
        code.push_str("}\n\n");
        FnOut { code, calls: st.calls }
    }

    /// Branch condition for BO/BI; emits the CTR decrement first.
    fn cond(&self, st: &mut St, bo: u32, bi: u32) -> Option<String> {
        let mut parts = Vec::new();
        if bo & 4 == 0 {
            st.line("ctx.ctr = ctx.ctr.wrapping_sub(1);");
            parts.push(if bo & 2 != 0 { "ctx.ctr as u32 == 0" } else { "ctx.ctr as u32 != 0" }.to_string());
        }
        if bo & 0x10 == 0 {
            let f = ["lt", "gt", "eq", "so"][(bi % 4) as usize];
            parts.push(format!("ctx.cr[{}].{f} {} 0", bi / 4, if bo & 8 != 0 { "!=" } else { "==" }));
        }
        if parts.is_empty() { None } else { Some(parts.join(" && ")) }
    }

    /// Transfer to `t` outside the function (tail call), then return.
    fn tail(&mut self, st: &mut St, site: u32, t: u32) {
        let an = self.an;
        if let Some(h) = an.helper_at(t).copied() {
            self.inline_helper(st, t, h.end, true, h.kind);
        } else if an.function_at(t).is_some() {
            st.calls.insert(t);
            st.line(&format!("{}(ctx); return;", sym(t)));
        } else if let Some(n) = an.thunks.get(&t) {
            st.line(&format!("call_indirect(ctx, 0x{t:08X}); return; // {n}"));
        } else {
            self.unresolved.push((site, t));
            st.line(&format!("unresolved(ctx, 0x{site:08X}, 0x{t:08X}); return;"));
        }
    }

    /// `bl t`: LR is already set.
    fn call(&mut self, st: &mut St, site: u32, t: u32) {
        let an = self.an;
        if let Some(n) = an.thunks.get(&t) {
            st.line(&format!("call_indirect(ctx, 0x{t:08X}); // {n}"));
        } else if let Some(h) = an.helper_at(t).copied() {
            self.inline_helper(st, t, h.end, false, h.kind);
        } else if Some(t) == an.longjmp {
            st.line("abi::guest_longjmp(ctx.r[3] as u32, ctx.r[4] as u32);");
        } else if Some(t) == an.setjmp && st.sj {
            let k = st.arms[&(site + 4)];
            st.line(&format!("sj.save(ctx, {k});"));
            st.line("ctx.r[3] = 0;");
        } else if t == site + 4 {
            // bl $+4: reads the PC.
        } else if an.function_at(t).is_some() {
            st.calls.insert(t);
            st.line(&format!("{}(ctx);", sym(t)));
        } else {
            self.unresolved.push((site, t));
            st.line(&format!("call_indirect(ctx, 0x{t:08X}); // not a function start"));
        }
    }

    fn inline_helper(&mut self, st: &mut St, from: u32, end: u32, tail: bool, kind: HelperKind) {
        let mut p = from;
        while p + 4 < end {
            let i = self.an.insn(p).expect("helper decodes");
            self.plain(st, p, &i);
            p += 4;
        }
        if tail || kind == HelperKind::RestGprLr {
            st.line("return;");
        }
    }

    fn plain(&mut self, st: &mut St, p: u32, i: &Insn) {
        if self.trivial {
            st.line(&format!("ctx.r[{}] = ctx.r[{}].wrapping_add(0x{:X});", i.rd(), i.ra(), i.word & 0xFFFF));
            return;
        }
        let mut c = Ctx { out: &mut st.out, untranslated: &mut self.untranslated };
        c.insn(p, i);
    }

    /// Emit one instruction; true if control never falls through.
    fn insn(&mut self, st: &mut St, p: u32) -> bool {
        let an = self.an;
        let Some(i) = an.insn(p) else {
            let w = an.image.word(p).unwrap_or(0);
            st.line(&format!("invalid(ctx, 0x{p:08X}, 0x{w:08X});"));
            return false;
        };
        st.line(&format!("// {p:08X}: {}", i.disasm(p)));
        let f = st.f;
        match i.op {
            Op::B => {
                let t = i.target(p);
                if i.lk() {
                    st.line(&format!("ctx.lr = 0x{:08X};", p + 4));
                    self.call(st, p, t);
                    false
                } else if f.contains(t) {
                    let g = st.goto(t);
                    st.line(&g);
                    true
                } else {
                    self.tail(st, p, t);
                    true
                }
            }
            Op::Bc => {
                let t = i.target(p);
                let c = self.cond(st, i.bo(), i.bi());
                let open = |st: &mut St| {
                    if let Some(c) = &c {
                        st.line(&format!("if {c} {{"));
                    }
                };
                let close = |st: &mut St| {
                    if c.is_some() {
                        st.line("}");
                    }
                };
                open(st);
                if i.lk() {
                    st.line(&format!("ctx.lr = 0x{:08X};", p + 4));
                    if t != p + 4 {
                        self.call(st, p, t);
                    }
                } else if f.contains(t) {
                    let g = st.goto(t);
                    st.line(&g);
                } else {
                    self.tail(st, p, t);
                }
                close(st);
                c.is_none() && !i.lk()
            }
            Op::Bclr => {
                let c = self.cond(st, i.bo(), i.bi());
                if let Some(c) = &c {
                    st.line(&format!("if {c} {{"));
                }
                if i.lk() {
                    st.line(&format!("{{ let t = ctx.lr as u32; ctx.lr = 0x{:08X}; call_indirect(ctx, t); }}", p + 4));
                } else {
                    st.line("return;");
                }
                if c.is_some() {
                    st.line("}");
                }
                c.is_none() && !i.lk()
            }
            Op::Bcctr => {
                // BO must not decrement CTR here; ignore that bit.
                let c = self.cond(st, i.bo() | 4, i.bi());
                if let Some(c) = &c {
                    st.line(&format!("if {c} {{"));
                }
                if i.lk() {
                    st.line(&format!("ctx.lr = 0x{:08X};", p + 4));
                    st.line("call_indirect(ctx, ctx.ctr as u32);");
                } else if let Some(jt) = an.jump_tables.get(&p) {
                    st.line("match ctx.ctr as u32 {");
                    let mut by_target: BTreeMap<u32, ()> = BTreeMap::new();
                    for &t in &jt.targets {
                        by_target.insert(t, ());
                    }
                    // Group targets that go to the same arm.
                    let mut groups: BTreeMap<String, Vec<u32>> = BTreeMap::new();
                    let mut order: Vec<String> = Vec::new();
                    for &t in by_target.keys() {
                        let action = if f.contains(t) && st.arms.contains_key(&t) {
                            st.goto(t)
                        } else {
                            let mut s2 = St { f: st.f, arms: st.arms.clone(), looped: st.looped, sj: st.sj, out: String::new(), calls: BTreeSet::new() };
                            self.tail(&mut s2, p, t);
                            st.calls.extend(s2.calls);
                            s2.out.trim_end().to_string()
                        };
                        if !groups.contains_key(&action) {
                            order.push(action.clone());
                        }
                        groups.entry(action).or_default().push(t);
                    }
                    for action in order {
                        let pats: Vec<String> = groups[&action].iter().map(|t| format!("0x{t:08X}")).collect();
                        st.line(&format!("{} => {{ {action} }}", pats.join(" | ")));
                    }
                    st.line("_ => { call_indirect(ctx, ctx.ctr as u32); return; }");
                    st.line("}");
                } else {
                    st.line("call_indirect(ctx, ctx.ctr as u32); return;");
                }
                if c.is_some() {
                    st.line("}");
                }
                c.is_none() && !i.lk()
            }
            _ => {
                self.plain(st, p, &i);
                if self.insn_hooks.contains(&p) {
                    st.line(&format!("abi::insn_hook(ctx, 0x{p:08X});"));
                }
                false
            }
        }
    }
}
