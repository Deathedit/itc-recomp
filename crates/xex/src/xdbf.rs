//! XDBF: the title's SPA data, a XEX resource named after the title id
//! (`555307EE` here). It holds the achievement table (`XACH`), localised
//! string tables (`XSTR`, namespace 3, one per locale) and PNG images (achievement and
//! title icons), all big-endian.
//!
//! Layout: a 0x18-byte header (`XDBF`, version, entry table length, entry
//! count, free table length, free count), the entry table (0x12 bytes each:
//! namespace u16, id u64, offset u32, length u32), the free table (8 bytes
//! each), then the data the offsets are relative to.

use crate::{Xex, be16, be32};
use anyhow::{Result, bail, ensure};

/// Entry namespaces.
pub const NS_METADATA: u16 = 1;
pub const NS_IMAGE: u16 = 2;
pub const NS_STRING_TABLE: u16 = 3;

/// Metadata section ids.
pub const ID_XACH: u64 = 0x5841_4348;
pub const ID_XTHD: u64 = 0x5854_4844;
/// The title's own icon (namespace 2) and title-name string id.
pub const IMAGE_TITLE: u64 = 0x8000;
pub const STRING_TITLE_NAME: u16 = 0x8000;
/// String table locales (the entry id): 1 = English.
pub const LOCALE_ENGLISH: u64 = 1;

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub namespace: u16,
    pub id: u64,
    pub offset: u32,
    pub length: u32,
}

pub struct Xdbf<'a> {
    pub data: &'a [u8],
    pub entries: Vec<Entry>,
    data_start: usize,
}

/// One row of the XACH table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Achievement {
    pub id: u16,
    pub label_id: u16,
    pub description_id: u16,
    pub unachieved_id: u16,
    pub image_id: u32,
    pub gamerscore: u16,
    /// Low 3 bits: type (1 completion, 2 leveling, 3 unlock, 4 event,
    /// 5 tournament, 6 checkpoint, 7 other); 0x8: shown before it's earned
    /// (otherwise secret).
    pub flags: u32,
}

impl Achievement {
    pub fn secret(&self) -> bool {
        self.flags & 0x8 == 0
    }
}

/// An achievement with its strings resolved.
#[derive(Clone, Debug)]
pub struct AchievementInfo {
    pub id: u16,
    pub name: String,
    /// Shown once earned.
    pub description: String,
    /// Shown before (how to earn it).
    pub unachieved: String,
    pub gamerscore: u16,
    pub image_id: u32,
    pub secret: bool,
}

