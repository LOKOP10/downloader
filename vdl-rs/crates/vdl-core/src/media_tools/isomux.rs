//! 仅重建 ISO BMFF 索引。保留编码描述和样本字节，按解码时间分块交错写入。
use std::fs::{self, File};
use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_META: u64 = 64 << 20;
const MAX_SAMPLES: u32 = 4_000_000;
const MAX_CHUNKS: usize = 1_000_000;
const INVALID: &str = "MP4 结构损坏、样本索引不一致或超出文件范围";
const LIMIT: &str = "MP4 索引、样本数或时长超出安全上限";

fn bad() -> Error {
    Error::new(ErrorKind::InvalidData, INVALID)
}
fn limit() -> Error {
    Error::new(ErrorKind::InvalidData, LIMIT)
}
fn unsupported() -> Error {
    Error::new(
        ErrorKind::Unsupported,
        "原生合流不支持此 MP4 结构或音视频轨道",
    )
}
fn check(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(Error::new(ErrorKind::Interrupted, "已取消"));
    }
    Ok(())
}

fn field<const N: usize>(b: &[u8], p: usize) -> Result<[u8; N]> {
    b.get(p..)
        .and_then(|r| r.first_chunk::<N>())
        .copied()
        .ok_or_else(bad)
}
fn word(b: &[u8], p: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(field(b, p)?))
}
fn long(b: &[u8], p: usize, wide: bool) -> Result<u64> {
    if wide {
        Ok(u64::from_be_bytes(field(b, p)?))
    } else {
        Ok(word(b, p)? as u64)
    }
}

/// 顶层 box，返回不含头部的文件区间，支持 largesize 和延伸至 EOF 的 size=0。
pub(super) fn header(f: &mut File, pos: u64, end: u64) -> Result<([u8; 4], Range<u64>)> {
    let left = end.checked_sub(pos).ok_or_else(bad)?;
    if left < 8 {
        return Err(bad());
    }
    f.seek(SeekFrom::Start(pos))?;
    let mut h = [0; 8];
    f.read_exact(&mut h)?;
    let tag = field(&h, 4)?;
    let (n, offset) = match word(&h, 0)? {
        0 => (left, 8),
        1 if left >= 16 => {
            f.read_exact(&mut h)?;
            (u64::from_be_bytes(h), 16)
        }
        n => (n as u64, 8),
    };
    if n < offset || n > left {
        return Err(bad());
    }
    Ok((tag, pos + offset..pos + n))
}

#[derive(Clone, Copy)]
pub(super) struct Atom<'a> {
    pub(super) tag: &'a [u8; 4],
    pub(super) data: &'a [u8],
}

pub(super) fn atoms(mut data: &[u8]) -> Result<Vec<Atom<'_>>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        if out.len() >= 4096 {
            return Err(limit());
        }
        let (n, offset) = match word(data, 0)? {
            0 => (data.len(), 8),
            1 => (
                usize::try_from(long(data, 8, true)?).map_err(|_| limit())?,
                16,
            ),
            n => (n as usize, 8),
        };
        let body = data.get(offset..n).ok_or_else(bad)?;
        out.push(Atom {
            tag: data[4..].first_chunk().ok_or_else(bad)?,
            data: body,
        });
        data = &data[n..];
    }
    Ok(out)
}

fn optional<'a>(list: &[Atom<'a>], tag: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    let mut iter = list.iter().filter(|a| a.tag == tag);
    let first = iter.next();
    if iter.next().is_some() {
        return Err(bad());
    }
    Ok(first.map(|a| a.data))
}
fn one<'a>(list: &[Atom<'a>], tag: &[u8; 4]) -> Result<&'a [u8]> {
    optional(list, tag)?.ok_or_else(bad)
}

fn load(f: &mut File, span: &Range<u64>, cancel: Option<&AtomicBool>) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(span.start))?;
    let mut data = vec![0; (span.end - span.start) as usize];
    for part in data.chunks_mut(1 << 20) {
        check(cancel)?;
        f.read_exact(part)?;
    }
    Ok(data)
}

struct Source {
    file: File,
    movie: Vec<u8>,
    media: Vec<Range<u64>>,
    fragments: Vec<(u64, Range<u64>)>,
}

fn source(path: &Path, cancel: Option<&AtomicBool>) -> Result<Source> {
    let mut opts = File::options();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut opts, 1);
    let mut file = opts.read(true).open(path)?;
    let end = file.metadata()?.len();
    let mut first = [0; 8];
    file.read_exact(&mut first)?;
    if !matches!(
        &first[4..],
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip" | b"styp" | b"sidx" | b"moof"
    ) {
        return Err(unsupported());
    }
    let (mut pos, mut count, mut meta) = (0, 0, 0);
    let mut movie = None;
    let mut media = Vec::new();
    let mut fragments = Vec::new();
    while pos < end {
        check(cancel)?;
        count += 1;
        let (tag, span) = header(&mut file, pos, end)?;
        let next = span.end;
        if matches!(&tag, b"moov" | b"moof") {
            meta += span.end - span.start;
        }
        if count > 500_000 || meta > MAX_META {
            return Err(limit());
        }
        match &tag {
            b"moov" if movie.is_none() => movie = Some(load(&mut file, &span, cancel)?),
            b"moov" => return Err(bad()),
            b"mdat" => media.push(span),
            b"moof" => fragments.push((pos, span)),
            b"ftyp" if span.end - span.start < 8 => return Err(bad()),
            _ => {}
        }
        pos = next;
    }
    if media.is_empty() {
        return Err(bad());
    }
    Ok(Source {
        file,
        movie: movie.ok_or_else(bad)?,
        media,
        fragments,
    })
}

fn append(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend(((data.len() + 8) as u32).to_be_bytes());
    out.extend(tag);
    out.extend(data);
}

fn table(data: &[u8], width: usize) -> Result<&[u8]> {
    let count = word(data, 4)? as u64;
    if data.len() as u64 != 8 + count * width as u64 {
        return Err(bad());
    }
    Ok(&data[8..])
}

fn write_table(out: &mut Vec<u8>, tag: &[u8; 4], width: usize, rows: &[u8]) {
    out.extend(((rows.len() + 16) as u32).to_be_bytes());
    out.extend(tag);
    out.extend(0u32.to_be_bytes());
    out.extend(((rows.len() / width) as u32).to_be_bytes());
    out.extend(rows);
}

