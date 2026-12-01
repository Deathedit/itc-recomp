//! Rtl*: critical sections, strings, time conversion, printf, exceptions;
//! Dbg* and bug checks.

use super::status;
use super::thread;
use crate::imports::ImportList;
use crate::memory::{self, ld8, ld16, ld32, st8, st16, st32};
use abi::{PpcContext, guest_import};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ---- critical sections ----
// RTL_CRITICAL_SECTION: dispatcher header (type 1), LockCount +0x10 (-1
// free), RecursionCount +0x14, OwningThread +0x18 (the owner's KTHREAD),
// all big-endian as the kernel keeps them. Contended sections hand off
// FIFO: the leaving owner gives the section to the longest waiter.

fn owner_word(cs: u32) -> &'static AtomicU32 {
    unsafe { &*(memory::host(cs + 0x18) as *const AtomicU32) }
}

fn me_tag() -> u32 {
    let t = thread::current();
    (if t.kthread != 0 { t.kthread } else { t.id }).to_be()
}

pub fn init_critical_section(cs: u32) {
    unsafe {
        st8(cs, 1);
        st8(cs + 2, 4);
        st32(cs + 4, 0);
        st32(cs + 8, cs + 8);
        st32(cs + 0xC, cs + 8);
        st32(cs + 0x10, 0xFFFF_FFFF);
        st32(cs + 0x14, 0);
        st32(cs + 0x18, 0);
    }
}

static QUEUES: Mutex<Option<HashMap<u32, VecDeque<u32>>>> = Mutex::new(None);
static QUEUED: AtomicU32 = AtomicU32::new(0);

fn taken(cs: u32, recursion: u32) {
    unsafe {
        st32(cs + 0x14, recursion);
        st32(cs + 0x10, 0);
    }
}

pub fn cs_enter(cs: u32) {
    let me = me_tag();
    let owner = owner_word(cs);
    if owner.load(Ordering::Relaxed) == me {
        let r = unsafe { ld32(cs + 0x14) };
        unsafe { st32(cs + 0x14, r + 1) };
        return;
    }
    for _ in 0..100 {
        if owner.compare_exchange_weak(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            taken(cs, 1);
            return;
        }
        std::hint::spin_loop();
    }
    {
        let mut q = QUEUES.lock().unwrap();
        if owner.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            taken(cs, 1);
            return;
        }
        q.get_or_insert_with(HashMap::new).entry(cs).or_default().push_back(me);
        QUEUED.fetch_add(1, Ordering::AcqRel);
    }
    let start = Instant::now();
    let mut reported = false;
    loop {
        let cur = owner.load(Ordering::Acquire);
        if cur == me {
            break; // handed over
        }
        if cur == 0 {
            let mut q = QUEUES.lock().unwrap();
            if owner.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                if let Some(v) = q.as_mut().and_then(|m| m.get_mut(&cs)) {
                    if let Some(i) = v.iter().position(|&x| x == me) {
                        v.remove(i);
                        QUEUED.fetch_sub(1, Ordering::AcqRel);
                    }
                    if v.is_empty() {
                        q.as_mut().unwrap().remove(&cs);
                    }
                }
                break;
            }
            continue;
        }
        crate::platform::wait_while_equal(owner, cur, 100);
        if !reported && start.elapsed() > Duration::from_secs(5) {
            reported = true;
            tracing::warn!(
                "[kernel] thread {} has waited 5 s for critical section {cs:08X}, owned by {:08X}",
                thread::current_id(),
                u32::from_be(cur)
            );
            crate::debug::dump_threads("critical section wait");
        }
    }
    taken(cs, 1);
}

pub fn cs_try_enter(cs: u32) -> bool {
    let me = me_tag();
    let owner = owner_word(cs);
    if owner.load(Ordering::Relaxed) == me {
        let r = unsafe { ld32(cs + 0x14) };
        unsafe { st32(cs + 0x14, r + 1) };
        return true;
    }
    if owner.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok() {
        taken(cs, 1);
        true
    } else {
        false
    }
}

