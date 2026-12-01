//! A minimal reader for big-endian XACT wave banks (version 39, as on the
//! Xbox 360), for tests and dev tools.

/// One wave bank entry.
#[derive(Clone, Debug)]
pub struct Entry {
    pub index: usize,
    /// Duration in samples.
    pub duration: u32,
    /// MINIWAVEFORMAT tag: 0 PCM, 1 XMA, 2 ADPCM, 3 WMA.
    pub tag: u32,
    pub channels: u32,
    pub sample_rate: u32,
    pub block_align: u32,
    pub bits: u32,
    /// Byte range of the entry's data in the file.
    pub offset: usize,
    pub length: usize,
    pub loop_start: u32,
    pub loop_length: u32,
}

impl Entry {
    pub const XMA: u32 = 1;
}

pub struct Bank {
    pub name: String,
    pub entries: Vec<Entry>,
}

fn be32(d: &[u8], at: usize) -> Result<u32, String> {
    d.get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| format!("truncated at {at:#x}"))
}

/// Parses a wave bank's header and entry table.
pub fn parse(d: &[u8]) -> Result<Bank, String> {
    if d.get(..4) != Some(b"DNBW") {
        return Err("not a big-endian wave bank (no 'DNBW')".into());
    }
    let version = be32(d, 4)?;
    if version != 39 {
        return Err(format!("wave bank version {version}, expected 39"));
    }
    let seg = |i: usize| -> Result<(usize, usize), String> {
        Ok((be32(d, 8 + i * 8)? as usize, be32(d, 12 + i * 8)? as usize))
    };
    let (bank, _) = seg(0)?;
    let (meta, _) = seg(1)?;
    let (wave, _) = seg(4)?;
    let count = be32(d, bank + 4)? as usize;
    let name_bytes = d.get(bank + 8..bank + 72).ok_or("truncated bank data")?;
    let name =
        String::from_utf8_lossy(name_bytes.split(|&b| b == 0).next().unwrap_or(&[])).into_owned();
    let meta_size = be32(d, bank + 72)? as usize;
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let e = meta + index * meta_size;
        let flags_duration = be32(d, e)?;
        let format = be32(d, e + 4)?;
        entries.push(Entry {
            index,
            duration: flags_duration >> 4,
            tag: format & 3,
            channels: (format >> 2) & 7,
            sample_rate: (format >> 5) & 0x3FFFF,
            block_align: (format >> 23) & 0xFF,
            bits: format >> 31,
            offset: wave + be32(d, e + 8)? as usize,
            length: be32(d, e + 12)? as usize,
            loop_start: be32(d, e + 16)?,
            loop_length: be32(d, e + 20)?,
        });
    }
    Ok(Bank { name, entries })
}
