//! WAV（RIFF）容器解析 + PCM 解码。
//!
//! 为什么不直接用 symphonia：它对 chunk 长度做严格校验，而 Logic 导出的一批老采样
//! 会把某个 chunk 的长度写得比 RIFF 父块还大（symphonia 报
//! `chunk length exceeds parent (list) chunk length`），实际音频数据完好。
//! 这里改成「以文件实际长度为界」遍历，遇到超长 chunk 就截断，能读就读。
//!
//! 只处理 PCM / IEEE float / A-law / µ-law；ADPCM、MP3 之类返回 `None`，
//! 由调用方回退给 symphonia（那些格式它支持得比我们好）。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::pcm::{self, PcmKind};
use super::AudioData;

/// WAV 文件头里我们关心的部分。
#[derive(Debug, Clone, Copy)]
pub struct WavInfo {
    /// 展开 extensible 之后的实际编码 tag
    pub codec: u16,
    pub channels: usize,
    pub rate: u32,
    /// 有效位深（wValidBitsPerSample 优先）
    pub bits: u32,
    pub block_align: usize,
    pub data_off: u64,
    pub data_len: u64,
}

impl WavInfo {
    pub fn frames(&self) -> u64 {
        let ba = if self.block_align > 0 {
            self.block_align
        } else {
            (self.channels * (self.bits as usize).div_ceil(8)).max(1)
        };
        self.data_len / ba as u64
    }

    /// 能自己解的编码；解不了的返回 `None`，交给 symphonia。
    pub fn kind(&self) -> Option<PcmKind> {
        match self.codec {
            0x0001 => Some(if self.bits <= 8 {
                // WAV 的 8 位是无符号的，16 位以上才有符号
                PcmKind::Unsigned
            } else {
                PcmKind::SignedLe
            }),
            0x0003 => Some(PcmKind::FloatLe),
            0x0006 => Some(PcmKind::ALaw),
            0x0007 => Some(PcmKind::MuLaw),
            _ => None,
        }
    }
}

/// 顺序扫描 chunk 头，拿到 fmt 与 data 的位置。只读几十字节，不解码。
pub fn scan<R: Read + Seek>(r: &mut R, file_len: u64) -> Result<WavInfo> {
    r.seek(SeekFrom::Start(0))?;
    let mut head = [0u8; 12];
    r.read_exact(&mut head).context("文件太短，不是 WAV")?;
    if &head[0..4] != b"RIFF" && &head[0..4] != b"RIFX" {
        bail!("不是 RIFF/WAVE 文件");
    }
    let be = &head[0..4] == b"RIFX";
    if &head[8..12] != b"WAVE" {
        bail!("RIFF 里不是 WAVE");
    }

    let mut fmt: Option<(u16, usize, u32, u32, usize)> = None;
    let mut data: Option<(u64, u64)> = None;

    let mut pos: u64 = 12;
    // 最多扫 4096 个 chunk，防畸形文件把这里变成死循环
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
        let raw = if be {
            u32::from_be_bytes([h[4], h[5], h[6], h[7]])
        } else {
            u32::from_le_bytes([h[4], h[5], h[6], h[7]])
        } as u64;
        let body = pos + 8;
        let avail = file_len.saturating_sub(body);

        // 长度不可信：超过父块就按实际剩余截断；写成 0 的按「到文件尾」理解
        let trusted = raw != 0 && raw <= avail;
        let len = if trusted { raw } else { avail };

        if &id == b"fmt " && fmt.is_none() {
            let want = len.min(64) as usize;
            let mut b = vec![0u8; want];
            r.seek(SeekFrom::Start(body))?;
            r.read_exact(&mut b).ok();
            if let Some(f) = parse_fmt(&b, be) {
                fmt = Some(f);
            }
        } else if &id == b"data" && data.is_none() {
            // data 长度写 0（流式写入的常见写法）→ 认为一直延伸到文件尾
            let dlen = if raw == 0 { avail } else { len };
            data = Some((body, dlen));
        }

        if fmt.is_some() && data.is_some() {
            break;
        }
        // 长度不可信时，试着在它后面重新找回块边界（畸形 WAV 里很常见）
        if !trusted {
            if let Some(next) = recover_next_chunk(r, body + 2, file_len, be) {
                pos = next;
                continue;
            }
        }
        // chunk 之间按 2 字节对齐
        pos = body + len + (len & 1);
        if len == 0 {
            pos = body;
            if pos <= 12 {
                break;
            }
        }
    }

    let (codec, channels, rate, bits, block_align) = fmt.context("WAV 里没有 fmt 块")?;
    let (data_off, data_len) = data.context("WAV 里没有 data 块")?;
    if channels == 0 {
        bail!("WAV 通道数为 0");
    }
    Ok(WavInfo {
        codec,
        channels,
        rate,
        bits,
        block_align,
        data_off,
        data_len,
    })
}