pub fn cs_leave(cs: u32) {
    let r = unsafe { ld32(cs + 0x14) }.wrapping_sub(1);
    unsafe { st32(cs + 0x14, r) };
    if r as i32 > 0 {
        return;
    }
    let owner = owner_word(cs);
    if QUEUED.load(Ordering::Acquire) != 0 {
        let mut q = QUEUES.lock().unwrap();
        if let Some(m) = q.as_mut() {
            if let Some(v) = m.get_mut(&cs) {
                let next = v.pop_front().unwrap();
                QUEUED.fetch_sub(1, Ordering::AcqRel);
                if v.is_empty() {
                    m.remove(&cs);
                }
                owner.store(next, Ordering::Release);
                crate::platform::wake_all(owner);
                return;
            }
        }
    }
    unsafe { st32(cs + 0x10, 0xFFFF_FFFF) };
    owner.store(0, Ordering::Release);
    crate::platform::wake_all(owner);
}

guest_import! { pub fn RtlInitializeCriticalSection(cs: u32) { init_critical_section(cs) } }
guest_import! { pub fn RtlEnterCriticalSection(cs: u32) { cs_enter(cs) } }
guest_import! { pub fn RtlTryEnterCriticalSection(cs: u32) -> bool { cs_try_enter(cs) } }
guest_import! { pub fn RtlLeaveCriticalSection(cs: u32) { cs_leave(cs) } }

// ---- strings ----

guest_import! {
    pub fn RtlInitAnsiString(dst: u32, src: u32) {
        let len = if src != 0 { memory::read_cstr(src, 0xFFFF).len() as u16 } else { 0 };
        unsafe {
            st16(dst, len);
            st16(dst + 2, if src != 0 { len + 1 } else { 0 });
            st32(dst + 4, src);
        }
    }
}

guest_import! {
    pub fn RtlInitUnicodeString(dst: u32, src: u32) {
        let mut n = 0u32;
        if src != 0 {
            while unsafe { ld16(src + n * 2) } != 0 {
                n += 1;
            }
        }
        unsafe {
            st16(dst, (n * 2) as u16);
            st16(dst + 2, if src != 0 { ((n + 1) * 2) as u16 } else { 0 });
            st32(dst + 4, src);
        }
    }
}

guest_import! {
    pub fn RtlFreeAnsiString(s: u32) {
        let buf = unsafe { ld32(s + 4) };
        if buf != 0 {
            crate::heap::user().free(buf);
        }
        unsafe {
            st32(s, 0);
            st32(s + 4, 0);
        }
    }
}

