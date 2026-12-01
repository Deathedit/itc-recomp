//! XEX2 (Xbox 360 executable) loader.
//!
//! `Xex::parse` reads the headers, decrypts (AES-128-CBC, retail key, then
//! devkit key) and decompresses (none/basic; LZX is not needed by this game
//! and is rejected) the PE image, and parses what the recompiler and runtime
//! need: entry point, base, import libraries bound to export names by
//! ordinal, PE sections, `.pdata`, TLS, page kinds, exec info.

use aes::Aes128;
use aes::cipher::{BlockDecrypt, KeyInit, generic_array::GenericArray};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;

pub mod xdbf;

include!(concat!(env!("OUT_DIR"), "/exports.rs"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportKind {
    Function,
    Variable,
}

#[derive(Clone, Copy, Debug)]
pub struct Export {
    pub ordinal: u16,
    pub name: &'static str,
    pub kind: ExportKind,
}

/// The export of `module` ("xboxkrnl.exe" / "xam.xex") with this ordinal.
pub fn lookup_export(module: &str, ordinal: u16) -> Option<&'static Export> {
    let table = match module.to_ascii_lowercase().as_str() {
        "xboxkrnl.exe" => XBOXKRNL,
        "xam.xex" => XAM,
        _ => return None,
    };
    table.iter().find(|e| e.ordinal == ordinal)
}

pub const KEY_RETAIL: [u8; 16] = [
    0x20, 0xB1, 0x85, 0xA5, 0x9D, 0x28, 0xFD, 0xC3, 0x40, 0x58, 0x3F, 0xBB, 0x08, 0x96, 0xBF, 0x91,
];
pub const KEY_DEVKIT: [u8; 16] = [0; 16];

// Optional header keys.
pub const HDR_RESOURCE_INFO: u32 = 0x0000_02FF;
pub const HDR_FILE_FORMAT_INFO: u32 = 0x0000_03FF;
pub const HDR_ENTRY_POINT: u32 = 0x0001_0100;
pub const HDR_IMAGE_BASE_ADDRESS: u32 = 0x0001_0201;
pub const HDR_IMPORT_LIBRARIES: u32 = 0x0001_03FF;
pub const HDR_ORIGINAL_PE_NAME: u32 = 0x0001_83FF;
pub const HDR_STATIC_LIBRARIES: u32 = 0x0002_00FF;
pub const HDR_TLS_INFO: u32 = 0x0002_0104;
pub const HDR_DEFAULT_STACK_SIZE: u32 = 0x0002_0200;
pub const HDR_DEFAULT_HEAP_SIZE: u32 = 0x0002_0401;
pub const HDR_SYSTEM_FLAGS: u32 = 0x0003_0000;
pub const HDR_EXECUTION_INFO: u32 = 0x0004_0006;

#[inline]
pub fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}
#[inline]
pub fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes(b[o..o + 2].try_into().unwrap())
}
#[inline]
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
#[inline]
fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageKind {
    Code,
    Data,
    ReadOnly,
    Other(u8),
}

#[derive(Clone, Debug)]
pub struct PageRange {
    /// Guest address.
    pub start: u32,
    pub size: u32,
    pub kind: PageKind,
}

#[derive(Clone, Debug)]
pub struct Section {
    pub name: String,
    /// Guest address.
    pub addr: u32,
    pub size: u32,
    pub characteristics: u32,
}

