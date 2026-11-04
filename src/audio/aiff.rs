//! AIFF / AIFF-C 容器解析 + PCM 解码。
//!
//! 为什么不直接用 symphonia：它遇到 `SSND` 块里 `offset` 或 `blockSize` 非 0 就直接放弃
//! （`No support for AIFF block-aligned data`）。这两个字段是 AIFF 规范里的合法内容，
//! Logic 早年导出的一批 .aif 就是这么写的，音频数据完全正常。
//!
//! 这里按规范处理 offset，并支持 AIFF-C 的 `NONE`/`twos`/`sowt`/`fl32`/`fl64`/`alaw`/`ulaw`。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::pcm::{self, PcmKind};
use super::AudioData;

#[derive(Debug, Clone, Copy)]
pub struct AiffInfo {
    pub channels: usize,
    pub rate: u32,
    pub bits: u32,
    /// AIFF-C 的压缩类型（纯 AIFF 为 NONE），诊断用
    pub compression: [u8; 4],
    pub kind: PcmKind,
    pub frames: u64,
    pub data_off: u64,
    pub data_len: u64,
}

fn compression_kind(tag: &[u8; 4]) -> Option<PcmKind> {
    match tag {
        b"NONE" | b"none" | b"twos" | b"TWOS" => Some(PcmKind::SignedBe),
        // sowt = 小端 PCM（AIFF-C 里最常见的一种）
        b"sowt" | b"SOWT" => Some(PcmKind::SignedLe),
        b"fl32" | b"FL32" | b"fl64" | b"FL64" => Some(PcmKind::FloatBe),
        b"alaw" | b"ALAW" => Some(PcmKind::ALaw),
        b"ulaw" | b"ULAW" => Some(PcmKind::MuLaw),
        _ => None,
    }
}

/// COMM 块里我们需要的字段。
type CommInfo = (usize, u64, u32, u32, Option<PcmKind>, [u8; 4]);

/// 扫描 chunk，拿到 COMM 与 SSND 的位置。
pub fn scan<R: Read + Seek>(r: &mut R, file_len: u64) -> Result<AiffInfo> {
    r.seek(SeekFrom::Start(0))?;
    let mut head = [0u8; 12];
    r.read_exact(&mut head).context("文件太短，不是 AIFF")?;
    if &head[0..4] != b"FORM" {
        bail!("不是 FORM/AIFF 文件");
    }
    let is_aifc = &head[8..12] == b"AIFC";
    if &head[8..12] != b"AIFF" && !is_aifc {
        bail!("FORM 里不是 AIFF/AIFC");
    }

    let mut comm: Option<CommInfo> = None;
    let mut ssnd: Option<(u64, u64)> = None;

    let mut pos: u64 = 12;
    for _ in 0..4096 {
        if pos + 8 > file_len {
            break;
        }
        r.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 8];
        if r.read_exact(&mut h).is_err() {
            break;
        }
        let id = [h[0], h[1], h[2], h[3]];
        let size = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64;
        let body = pos + 8;
        let avail = file_len.saturating_sub(body);
        let len = if size > avail { avail } else { size };

        if &id == b"COMM" && comm.is_none() {
            let want = len.min(64) as usize;
            let mut b = vec![0u8; want];
            r.seek(SeekFrom::Start(body))?;
            r.read_exact(&mut b).ok();
            if b.len() >= 18 {
                let channels = u16::from_be_bytes([b[0], b[1]]) as usize;
                let num_frames = u32::from_be_bytes([b[2], b[3], b[4], b[5]]) as u64;
                let bits = u16::from_be_bytes([b[6], b[7]]) as u32;
                let rate = ext80(&b[8..18]).round().max(0.0) as u32;
                let mut tag = *b"NONE";
                let kind = if b.len() >= 22 {
                    tag.copy_from_slice(&b[18..22]);
                    compression_kind(&tag)
                } else {
                    // 纯 AIFF 一定是大端有符号 PCM
                    Some(PcmKind::SignedBe)
                };
                comm = Some((channels, num_frames, bits, rate, kind, tag));
            }
        } else if &id == b"SSND" && ssnd.is_none() {
            // SSND: offset(4) blockSize(4) 之后才是采样
            let mut b = [0u8; 8];
            r.seek(SeekFrom::Start(body))?;
            r.read_exact(&mut b).ok();
            let offset = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64;
            let start = body + 8 + offset;
            let dlen = len.saturating_sub(8 + offset);
            let real = dlen.min(file_len.saturating_sub(start));
            ssnd = Some((start, real));
        }

        if comm.is_some() && ssnd.is_some() {
            break;
        }
        pos = body + len + (len & 1);
        if len == 0 {
            pos = body;
            if pos <= 12 {
                break;
            }
        }
    }

    let (channels, num_frames, bits, rate, kind, compression) =
        comm.context("AIFF 里没有 COMM 块")?;
    let kind = kind.with_context(|| {
        format!(
            "AIFF-C 的压缩类型 {:?} 不支持（自研只认 PCM / sowt / fl32 / fl64 / alaw / ulaw）",
            String::from_utf8_lossy(&compression)
        )
    })?;
    let (data_off, data_len) = ssnd.context("AIFF 里没有 SSND 块")?;
    if channels == 0 {
        bail!("AIFF 通道数为 0");
    }
    let effective_bits = match kind {
        PcmKind::ALaw | PcmKind::MuLaw => 16,
        PcmKind::FloatBe | PcmKind::FloatLe => bits,
        _ => bits,
    };
    let width = ((effective_bits as usize).div_ceil(8)).max(1);
    let by_bytes = data_len / (width * channels) as u64;
    // COMM 的帧数有时为 0 或不可信，取两者中较小且非零的
    let frames = match (num_frames, by_bytes) {
        (0, b) => b,
        (n, 0) => n,
        (n, b) => n.min(b),
    };

    Ok(AiffInfo {
        channels,
        rate,
        bits: effective_bits,
        compression,
        kind,
        frames,
        data_off,
        data_len,
    })
}

