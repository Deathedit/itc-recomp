//! itc-dis: disassembler and opcode histogram over the XEX's code pages.
//!
//!   itc-dis <default.xex> hist [--config config/itc.toml]   opcode histogram, unknown words
//!   itc-dis <default.xex> dis <addr> [count]                disassemble
//!   itc-dis <default.xex> sections                          code sections and pdata coverage
//!
//! `--config` reads `invalid_instructions = [{ start, end }]` (data in .text)
//! from itc.toml, which `hist` then skips.
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;

#[derive(serde::Deserialize, Default)]
struct Config {
    #[serde(default)]
    invalid_instructions: Vec<Range>,
}
#[derive(serde::Deserialize)]
struct Range {
    start: u32,
    end: u32,
}

fn parse_num(s: &str) -> Result<u32> {
    let s = s.trim();
    Ok(if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(h, 16)?
    } else {
        s.parse()?
    })
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let usage = "usage: itc-dis <default.xex> hist|dis <addr> [count]|sections [--config itc.toml]";
    let path = args.get(1).context(usage)?;
    let cmd = args.get(2).map(String::as_str).unwrap_or("hist");
    let mut cfg = Config::default();
    if let Some(p) = args.iter().position(|a| a == "--config") {
        let f = args.get(p + 1).context("--config needs a path")?;
        cfg = toml::from_str(&std::fs::read_to_string(f)?)?;
    }
    let x = xex::Xex::parse(&std::fs::read(path).with_context(|| format!("reading {path}"))?)?;
    match cmd {
        "dis" => {
            let a = parse_num(args.get(3).context(usage)?)?;
            let n = args.get(4).filter(|s| !s.starts_with("--")).map(|s| parse_num(s)).transpose()?.unwrap_or(32);
            for k in 0..n {
                let addr = a + 4 * k;
                let Some(w) = x.read32(addr) else { break };
                let text = match ppc::decode(w) {
                    Some(i) => i.disasm(addr),
                    None => format!(".long 0x{w:08X}"),
                };
                println!("{addr:08X}  {w:08X}  {text}");
            }
        }
        "hist" => {
            let skip = |a: u32| cfg.invalid_instructions.iter().any(|r| a >= r.start && a < r.end);
            let mut hist: BTreeMap<&'static str, u64> = BTreeMap::new();
            let mut unknown: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            let mut total = 0u64;
            let mut skipped = 0u64;
            let mut zeros = 0u64;
            let mut thunk_words = 0u64;
            let thunks: std::collections::BTreeSet<u32> =
                x.thunks().flat_map(|(t, _, _)| [t, t + 4, t + 8, t + 12]).collect();
            for (start, size) in x.code_ranges() {
                for a in (start..start + size).step_by(4) {
                    if skip(a) {
                        skipped += 1;
                        continue;
                    }
                    let Some(w) = x.read32(a) else { continue };
                    if thunks.contains(&a) {
                        thunk_words += 1;
                        continue;
                    }
                    if w == 0 {
                        zeros += 1;
                        continue;
                    }
                    total += 1;
                    match ppc::decode(w) {
                        Some(i) => *hist.entry(i.op.name()).or_default() += 1,
                        None => unknown.entry(w >> 26).or_default().push(a),
                    }
                }
            }
            let mut v: Vec<_> = hist.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            for (n, c) in &v {
                println!("{c:9} {n}");
            }
            let nunk: usize = unknown.values().map(Vec::len).sum();
            println!(
                "words {total}, zero (padding) {zeros}, import thunk words {thunk_words}, invalid_instructions {skipped}, opcodes used {}, unknown {nunk}",
                v.len()
            );
            for (op, addrs) in &unknown {
                let show: Vec<String> = addrs.iter().take(8).map(|a| format!("{a:08X}")).collect();
                println!("  unknown primary {op:2}: {:6}  e.g. {}", addrs.len(), show.join(" "));
            }
        }
        "sections" => {
            for s in x.sections.iter().filter(|s| s.is_code()) {
                let covered: u64 = x
                    .pdata
                    .iter()
                    .filter(|p| s.contains(p.begin))
                    .map(|p| p.size as u64)
                    .sum();
                let n = x.pdata.iter().filter(|p| s.contains(p.begin)).count();
                println!("{:10} {:#010x} +{:#09x} pdata {n} funcs, {covered:#x} bytes", s.name, s.addr, s.size);
            }
        }
        _ => bail!("{usage}"),
    }
    Ok(())
}
