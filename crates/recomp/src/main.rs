//! itc-recomp [config/itc.toml] [--xex PATH] [--out DIR] [--analyse-only] [--trivial]
//!            [--register-locals off|leaf|all] [--locals-range LO-HI]
//!
//! Analyses default.xex and writes the guest crates to generated/ (only
//! files whose bytes changed), plus generated/report.txt,
//! generated/symbols.tsv, generated/shards.txt and config/switch_tables.toml.
//! `--trivial` (compile-time spike) emits every non-branch instruction as
//! one trivial statement.
//! `--register-locals` overrides `register_locals` in the config (which
//! functions keep guest registers in Rust locals); `--locals-range` limits
//! that to functions at hex addresses LO..=HI (for bisecting a miscompile).

use analyse::{Analysis, Config, config::Hooks};
use anyhow::{Context, Result};
use itc_recomp::func::{Emitter, FnOut};
use itc_recomp::{output, write_if_changed};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let opt = |f: &str| args.iter().position(|a| a == f).and_then(|p| args.get(p + 1)).cloned();
    let cfg_path = PathBuf::from(
        args.iter()
            .enumerate()
            .find(|(k, a)| !a.starts_with("--") && (*k == 0 || !args[k - 1].starts_with("--")))
            .map(|(_, a)| a.clone())
            .unwrap_or("config/itc.toml".into()),
    );
    let root = cfg_path.canonicalize()?.parent().and_then(Path::parent).context("config must be in <repo>/config")?.to_path_buf();
    let cfg = Config::load(&cfg_path).with_context(|| format!("reading {}", cfg_path.display()))?;
    let hooks: BTreeSet<u32> = {
        let p = root.join("config/hooks.toml");
        let h: Hooks = toml::from_str(&std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?)?;
        h.hooks.into_iter().collect()
    };
    // Frame-rate patch sites: instructions followed by abi::insn_hook.
    let insn_hooks: BTreeSet<u32> = {
        let p = root.join("config/framerate.toml");
        match std::fs::read_to_string(&p) {
            Ok(t) => {
                let h: analyse::config::InsnHooks = toml::from_str(&t).with_context(|| format!("reading {}", p.display()))?;
                h.insn.into_iter().map(|i| i.addr).collect()
            }
            Err(_) => BTreeSet::new(),
        }
    };
    let xex_path = opt("--xex").map(PathBuf::from).unwrap_or(root.join(&cfg.xex));
    let out_dir = opt("--out").map(PathBuf::from).unwrap_or(root.join(&cfg.out));

    let t0 = Instant::now();
    let x = xex::Xex::parse(&std::fs::read(&xex_path).with_context(|| format!("reading {}", xex_path.display()))?)?;
    let an = Analysis::run(&x, &cfg)?;
    let t_an = t0.elapsed();
    eprintln!("analysis: {} functions ({} pdata) in {:.1?}", an.functions.len(), an.pdata_count, t_an);
    write_if_changed(&root.join("config/switch_tables.toml"), output::switch_tables_toml(&an).as_bytes())?;
    for &a in &insn_hooks {
        let ok = an.function_containing(a).is_some()
            && an.insn(a).is_some_and(|i| !matches!(i.op, ppc::Op::B | ppc::Op::Bc | ppc::Op::Bclr | ppc::Op::Bcctr));
        anyhow::ensure!(ok, "config/framerate.toml: {a:08X} is not a plain instruction inside a function");
    }
    if !insn_hooks.is_empty() {
        eprintln!("{} instruction hooks (config/framerate.toml)", insn_hooks.len());
    }

    let mut untranslated: BTreeMap<String, usize> = BTreeMap::new();
    let mut unresolved: Vec<(u32, u32)> = Vec::new();
    let mut noreturn: Vec<(u32, u32)> = Vec::new();
    let mut code: Vec<FnOut> = Vec::new();
    let shards = output::plan(&an.functions, cfg.shard_insns, cfg.big_function_insns);
    if !flag("--analyse-only") {
        // Emit in parallel, by chunks of functions.
        let n = an.functions.len();
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(10);
        let chunk = n.div_ceil(threads);
        let trivial = flag("--trivial");
        let register_locals = match opt("--register-locals") {
            Some(m) => m.parse().map_err(anyhow::Error::msg)?,
            None => cfg.register_locals,
        };
        let locals_range = match opt("--locals-range") {
            Some(r) => {
                let (a, b) = r.split_once('-').context("--locals-range LO-HI (hex)")?;
                (u32::from_str_radix(a, 16)?, u32::from_str_radix(b, 16)?)
            }
            None => (0, u32::MAX),
        };
        let results: Vec<(Vec<FnOut>, BTreeMap<String, usize>, Vec<(u32, u32)>, Vec<(u32, u32)>)> = std::thread::scope(|sc| {
            let hs: Vec<_> = an
                .functions
                .chunks(chunk)
                .map(|fs| {
                    let an = &an;
                    let hooks = &hooks;
                    let insn_hooks = &insn_hooks;
                    sc.spawn(move || {
                        let mut e = Emitter::new(an, hooks);
                        e.trivial = trivial;
                        e.insn_hooks = insn_hooks.clone();
                        e.register_locals = register_locals;
                        e.locals_range = locals_range;
                        let v: Vec<FnOut> = fs.iter().map(|f| e.function(f)).collect();
                        (v, e.untranslated, e.unresolved, e.noreturn)
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (v, u, r, nr) in results {
            noreturn.extend(nr);
            code.extend(v);
            for (k, c) in u {
                *untranslated.entry(k).or_default() += c;
            }
            unresolved.extend(r);
        }
        let mut changed = output::write_crates(&out_dir, &an, &hooks, &shards, &code)?;
        let po = output::ProfileOpts {
            dev_opt: cfg.dev_opt_level,
            release_opt: cfg.release_opt_level,
            big_opt: cfg.big_opt_level,
            codegen_units: cfg.codegen_units,
        };
        changed += output::root_profiles(&root, &shards, &po)? as usize;
        eprintln!("emitted {} shards in {:.1?}, {changed} files changed", shards.len(), t0.elapsed());
    }

    // symbols.tsv, shards.txt, report.txt
    write_if_changed(&out_dir.join("symbols.tsv"), output::symbols_tsv(&an).as_bytes())?;
    let mut sh = String::from("# shard\tfunctions\tinstructions\tfirst\tlast\n");
    for s in &shards {
        let first = an.functions[s.funcs[0]].addr;
        let last = an.functions[*s.funcs.last().unwrap()].addr;
        writeln!(sh, "{}\t{}\t{}\t{first:08X}\t{last:08X}", s.name, s.funcs.len(), s.insns)?;
    }
    write_if_changed(&out_dir.join("shards.txt"), sh.as_bytes())?;

    let mut r = String::new();
    writeln!(r, "itc-recomp report ({})", xex_path.file_name().unwrap().to_string_lossy())?;
    let total_insns: usize = an.functions.iter().map(|f| f.insns()).sum();
    let by_src = |s: analyse::Source| an.functions.iter().filter(|f| f.source == s).count();
    writeln!(
        r,
        "functions: {} (pdata entries {}, from pdata {}, config {}, call targets {}, entries inside functions {}), {} instructions",
        an.functions.len(),
        an.pdata_count,
        by_src(analyse::Source::Pdata),
        by_src(analyse::Source::Config),
        by_src(analyse::Source::Call),
        by_src(analyse::Source::Entry),
        total_insns
    )?;
    writeln!(r, "helpers (inlined):")?;
    for h in &an.helpers {
        writeln!(r, "  {:08X}..{:08X} {:?} from r/f/v{}", h.start, h.end, h.kind, h.first_reg)?;
    }
    writeln!(r, "setjmp: {:08X?}, longjmp: {:08X?}", an.setjmp, an.longjmp)?;
    writeln!(r, "setjmp sites: {}", an.setjmp_sites.len())?;
    for s in &an.setjmp_sites {
        let f = an.function_containing(*s).map(|f| f.addr).unwrap_or(0);
        writeln!(r, "  {s:08X} in sub_{f:08X}")?;
    }
    let tot: usize = untranslated.values().sum();
    writeln!(r, "untranslated instructions: {tot}")?;
    let mut u: Vec<_> = untranslated.iter().collect();
    u.sort_by(|a, b| b.1.cmp(a.1));
    for (k, c) in u {
        writeln!(r, "  {c:7} {k}")?;
    }
    writeln!(r, "invalid words inside functions: {}", an.invalid_in_functions.len())?;
    for (a, w) in an.invalid_in_functions.iter().take(50) {
        writeln!(r, "  {a:08X} {w:08X}")?;
    }
    writeln!(
        r,
        "jump tables: {} ({} by bounds check, {} by mask, {} inline, {} byte range, {} config); indirect bctr (function pointers): {}",
        an.jump_tables.len(),
        an.jump_tables.values().filter(|j| j.bound == "cmplwi").count(),
        an.jump_tables.values().filter(|j| j.bound == "mask").count(),
        an.jump_tables.values().filter(|j| j.bound == "inline").count(),
        an.jump_tables.values().filter(|j| j.bound == "byte range").count(),
        an.jump_tables.values().filter(|j| j.bound == "config").count(),
        an.indirect_bctr
    )?;
    writeln!(r, "unresolved bctr (table-like, no table found): {}", an.unresolved_bctr.len())?;
    for (a, why) in &an.unresolved_bctr {
        let f = an.function_containing(*a).map(|f| f.addr).unwrap_or(0);
        writeln!(r, "  {a:08X} in sub_{f:08X}: {why}")?;
    }
    writeln!(r, "unresolved branch/call targets: {}", unresolved.len())?;
    for (s, t) in unresolved.iter().take(200) {
        writeln!(r, "  {s:08X} -> {t:08X}")?;
    }
    writeln!(r, "functions ending in a no-return call (trap if it returns): {}", noreturn.len())?;
    writeln!(r, "label checker failures: {}", an.label_failures.len())?;
    for l in an.label_failures.iter().take(200) {
        writeln!(r, "  {l}")?;
    }
    let unc: u32 = an.uncovered.iter().map(|(s, e)| (e - s) / 4).sum();
    writeln!(r, "non-zero words outside functions/helpers/thunks: {unc} in {} runs", an.uncovered.len())?;
    for (s, e) in an.uncovered.iter().take(100) {
        writeln!(r, "  {s:08X}..{e:08X} ({} words)", (e - s) / 4)?;
    }
    writeln!(r, "shards:")?;
    for s in &shards {
        writeln!(r, "  {} {} functions, {} instructions", s.name, s.funcs.len(), s.insns)?;
    }
    write_if_changed(&out_dir.join("report.txt"), r.as_bytes())?;
    print!("{r}");
    Ok(())
}
