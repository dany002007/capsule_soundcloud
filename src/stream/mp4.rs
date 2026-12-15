use thiserror::Error;

#[derive(Debug, Error)]
pub enum Mp4Error {
    #[error("mp4: {0}")]
    Bad(String),
}

#[derive(Debug, Clone)]
pub struct InitInfo {
    pub timescale: u32,
    pub asc: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Sample {
    /// Абсолютное смещение в файле сегмента.
    pub offset: usize,
    pub size: usize,
    /// Длительность в единицах timescale.
    pub duration: u32,
}

#[derive(Debug, Clone)]
pub struct SegmentBox {
    pub samples: Vec<Sample>,
}

#[derive(Debug, Clone, Copy)]
struct B {
    typ: [u8; 4],
    start: usize,
    size: usize,
    hdr: usize,
}

impl B {
    fn kind(&self) -> &str {
        std::str::from_utf8(&self.typ).unwrap_or("????")
    }
    fn body(&self) -> usize {
        self.start + self.hdr
    }
    fn end(&self) -> usize {
        self.start + self.size
    }
}

fn boxes(data: &[u8], start: usize, end: usize) -> Result<Vec<B>, Mp4Error> {
    let end = end.min(data.len());
    let mut out = Vec::new();
    let mut off = start;
    while off + 8 <= end {
        let size32 = u32::from_be_bytes(
            data[off..off + 4]
                .try_into()
                .map_err(|_| Mp4Error::Bad("короткий заголовок бокса".into()))?,
        ) as usize;
        let mut typ = [0u8; 4];
        typ.copy_from_slice(&data[off + 4..off + 8]);
        let (size, hdr) = match size32 {
            0 => (end - off, 8),
            1 => {
                if off + 16 > end {
                    return Err(Mp4Error::Bad("обрезанный 64-битный бокс".into()));
                }
                let s = u64::from_be_bytes(
                    data[off + 8..off + 16]
                        .try_into()
                        .map_err(|_| Mp4Error::Bad("size64".into()))?,
                );
                (s as usize, 16)
            }
            s => (s, 8),
        };
        if size < hdr || off + size > end {
            return Err(Mp4Error::Bad(format!(
                "бокс {} size={} off={} выходит за границы",
                std::str::from_utf8(&typ).unwrap_or("????"),
                size,
                off
            )));
        }
        out.push(B {
            typ,
            start: off,
            size,
            hdr,
        });
        off += size;
    }
    Ok(out)
}

fn find<'a>(list: &'a [B], kind: &str) -> Option<&'a B> {
    list.iter().find(|b| b.kind() == kind)
}

fn children(data: &[u8], b: &B, skip: usize) -> Result<Vec<B>, Mp4Error> {
    boxes(data, b.body() + skip, b.end())
}

/// Ищет бокс по пути, спускаясь в контейнеры.
fn find_path(data: &[u8], path: &[&str]) -> Result<Option<B>, Mp4Error> {
    let mut list = boxes(data, 0, data.len())?;
    let mut current: Option<B> = None;
    for (depth, kind) in path.iter().enumerate() {
        let b = match find(&list, kind) {
            Some(b) => *b,
            None => return Ok(None),
        };
        if depth + 1 == path.len() {
            current = Some(b);
            break;
        }
        let skip = match b.kind() {
            "stsd" => 8,
            "mp4a" => 28,
            _ => 0,
        };
        list = children(data, &b, skip)?;
    }
    Ok(current)
}

pub fn parse_init(data: &[u8]) -> Result<InitInfo, Mp4Error> {
    let mdhd = find_path(data, &["moov", "trak", "mdia", "mdhd"])?
        .ok_or_else(|| Mp4Error::Bad("нет mdhd".into()))?;
    let body = mdhd.body();
    if body + 16 > mdhd.end() {
        return Err(Mp4Error::Bad("mdhd слишком короткий".into()));
    }
    let version = data[body];
    let timescale = if version == 1 {
        if body + 24 > mdhd.end() {
            return Err(Mp4Error::Bad("mdhd v1 обрезан".into()));
        }
        u32::from_be_bytes(data[body + 20..body + 24].try_into().unwrap())
    } else {
        u32::from_be_bytes(data[body + 12..body + 16].try_into().unwrap())
    };
    if timescale == 0 {
        return Err(Mp4Error::Bad("timescale = 0".into()));
    }

    let stsd = find_path(data, &["moov", "trak", "mdia", "minf", "stbl", "stsd"])?
        .ok_or_else(|| Mp4Error::Bad("нет stsd".into()))?;
    let entries = children(data, &stsd, 8)?;
    let mut asc = None;
    for entry in &entries {
        let kids = children(data, entry, if entry.kind() == "mp4a" { 28 } else { 0 })?;
        if let Some(esds) = find(&kids, "esds") {
            asc = parse_esds(data, esds)?;
            if asc.is_some() {
                break;
            }
        }
    }
    let asc = asc.ok_or_else(|| Mp4Error::Bad("в esds нет DecoderSpecificInfo (ASC)".into()))?;
    Ok(InitInfo { timescale, asc })
}

