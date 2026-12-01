//! Turns Xenia's export tables (data/*.inc, BSD licence, see data/LICENSE-xenia)
//! into `static XBOXKRNL: &[Export]` and `static XAM: &[Export]`.
use std::{env, fs, path::Path};

fn table(name: &str, file: &str, out: &mut String) {
    println!("cargo:rerun-if-changed=data/{file}");
    let src = fs::read_to_string(Path::new("data").join(file)).unwrap();
    out.push_str(&format!("pub static {name}: &[Export] = &[\n"));
    for line in src.lines() {
        let Some(rest) = line.trim().strip_prefix("XE_EXPORT(") else { continue };
        let parts: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
        let ord = u16::from_str_radix(parts[1].trim_start_matches("0x"), 16).unwrap();
        let ident = parts[2];
        let kind = if parts[3].starts_with("kVariable") { "Variable" } else { "Function" };
        out.push_str(&format!(
            "    Export {{ ordinal: {ord:#06x}, name: \"{ident}\", kind: ExportKind::{kind} }},\n"
        ));
    }
    out.push_str("];\n");
}

fn main() {
    let mut out = String::new();
    table("XBOXKRNL", "xboxkrnl_table.inc", &mut out);
    table("XAM", "xam_table.inc", &mut out);
    fs::write(Path::new(&env::var("OUT_DIR").unwrap()).join("exports.rs"), out).unwrap();
}