struct Chunk {
    start: u64,
    end: u64,
    dts: u64,
    count: u32,
}

// 只记录连续区间，单个源 chunk 可能横跨整部电影，约每半秒切一块便于交错。
struct Index<'a> {
    scale: u32,
    media: &'a [Range<u64>],
    cancel: Option<&'a AtomicBool>,
    chunks: Vec<Chunk>,
    count: u32,
    duration: u64,
    end_pts: i128,
}

impl Index<'_> {
    fn sample(&mut self, offset: u64, size: u32, delta: u32, cts: i64) -> Result<u64> {
        if self.count.is_multiple_of(4096) {
            check(self.cancel)?;
        }
        if self.count >= MAX_SAMPLES {
            return Err(limit());
        }
        if size == 0 || delta == 0 {
            return Err(bad());
        }
        let end = offset.checked_add(size as u64).ok_or_else(bad)?;
        while self.media.first().is_some_and(|m| m.end <= offset) {
            self.media = &self.media[1..];
        }
        if !self
            .media
            .first()
            .is_some_and(|m| offset >= m.start && end <= m.end)
        {
            return Err(bad());
        }
        let dts = self.duration;
        self.duration += delta as u64;
        self.end_pts = self.end_pts.max(self.duration as i128 + cts as i128);
        self.count += 1;
        if let Some(last) = self.chunks.last_mut() {
            if offset < last.end {
                return Err(bad());
            }
            if offset == last.end && (dts - last.dts) * 2 < self.scale as u64 {
                last.count += 1;
                last.end = end;
                return Ok(end);
            }
        }
        if self.chunks.len() >= MAX_CHUNKS {
            return Err(limit());
        }
        self.chunks.push(Chunk {
            start: offset,
            end,
            dts,
            count: 1,
        });
        Ok(end)
    }
}

fn runs(data: &[u8], count: u32) -> Result<impl Iterator<Item = u32> + '_> {
    let pairs = table(data, 8)?.chunks_exact(8);
    if pairs.len() > count as usize {
        return Err(bad());
    }
    let mut total = 0u64;
    for row in pairs.clone() {
        let n = word(row, 0)?;
        if n == 0 {
            return Err(bad());
        }
        total += n as u64;
    }
    if total != count as u64 {
        return Err(bad());
    }
    Ok(pairs.flat_map(|r| {
        std::iter::repeat_n(
            u32::from_be_bytes(r[4..].try_into().unwrap()),
            u32::from_be_bytes(r[..4].try_into().unwrap()) as usize,
        )
    }))
}