impl<'a> Xdbf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Xdbf<'a>> {
        ensure!(data.len() >= 0x18 && &data[0..4] == b"XDBF", "not an XDBF blob");
        let table_len = be32(data, 8) as usize;
        let count = be32(data, 12) as usize;
        let free_len = be32(data, 16) as usize;
        ensure!(count <= table_len, "XDBF: {count} entries in a table of {table_len}");
        let data_start = 0x18 + table_len * 0x12 + free_len * 8;
        ensure!(data_start <= data.len(), "XDBF: tables run past the end");
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let o = 0x18 + i * 0x12;
            let id = (be32(data, o + 2) as u64) << 32 | be32(data, o + 6) as u64;
            entries.push(Entry { namespace: be16(data, o), id, offset: be32(data, o + 10), length: be32(data, o + 14) });
        }
        Ok(Xdbf { data, entries, data_start })
    }

    /// The bytes of an entry.
    pub fn get(&self, namespace: u16, id: u64) -> Option<&'a [u8]> {
        let e = self.entries.iter().find(|e| e.namespace == namespace && e.id == id)?;
        let start = self.data_start + e.offset as usize;
        self.data.get(start..start + e.length as usize)
    }

    pub fn achievements(&self) -> Result<Vec<Achievement>> {
        let Some(x) = self.get(NS_METADATA, ID_XACH) else { return Ok(Vec::new()) };
        ensure!(x.len() >= 14 && &x[0..4] == b"XACH", "XACH header");
        let count = be16(x, 12) as usize;
        ensure!(14 + count * 0x24 <= x.len(), "XACH: {count} rows don't fit");
        Ok((0..count)
            .map(|i| {
                let o = 14 + i * 0x24;
                Achievement {
                    id: be16(x, o),
                    label_id: be16(x, o + 2),
                    description_id: be16(x, o + 4),
                    unachieved_id: be16(x, o + 6),
                    image_id: be32(x, o + 8),
                    gamerscore: be16(x, o + 12),
                    flags: be32(x, o + 16),
                }
            })
            .collect())
    }

    /// A locale's string table: (id, UTF-8 text).
    pub fn strings(&self, locale: u64) -> Result<Vec<(u16, String)>> {
        let Some(x) = self.get(NS_STRING_TABLE, locale) else { return Ok(Vec::new()) };
        ensure!(x.len() >= 14 && &x[0..4] == b"XSTR", "XSTR header");
        let count = be16(x, 12) as usize;
        let mut out = Vec::with_capacity(count);
        let mut o = 14;
        for _ in 0..count {
            if o + 4 > x.len() {
                bail!("XSTR: truncated");
            }
            let id = be16(x, o);
            let len = be16(x, o + 2) as usize;
            let s = x.get(o + 4..o + 4 + len).ok_or_else(|| anyhow::anyhow!("XSTR: truncated string"))?;
            out.push((id, String::from_utf8_lossy(s).into_owned()));
            o += 4 + len;
        }
        Ok(out)
    }

    /// An image (PNG bytes).
    pub fn image(&self, id: u64) -> Option<&'a [u8]> {
        self.get(NS_IMAGE, id)
    }

    /// The achievements with English strings (falling back to the first
    /// string table present).
    pub fn achievement_infos(&self) -> Result<Vec<AchievementInfo>> {
        let mut strings = self.strings(LOCALE_ENGLISH)?;
        if strings.is_empty() {
            if let Some(e) = self.entries.iter().find(|e| e.namespace == NS_STRING_TABLE) {
                strings = self.strings(e.id)?;
            }
        }
        let s = |id: u16| strings.iter().find(|(i, _)| *i == id).map(|(_, t)| t.trim().to_string()).unwrap_or_default();
        Ok(self
            .achievements()?
            .into_iter()
            .map(|a| AchievementInfo {
                id: a.id,
                name: s(a.label_id),
                description: s(a.description_id),
                unachieved: s(a.unachieved_id),
                gamerscore: a.gamerscore,
                image_id: a.image_id,
                secret: a.secret(),
            })
            .collect())
    }

    /// The title's name from the English string table.
    pub fn title_name(&self) -> Option<String> {
        self.strings(LOCALE_ENGLISH).ok()?.into_iter().find(|(i, _)| *i == STRING_TITLE_NAME).map(|(_, s)| s)
    }
}

/// A XEX resource (HDR_RESOURCE_INFO): name, guest address, size.
#[derive(Clone, Debug)]
pub struct Resource {
    pub name: String,
    pub address: u32,
    pub size: u32,
}

impl Xex {
    /// The resources listed in the header (their data is in the image).
    pub fn resources(&self) -> Vec<Resource> {
        let Some(off) = self.opt_header(crate::HDR_RESOURCE_INFO) else { return Vec::new() };
        let off = off as usize;
        if off + 4 > self.header.len() {
            return Vec::new();
        }
        let size = be32(&self.header, off) as usize;
        let mut out = Vec::new();
        let mut o = off + 4;
        while o + 16 <= (off + size).min(self.header.len()) {
            let name = String::from_utf8_lossy(&self.header[o..o + 8]).trim_end_matches('\0').to_string();
            out.push(Resource { name, address: be32(&self.header, o + 8), size: be32(&self.header, o + 12) });
            o += 16;
        }
        out
    }

    /// The title's XDBF (SPA) resource: the first resource that is one.
    pub fn xdbf(&self) -> Option<&[u8]> {
        self.resources()
            .iter()
            .filter_map(|r| self.bytes_at(r.address, r.size as usize))
            .find(|b| b.len() >= 4 && &b[0..4] == b"XDBF")
    }
}
