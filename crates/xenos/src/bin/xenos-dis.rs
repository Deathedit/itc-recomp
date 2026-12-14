//! `xenos-dis <file.xpu|file.xvu|raw.bin> [--vs|--ps] [--wgsl] [--spv out.spv] [--interp N] [--param-gen R] [--generic]`
//!
//! Disassembles Xenos microcode from a D3DX shader container or a raw dump
//! (little-endian host dwords, as `ITC_DUMP_SHADERS` writes; the stage
//! comes from `--vs`/`--ps`, or from a `vs`/`ps` in the file name), then
//! translates it and reports the result. `--wgsl` prints the generated
//! WGSL; `--spv` writes the SPIR-V; `--generic` translates a vertex shader
//! with its fetch layout read from push constants (`xenos::generic`).

use anyhow::{Context, Result, bail};
use xenos::{Options, Stage, container};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut path = None;
    let mut stage = None;
    let mut wgsl = false;
    let mut spv_out = None;
    let mut interp = None;
    let mut param_gen = None;
    let mut generic = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--vs" => stage = Some(Stage::Vertex),
            "--ps" => stage = Some(Stage::Pixel),
            "--wgsl" => wgsl = true,
            "--generic" => generic = true,
            "--spv" => spv_out = Some(it.next().context("--spv needs a path")?.clone()),
            "--interp" => {
                interp = Some(it.next().context("--interp needs a count")?.parse::<u8>()?)
            }
            "--param-gen" => {
                param_gen = Some(
                    it.next()
                        .context("--param-gen needs a register")?
                        .parse::<u8>()?,
                )
            }
            "-h" | "--help" => {
                println!(
                    "usage: xenos-dis <file.xpu|file.xvu|raw.bin> [--vs|--ps] [--wgsl] [--spv out.spv] [--interp N] [--param-gen R] [--generic]"
                );
                return Ok(());
            }
            _ if path.is_none() => path = Some(a.clone()),
            _ => bail!("unexpected argument {a}"),
        }
    }
    let path = path.context("no input file (see --help)")?;
    let data = std::fs::read(&path).with_context(|| format!("reading {path}"))?;
    let (ucode, stage) = if container::is_container(&data) {
        let c = container::parse(&data)?;
        (c.ucode, stage.unwrap_or(c.stage))
    } else {
        let lower = path.to_ascii_lowercase();
        let guess = if lower.contains("ps") {
            Some(Stage::Pixel)
        } else if lower.contains("vs") {
            Some(Stage::Vertex)
        } else {
            None
        };
        let Some(stage) = stage.or(guess) else {
            bail!("raw microcode: pass --vs or --ps")
        };
        (container::raw_dwords(&data), stage)
    };
    let pixel = stage == Stage::Pixel;
    println!(
        "; {path}: {} shader, {} dwords",
        if pixel { "pixel" } else { "vertex" },
        ucode.len()
    );
    print!("{}", xenos::ucode::disassemble(&ucode, pixel));

    let opts = Options {
        interpolator_count: interp.unwrap_or(if pixel {
            container::guess_ps_inputs(&ucode)
        } else {
            16
        }),
        ps_param_gen: param_gen,
        ..Default::default()
    };
    let translated = if generic {
        if pixel {
            bail!("--generic is for vertex shaders");
        }
        match xenos::generic::fetch_layout(&ucode) {
            Some(l) => println!("; fetch layout {:016x}, {} fetches", l.key, l.fetches.len()),
            None => println!("; no generic fetch layout"),
        }
        xenos::translate_generic_fetch(&ucode, &opts)
    } else {
        xenos::translate(&ucode, stage, &opts)
    };
    if wgsl {
        match &translated {
            Ok(t) => println!("\n{}", t.wgsl),
            Err(_) => println!("\n{}", xenos::translate_wgsl(&ucode, stage, &opts)?.wgsl),
        }
    }
    match translated {
        Ok(t) => {
            println!("; translated: {} SPIR-V words; {:?}", t.spirv.len(), t.info);
            if let Some(out) = spv_out {
                let bytes: Vec<u8> = t.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
                std::fs::write(&out, bytes).with_context(|| format!("writing {out}"))?;
            }
        }
        Err(e) => {
            println!("; translation FAILED: {e:#}");
            std::process::exit(1);
        }
    }
    Ok(())
}