/// 80 位 Extended 浮点（AIFF 的采样率就存成这样）。
fn ext80(b: &[u8]) -> f64 {
    let sign = if b[0] & 0x80 != 0 { -1.0 } else { 1.0 };
    let exp = (((b[0] & 0x7f) as i32) << 8) | b[1] as i32;
    let mant = u64::from_be_bytes([b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9]]);
    if exp == 0 && mant == 0 {
        return 0.0;
    }
    if exp == 0x7fff {
        return f64::NAN;
    }
    sign * (mant as f64) * 2f64.powi(exp - 16383 - 63)
}

/// 80 位 Extended 编码（写测试夹具用）。
#[cfg(test)]
fn ext80_encode(v: f64) -> [u8; 10] {
    let mut out = [0u8; 10];
    if v == 0.0 {
        return out;
    }
    let sign = if v < 0.0 { 0x8000u16 } else { 0 };
    let a = v.abs();
    let exp = a.log2().floor() as i32;
    let mant = (a / 2f64.powi(exp) * 2f64.powi(63)) as u64;
    let e = (exp + 16383) as u16;
    out[0] = ((sign | (e & 0x7fff)) >> 8) as u8;
    out[1] = (e & 0xff) as u8;
    out[2..10].copy_from_slice(&mant.to_be_bytes());
    out
}

pub fn probe(path: &Path) -> Result<AiffInfo> {
    let mut f = File::open(path).with_context(|| format!("打开失败: {}", path.display()))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    scan(&mut f, len)
}

pub fn decode(path: &Path) -> Result<AudioData> {
    let mut f = File::open(path).with_context(|| format!("打开失败: {}", path.display()))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let info = scan(&mut f, len)?;

    let n = info.data_len as usize;
    let mut buf = vec![0u8; n];
    f.seek(SeekFrom::Start(info.data_off))?;
    f.read_exact(&mut buf)
        .with_context(|| format!("读取 AIFF 数据失败: {}", path.display()))?;

    let samples = pcm::decode(&buf, info.frames as usize, info.channels, info.bits, info.kind);
    Ok(pcm::build(
        info.rate,
        info.channels,
        info.bits,
        info.kind,
        samples,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_aiff(samples: &[i16], rate: f64, ssnd_offset: u32) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_be_bytes()).collect();

        let mut comm = Vec::new();
        comm.extend_from_slice(&1u16.to_be_bytes()); // mono
        comm.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        comm.extend_from_slice(&16u16.to_be_bytes());
        comm.extend_from_slice(&ext80_encode(rate));

        let mut ssnd = Vec::new();
        ssnd.extend_from_slice(&ssnd_offset.to_be_bytes());
        ssnd.extend_from_slice(&0u32.to_be_bytes());
        ssnd.extend_from_slice(&vec![0u8; ssnd_offset as usize]);
        ssnd.extend_from_slice(&data);

        let mut body = Vec::new();
        body.extend_from_slice(b"AIFF");
        body.extend_from_slice(b"COMM");
        body.extend_from_slice(&(comm.len() as u32).to_be_bytes());
        body.extend_from_slice(&comm);
        body.extend_from_slice(b"SSND");
        body.extend_from_slice(&(ssnd.len() as u32).to_be_bytes());
        body.extend_from_slice(&ssnd);

        let mut v = Vec::new();
        v.extend_from_slice(b"FORM");
        v.extend_from_slice(&(body.len() as u32).to_be_bytes());
        v.extend_from_slice(&body);
        v
    }

    #[test]
    fn parses_plain_aiff() {
        let bytes = make_aiff(&[1, -2, 3], 44100.0, 0);
        let info = scan(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
        assert_eq!(info.channels, 1);
        assert_eq!(info.rate, 44100);
        assert_eq!(info.bits, 16);
        assert_eq!(info.frames, 3);
        assert_eq!(info.kind, PcmKind::SignedBe);
    }

    #[test]
    fn honors_ssnd_offset() {
        // 这正是 symphonia 直接拒绝的情况：SSND 前面有 8 字节偏移
        let bytes = make_aiff(&[100, 200], 48000.0, 8);
        let info = scan(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
        assert_eq!(info.frames, 2);
        let s = pcm::decode(
            &bytes[info.data_off as usize..(info.data_off + info.data_len) as usize],
            info.frames as usize,
            info.channels,
            info.bits,
            info.kind,
        );
        assert_eq!(s, vec![100, 200]);
    }

    #[test]
    fn extended_float_roundtrip() {
        for r in [44100.0, 48000.0, 96000.0, 22050.0] {
            assert!((ext80(&ext80_encode(r)) - r).abs() < 0.5, "{r}");
        }
    }

    #[test]
    fn sowt_is_little_endian() {
        assert_eq!(compression_kind(b"sowt"), Some(PcmKind::SignedLe));
        assert_eq!(compression_kind(b"NONE"), Some(PcmKind::SignedBe));
        assert_eq!(compression_kind(b"ima4"), None);
    }
}