fn flat(st: &[Atom<'_>], idx: &mut Index, out: &mut Vec<u8>) -> Result<()> {
    let sizes = one(st, b"stsz")?;
    let fixed = word(sizes, 4)?;
    let count = word(sizes, 8)?;
    if count > MAX_SAMPLES {
        return Err(limit());
    }
    if count == 0 || sizes.len() != 12 + if fixed == 0 { count as usize * 4 } else { 0 } {
        return Err(bad());
    }
    let mut times = runs(one(st, b"stts")?, count)?;
    let ctts = optional(st, b"ctts")?;
    let mut cts = ctts.map(|data| runs(data, count)).transpose()?;
    if ctts.is_some_and(|b| b[0] > 1) {
        return Err(bad());
    }
    if let Some(sync) = optional(st, b"stss")? {
        if word(sync, 4)? > count {
            return Err(bad());
        }
        let mut prev = 0;
        for row in table(sync, 4)?.chunks_exact(4) {
            let n = word(row, 0)?;
            if n <= prev || n > count {
                return Err(bad());
            }
            prev = n;
        }
    }
    let (co, width) = match (optional(st, b"stco")?, optional(st, b"co64")?) {
        (Some(b), None) => (b, 4),
        (None, Some(b)) => (b, 8),
        _ => return Err(bad()),
    };
    let offsets = table(co, width)?.chunks_exact(width);
    let mut sc = table(one(st, b"stsc")?, 12)?.chunks_exact(12).peekable();
    let mut per_chunk = 0;
    for (k, row) in offsets.enumerate() {
        let chunk = k as u32 + 1;
        if let Some(&r) = sc.peek() {
            if word(r, 0)? == chunk {
                per_chunk = word(r, 4)?;
                if word(r, 8)? != 1 {
                    return Err(bad());
                }
                sc.next();
            }
        }
        if per_chunk == 0 || per_chunk > count - idx.count {
            return Err(bad());
        }
        let mut pos = long(row, 0, width == 8)?;
        for _ in 0..per_chunk {
            let size = if fixed != 0 {
                fixed
            } else {
                word(sizes, 12 + idx.count as usize * 4)?
            };
            let raw = cts.as_mut().and_then(|it| it.next()).unwrap_or(0);
            let offset = if ctts.is_some_and(|b| b[0] == 1) {
                raw as i32 as i64
            } else {
                raw as i64
            };
            pos = idx.sample(pos, size, times.next().ok_or_else(bad)?, offset)?;
        }
    }
    if sc.next().is_some() || idx.count != count {
        return Err(bad());
    }
    for a in st {
        if !matches!(a.tag, b"stco" | b"co64" | b"stsc" | b"stsd") {
            append(out, a.tag, a.data);
        }
    }
    Ok(())
}

// 同一连续值只留一行，避免固定帧率和固定采样率的索引按帧膨胀。
#[derive(Default)]
struct Runs(Vec<u8>);
impl Runs {
    fn push(&mut self, value: u32) {
        self.add(1, value);
    }

    fn add(&mut self, count: u32, value: u32) {
        if let Some(last) = self.0.last_chunk_mut::<8>() {
            if last[4..] == value.to_be_bytes() {
                let n = u32::from_be_bytes(last[..4].try_into().unwrap());
                last[..4].copy_from_slice(&(n + count).to_be_bytes());
                return;
            }
        }
        self.0.extend(count.to_be_bytes());
        self.0.extend(value.to_be_bytes());
    }
}

fn take(buf: &mut &[u8], present: bool, default: u32) -> Result<u32> {
    if !present {
        return Ok(default);
    }
    let n = word(buf, 0)?;
    *buf = &buf[4..];
    Ok(n)
}

// 某些 DASH 音频在初始化段声明预卷距离，随后每片给出对应的样本组。
// 合并为普通 MP4 时必须同时保留描述和逐段映射，不能直接丢掉或复制第一片。
#[derive(Default)]
struct Preroll {
    rows: Runs,
    present: bool,
}

impl Preroll {
    fn fragment(&mut self, group: Option<&[u8]>, samples: u32, descriptions: u32) -> Result<()> {
        let Some(group) = group else {
            self.rows.add(samples, 0);
            return Ok(());
        };
        if word(group, 0)? != 0 || field::<4>(group, 4)? != *b"roll" || descriptions == 0 {
            return Err(unsupported());
        }
        let mut remaining = samples;
        for row in table(&group[4..], 8)?.chunks_exact(8) {
            let count = word(row, 0)?;
            let index = word(row, 4)?;
            if count == 0 || count > remaining || index > descriptions {
                return Err(bad());
            }
            remaining -= count;
            self.rows.add(count, index);
        }
        if remaining != 0 {
            return Err(bad());
        }
        self.present = true;
        Ok(())
    }

    fn write(self, description: Option<&[u8]>, out: &mut Vec<u8>) -> Result<()> {
        if self.present {
            append(out, b"sgpd", description.ok_or_else(bad)?);
            let mut map = Vec::new();
            map.extend(0u32.to_be_bytes());
            map.extend(b"roll");
            map.extend(((self.rows.0.len() / 8) as u32).to_be_bytes());
            map.extend(self.rows.0);
            append(out, b"sbgp", &map);
        }
        Ok(())
    }
}

fn roll_count(description: Option<&[u8]>) -> Result<u32> {
    let Some(data) = description else {
        return Ok(0);
    };
    if field::<4>(data, 4)? != *b"roll" {
        return Ok(0);
    }
    // 只支持 2 字节有符号 roll_distance 和轨道级描述引用。
    let start = match word(data, 0)? {
        0 => 8,
        0x01000000 if word(data, 8)? == 2 => 12,
        _ => return Err(unsupported()),
    };
    let count = word(data, start)?;
    if count == 0 || count > u16::MAX as u32 || data.len() != start + 4 + count as usize * 2 {
        return Err(bad());
    }
    Ok(count)
}

// DASH 的缺省值由 trex → tfhd → trun 逐级覆盖。只折叠连续的解码时间轴。
fn fragmented(
    file: &mut File,
    moofs: &[(u64, Range<u64>)],
    trex: &[u8],
    roll: Option<&[u8]>,
    idx: &mut Index,
    out: &mut Vec<u8>,
) -> Result<()> {
    let (mut times, mut cts) = (Runs::default(), Runs::default());
    let (mut sizes, mut keys) = (vec![0u8; 12], Vec::new());
    let (mut min_cts, mut has_cts) = (0i32, false);
    let mut preroll = Preroll::default();
    let roll_entries = roll_count(roll)?;
    for (start, range) in moofs {
        let bytes = load(file, range, idx.cancel)?;
        let moof = atoms(&bytes)?;
        word(one(&moof, b"mfhd")?, 4)?;
        for (k, traf) in moof.iter().filter(|a| a.tag == b"traf").enumerate() {
            let boxes = atoms(traf.data)?;
            let h = one(&boxes, b"tfhd")?;
            if word(h, 4)? != word(trex, 4)? {
                continue;
            }
            if boxes
                .iter()
                .any(|a| !matches!(a.tag, b"tfhd" | b"tfdt" | b"trun" | b"free" | b"sbgp"))
            {
                return Err(unsupported());
            }
            if let Some(b) = optional(&boxes, b"tfdt")? {
                if !matches!((b.first(), b.len()), (Some(0), 8) | (Some(1), 12)) {
                    return Err(bad());
                }
                if long(b, 4, b[0] == 1)? != idx.duration {
                    return Err(unsupported());
                }
            }
            let flags = word(h, 0)?;
            if flags & !0x02003b != 0 {
                return Err(unsupported());
            }
            let mut fields = &h[8..];
            let base = if flags & 1 != 0 {
                let offset = long(fields, 0, true)?;
                fields = &fields[8..];
                offset
            } else if k == 0 || flags & 0x20000 != 0 {
                *start
            } else {
                return Err(unsupported());
            };
            if take(&mut fields, flags & 2 != 0, word(trex, 8)?)? != 1 {
                return Err(unsupported());
            }
            let duration = take(&mut fields, flags & 8 != 0, word(trex, 12)?)?;
            let size = take(&mut fields, flags & 16 != 0, word(trex, 16)?)?;
            let default = take(&mut fields, flags & 32 != 0, word(trex, 20)?)?;
            // Media Foundation 在仅指定绝对基址时会在 tfhd 末尾多写一个零字。
            // 保留其余长度和内容校验，样本仍须全部落在 mdat 内。
            if !(fields.is_empty() || (flags == 1 && fields == [0; 4])) {
                return Err(bad());
            }
            let mut pos = base;
            let before = idx.count;
            for t in boxes.iter().filter(|a| a.tag == b"trun") {
                let f = word(t.data, 0)?;
                let n = word(t.data, 4)?;
                if n > MAX_SAMPLES - idx.count {
                    return Err(limit());
                }
                if f & !0x01000f05 != 0 || f & 0x404 == 0x404 {
                    return Err(bad());
                }
                let mut fields = &t.data[8..];
                if f & 1 != 0 {
                    let rel = take(&mut fields, true, 0)? as i32;
                    pos = base.checked_add_signed(rel as i64).ok_or_else(bad)?;
                }
                let first = take(&mut fields, f & 4 != 0, default)?;
                for i in 0..n {
                    let delta = take(&mut fields, f & 0x100 != 0, duration)?;
                    let len = take(&mut fields, f & 0x200 != 0, size)?;
                    let flag = take(
                        &mut fields,
                        f & 0x400 != 0,
                        if i == 0 { first } else { default },
                    )?;
                    let raw = take(&mut fields, f & 0x800 != 0, 0)?;
                    if t.data[0] == 0 && raw > i32::MAX as u32 {
                        return Err(unsupported());
                    }
                    pos = idx.sample(pos, len, delta, raw as i32 as i64)?;
                    times.push(delta);
                    sizes.extend(len.to_be_bytes());
                    cts.push(raw);
                    has_cts |= raw != 0;
                    min_cts = min_cts.min(raw as i32);
                    if flag & 0x10000 == 0 && flag >> 24 & 3 != 1 {
                        keys.extend(idx.count.to_be_bytes());
                    }
                }
                if !fields.is_empty() {
                    return Err(bad());
                }
            }
            if idx.count == before {
                return Err(bad());
            }
            preroll.fragment(optional(&boxes, b"sbgp")?, idx.count - before, roll_entries)?;
        }
    }
    if idx.count == 0 || keys.is_empty() {
        return Err(bad());
    }
    preroll.write(roll, out)?;
    write_table(out, b"stts", 8, &times.0);
    if keys.len() / 4 != idx.count as usize {
        write_table(out, b"stss", 4, &keys);
    }
    if has_cts {
        // 分片的有符号合成偏移以 tfdt 为解码原点。普通 ctts v1 会把首个 DTS
        // 前移，转为等价的非负偏移以保持分片播放器报告的 PTS 和 DTS。
        if min_cts < 0 {
            idx.end_pts -= min_cts as i128;
            for row in cts.0.chunks_exact_mut(8) {
                let shifted = (word(row, 4)? as i32)
                    .checked_sub(min_cts)
                    .ok_or_else(unsupported)?;
                row[4..].copy_from_slice(&shifted.to_be_bytes());
            }
        }
        write_table(out, b"ctts", 8, &cts.0);
    }
    sizes[8..12].copy_from_slice(&idx.count.to_be_bytes());
    append(out, b"stsz", &sizes);
    Ok(())
}

// mvhd、tkhd、mdhd 的创建/修改时间和 duration 在版本 1 升为 64 位。
fn clock(src: &[u8], fixed: usize) -> Result<(u32, u64)> {
    let wide = match src.first() {
        Some(0) => false,
        Some(1) => true,
        _ => return Err(bad()),
    };
    if src.len() != fixed + if wide { 12 } else { 0 } {
        return Err(bad());
    }
    let p = if wide { 20 } else { 12 };
    let value = word(src, p)?;
    if value == 0 {
        return Err(bad());
    }
    Ok((value, long(src, p + if fixed == 84 { 8 } else { 4 }, wide)?))
}

fn set_clock(src: &[u8], track: bool, value: u32, duration: u64) -> Vec<u8> {
    let mut b = src.to_vec();
    let mut p = if b[0] == 1 { 20 } else { 12 };
    let gap = if track { 8 } else { 4 };
    if b[0] == 0 && duration >= u32::MAX as u64 {
        for i in [p + gap, 8, 4] {
            b.splice(i..i, [0; 4]);
        }
        b[0] = 1;
        p = 20;
    }
    b[p..p + 4].copy_from_slice(&value.to_be_bytes());
    p += gap;
    if b[0] == 1 {
        b[p..p + 8].copy_from_slice(&duration.to_be_bytes());
    } else {
        b[p..p + 4].copy_from_slice(&(duration as u32).to_be_bytes());
    }
    b
}

fn rescale(ticks: u64, from: u32, to: u32) -> Result<u64> {
    u64::try_from((ticks as u128 * to as u128 + from as u128 / 2) / from as u128)
        .map_err(|_| limit())
}

// elst 中 segment_duration 属于电影时间基，media_time 属于轨道时间基，后者不换算。
fn edits(data: &[u8], old: u32, new: u32, idx: &Index) -> Result<(u64, Vec<u8>)> {
    let e = one(&atoms(data)?, b"elst")?;
    let wide = match e.first() {
        Some(0) => false,
        Some(1) => true,
        _ => return Err(bad()),
    };
    let width = if wide { 20 } else { 12 };
    let rows = table(e, width)?;
    if rows.len() / width > 4096 {
        return Err(limit());
    }
    let mut b = e[..8].to_vec();
    b[0] = 1;
    let mut total = 0u64;
    for row in rows.chunks_exact(width) {
        let len = long(row, 0, wide)?;
        let start = if wide {
            long(row, 8, true)? as i64
        } else {
            word(row, 4)? as i32 as i64
        };
        if start < -1 {
            return Err(bad());
        }
        // delay_moov 常写一个全零占位项，普通 MP4 中保留它会把首个 PTS 强制移到 0。
        if rows.len() == width && len == 0 && start == 0 && word(row, width - 4)? == 0x10000 {
            return Ok((rescale(idx.end_pts as u64, idx.scale, new)?, Vec::new()));
        }
        let n = if len == 0 && start >= 0 {
            let rest = u64::try_from(idx.end_pts - start as i128).map_err(|_| bad())?;
            rescale(rest, idx.scale, new)?
        } else {
            rescale(len, old, new)?
        };
        total = total.checked_add(n).ok_or_else(limit)?;
        b.extend(n.to_be_bytes());
        b.extend(start.to_be_bytes());
        b.extend(&row[width - 4..]);
    }
    let mut out = Vec::new();
    append(&mut out, b"elst", &b);
    Ok((total, out))
}

fn validate_description(minf: &[Atom<'_>], st: &[Atom<'_>], video: bool) -> Result<()> {
    let dref = one(&atoms(one(minf, b"dinf")?)?, b"dref")?;
    let stsd = one(st, b"stsd")?;
    for b in [dref, stsd] {
        match word(b, 4)? {
            0 => return Err(bad()),
            1 => {}
            _ => return Err(unsupported()),
        }
    }
    let refs = atoms(&dref[8..])?;
    if refs.len() != 1 || refs[0].tag != b"url " || word(refs[0].data, 0)? != 1 {
        return Err(bad());
    }
    let entries = atoms(&stsd[8..])?;
    if entries.len() != 1 {
        return Err(bad());
    }
    let e = entries[0];
    if matches!(e.tag, b"encv" | b"enca")
        || st
            .iter()
            .any(|a| matches!(a.tag, b"saio" | b"saiz" | b"senc" | b"stz2"))
    {
        return Err(unsupported());
    }
    if e.data.len() < if video { 78 } else { 28 } || e.data[6..8] != [0, 1] {
        return Err(bad());
    }
    if video && (e.data[24..26] == [0, 0] || e.data[26..28] == [0, 0]) {
        return Err(bad());
    }
    if !video && e.data[8..10] != [0, 0] {
        return Err(unsupported());
    }
    let nested = atoms(&e.data[if video { 78 } else { 28 }..])?;
    let config = match e.tag {
        b"avc1" | b"avc3" => Some((b"avcC", 7)),
        b"hev1" | b"hvc1" => Some((b"hvcC", 23)),
        b"av01" => Some((b"av1C", 4)),
        b"mp4a" | b"mp4v" => Some((b"esds", 5)),
        _ => None,
    };
    if let Some((tag, min)) = config {
        let bytes = one(&nested, tag)?;
        // 某些直播分片只在首个 AV1 样本里携带序列头，无法直接沿用空的配置盒。
        if tag == b"av1C" && bytes.is_empty() {
            return Err(unsupported());
        }
        if bytes.len() < min {
            return Err(bad());
        }
    }
    Ok(())
}

struct Track {
    bytes: Vec<u8>, // co64 表在尾部，按最终交错写入位置回填。
    chunks: Vec<Chunk>,
    scale: u32,
    duration: u64,
}

fn start(out: &mut Vec<u8>, tag: &[u8; 4]) -> usize {
    let p = out.len();
    append(out, tag, &[]);
    p
}

struct Selection {
    slot: usize,
    video: bool,
    old: u32,
    scale: u32,
}

fn select(src: &Source, video: bool) -> Result<(&[u8], Selection)> {
    let movie = atoms(&src.movie)?;
    let mvhd = one(&movie, b"mvhd")?;
    let (old, _) = clock(mvhd, 100)?;
    for (slot, t) in movie.iter().enumerate().filter(|(_, a)| a.tag == b"trak") {
        let trak = atoms(t.data)?;
        let mdia = atoms(one(&trak, b"mdia")?)?;
        let handler = one(&mdia, b"hdlr")?;
        if field::<4>(handler, 8)? != *if video { b"vide" } else { b"soun" } {
            continue;
        }
        let (scale, _) = clock(one(&mdia, b"mdhd")?, 24)?;
        return Ok((
            mvhd,
            Selection {
                slot,
                video,
                old,
                scale,
            },
        ));
    }
    Err(Error::new(
        ErrorKind::InvalidData,
        if video {
            "MP4 缺少视频轨"
        } else {
            "MP4 缺少音轨"
        },
    ))
}

fn track(
    src: &mut Source,
    selected: Selection,
    new: u32,
    cancel: Option<&AtomicBool>,
) -> Result<Track> {
    let Selection {
        slot,
        video,
        old,
        scale,
    } = selected;
    let movie = atoms(&src.movie)?;
    let trak = atoms(movie[slot].data)?;
    let mdia = atoms(one(&trak, b"mdia")?)?;
    let handler = one(&mdia, b"hdlr")?;
    if optional(&trak, b"tref")?.is_some() {
        return Err(unsupported());
    }
    let tkhd = one(&trak, b"tkhd")?;
    let mdhd = one(&mdia, b"mdhd")?;
    let (id, tk_duration) = clock(tkhd, 84)?;
    let minf = atoms(one(&mdia, b"minf")?)?;
    let st = atoms(one(&minf, b"stbl")?)?;
    validate_description(&minf, &st, video)?;
    let mut idx = Index {
        scale,
        media: &src.media,
        cancel,
        chunks: Vec::new(),
        count: 0,
        duration: 0,
        end_pts: 0,
    };
    let mut tables = Vec::new();
    append(&mut tables, b"stsd", one(&st, b"stsd")?);
    if src.fragments.is_empty() {
        flat(&st, &mut idx, &mut tables)?;
    } else {
        let sz = one(&st, b"stsz")?;
        if word(sz, 8)? != 0 {
            return Err(unsupported());
        }
        if sz.len() != 12 || one(&st, b"stts")? != [0; 8] || one(&st, b"stsc")? != [0; 8] {
            return Err(bad());
        }
        match (optional(&st, b"stco")?, optional(&st, b"co64")?) {
            (Some(b), None) | (None, Some(b)) if b == [0; 8] => {}
            _ => return Err(bad()),
        }
        let mvex = atoms(one(&movie, b"mvex")?)?;
        let mut matches = mvex
            .iter()
            .filter(|a| a.tag == b"trex" && word(a.data, 4).ok() == Some(id));
        let trex = matches.next().ok_or_else(bad)?;
        if trex.data.len() != 24 || matches.next().is_some() {
            return Err(bad());
        }
        let roll = if video { None } else { optional(&st, b"sgpd")? };
        fragmented(
            &mut src.file,
            &src.fragments,
            trex.data,
            roll,
            &mut idx,
            &mut tables,
        )?;
    }
    let (duration, edts) = if let Some(edts) = optional(&trak, b"edts")? {
        edits(edts, old, new, &idx)?
    } else if src.fragments.is_empty() && tk_duration > 0 {
        (rescale(tk_duration, old, new)?, Vec::new())
    } else {
        (
            rescale(idx.duration.max(idx.end_pts as u64), scale, new)?,
            Vec::new(),
        )
    };
    if duration == 0 {
        return Err(bad());
    }
    if duration > i64::MAX as u64 {
        return Err(limit());
    }
    let mut out = Vec::new();
    let outer = start(&mut out, b"trak");
    append(
        &mut out,
        b"tkhd",
        &set_clock(tkhd, true, if video { 1 } else { 2 }, duration),
    );
    if !edts.is_empty() {
        append(&mut out, b"edts", &edts);
    }
    let m = start(&mut out, b"mdia");
    append(
        &mut out,
        b"mdhd",
        &set_clock(mdhd, false, scale, idx.duration),
    );
    append(&mut out, b"hdlr", handler);
    let i = start(&mut out, b"minf");
    let tag = if video { b"vmhd" } else { b"smhd" };
    append(&mut out, tag, one(&minf, tag)?);
    append(&mut out, b"dinf", one(&minf, b"dinf")?);
    let s = start(&mut out, b"stbl");
    out.extend(tables);
    let mut map = Vec::new();
    let mut last = 0;
    for (k, c) in idx.chunks.iter().enumerate() {
        if c.count != last {
            map.extend((k as u32 + 1).to_be_bytes());
            map.extend(c.count.to_be_bytes());
            map.extend(1u32.to_be_bytes());
            last = c.count;
        }
    }
    write_table(&mut out, b"stsc", 12, &map);
    write_table(&mut out, b"co64", 8, &vec![0; idx.chunks.len() * 8]);
    for p in [s, i, m, outer] {
        let n = (out.len() - p) as u32;
        out[p..p + 4].copy_from_slice(&n.to_be_bytes());
    }
    Ok(Track {
        bytes: out,
        chunks: idx.chunks,
        scale,
        duration,
    })
}

fn common_scale(x: u32, y: u32) -> Result<u32> {
    let (mut a, mut b) = (x, y);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    (x / a)
        .checked_mul(y)
        .filter(|n| *n <= i32::MAX as u32)
        .ok_or_else(unsupported)
}

fn write_mp4(
    out: &mut File,
    files: [&mut File; 2],
    mut tracks: [Track; 2],
    mvhd: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    let mut head = Vec::new();
    append(&mut head, b"ftyp", b"isom\0\0\x02\0isomiso2iso6mp41");
    let size = 8 + 8 + mvhd.len() + tracks[0].bytes.len() + tracks[1].bytes.len();
    if size as u64 > MAX_META {
        return Err(limit());
    }
    head.extend((size as u32).to_be_bytes());
    head.extend(b"moov");
    append(&mut head, b"mvhd", mvhd);
    let mdat = (head.len() + tracks[0].bytes.len() + tracks[1].bytes.len()) as u64;
    let mut pos = mdat + 16;
    out.seek(SeekFrom::Start(pos))?;
    let mut buf = vec![0; 1 << 20];
    let mut next = [0usize; 2];
    loop {
        let j = match (tracks[0].chunks.get(next[0]), tracks[1].chunks.get(next[1])) {
            (None, None) => break,
            (None, _) => 1,
            (_, None) => 0,
            (Some(v), Some(a)) => usize::from(
                v.dts as u128 * tracks[1].scale as u128 > a.dts as u128 * tracks[0].scale as u128,
            ),
        };
        let t = &mut tracks[j];
        let c = &t.chunks[next[j]];
        let p = t.bytes.len() - 8 * (t.chunks.len() - next[j]);
        t.bytes[p..p + 8].copy_from_slice(&pos.to_be_bytes());
        next[j] += 1;
        files[j].seek(SeekFrom::Start(c.start))?;
        let mut left = c.end - c.start;
        pos = pos.checked_add(left).ok_or_else(limit)?;
        while left != 0 {
            check(cancel)?;
            let n = left.min(buf.len() as u64) as usize;
            files[j].read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
    }
    out.rewind()?;
    out.write_all(&head)?;
    for t in tracks {
        for part in t.bytes.chunks(buf.len()) {
            check(cancel)?;
            out.write_all(part)?;
        }
    }
    out.write_all(b"\0\0\0\x01mdat")?;
    out.write_all(&(pos - mdat).to_be_bytes())?;
    if out.metadata()?.len() != pos {
        return Err(bad());
    }
    out.sync_all()
}

fn assemble(video: &Path, audio: &Path, output: &Path, cancel: Option<&AtomicBool>) -> Result<()> {
    check(cancel)?;
    if let Ok(dst) = output.canonicalize() {
        if dst == video.canonicalize()? || dst == audio.canonicalize()? {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "输出路径不能与输入相同",
            ));
        }
    }
    let mut v = source(video, cancel)?;
    let mut a = source(audio, cancel)?;
    let (mvhd, vs) = select(&v, true)?;
    let mvhd = mvhd.to_vec();
    let (_, audio_track) = select(&a, false)?;
    let mut scale = common_scale(vs.old, audio_track.old)?;
    // 非分片沿用原电影刻度。分片时长来自样本，优先选也能精确表达它的时间基。
    for (src, t) in [(&v, &vs), (&a, &audio_track)] {
        if !src.fragments.is_empty() {
            scale = common_scale(scale, t.scale).unwrap_or(scale);
        }
    }
    let vt = track(&mut v, vs, scale, cancel)?;
    let at = track(&mut a, audio_track, scale, cancel)?;
    let mut h = set_clock(&mvhd, false, scale, vt.duration.max(at.duration));
    h.last_chunk_mut::<4>()
        .unwrap()
        .copy_from_slice(&3u32.to_be_bytes());
    check(cancel)?;
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let tmp = output.with_file_name(format!(
        ".vdl-mux-{}-{}.tmp",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let mut out = File::create_new(&tmp)?;
    let result = write_mp4(&mut out, [&mut v.file, &mut a.file], [vt, at], &h, cancel);
    drop(out);
    let result = result
        .and_then(|_| check(cancel))
        .and_then(|_| fs::rename(&tmp, output));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(super) fn mux(
    video: &Path,
    audio: &Path,
    output: &Path,
    cancel: Option<&AtomicBool>,
) -> std::result::Result<(), String> {
    assemble(video, audio, output, cancel).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|n| n.to_be_bytes()).collect()
    }
    fn atom(tag: &[u8; 4], bytes: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        append(&mut b, tag, bytes);
        b
    }
    fn child<'a>(data: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
        one(&atoms(data).unwrap(), tag).unwrap()
    }

    // 极小的合成索引。视频包含 B 帧重排，音频裁掉一个预卷包，两轨的源 ID 均为 7。
    fn fixture(video: bool, frag: bool) -> Vec<u8> {
        fixture_with_padding(video, frag, None)
    }

    fn fixture_with_padding(video: bool, frag: bool, padding: Option<u32>) -> Vec<u8> {
        fixture_with_metadata(video, frag, padding, None)
    }

    fn fixture_with_metadata(
        video: bool,
        frag: bool,
        padding: Option<u32>,
        roll: Option<u32>,
    ) -> Vec<u8> {
        let (movie, scale, delta, len) = if video {
            (1000, 30000, 1000, 100)
        } else {
            (48000, 48000, 1024, 2048)
        };
        let mut f = atom(b"ftyp", b"isom\0\0\0\0");
        let mut moov = atom(b"mvhd", &set_clock(&[0; 100], false, movie, len));
        let mut trak = atom(b"tkhd", &set_clock(&[0; 84], true, 7, len));
        append(
            &mut trak,
            b"edts",
            &atom(b"elst", &words(&[0, 1, len as u32, delta, 65536])),
        );
        let mut mdia = atom(
            b"mdhd",
            &set_clock(&[0; 24], false, scale, delta as u64 * 3),
        );
        let mut handler = vec![0; 24];
        handler[8..12].copy_from_slice(if video { b"vide" } else { b"soun" });
        append(&mut mdia, b"hdlr", &handler);
        let mut minf = atom(if video { b"vmhd" } else { b"smhd" }, &[0; 12]);
        let mut refs = words(&[0, 1]);
        append(&mut refs, b"url ", &words(&[1]));
        append(&mut minf, b"dinf", &atom(b"dref", &refs));
        let mut entry = vec![0; if video { 78 } else { 28 }];
        entry[7] = 1;
        if video {
            entry[24..28].copy_from_slice(&[0, 64, 0, 32]);
        }
        append(&mut entry, if video { b"avcC" } else { b"esds" }, &[1; 8]);
        let mut desc = words(&[0, 1]);
        append(&mut desc, if video { b"avc1" } else { b"mp4a" }, &entry);
        let mut st = atom(b"stsd", &desc);
        if roll.is_some() {
            let mut data = words(&[0x01000000, u32::from_be_bytes(*b"roll"), 2, 1]);
            data.extend((-1i16).to_be_bytes());
            append(&mut st, b"sgpd", &data);
        }
        if frag {
            append(&mut st, b"stsz", &words(&[0, 0, 0]));
            for tag in [b"stts", b"stsc", b"stco"] {
                append(&mut st, tag, &[0; 8]);
            }
            append(
                &mut moov,
                b"mvex",
                &atom(b"trex", &words(&[0, 7, 1, delta, 2, 0x01010000])),
            );
        } else {
            append(&mut st, b"stsz", &words(&[0, 2, 3]));
            append(&mut st, b"stts", &words(&[0, 1, 3, delta]));
            append(&mut st, b"stsc", &words(&[0, 1, 1, 3, 1]));
            if video {
                append(&mut st, b"ctts", &words(&[0, 3, 1, 1000, 1, 2000, 1, 0]));
                append(&mut st, b"stco", &words(&[0, 1, 24]));
            } else {
                append(&mut st, b"co64", &words(&[0, 1, 0, 24]));
            }
            append(&mut f, b"mdat", if video { b"IIPPBB" } else { b"AABBCC" });
        }
        append(&mut minf, b"stbl", &st);
        append(&mut mdia, b"minf", &minf);
        append(&mut trak, b"mdia", &mdia);
        append(&mut moov, b"trak", &trak);
        append(&mut f, b"moov", &moov);
        if frag {
            let mut moof = atom(b"mfhd", &words(&[0, 1]));
            let mut traf = match padding {
                Some(word) => atom(b"tfhd", &words(&[1, 7, 0, f.len() as u32, word])),
                None => atom(b"tfhd", &words(&[0x20008, 7, delta])),
            };
            append(&mut traf, b"tfdt", &[0; 8]);
            if let Some(n) = roll {
                append(
                    &mut traf,
                    b"sbgp",
                    &words(&[0, u32::from_be_bytes(*b"roll"), 1, n, 1]),
                );
            }
            let rel = (8 + moof.len() + 8 + traf.len() + 8 + 7 * 4 + 8) as u32;
            append(
                &mut traf,
                b"trun",
                &words(&[0x01000805, 3, rel, 0x02000000, 0, delta, (-1000i32) as u32]),
            );
            append(&mut moof, b"traf", &traf);
            append(&mut f, b"moof", &moof);
            append(&mut f, b"mdat", b"IIPPBB");
        }
        f
    }

    fn with_files(run: impl FnOnce(&Path, &Path, &Path)) {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "_tmp_vdl_isomux_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let (v, a, o) = (dir.join("v"), dir.join("a"), dir.join("o"));
        fs::write(&v, fixture(true, false)).unwrap();
        fs::write(&a, fixture(false, false)).unwrap();
        run(&v, &a, &o);
        for p in [v, a, o] {
            fs::remove_file(p).unwrap();
        }
        fs::remove_dir(dir).unwrap(); // 同时核对失败后没有额外临时文件。
    }

    #[test]
    fn fragmented_audio_preserves_roll_group_and_media_samples() {
        with_files(|v, a, o| {
            let audio = fixture_with_metadata(false, true, None, Some(3));
            fs::write(a, audio).unwrap();
            mux(v, a, o, None).unwrap();
            let result = fs::read(o).unwrap();
            let moov = child(&result, b"moov");
            let track = atoms(moov)
                .unwrap()
                .into_iter()
                .filter(|b| b.tag == b"trak")
                .nth(1)
                .unwrap();
            let st = child(child(child(track.data, b"mdia"), b"minf"), b"stbl");
            assert_eq!(child(st, b"sgpd")[16..], (-1i16).to_be_bytes());
            assert_eq!(
                child(st, b"sbgp"),
                words(&[0, u32::from_be_bytes(*b"roll"), 1, 3, 1])
            );
            let offset = long(child(st, b"co64"), 8, true).unwrap() as usize;
            assert_eq!(&result[offset..offset + 6], b"IIPPBB");
            fs::write(a, fixture_with_metadata(false, true, None, Some(4))).unwrap();
            assert!(mux(v, a, o, None).is_err());
            assert_eq!(fs::read(o).unwrap(), result);
        });
    }

    #[test]
    fn audio_roll_fragments_form_one_checked_sample_table() {
        let mut description = words(&[0x01000000, u32::from_be_bytes(*b"roll"), 2, 1]);
        description.extend((-1i16).to_be_bytes());
        let count = roll_count(Some(&description)).unwrap();
        let group = |n, ix| words(&[0, u32::from_be_bytes(*b"roll"), 1, n, ix]);
        let mut preroll = Preroll::default();
        preroll.fragment(Some(&group(234, 1)), 234, count).unwrap();
        preroll.fragment(Some(&group(235, 1)), 235, count).unwrap();
        preroll.fragment(None, 88, count).unwrap();
        let mut out = Vec::new();
        preroll.write(Some(&description), &mut out).unwrap();
        assert_eq!(child(&out, b"sgpd"), description);
        assert_eq!(
            child(&out, b"sbgp"),
            words(&[0, u32::from_be_bytes(*b"roll"), 2, 469, 1, 88, 0])
        );
        for (n, ix) in [(233, 1), (235, 1), (0, 1), (234, 2), (234, 65537)] {
            assert!(Preroll::default()
                .fragment(Some(&group(n, ix)), 234, count)
                .is_err());
        }
        assert!(Preroll::default()
            .fragment(Some(&group(234, 1)), 234, 0)
            .is_err());
        let mut unknown = group(234, 1);
        unknown[4..8].copy_from_slice(b"seig");
        assert!(Preroll::default()
            .fragment(Some(&unknown), 234, count)
            .is_err());
        description.pop();
        assert!(roll_count(Some(&description)).is_err());
    }

    #[test]
    fn faststart_mixed_timescales_b_frames_and_fragments() {
        with_files(|v, a, o| {
            for frag in [false, true] {
                fs::write(v, fixture(true, frag)).unwrap();
                mux(v, a, o, None).unwrap();
                let bytes = fs::read(o).unwrap();
                let top = atoms(&bytes).unwrap();
                assert_eq!(
                    (top[0].tag, top[1].tag, top[2].tag),
                    (b"ftyp", b"moov", b"mdat")
                );
                assert_eq!(top[2].data, b"IIPPBBAABBCC");
                let moov = top[1].data;
                let factor = if frag { 5 } else { 1 };
                assert_eq!(
                    clock(child(moov, b"mvhd"), 100).unwrap(),
                    (48000 * factor, 4800 * factor as u64)
                );
                let movie = atoms(moov).unwrap();
                for (i, n, delta) in [(1, 4800, 1000), (2, 2048, 1024)] {
                    let n = n * factor as u64;
                    let t = movie[i].data;
                    assert_eq!(clock(child(t, b"tkhd"), 84).unwrap(), (i as u32, n));
                    let e = child(child(t, b"edts"), b"elst");
                    assert_eq!(
                        (long(e, 8, true).unwrap(), long(e, 16, true).unwrap()),
                        (n, delta)
                    );
                    let st = child(child(child(t, b"mdia"), b"minf"), b"stbl");
                    let p = long(child(st, b"co64"), 8, true).unwrap() as usize;
                    assert_eq!(&bytes[p..p + 6], if i == 1 { b"IIPPBB" } else { b"AABBCC" });
                    if i == 1 {
                        assert_eq!(child(st, b"ctts"), words(&[0, 3, 1, 1000, 1, 2000, 1, 0]));
                    }
                }
            }
        });
    }

    #[test]
    fn absolute_base_accepts_only_zero_padding() {
        with_files(|v, a, o| {
            fs::write(v, fixture_with_padding(true, true, Some(0))).unwrap();
            mux(v, a, o, None).unwrap();
            let saved = fs::read(o).unwrap();
            fs::write(v, fixture_with_padding(true, true, Some(1))).unwrap();
            assert_eq!(mux(v, a, o, None).unwrap_err(), INVALID);
            assert_eq!(fs::read(o).unwrap(), saved);
        });
    }

    #[test]
    fn cancel_unsupported_corrupt_or_oversized_preserves_destination() {
        with_files(|v, a, o| {
            fs::write(o, b"old").unwrap();
            assert_eq!(
                mux(v, a, o, Some(&AtomicBool::new(true))).unwrap_err(),
                "已取消"
            );
            assert!(mux(v, a, v, None).is_err());
            fs::write(v, b"other container").unwrap();
            assert!(mux(v, a, o, None).unwrap_err().contains("不支持"));
            let mut discontinuity = fixture(true, true);
            let p = discontinuity.windows(4).position(|w| w == b"tfdt").unwrap() + 8;
            discontinuity[p..p + 4].copy_from_slice(&1000u32.to_be_bytes());
            fs::write(v, discontinuity).unwrap();
            assert!(mux(v, a, o, None).unwrap_err().contains("不支持"));
            for (tag, value) in [
                (b"stco", 0),
                (b"stsz", MAX_SAMPLES + 1),
                (b"trun", u32::MAX / 2),
            ] {
                let mut bad = fixture(true, tag == b"trun");
                let pos = bad.windows(4).position(|w| w == tag).unwrap() + 12;
                bad[pos..pos + 4].copy_from_slice(&value.to_be_bytes());
                fs::write(v, bad).unwrap();
                assert!(mux(v, a, o, None).is_err());
            }
            let mut huge = File::create(v).unwrap();
            huge.write_all(b"\0\0\0\0moov").unwrap();
            huge.set_len(MAX_META + 9).unwrap();
            drop(huge);
            assert_eq!(mux(v, a, o, None).unwrap_err(), LIMIT);
            assert_eq!(fs::read(o).unwrap(), b"old");
        });
    }

    #[test]
    fn co64_offsets_beyond_four_gib_and_mdat_bounds() {
        let start = (1u64 << 32) + 32;
        let media = std::iter::once(start..start + 6).collect::<Vec<_>>();
        let mut index = Index {
            scale: 48000,
            media: &media,
            cancel: None,
            chunks: Vec::new(),
            count: 0,
            duration: 0,
            end_pts: 0,
        };
        let mut st = atom(b"stsz", &words(&[0, 2, 3]));
        append(&mut st, b"stts", &words(&[0, 1, 3, 1024]));
        append(&mut st, b"stsc", &words(&[0, 1, 1, 3, 1]));
        append(&mut st, b"co64", &words(&[0, 1, 1, 32]));
        flat(&atoms(&st).unwrap(), &mut index, &mut Vec::new()).unwrap();
        assert_eq!(index.chunks[0].start, start);
        assert!(index.sample(start + 6, 2, 1024, 0).is_err());
        assert!(index.sample(u64::MAX, 2, 1024, 0).is_err());
    }

    #[test]
    fn extended_headers_and_clock_upgrade() {
        let mut b = words(&[1, u32::from_be_bytes(*b"mdat"), 0, 18]);
        assert!(atoms(&b).is_err());
        b.extend([11, 22]);
        assert_eq!(child(&b, b"mdat"), [11, 22]);
        for len in [24, 84, 100] {
            let t = 1u64 << 35;
            let data = set_clock(&vec![0; len], len == 84, 99, t);
            assert_eq!(clock(&data, len).unwrap(), (99, t));
        }
    }
}