guest_import! {
    pub fn RtlUnicodeStringToAnsiString(dst: u32, src: u32, allocate: bool) -> u32 {
        let len = unsafe { ld16(src) } as u32 / 2;
        let sbuf = unsafe { ld32(src + 4) };
        if allocate {
            let b = crate::heap::alloc(len + 1);
            unsafe {
                st32(dst + 4, b);
                st16(dst + 2, (len + 1) as u16);
            }
        } else if (unsafe { ld16(dst + 2) } as u32) < len + 1 {
            return status::BUFFER_OVERFLOW;
        }
        let out = unsafe { ld32(dst + 4) };
        for i in 0..len {
            let c = unsafe { ld16(sbuf + i * 2) };
            unsafe { st8(out + i, if c < 0x100 { c as u8 } else { b'?' }) };
        }
        unsafe {
            st8(out + len, 0);
            st16(dst, len as u16);
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn RtlMultiByteToUnicodeN(dst: u32, max_bytes: u32, written: u32, src: u32, src_bytes: u32) -> u32 {
        let n = (max_bytes / 2).min(src_bytes);
        for i in 0..n {
            unsafe { st16(dst + i * 2, ld8(src + i) as u16) };
        }
        if written != 0 {
            unsafe { st32(written, n * 2) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn RtlUnicodeToMultiByteN(dst: u32, max_bytes: u32, written: u32, src: u32, src_bytes: u32) -> u32 {
        let n = max_bytes.min(src_bytes / 2);
        for i in 0..n {
            let c = unsafe { ld16(src + i * 2) };
            unsafe { st8(dst + i, if c < 0x100 { c as u8 } else { b'?' }) };
        }
        if written != 0 {
            unsafe { st32(written, n) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn RtlNtStatusToDosError(s: u32) -> u32 {
        match s {
            status::SUCCESS => 0,
            status::INVALID_HANDLE => 6,
            status::NO_MEMORY => 8,
            status::INVALID_PARAMETER => 87,
            status::OBJECT_NAME_NOT_FOUND | status::NO_SUCH_FILE => 2,
            status::OBJECT_PATH_NOT_FOUND => 3,
            status::END_OF_FILE => 38,
            status::NOT_IMPLEMENTED => 1,
            status::PENDING => 997,
            status::OBJECT_NAME_EXISTS | status::OBJECT_NAME_COLLISION => 183,
            status::NO_MORE_FILES => 18,
            status::ACCESS_DENIED | status::FILE_IS_A_DIRECTORY => 5,
            status::NOT_A_DIRECTORY => 267,
            status::BUFFER_TOO_SMALL => 122,
            status::INVALID_INFO_CLASS => 87,
            status::MUTANT_NOT_OWNED => 288,
            status::SEMAPHORE_LIMIT_EXCEEDED => 298,
            status::TIMEOUT => 1460,
            s if s & 0xFFFF_0000 == 0x8007_0000 => s & 0xFFFF,
            _ => 317,
        }
    }
}

// ---- time ----

/// Days since 1970-01-01 -> (year, month, day) (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const EPOCH_1601_TO_1970_DAYS: i64 = 134_774;

/// FILETIME -> (year, month, day, hour, minute, second, ms, weekday).
pub fn split_time(t: u64) -> [i16; 8] {
    let ms_total = (t / 10_000) as i64;
    let days = ms_total.div_euclid(86_400_000);
    let ms_day = ms_total.rem_euclid(86_400_000);
    let (y, mo, d) = civil_from_days(days - EPOCH_1601_TO_1970_DAYS);
    let weekday = (days + 1).rem_euclid(7); // 1601-01-01 was a Monday
    [
        y as i16,
        mo as i16,
        d as i16,
        (ms_day / 3_600_000) as i16,
        (ms_day / 60_000 % 60) as i16,
        (ms_day / 1000 % 60) as i16,
        (ms_day % 1000) as i16,
        weekday as i16,
    ]
}

pub fn join_time(f: [i16; 7]) -> Option<u64> {
    let [y, mo, d, h, mi, s, ms] = f;
    if !(1601..=30827).contains(&y) || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    if !(0..24).contains(&h) || !(0..60).contains(&mi) || !(0..60).contains(&s) || !(0..1000).contains(&ms) {
        return None;
    }
    let days = days_from_civil(y as i64, mo as u32, d as u32) + EPOCH_1601_TO_1970_DAYS;
    let ms_total = days * 86_400_000 + h as i64 * 3_600_000 + mi as i64 * 60_000 + s as i64 * 1000 + ms as i64;
    Some(ms_total as u64 * 10_000)
}

guest_import! {
    pub fn RtlTimeToTimeFields(time_ptr: u32, fields: u32) {
        let f = split_time(unsafe { abi::mem::ld64(time_ptr) });
        for (i, v) in f.iter().enumerate() {
            unsafe { st16(fields + i as u32 * 2, *v as u16) };
        }
    }
}

guest_import! {
    pub fn RtlTimeFieldsToTime(fields: u32, time_ptr: u32) -> bool {
        let mut f = [0i16; 7];
        for (i, v) in f.iter_mut().enumerate() {
            *v = unsafe { ld16(fields + i as u32 * 2) } as i16;
        }
        match join_time(f) {
            Some(t) => {
                unsafe { abi::mem::st64(time_ptr, t) };
                true
            }
            None => false,
        }
    }
}

// ---- printf ----

/// Where a format's arguments come from: the registers and stack of a
/// varargs call (from integer argument `first`), or a va_list (8-byte slots
/// in guest memory). Floats travel in the integer slots.
pub enum Args<'a> {
    Regs { ctx: &'a PpcContext, next: usize },
    VaList { ptr: u32 },
}

impl Args<'_> {
    fn next64(&mut self) -> u64 {
        match self {
            Args::Regs { ctx, next } => {
                let i = *next;
                *next += 1;
                if i < 8 {
                    ctx.r[3 + i]
                } else {
                    unsafe { abi::mem::ld64((ctx.r[1] as u32).wrapping_add(0x50 + 8 * (i as u32 - 8))) }
                }
            }
            Args::VaList { ptr } => {
                let v = unsafe { abi::mem::ld64(*ptr) };
                *ptr += 8;
                v
            }
        }
    }
}

/// A Microsoft-flavoured printf over guest memory. `wide`: the format and
/// %s strings are UTF-16 (vswprintf). Returns the characters.
pub fn format_guest(fmt: &[u32], args: &mut Args, wide: bool) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut i = 0;
    let push_str = |out: &mut Vec<u32>, s: &[u32], width: usize, left: bool, zero: bool| {
        let pad = width.saturating_sub(s.len());
        if !left {
            out.extend(std::iter::repeat_n(if zero { '0' as u32 } else { ' ' as u32 }, pad));
        }
        out.extend_from_slice(s);
        if left {
            out.extend(std::iter::repeat_n(' ' as u32, pad));
        }
    };
    while i < fmt.len() {
        let c = fmt[i];
        i += 1;
        if c != '%' as u32 {
            out.push(c);
            continue;
        }
        let (mut left, mut plus, mut space, mut alt, mut zero) = (false, false, false, false, false);
        while i < fmt.len() {
            match char::from_u32(fmt[i]).unwrap_or('\0') {
                '-' => left = true,
                '+' => plus = true,
                ' ' => space = true,
                '#' => alt = true,
                '0' => zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut width = 0usize;
        if i < fmt.len() && fmt[i] == '*' as u32 {
            let w = args.next64() as i32;
            if w < 0 {
                left = true;
            }
            width = w.unsigned_abs() as usize;
            i += 1;
        } else {
            while i < fmt.len() && (b'0' as u32..=b'9' as u32).contains(&fmt[i]) {
                width = width * 10 + (fmt[i] - b'0' as u32) as usize;
                i += 1;
            }
        }
        let mut prec: Option<usize> = None;
        if i < fmt.len() && fmt[i] == '.' as u32 {
            i += 1;
            let mut p = 0usize;
            if i < fmt.len() && fmt[i] == '*' as u32 {
                p = (args.next64() as i32).max(0) as usize;
                i += 1;
            } else {
                while i < fmt.len() && (b'0' as u32..=b'9' as u32).contains(&fmt[i]) {
                    p = p * 10 + (fmt[i] - b'0' as u32) as usize;
                    i += 1;
                }
            }
            prec = Some(p);
        }
        // Length: h, hh, l, ll, I64, I32, w, L, z.
        let mut long64 = false;
        let mut half = false;
        let mut wide_arg = false;
        let mut narrow_arg = false;
        loop {
            if i >= fmt.len() {
                break;
            }
            let ch = char::from_u32(fmt[i]).unwrap_or('\0');
            match ch {
                'h' => {
                    half = true;
                    narrow_arg = true;
                }
                'l' => {
                    if i + 1 < fmt.len() && fmt[i + 1] == 'l' as u32 {
                        long64 = true;
                        i += 1;
                    }
                    wide_arg = true;
                }
                'w' => wide_arg = true,
                'L' | 'z' | 't' | 'j' => {}
                'I' => {
                    if fmt.get(i + 1..i + 3) == Some(&['6' as u32, '4' as u32]) {
                        long64 = true;
                        i += 2;
                    } else if fmt.get(i + 1..i + 3) == Some(&['3' as u32, '2' as u32]) {
                        i += 2;
                    }
                }
                _ => break,
            }
            i += 1;
        }
        if i >= fmt.len() {
            break;
        }
        let conv = char::from_u32(fmt[i]).unwrap_or('?');
        i += 1;
        let sign_prefix = |neg: bool| -> &'static str {
            if neg {
                "-"
            } else if plus {
                "+"
            } else if space {
                " "
            } else {
                ""
            }
        };
        let s: String = match conv {
            '%' => "%".into(),
            'd' | 'i' => {
                let raw = args.next64();
                let v: i64 = if long64 { raw as i64 } else if half { raw as i16 as i64 } else { raw as i32 as i64 };
                let mut digits = v.unsigned_abs().to_string();
                if let Some(p) = prec {
                    while digits.len() < p {
                        digits.insert(0, '0');
                    }
                }
                let pre = sign_prefix(v < 0);
                if zero && !left && prec.is_none() && width > digits.len() + pre.len() {
                    let pad = width - digits.len() - pre.len();
                    format!("{pre}{}{digits}", "0".repeat(pad))
                } else {
                    format!("{pre}{digits}")
                }
            }
            'u' | 'x' | 'X' | 'o' | 'p' => {
                let raw = args.next64();
                let v: u64 = if long64 { raw } else if half { raw as u16 as u64 } else { raw as u32 as u64 };
                let mut digits = match conv {
                    'u' => v.to_string(),
                    'x' => format!("{v:x}"),
                    'X' => format!("{v:X}"),
                    'p' => format!("{v:08X}"),
                    _ => format!("{v:o}"),
                };
                if let Some(p) = prec {
                    while digits.len() < p {
                        digits.insert(0, '0');
                    }
                }
                let pre = match conv {
                    'x' if alt && v != 0 => "0x",
                    'X' if alt && v != 0 => "0X",
                    'o' if alt => "0",
                    _ => "",
                };
                if zero && !left && prec.is_none() && width > digits.len() + pre.len() {
                    format!("{pre}{}{digits}", "0".repeat(width - digits.len() - pre.len()))
                } else {
                    format!("{pre}{digits}")
                }
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' | 'a' | 'A' => {
                let v = f64::from_bits(args.next64());
                let p = prec.unwrap_or(6);
                let body = match conv {
                    'f' | 'F' => format!("{:.*}", p, v.abs()),
                    'e' | 'E' => fmt_exp(v.abs(), p, conv == 'E'),
                    'a' | 'A' => format!("{:e}", v.abs()),
                    _ => fmt_general(v.abs(), p.max(1), conv == 'G', alt),
                };
                let body = if v.is_nan() { "nan".to_string() } else if v.is_infinite() { "inf".to_string() } else { body };
                let pre = sign_prefix(v.is_sign_negative() && !v.is_nan());
                if zero && !left && width > body.len() + pre.len() {
                    format!("{pre}{}{body}", "0".repeat(width - body.len() - pre.len()))
                } else {
                    format!("{pre}{body}")
                }
            }
            'c' | 'C' => {
                let v = args.next64() as u32;
                let ch = if (conv == 'c') != wide { v & 0xFF } else { v & 0xFFFF };
                char::from_u32(ch).unwrap_or('?').to_string()
            }
            's' | 'S' => {
                let p = args.next64() as u32;
                // In a wide format %s is wide; %S the other kind; h/l force.
                let is_wide = if wide_arg {
                    true
                } else if narrow_arg {
                    false
                } else {
                    (conv == 's') == wide
                };
                let text: Vec<u32> = if p == 0 {
                    "(null)".chars().map(|c| c as u32).collect()
                } else if is_wide {
                    let mut v = Vec::new();
                    let mut a = p;
                    while v.len() < prec.unwrap_or(usize::MAX) {
                        let c = unsafe { ld16(a) };
                        if c == 0 {
                            break;
                        }
                        v.push(c as u32);
                        a += 2;
                    }
                    v
                } else {
                    let mut v = Vec::new();
                    let mut a = p;
                    while v.len() < prec.unwrap_or(usize::MAX) {
                        let c = unsafe { ld8(a) };
                        if c == 0 {
                            break;
                        }
                        v.push(c as u32);
                        a += 1;
                    }
                    v
                };
                push_str(&mut out, &text, width, left, false);
                continue;
            }
            'n' => {
                let p = args.next64() as u32;
                if p != 0 {
                    unsafe { st32(p, out.len() as u32) };
                }
                continue;
            }
            other => {
                format!("%{other}")
            }
        };
        let chars: Vec<u32> = s.chars().map(|c| c as u32).collect();
        push_str(&mut out, &chars, width, left, false);
    }
    out
}

fn fmt_exp(v: f64, p: usize, upper: bool) -> String {
    let s = format!("{:.*e}", p, v);
    // Rust: 1.5e3 -> C: 1.5e+003 (MS uses three exponent digits).
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    let r = format!("{m}e{}{:03}", if e < 0 { '-' } else { '+' }, e.abs());
    if upper { r.to_uppercase() } else { r }
}

fn fmt_general(v: f64, p: usize, upper: bool, alt: bool) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let exp = v.log10().floor() as i32;
    let mut s = if exp < -4 || exp >= p as i32 {
        fmt_exp(v, p - 1, upper)
    } else {
        format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, v)
    };
    if !alt && s.contains('.') {
        let (mant, rest) = match s.find(['e', 'E']) {
            Some(i) => (s[..i].to_string(), s[i..].to_string()),
            None => (s.clone(), String::new()),
        };
        let mant = mant.trim_end_matches('0').trim_end_matches('.').to_string();
        s = mant + &rest;
    }
    s
}

fn guest_narrow(p: u32) -> Vec<u32> {
    let mut v = Vec::new();
    let mut a = p;
    loop {
        let c = unsafe { ld8(a) };
        if c == 0 {
            return v;
        }
        v.push(c as u32);
        a += 1;
    }
}

fn guest_wide(p: u32) -> Vec<u32> {
    let mut v = Vec::new();
    let mut a = p;
    loop {
        let c = unsafe { ld16(a) };
        if c == 0 {
            return v;
        }
        v.push(c as u32);
        a += 2;
    }
}

fn store_narrow(buf: u32, s: &[u32], cap: Option<usize>) -> i32 {
    let n = cap.map_or(s.len(), |c| s.len().min(c));
    for (i, &c) in s[..n].iter().enumerate() {
        unsafe { st8(buf + i as u32, c as u8) };
    }
    match cap {
        Some(c) if s.len() >= c => {
            if s.len() == c {
                // MS: exactly full, no terminator, returns the length.
                return s.len() as i32;
            }
            -1
        }
        _ => {
            unsafe { st8(buf + n as u32, 0) };
            n as i32
        }
    }
}

guest_import! {
    pub fn sprintf(ctx; buf: u32, fmt: u32) -> i32 {
        let f = guest_narrow(fmt);
        let mut args = Args::Regs { ctx: &*ctx, next: 2 };
        let out = format_guest(&f, &mut args, false);
        store_narrow(buf, &out, None)
    }
}

guest_import! {
    pub fn _vsnprintf(buf: u32, count: u32, fmt: u32, va: u32) -> i32 {
        let f = guest_narrow(fmt);
        let out = format_guest(&f, &mut Args::VaList { ptr: va }, false);
        store_narrow(buf, &out, Some(count as usize))
    }
}

guest_import! {
    pub fn vswprintf(buf: u32, fmt: u32, va: u32) -> i32 {
        let f = guest_wide(fmt);
        let out = format_guest(&f, &mut Args::VaList { ptr: va }, true);
        for (i, &c) in out.iter().enumerate() {
            unsafe { st16(buf + i as u32 * 2, c as u16) };
        }
        unsafe { st16(buf + out.len() as u32 * 2, 0) };
        out.len() as i32
    }
}

// ---- debugging, exceptions ----

guest_import! {
    pub fn DbgPrint(ctx; fmt: u32) -> u32 {
        let f = guest_narrow(fmt);
        let out = format_guest(&f, &mut Args::Regs { ctx: &*ctx, next: 1 }, false);
        let s: String = out.iter().map(|&c| char::from_u32(c).unwrap_or('?')).collect();
        tracing::info!("[guest] {}", s.trim_end());
        0
    }
}

guest_import! {
    pub fn DbgBreakPoint(ctx;) {
        tracing::warn!("[guest] DbgBreakPoint at {}", crate::debug::backtrace(ctx));
    }
}

fn bugcheck(ctx: &PpcContext, code: u32, p: [u32; 4]) -> ! {
    tracing::error!(
        "[guest] KeBugCheckEx({code:08X}, {:08X}, {:08X}, {:08X}, {:08X}) at {}",
        p[0],
        p[1],
        p[2],
        p[3],
        crate::debug::backtrace(ctx)
    );
    crate::debug::dump_threads("bug check");
    panic!("guest bug check {code:08X}");
}

guest_import! { pub fn KeBugCheck(ctx; code: u32) -> () { bugcheck(ctx, code, [0; 4]) } }
guest_import! {
    pub fn KeBugCheckEx(ctx; code: u32, a: u32, b: u32, c: u32, d: u32) -> () { bugcheck(ctx, code, [a, b, c, d]) }
}

guest_import! {
    /// C++ throw / SEH raise. Exceptions aren't dispatched yet: logged,
    /// with the record, then fatal.
    pub fn RtlRaiseException(ctx; record: u32) -> () {
        let code = unsafe { ld32(record) };
        let info: Vec<String> = (0..4).map(|i| format!("{:08X}", unsafe { ld32(record + 0x14 + i * 4) })).collect();
        tracing::error!(
            "[guest] RtlRaiseException code {code:08X} flags {:08X} params [{}] at {}",
            unsafe { ld32(record + 4) },
            info.join(" "),
            crate::debug::backtrace(ctx)
        );
        panic!("guest exception {code:08X} raised (SEH dispatch not implemented)");
    }
}

pub const IMPORTS: ImportList = crate::exports![
    RtlInitializeCriticalSection,
    RtlEnterCriticalSection,
    RtlTryEnterCriticalSection,
    RtlLeaveCriticalSection,
    RtlInitAnsiString,
    RtlInitUnicodeString,
    RtlFreeAnsiString,
    RtlUnicodeStringToAnsiString,
    RtlMultiByteToUnicodeN,
    RtlUnicodeToMultiByteN,
    RtlNtStatusToDosError,
    RtlTimeToTimeFields,
    RtlTimeFieldsToTime,
    sprintf,
    _vsnprintf,
    vswprintf,
    DbgPrint,
    DbgBreakPoint,
    KeBugCheck,
    KeBugCheckEx,
    RtlRaiseException,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_round_trip() {
        // 2026-12-01 12:34:56.789, a Tuesday.
        let t = join_time([2026, 12, 1, 12, 34, 56, 789]).unwrap();
        assert_eq!(split_time(t), [2026, 12, 1, 12, 34, 56, 789, 2]);
        assert_eq!(split_time(0), [1601, 1, 1, 0, 0, 0, 0, 1]);
        assert!(join_time([2026, 13, 1, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn printf_formats() {
        crate::runtime::test_init();
        let s = crate::heap::alloc(64);
        memory::write_cstr(s, "abc");
        let va = crate::heap::alloc(64);
        let vals: [u64; 6] = [(-42i64) as u64, 0xBEEF, s as u64, 1.5f64.to_bits(), 7, 'Z' as u64];
        for (i, v) in vals.iter().enumerate() {
            unsafe { abi::mem::st64(va + i as u32 * 8, *v) };
        }
        let fmt: Vec<u32> = "[%5d|%08X|%-5s|%.2f|%03u|%c|%%]".chars().map(|c| c as u32).collect();
        let out = format_guest(&fmt, &mut Args::VaList { ptr: va }, false);
        let text: String = out.iter().map(|&c| char::from_u32(c).unwrap()).collect();
        assert_eq!(text, "[  -42|0000BEEF|abc  |1.50|007|Z|%]");
        let fmt: Vec<u32> = "%g %g %e".chars().map(|c| c as u32).collect();
        for (i, v) in [100.0f64, 0.0001, 12345.678].iter().enumerate() {
            unsafe { abi::mem::st64(va + i as u32 * 8, v.to_bits()) };
        }
        let out = format_guest(&fmt, &mut Args::VaList { ptr: va }, false);
        let text: String = out.iter().map(|&c| char::from_u32(c).unwrap()).collect();
        assert_eq!(text, "100 0.0001 1.234568e+004");
    }

    #[test]
    fn critical_section_excludes() {
        crate::runtime::test_init();
        let cs = crate::heap::alloc(0x20);
        let counter = crate::heap::alloc(4);
        init_critical_section(cs);
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(move || {
                    for _ in 0..2000 {
                        cs_enter(cs);
                        cs_enter(cs); // recursion
                        let v = unsafe { ld32(counter) };
                        std::hint::spin_loop();
                        unsafe { st32(counter, v + 1) };
                        cs_leave(cs);
                        cs_leave(cs);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(unsafe { ld32(counter) }, 8000);
        assert_eq!(unsafe { ld32(cs + 0x18) }, 0, "free at the end");
        assert!(cs_try_enter(cs));
        let other = std::thread::spawn(move || cs_try_enter(cs)).join().unwrap();
        assert!(!other);
        cs_leave(cs);
    }
}