/// 某个 chunk 的长度不可信时，从它后面按 2 字节对齐找下一个合法 chunk 头。
///
/// 真实世界的畸形 WAV 大多是「长度字段写错，内容其实还在」——比如某个 LIST 块写着
/// 2 GB。按长度跳过去会直接跳到文件尾，把后面的 data 丢掉。这里做一次保守恢复：
/// 只认已知 chunk id，且要求它声明的长度确实落在文件内，避免把音频数据里的
/// "data" 字节序列误当成块头。
fn recover_next_chunk<R: Read + Seek>(
    r: &mut R,
    from: u64,
    file_len: u64,
    be: bool,
) -> Option<u64> {
    const KNOWN: [&[u8; 4]; 10] = [
        b"data", b"fmt ", b"LIST", b"JUNK", b"id3 ", b"fact", b"cue ", b"PEAK", b"bext", b"iXML",
    ];
    let cap: u64 = 64 << 20; // 只在前 64 MB 里找，避免把整个大文件读两遍
    let end = (from + cap).min(file_len);
    if end <= from + 8 {
        return None;
    }
    let mut buf = vec![0u8; (end - from) as usize];
    r.seek(SeekFrom::Start(from)).ok()?;
    r.read_exact(&mut buf).ok()?;

    let mut off = 0usize;
    while off + 8 <= buf.len() {
        let id = &buf[off..off + 4];
        if KNOWN.iter().any(|k| *k == id) {
            let raw = if be {
                u32::from_be_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]])
            } else {
                u32::from_le_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]])
            } as u64;
            let body = from + off as u64 + 8;
            if raw <= file_len.saturating_sub(body) {
                return Some(from + off as u64);
            }
        }
        off += 2;
    }
    None
}

/// 解析 fmt 块，返回（实际 codec、声道、采样率、有效位深、块对齐）。
fn parse_fmt(b: &[u8], be: bool) -> Option<(u16, usize, u32, u32, usize)> {
    if b.len() < 16 {
        return None;
    }
    let u16at = |o: usize| -> u16 {
        let a = [b[o], b[o + 1]];
        if be { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) }
    };
    let u32at = |o: usize| -> u32 {
        let a = [b[o], b[o + 1], b[o + 2], b[o + 3]];
        if be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
    };
    let mut codec = u16at(0);
    let channels = u16at(2) as usize;
    let rate = u32at(4);
    let block_align = u16at(12) as usize;
    let mut bits = u16at(14) as u32;

    // WAVE_FORMAT_EXTENSIBLE：真正的编码在 SubFormat GUID 的前 2 字节
    // SubFormat GUID 的前 2 字节就是真实编码，fmt 块被截断到 26 字节也能读
    if codec == 0xFFFE && b.len() >= 26 {
        let valid = u16at(18) as u32;
        if valid > 0 {
            bits = valid;
        }
        codec = u16at(24);
    }
    if bits == 0 {
        bits = (block_align / channels.max(1) * 8) as u32;
    }
    Some((codec, channels, rate, bits, block_align))
}

/// 只读文件头。
pub fn probe(path: &Path) -> Result<WavInfo> {
    let mut f = File::open(path).with_context(|| format!("打开失败: {}", path.display()))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    scan(&mut f, len)
}

/// 完整解码。
pub fn decode(path: &Path) -> Result<AudioData> {
    let mut f = File::open(path).with_context(|| format!("打开失败: {}", path.display()))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let info = scan(&mut f, len)?;
    let kind = info
        .kind()
        .with_context(|| format!("自研 WAV 解码器不支持编码 0x{:04X}", info.codec))?;

    let n = info.data_len.min(len.saturating_sub(info.data_off)) as usize;
    let mut buf = vec![0u8; n];
    f.seek(SeekFrom::Start(info.data_off))?;
    f.read_exact(&mut buf)
        .with_context(|| format!("读取 WAV 数据失败: {}", path.display()))?;

    let frames = info.frames() as usize;
    let samples = pcm::decode(&buf, frames, info.channels, info.bits, kind);
    Ok(pcm::build(info.rate, info.channels, info.bits, kind, samples))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// 造一个最小 WAV：16 位单声道。
    fn make_wav(samples: &[i16], rate: u32, bad_riff_len: bool) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        let riff_len = if bad_riff_len { 12 } else { 36 + data.len() as u32 };
        v.extend_from_slice(&riff_len.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&1u16.to_le_bytes()); // mono
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * 2).to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&data);
        v
    }

    #[test]
    fn parses_simple_pcm() {
        let bytes = make_wav(&[1, -2, 3], 44100, false);
        let info = scan(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
        assert_eq!(info.codec, 1);
        assert_eq!(info.channels, 1);
        assert_eq!(info.rate, 44100);
        assert_eq!(info.bits, 16);
        assert_eq!(info.frames(), 3);
    }

    #[test]
    fn tolerates_short_riff_length() {
        // RIFF 头声明的长度比实际短——symphonia 会在这里报错，我们必须照读
        let bytes = make_wav(&[7, 8, 9, 10], 48000, true);
        let info = scan(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
        assert_eq!(info.frames(), 4);
    }

    #[test]
    fn decodes_to_original_scale() {
        let bytes = make_wav(&[0, 32767, -32768], 44100, false);
        let info = scan(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
        let kind = info.kind().unwrap();
        let s = pcm::decode(
            &bytes[info.data_off as usize..(info.data_off + info.data_len) as usize],
            info.frames() as usize,
            info.channels,
            info.bits,
            kind,
        );
        assert_eq!(s, vec![0, 32767, -32768]);
    }

    #[test]
    fn extensible_reads_subformat() {
        let mut b = Vec::new();
        b.extend_from_slice(&0xFFFEu16.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes()); // stereo
        b.extend_from_slice(&44100u32.to_le_bytes());
        b.extend_from_slice(&44100u32.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        b.extend_from_slice(&24u16.to_le_bytes()); // valid bits
        b.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        b.extend_from_slice(&3u16.to_le_bytes()); // subformat = IEEE float
        let f = parse_fmt(&b, false).unwrap();
        assert_eq!(f, (3, 2, 44100, 24, 4));
    }
}