impl Section {
    pub fn is_code(&self) -> bool {
        self.characteristics & 0x2000_0020 != 0
    }
    pub fn contains(&self, a: u32) -> bool {
        a >= self.addr && a - self.addr < self.size
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pdata {
    pub begin: u32,
    /// Function length in bytes.
    pub size: u32,
    pub prolog_insns: u32,
    pub flag_32bit: bool,
    pub exception: bool,
}

#[derive(Clone, Debug)]
pub struct Import {
    pub ordinal: u16,
    /// From Xenia's tables; None for an ordinal they don't list.
    pub name: Option<&'static str>,
    pub kind: Option<ExportKind>,
    /// Address of the type-0 record: the import's variable slot (for a data
    /// import the loader writes the variable's guest address here; for a
    /// function, the thunk address).
    pub slot: Option<u32>,
    /// Address of the type-1 record: the 16-byte thunk code callers `bl` to.
    pub thunk: Option<u32>,
}

impl Import {
    pub fn display_name(&self) -> String {
        match self.name {
            Some(n) => n.to_string(),
            None => format!("Ordinal_{:04X}", self.ordinal),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImportLibrary {
    pub name: String,
    pub version: u32,
    pub version_min: u32,
    pub imports: Vec<Import>,
}

#[derive(Clone, Copy, Debug)]
pub struct TlsInfo {
    pub slot_count: u32,
    pub raw_data_address: u32,
    pub data_size: u32,
    pub raw_data_size: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ExecInfo {
    pub media_id: u32,
    pub version: u32,
    pub base_version: u32,
    pub title_id: u32,
    pub platform: u8,
    pub executable_type: u8,
    pub disc_number: u8,
    pub disc_count: u8,
    pub savegame_id: u32,
}

#[derive(Clone, Debug)]
pub struct StaticLibrary {
    pub name: String,
    pub major: u16,
    pub minor: u16,
    pub build: u16,
    pub qfe: u16,
}

pub struct Xex {
    /// The raw XEX header (file bytes before the image), for
    /// `RtlImageXexHeaderField` and the module struct.
    pub header: Vec<u8>,
    pub module_flags: u32,
    /// Optional headers: key -> inline value or file offset of its data.
    pub opt: BTreeMap<u32, u32>,
    pub base: u32,
    pub entry: u32,
    pub image_size: u32,
    pub image_flags: u32,
    pub export_table: u32,
    pub stack_size: u32,
    pub heap_size: u32,
    pub system_flags: u32,
    pub key_used: &'static str,
    pub encrypted: bool,
    pub compression: u16,
    /// The decrypted, decompressed image, mapped at `base`.
    pub image: Vec<u8>,
    pub pages: Vec<PageRange>,
    pub sections: Vec<Section>,
    pub pdata: Vec<Pdata>,
    pub libraries: Vec<ImportLibrary>,
    pub static_libraries: Vec<StaticLibrary>,
    pub tls: Option<TlsInfo>,
    pub exec: Option<ExecInfo>,
    pub original_name: Option<String>,
}

fn aes_ecb_decrypt_block(key: &[u8; 16], block: &mut [u8; 16]) {
    let c = Aes128::new(GenericArray::from_slice(key));
    c.decrypt_block(GenericArray::from_mut_slice(block));
}

/// AES-128-CBC decryption with a running IV (continues across calls).
struct CbcDec {
    c: Aes128,
    iv: [u8; 16],
}

impl CbcDec {
    fn new(key: &[u8; 16]) -> Self {
        CbcDec { c: Aes128::new(GenericArray::from_slice(key)), iv: [0; 16] }
    }
    fn decrypt(&mut self, data: &mut [u8]) {
        for chunk in data.chunks_exact_mut(16) {
            let ct: [u8; 16] = chunk.try_into().unwrap();
            self.c.decrypt_block(GenericArray::from_mut_slice(chunk));
            for (b, v) in chunk.iter_mut().zip(self.iv.iter()) {
                *b ^= v;
            }
            self.iv = ct;
        }
    }
}

impl Xex {
    pub fn parse(file: &[u8]) -> Result<Xex> {
        ensure!(file.len() >= 24 && &file[0..4] == b"XEX2", "not a XEX2 file");
        let module_flags = be32(file, 4);
        let pe_off = be32(file, 8) as usize;
        let sec_off = be32(file, 16) as usize;
        let count = be32(file, 20) as usize;
        let mut opt = BTreeMap::new();
        for i in 0..count {
            let o = 24 + i * 8;
            opt.insert(be32(file, o), be32(file, o + 4));
        }
        let get = |k: u32| opt.get(&k).copied();

        let image_size = be32(file, sec_off + 4);
        let image_flags = be32(file, sec_off + 0x10C);
        let load_addr = be32(file, sec_off + 0x110);
        let mut session_key: [u8; 16] = file[sec_off + 0x150..sec_off + 0x160].try_into().unwrap();
        let export_table = be32(file, sec_off + 0x160);
        let page_count = be32(file, sec_off + 0x180) as usize;

        let base = get(HDR_IMAGE_BASE_ADDRESS).unwrap_or(load_addr);
        let entry = get(HDR_ENTRY_POINT).context("no entry point header")?;

        // Pages: 64 KiB unless the 4 KiB page flag is set.
        let page_size: u32 = if image_flags & 0x1000_0000 != 0 { 0x1000 } else { 0x10000 };
        let mut pages = Vec::new();
        let mut addr = base;
        for i in 0..page_count {
            let info = be32(file, sec_off + 0x184 + i * 24);
            let n = info >> 4;
            let kind = match info & 0xF {
                1 => PageKind::Code,
                2 => PageKind::Data,
                3 => PageKind::ReadOnly,
                k => PageKind::Other(k as u8),
            };
            pages.push(PageRange { start: addr, size: n * page_size, kind });
            addr = addr.wrapping_add(n * page_size);
        }

        let ffi = get(HDR_FILE_FORMAT_INFO).context("no file format info")? as usize;
        let ffi_size = be32(file, ffi) as usize;
        let encryption = be16(file, ffi + 4);
        let compression = be16(file, ffi + 6);
        let payload = &file[pe_off..];

        let decompress = |key: Option<&[u8; 16]>| -> Result<Vec<u8>> {
            let mut img = vec![0u8; image_size as usize];
            let mut dec = key.map(CbcDec::new);
            match compression {
                0 => {
                    let mut data = payload[..payload.len().min(img.len()) & !15].to_vec();
                    if let Some(d) = dec.as_mut() {
                        d.decrypt(&mut data);
                    }
                    img[..data.len()].copy_from_slice(&data);
                }
                1 => {
                    let n = (ffi_size - 8) / 8;
                    let (mut src, mut dst) = (0usize, 0usize);
                    for i in 0..n {
                        let data_size = be32(file, ffi + 8 + i * 8) as usize;
                        let zero_size = be32(file, ffi + 12 + i * 8) as usize;
                        ensure!(src + data_size <= payload.len(), "basic block past end of file");
                        ensure!(dst + data_size + zero_size <= img.len(), "basic block past image end");
                        let mut data = payload[src..src + data_size].to_vec();
                        if let Some(d) = dec.as_mut() {
                            d.decrypt(&mut data);
                        }
                        img[dst..dst + data_size].copy_from_slice(&data);
                        src += data_size;
                        dst += data_size + zero_size;
                    }
                }
                2 => bail!("LZX (normal) compression is not implemented"),
                c => bail!("unsupported compression type {c}"),
            }
            Ok(img)
        };

        let (image, key_used) = if encryption == 0 {
            (decompress(None)?, "none")
        } else {
            let mut found = None;
            for (name, key) in [("retail", KEY_RETAIL), ("devkit", KEY_DEVKIT)] {
                let mut k = session_key;
                aes_ecb_decrypt_block(&key, &mut k);
                let img = decompress(Some(&k))?;
                if &img[0..2] == b"MZ" {
                    session_key = k;
                    found = Some((img, name));
                    break;
                }
            }
            found.context("image doesn't decrypt to MZ with the retail or devkit key")?
        };
        let _ = session_key;

        let mut x = Xex {
            header: file[..pe_off].to_vec(),
            module_flags,
            opt: opt.clone(),
            base,
            entry,
            image_size,
            image_flags,
            export_table,
            stack_size: get(HDR_DEFAULT_STACK_SIZE).unwrap_or(0x40000),
            heap_size: get(HDR_DEFAULT_HEAP_SIZE).unwrap_or(0),
            system_flags: get(HDR_SYSTEM_FLAGS).unwrap_or(0),
            key_used,
            encrypted: encryption != 0,
            compression,
            image,
            pages,
            sections: Vec::new(),
            pdata: Vec::new(),
            libraries: Vec::new(),
            static_libraries: Vec::new(),
            tls: None,
            exec: None,
            original_name: None,
        };
        x.parse_pe()?;
        x.parse_imports(file)?;
        if let Some(o) = get(HDR_TLS_INFO) {
            let o = o as usize;
            x.tls = Some(TlsInfo {
                slot_count: be32(file, o),
                raw_data_address: be32(file, o + 4),
                data_size: be32(file, o + 8),
                raw_data_size: be32(file, o + 12),
            });
        }
        if let Some(o) = get(HDR_EXECUTION_INFO) {
            let o = o as usize;
            x.exec = Some(ExecInfo {
                media_id: be32(file, o),
                version: be32(file, o + 4),
                base_version: be32(file, o + 8),
                title_id: be32(file, o + 12),
                platform: file[o + 16],
                executable_type: file[o + 17],
                disc_number: file[o + 18],
                disc_count: file[o + 19],
                savegame_id: be32(file, o + 20),
            });
        }
        if let Some(o) = get(HDR_ORIGINAL_PE_NAME) {
            let o = o as usize;
            let n = be32(file, o) as usize;
            let s = &file[o + 4..o + n];
            let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
            x.original_name = Some(String::from_utf8_lossy(&s[..end]).into_owned());
        }
        if let Some(o) = get(HDR_STATIC_LIBRARIES) {
            let o = o as usize;
            let n = (be32(file, o) as usize - 4) / 16;
            for i in 0..n {
                let e = o + 4 + i * 16;
                let name = &file[e..e + 8];
                let end = name.iter().position(|&c| c == 0).unwrap_or(8);
                x.static_libraries.push(StaticLibrary {
                    name: String::from_utf8_lossy(&name[..end]).into_owned(),
                    major: be16(file, e + 8),
                    minor: be16(file, e + 10),
                    build: be16(file, e + 12),
                    qfe: be16(file, e + 14) & 0xFF,
                });
            }
        }
        Ok(x)
    }

    fn parse_pe(&mut self) -> Result<()> {
        let img = &self.image;
        let lfanew = le32(img, 0x3C) as usize;
        ensure!(&img[lfanew..lfanew + 4] == b"PE\0\0", "no PE header");
        let nsec = le16(img, lfanew + 6) as usize;
        let opt_size = le16(img, lfanew + 20) as usize;
        let sec0 = lfanew + 24 + opt_size;
        for i in 0..nsec {
            let s = sec0 + i * 40;
            let raw = &img[s..s + 8];
            let end = raw.iter().position(|&c| c == 0).unwrap_or(8);
            let vsize = le32(img, s + 8);
            let rva = le32(img, s + 12);
            let rawsize = le32(img, s + 16);
            self.sections.push(Section {
                name: String::from_utf8_lossy(&raw[..end]).into_owned(),
                addr: self.base + rva,
                size: vsize.max(rawsize),
                characteristics: le32(img, s + 36),
            });
        }
        if let Some(p) = self.sections.iter().find(|s| s.name == ".pdata") {
            let off = (p.addr - self.base) as usize;
            let n = p.size as usize / 8;
            for i in 0..n {
                let begin = be32(img, off + i * 8);
                let d = be32(img, off + i * 8 + 4);
                if begin == 0 {
                    break;
                }
                self.pdata.push(Pdata {
                    begin,
                    size: ((d >> 8) & 0x3F_FFFF) * 4,
                    prolog_insns: d & 0xFF,
                    flag_32bit: d >> 30 & 1 != 0,
                    exception: d >> 31 != 0,
                });
            }
        }
        Ok(())
    }

    fn parse_imports(&mut self, file: &[u8]) -> Result<()> {
        let Some(&o) = self.opt.get(&HDR_IMPORT_LIBRARIES) else { return Ok(()) };
        let o = o as usize;
        let str_size = be32(file, o + 4) as usize;
        let nlib = be32(file, o + 8) as usize;
        let strings: Vec<String> = file[o + 12..o + 12 + str_size]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let mut p = o + 12 + str_size;
        for _ in 0..nlib {
            let size = be32(file, p) as usize;
            let version = be32(file, p + 0x1C);
            let version_min = be32(file, p + 0x20);
            let name_idx = be16(file, p + 0x24) as usize;
            let nrec = be16(file, p + 0x26) as usize;
            let name = strings.get(name_idx).cloned().unwrap_or_default();
            let mut by_ord: BTreeMap<u16, Import> = BTreeMap::new();
            for r in 0..nrec {
                let rec = be32(file, p + 0x28 + r * 4);
                let v = self.read32(rec).with_context(|| format!("import record {rec:#x}"))?;
                let ordinal = (v & 0xFFFF) as u16;
                let exp = lookup_export(&name, ordinal);
                let e = by_ord.entry(ordinal).or_insert_with(|| Import {
                    ordinal,
                    name: exp.map(|e| e.name),
                    kind: exp.map(|e| e.kind),
                    slot: None,
                    thunk: None,
                });
                match v >> 24 {
                    0 => e.slot = Some(rec),
                    1 => e.thunk = Some(rec),
                    t => bail!("import record {rec:#x}: type {t}"),
                }
            }
            self.libraries.push(ImportLibrary {
                name,
                version,
                version_min,
                imports: by_ord.into_values().collect(),
            });
            p += size;
        }
        Ok(())
    }

    /// A big-endian word of the image at a guest address.
    pub fn read32(&self, addr: u32) -> Option<u32> {
        let off = addr.checked_sub(self.base)? as usize;
        (off + 4 <= self.image.len()).then(|| be32(&self.image, off))
    }

    pub fn contains(&self, addr: u32) -> bool {
        addr >= self.base && ((addr - self.base) as usize) < self.image.len()
    }

    /// Bytes of the image from a guest address.
    pub fn bytes_at(&self, addr: u32, len: usize) -> Option<&[u8]> {
        let off = addr.checked_sub(self.base)? as usize;
        self.image.get(off..off + len)
    }

    /// Guest ranges of executable code (from the page descriptors).
    pub fn code_ranges(&self) -> Vec<(u32, u32)> {
        let mut v: Vec<(u32, u32)> = Vec::new();
        for p in self.pages.iter().filter(|p| p.kind == PageKind::Code) {
            match v.last_mut() {
                Some(last) if last.0 + last.1 == p.start => last.1 += p.size,
                _ => v.push((p.start, p.size)),
            }
        }
        v
    }

    /// The value (inline) or file offset of an optional header.
    pub fn opt_header(&self, key: u32) -> Option<u32> {
        self.opt.get(&key).copied()
    }

    /// Every function import with a thunk: (thunk address, library, import).
    pub fn thunks(&self) -> impl Iterator<Item = (u32, &ImportLibrary, &Import)> {
        self.libraries
            .iter()
            .flat_map(|l| l.imports.iter().filter_map(move |i| i.thunk.map(|t| (t, l, i))))
    }
}
