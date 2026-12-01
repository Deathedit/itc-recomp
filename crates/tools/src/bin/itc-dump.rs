//! itc-dump <default.xex> [--image out.bin] [--imports]
//! Prints the XEX's headers, sections, pages, imports, TLS, pdata count.
use anyhow::{Context, Result};

fn hash(b: &[u8]) -> u64 {
    // FNV-1a: a stable fingerprint of the image for comparing runs.
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).context("usage: itc-dump <default.xex> [--image out.bin] [--imports]")?;
    let file = std::fs::read(path).with_context(|| format!("reading {path}"))?;
    let x = xex::Xex::parse(&file)?;
    println!("module flags   {:#010x}", x.module_flags);
    println!("original name  {:?}", x.original_name);
    println!("base           {:#010x}", x.base);
    println!("image size     {:#x}", x.image_size);
    println!("image flags    {:#010x}", x.image_flags);
    println!("entry          {:#010x}", x.entry);
    println!("stack size     {:#x}", x.stack_size);
    println!("heap size      {:#x}", x.heap_size);
    println!("system flags   {:#010x}", x.system_flags);
    println!("export table   {:#010x}", x.export_table);
    println!("encryption     {} (key: {}), compression {}", x.encrypted, x.key_used, x.compression);
    println!("image fnv1a    {:016x}", hash(&x.image));
    if let Some(e) = x.exec {
        println!(
            "exec           title {:08X} media {:08X} version {:#x} disc {}/{}",
            e.title_id, e.media_id, e.version, e.disc_number, e.disc_count
        );
    }
    if let Some(t) = x.tls {
        println!(
            "tls            slots {} raw {:#010x} data {:#x} raw size {:#x}",
            t.slot_count, t.raw_data_address, t.data_size, t.raw_data_size
        );
    }
    println!("static libraries:");
    for l in &x.static_libraries {
        println!("  {:8} {}.{}.{}.{}", l.name, l.major, l.minor, l.build, l.qfe);
    }
    println!("pages:");
    let mut runs: Vec<(u32, u32, xex::PageKind)> = Vec::new();
    for p in &x.pages {
        match runs.last_mut() {
            Some(r) if r.2 == p.kind && r.0 + r.1 == p.start => r.1 += p.size,
            _ => runs.push((p.start, p.size, p.kind)),
        }
    }
    for (start, size, kind) in runs {
        println!("  {start:#010x} +{size:#09x} {kind:?}");
    }
    println!("code ranges: {:x?}", x.code_ranges());
    println!("sections:");
    for s in &x.sections {
        println!("  {:8} {:#010x} +{:#09x} chr {:#010x}", s.name, s.addr, s.size, s.characteristics);
    }
    let pdata_bytes: u64 = x.pdata.iter().map(|p| p.size as u64).sum();
    println!("pdata          {} functions, {:#x} bytes", x.pdata.len(), pdata_bytes);
    let show = args.iter().any(|a| a == "--imports");
    for l in &x.libraries {
        let unnamed = l.imports.iter().filter(|i| i.name.is_none()).count();
        let funcs = l.imports.iter().filter(|i| i.thunk.is_some()).count();
        println!(
            "import {}: {} imports ({} functions, {} variables, {} unnamed), version {:#x} min {:#x}",
            l.name,
            l.imports.len(),
            funcs,
            l.imports.len() - funcs,
            unnamed,
            l.version,
            l.version_min
        );
        if show {
            for i in &l.imports {
                println!(
                    "  {:04X} {:40} slot {:>10} thunk {:>10}",
                    i.ordinal,
                    i.display_name(),
                    i.slot.map(|a| format!("{a:#010x}")).unwrap_or_default(),
                    i.thunk.map(|a| format!("{a:#010x}")).unwrap_or_default()
                );
            }
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--image") {
        let out = args.get(i + 1).context("--image needs a path")?;
        std::fs::write(out, &x.image)?;
        println!("wrote {out}");
    }
    Ok(())
}