/// ES_Descriptor → DecoderConfigDescriptor → tag 0x05 (ASC).
fn parse_esds(data: &[u8], b: &B) -> Result<Option<Vec<u8>>, Mp4Error> {
    let body = b.body();
    if b.size < b.hdr + 4 {
        return Err(Mp4Error::Bad("esds обрезан".into()));
    }
    let mut i = body + 4; // version/flags
    let end = b.end();
    while i < end {
        let tag = data[i];
        i += 1;
        let mut size = 0usize;
        let mut n = 0;
        loop {
            if i >= end {
                return Err(Mp4Error::Bad("esds: обрезанная длина".into()));
            }
            let c = data[i];
            i += 1;
            size = (size << 7) | (c & 0x7f) as usize;
            n += 1;
            if c & 0x80 == 0 || n == 4 {
                break;
            }
        }
        if tag == 0x05 {
            if i + size > end {
                return Err(Mp4Error::Bad("esds: ASC за границей".into()));
            }
            return Ok(Some(data[i..i + size].to_vec()));
        }
        match tag {
            // ES_Descriptor: ES_ID(2) + flags(1), дальше вложенные дескрипторы.
            0x03 => i += 3,
            // DecoderConfigDescriptor: фиксированные 13 байт, дальше вложенные.
            0x04 => i += 13,
            _ => i += size,
        }
        if i > end {
            return Err(Mp4Error::Bad("esds: дескриптор вылез за границы".into()));
        }
    }
    Ok(None)
}

#[allow(unused_assignments)]
pub fn parse_segment(data: &[u8]) -> Result<SegmentBox, Mp4Error> {
    let top = boxes(data, 0, data.len())?;
    let moof = find(&top, "moof").ok_or_else(|| Mp4Error::Bad("нет moof".into()))?;
    let moof_start = moof.start;
    let trafs = children(data, moof, 0)?;
    let mut samples = Vec::new();

    for traf in trafs.iter().filter(|b| b.kind() == "traf") {
        let kids = children(data, traf, 0)?;
        let tfhd = find(&kids, "tfhd").ok_or_else(|| Mp4Error::Bad("нет tfhd".into()))?;
        let tbody = tfhd.body();
        if tbody + 8 > tfhd.end() {
            return Err(Mp4Error::Bad("tfhd обрезан".into()));
        }
        let flags = u32::from_be_bytes(data[tbody..tbody + 4].try_into().unwrap());
        let mut i = tbody + 8; // flags + track_id
        let mut base_offset: Option<u64> = None;
        let mut default_duration: u32 = 0;
        let mut default_size: u32 = 0;
        if flags & 0x01 != 0 {
            if i + 8 > tfhd.end() {
                return Err(Mp4Error::Bad("tfhd base_data_offset".into()));
            }
            base_offset = Some(u64::from_be_bytes(data[i..i + 8].try_into().unwrap()));
            i += 8;
        }
        if flags & 0x02 != 0 {
            i += 4; // sample_description_index
        }
        if flags & 0x08 != 0 {
            if i + 4 > tfhd.end() {
                return Err(Mp4Error::Bad("tfhd default_sample_duration".into()));
            }
            default_duration = u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
            i += 4;
        }
        if flags & 0x10 != 0 {
            if i + 4 > tfhd.end() {
                return Err(Mp4Error::Bad("tfhd default_sample_size".into()));
            }
            default_size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
            i += 4;
        }

        let base = base_offset.unwrap_or(moof_start as u64) as usize;

        for trun in kids.iter().filter(|b| b.kind() == "trun") {
            let tb = trun.body();
            if tb + 8 > trun.end() {
                return Err(Mp4Error::Bad("trun обрезан".into()));
            }
            let tflags = u32::from_be_bytes(data[tb..tb + 4].try_into().unwrap());
            let count = u32::from_be_bytes(data[tb + 4..tb + 8].try_into().unwrap()) as usize;
            let mut i = tb + 8;
            let mut data_start: Option<usize> = None;
            if tflags & 0x01 != 0 {
                if i + 4 > trun.end() {
                    return Err(Mp4Error::Bad("trun data_offset".into()));
                }
                let off = i32::from_be_bytes(data[i..i + 4].try_into().unwrap());
                data_start = Some((base as i64 + off as i64).max(0) as usize);
                i += 4;
            }
            if tflags & 0x04 != 0 {
                i += 4; // first_sample_flags
            }
            let mut cursor = data_start;
            for _ in 0..count {
                let dur = if tflags & 0x100 != 0 {
                    if i + 4 > trun.end() {
                        return Err(Mp4Error::Bad("trun sample_duration".into()));
                    }
                    let v = u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
                    i += 4;
                    v
                } else if default_duration > 0 {
                    default_duration
                } else {
                    1024
                };
                let size = if tflags & 0x200 != 0 {
                    if i + 4 > trun.end() {
                        return Err(Mp4Error::Bad("trun sample_size".into()));
                    }
                    let v = u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
                    i += 4;
                    v as usize
                } else {
                    default_size as usize
                };
                if tflags & 0x400 != 0 {
                    i += 4;
                }
                if tflags & 0x800 != 0 {
                    i += 4;
                }
                if size == 0 {
                    return Err(Mp4Error::Bad("сэмпл нулевого размера".into()));
                }
                let offset = cursor.ok_or_else(|| {
                    Mp4Error::Bad("trun без data_offset и без предыдущей позиции".into())
                })?;
                if offset + size > data.len() {
                    return Err(Mp4Error::Bad(format!(
                        "сэмпл {}..{} за границей сегмента ({})",
                        offset,
                        offset + size,
                        data.len()
                    )));
                }
                samples.push(Sample {
                    offset,
                    size,
                    duration: dur,
                });
                cursor = Some(offset + size);
            }
        }
    }

    if samples.is_empty() {
        return Err(Mp4Error::Bad("в сегменте нет сэмплов".into()));
    }
    Ok(SegmentBox { samples })
}
