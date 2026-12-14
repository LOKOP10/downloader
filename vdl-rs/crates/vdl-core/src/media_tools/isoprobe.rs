//! 从 MP4/MOV 的索引读取首个视频轨。跳过 mdat，不按文件大小分配缓冲区。
use super::{
    isomux::{atoms, header},
    VideoMeta,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn child<'a>(b: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    atoms(b)
        .ok()?
        .into_iter()
        .find(|a| a.tag == tag)
        .map(|a| a.data)
}

fn read_metadata(f: &mut File, range: Range<u64>, budget: &mut u64) -> Option<Vec<u8>> {
    let size = range.end.checked_sub(range.start)?;
    *budget = budget.checked_sub(size)?;
    f.seek(SeekFrom::Start(range.start)).ok()?;
    let mut buf = vec![0; usize::try_from(size).ok()?];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn versioned_field(b: &[u8]) -> Option<u32> {
    u32_at(
        b,
        match b.first()? {
            0 => 12,
            1 => 20,
            _ => return None,
        },
    )
}

// stts 是解码时间轴。包含 B 帧或剪辑的文件可能用 elst 指定较短的播放区间。
// 只计算非空编辑项，前置空白是时间偏移，不是视频采样时长。
fn edited_ms(trak: &[u8], movie_scale: u32) -> Option<u64> {
    let elst = child(child(trak, b"edts")?, b"elst")?;
    let stride = match elst.first()? {
        0 => 12,
        1 => 20,
        _ => return None,
    };
    let rows = elst.get(8..)?;
    if movie_scale == 0 || rows.len() != (u32_at(elst, 4)? as usize).checked_mul(stride)? {
        return None;
    }
    let mut duration = 0u64;
    for row in rows.chunks_exact(stride) {
        if u32_at(row, stride - 4)? != 0x10000 {
            return None;
        }
        let (ticks, empty) = if stride == 12 {
            (u64::from(u32_at(row, 0)?), u32_at(row, 4)? == u32::MAX)
        } else {
            (u64_at(row, 0)?, u64_at(row, 8)? == u64::MAX)
        };
        if !empty {
            duration = duration.checked_add(ticks)?;
        }
    }
    let scale = u128::from(movie_scale);
    let ms = (u128::from(duration) * 1000 + scale / 2) / scale;
    u64::try_from(ms).ok().filter(|ms| *ms > 0)
}

#[derive(Default)]
struct Timeline {
    id: u32,
    scale: u32,
    width: u32,
    height: u32,
    frames: u64,
    ticks: u64,
    display_ms: Option<u64>,
    default_delta: u32,
    next_dts: Option<u64>,
}

impl Timeline {
    fn track(trak: &[u8], movie_scale: u32) -> Option<Self> {
        let media = child(trak, b"mdia")?;
        if child(media, b"hdlr")?.get(8..12)? != b"vide" {
            return None;
        }
        let tkhd = child(trak, b"tkhd")?;
        let mdhd = child(media, b"mdhd")?;
        let id = versioned_field(tkhd)?;
        let scale = versioned_field(mdhd)?;
        if scale == 0 || id == 0 {
            return None;
        }
        let stbl = child(child(media, b"minf")?, b"stbl")?;
        let stsd = child(stbl, b"stsd")?;
        if u32_at(stsd, 4)? != 1 {
            return None;
        }
        let entries = atoms(stsd.get(8..)?).ok()?;
        let sample = entries.first()?.data;
        let size = u32_at(sample, 24)?;
        let (width, height) = (size >> 16, size & 0xffff);
        if width == 0 || height == 0 {
            return None;
        }
        let mut result = Self {
            id,
            scale,
            width,
            height,
            display_ms: edited_ms(trak, movie_scale),
            ..Self::default()
        };
        let table = child(stbl, b"stts")?;
        let n = u32_at(table, 4)? as usize;
        let entries = table.get(8..)?;
        if entries.len() != n.checked_mul(8)? {
            return None;
        }
        for run in entries.chunks_exact(8) {
            let count = u64::from(u32_at(run, 0)?);
            let duration = u64::from(u32_at(run, 4)?);
            result.frames = result.frames.checked_add(count)?;
            result.ticks = result.ticks.checked_add(count * duration)?;
        }
        let sizes = child(stbl, b"stsz").or_else(|| child(stbl, b"stz2"))?;
        if u64::from(u32_at(sizes, 8)?) != result.frames {
            return None;
        }
        Some(result)
    }

    // trun 里的逐样本时长优先于 tfhd，其次才是 trex 默认值。
    fn fragment(&mut self, traf: &[u8]) -> Option<()> {
        let tfhd = child(traf, b"tfhd")?;
        if u32_at(tfhd, 4)? != self.id {
            return Some(());
        }
        let flags = u32_at(tfhd, 0)?;
        let mut offset = 8;
        if flags & 1 != 0 {
            offset += 8;
        }
        if flags & 2 != 0 {
            offset += 4;
        }
        let delta = if flags & 8 != 0 {
            u32_at(tfhd, offset)?
        } else {
            self.default_delta
        };
        let mut dts = self.next_dts.unwrap_or(self.ticks);
        if let Some(tfdt) = child(traf, b"tfdt") {
            let start = match tfdt.first()? {
                0 => u64::from(u32_at(tfdt, 4)?),
                1 => u64_at(tfdt, 4)?,
                _ => return None,
            };
            if self.next_dts.is_some() && start != dts {
                return None;
            }
            dts = start;
        }
        for trun in atoms(traf).ok()?.into_iter().filter(|a| a.tag == b"trun") {
            let flags = u32_at(trun.data, 0)?;
            let n = u32_at(trun.data, 4)?;
            let start = 8 + 4 * (flags & 5).count_ones() as usize;
            let stride = 4 * (flags & 0xf00).count_ones() as usize;
            let samples = trun.data.get(start..)?;
            if samples.len() != stride.checked_mul(n as usize)? {
                return None;
            }
            let ticks = if flags & 0x100 != 0 {
                samples
                    .chunks_exact(stride)
                    .try_fold(0u64, |sum, row| sum.checked_add(u64::from(u32_at(row, 0)?)))?
            } else {
                u64::from(n) * u64::from(delta)
            };
            if n > 0 && ticks == 0 {
                return None;
            }
            self.frames = self.frames.checked_add(u64::from(n))?;
            self.ticks = self.ticks.checked_add(ticks)?;
            dts = dts.checked_add(ticks)?;
        }
        self.next_dts = Some(dts);
        Some(())
    }

    fn finish(&self) -> Option<VideoMeta> {
        if self.frames == 0 || self.ticks == 0 {
            return None;
        }
        let scale = u128::from(self.scale);
        let ms = (u128::from(self.ticks) * 1000 + scale / 2) / scale;
        Some(VideoMeta {
            duration_ms: self
                .display_ms
                .map_or(ms, |d| ms.min(u128::from(d)))
                .try_into()
                .ok()?,
            width: self.width,
            height: self.height,
            fps: self.frames as f64 * self.scale as f64 / self.ticks as f64,
            nb_frames: self.frames,
        })
    }
}

/// 不认识的容器、无法对账的表或不连续的分片留给系统媒体探测。
pub(super) fn probe(path: &Path) -> Option<VideoMeta> {
    let mut f = File::open(path).ok()?;
    let end = f.metadata().ok()?.len();
    let mut budget = 64 * 1024 * 1024;
    let mut pos = 0;
    let mut timeline: Option<Timeline> = None;
    let mut has_data = false;
    for _ in 0..100_000 {
        if pos == end {
            return if has_data { timeline?.finish() } else { None };
        }
        let (tag, range) = header(&mut f, pos, end).ok()?;
        if range.end <= pos || range.end > end {
            return None;
        }
        pos = range.end;
        match &tag {
            b"moov" if timeline.is_none() => {
                let moov = read_metadata(&mut f, range, &mut budget)?;
                let movie_scale = child(&moov, b"mvhd").and_then(versioned_field).unwrap_or(0);
                let mut track = atoms(&moov)
                    .ok()?
                    .into_iter()
                    .filter(|a| a.tag == b"trak")
                    .find_map(|a| Timeline::track(a.data, movie_scale))?;
                if let Some(mvex) = child(&moov, b"mvex") {
                    for a in atoms(mvex).ok()? {
                        if a.tag == b"trex" && u32_at(a.data, 4)? == track.id {
                            track.default_delta = u32_at(a.data, 12)?;
                        }
                    }
                }
                timeline = Some(track);
            }
            b"moov" => return None,
            b"moof" => {
                let moof = read_metadata(&mut f, range, &mut budget)?;
                for atom in atoms(&moof).ok()? {
                    if atom.tag == b"traf" {
                        timeline.as_mut()?.fragment(atom.data)?;
                    }
                }
            }
            b"mdat" => has_data |= !range.is_empty(),
            _ => {}
        }
    }
    None
}
