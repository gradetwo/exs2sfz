//! CAF（Core Audio Format）容器解析 + 解码。
//!
//! Logic 导出的 “_consolidated.caf” 通常是一整段 ALAC 流，所有样本以
//! (start, end) 帧区间的方式引用它；所以这里把整个文件解码一次，
//! 再按区间切片，而不是每个样本都调用一次外部解码器。

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_ALAC};
use symphonia::core::formats::Packet;

use super::AudioData;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CafCodec {
    Alac,
    Lpcm,
    Aac,
    Other([u8; 4]),
}

#[derive(Debug, Clone)]
pub struct CafDesc {
    pub sample_rate: f64,
    pub format: [u8; 4],
    pub flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub channels: u32,
    pub bits_per_channel: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct PacketEntry {
    pub offset: usize,
    pub len: usize,
    pub start_frame: u64,
    pub frames: u32,
}

#[derive(Debug, Clone, Default)]
pub struct PacketTable {
    pub num_packets: u64,
    pub num_valid_frames: u64,
    pub priming_frames: i32,
    pub remainder_frames: i32,
    pub packets: Vec<PacketEntry>,
}

pub struct CafFile {
    pub desc: CafDesc,
    pub cookie: Option<Vec<u8>>,
    pub pakt: Option<PacketTable>,
    pub data: Vec<u8>,
}

impl CafFile {
    pub fn codec(&self) -> CafCodec {
        match &self.desc.format {
            b"alac" => CafCodec::Alac,
            b"lpcm" => CafCodec::Lpcm,
            b"aac " => CafCodec::Aac,
            other => CafCodec::Other(*other),
        }
    }
}

pub fn parse(data: &[u8]) -> Result<CafFile> {
    ensure!(data.len() > 8, "CAF 文件过短");
    ensure!(&data[0..4] == b"caff", "不是 CAF 文件（缺少 caff 魔数）");

    let mut desc: Option<CafDesc> = None;
    let mut cookie = None;
    let mut pakt_raw: Option<&[u8]> = None;
    let mut audio: Option<&[u8]> = None;

    let mut pos = 8usize;
    while pos + 12 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = i64::from_be_bytes(data[pos + 4..pos + 12].try_into().unwrap());
        let body_start = pos + 12;
        let body_end = if size < 0 {
            data.len()
        } else {
            (body_start + size as usize).min(data.len())
        };
        let body = &data[body_start..body_end];
        match id {
            b"desc" => {
                ensure!(body.len() >= 32, "CAF desc 块损坏");
                desc = Some(CafDesc {
                    sample_rate: f64::from_be_bytes(body[0..8].try_into().unwrap()),
                    format: body[8..12].try_into().unwrap(),
                    flags: u32::from_be_bytes(body[12..16].try_into().unwrap()),
                    bytes_per_packet: u32::from_be_bytes(body[16..20].try_into().unwrap()),
                    frames_per_packet: u32::from_be_bytes(body[20..24].try_into().unwrap()),
                    channels: u32::from_be_bytes(body[24..28].try_into().unwrap()),
                    bits_per_channel: u32::from_be_bytes(body[28..32].try_into().unwrap()),
                });
            }
            b"kuki" => cookie = Some(body.to_vec()),
            b"pakt" => pakt_raw = Some(body),
            b"data" => audio = Some(body),
            _ => {}
        }
        pos = body_end;
    }

    let desc = desc.context("CAF 缺少 desc 块")?;
    let audio = audio.context("CAF 缺少 data 块")?;
    let pakt = match pakt_raw {
        Some(p) => Some(parse_pakt(p, &desc)?),
        None => None,
    };
    Ok(CafFile {
        desc,
        cookie,
        pakt,
        // data 块前 4 字节是 edit count
        data: audio.get(4..).unwrap_or(&[]).to_vec(),
    })
}

fn parse_pakt(body: &[u8], desc: &CafDesc) -> Result<PacketTable> {
    ensure!(body.len() >= 24, "pakt 块过短");
    let num_packets = u64::from_be_bytes(body[0..8].try_into().unwrap());
    let num_valid_frames = u64::from_be_bytes(body[8..16].try_into().unwrap());
    let priming_frames = i32::from_be_bytes(body[16..20].try_into().unwrap());
    let remainder_frames = i32::from_be_bytes(body[20..24].try_into().unwrap());

    let mut packets = Vec::with_capacity(num_packets.min(1 << 22) as usize);
    let mut p = 24usize;
    let mut start_frame = 0u64;
    let mut byte_off = 0usize;

    fn read_varint(body: &[u8], p: &mut usize) -> Result<u64> {
        let mut value: u64 = 0;
        loop {
            if *p >= body.len() {
                bail!("pakt 变量整数越界");
            }
            let b = body[*p];
            *p += 1;
            value = (value << 7) | (b & 0x7F) as u64;
            if b & 0x80 == 0 {
                break;
            }
        }
        Ok(value)
    }

    // CAF 包表有三种排布：
    //  - 定长包（bytes_per_packet>0 && frames_per_packet>0）：不存任何变长整数
    //  - 变长包 + 定长帧（frames_per_packet>0）：每包只存字节数
    //  - 全变长：每包存 (字节数, 帧数)
    let constant_size = desc.bytes_per_packet > 0 && desc.frames_per_packet > 0;
    let fixed_frames = desc.frames_per_packet > 0;
    for i in 0..num_packets {
        let len = if constant_size {
            desc.bytes_per_packet as usize
        } else {
            read_varint(body, &mut p)? as usize
        };
        let mut frames = if fixed_frames {
            desc.frames_per_packet
        } else {
            read_varint(body, &mut p)? as u32
        };
        if fixed_frames && num_valid_frames > 0 {
            let remaining = num_valid_frames.saturating_sub(start_frame);
            if i == num_packets - 1 && remaining > 0 && remaining < frames as u64 {
                frames = remaining as u32;
            }
        }
        packets.push(PacketEntry {
            offset: byte_off,
            len,
            start_frame,
            frames,
        });
        byte_off += len;
        start_frame += frames as u64;
    }

    Ok(PacketTable {
        num_packets,
        num_valid_frames,
        priming_frames,
        remainder_frames,
        packets,
    })
}

/// 只看文件头，估算「解码这个采样要占多少内存」。
///
/// 用于解码前的内存门控：consolidated CAF 的时长和体积严重脱节，
/// 不问一声就 vec![0i32; 2 亿] 很容易把整台机器拖进 swap。
/// 返回 `(解码后音频字节, 文件本身字节)`；认不出格式时返回 None。
/// 只读文件头得到的音频元信息。
#[derive(Debug, Clone, Copy)]
pub struct CafMeta {
    /// 有效帧数（已扣除 priming / remainder）
    pub frames: u64,
    pub rate: u32,
    pub channels: u32,
    pub bits: u32,
    /// 解码成 i32 交错缓冲后的字节数
    pub decoded_bytes: u64,
    pub file_bytes: u64,
}

pub fn estimate_bytes(path: &Path) -> Option<(u64, u64)> {
    probe(path).map(|m| (m.decoded_bytes, m.file_bytes))
}

/// 只读文件头（不碰 data）拿到帧数/声道/采样率。
///
/// 有了它就能在解码**之前**把各 zone 的区间算好、把输出文件名分好，
/// 于是解码完可以立刻切片、编码、释放大缓冲——不必把所有文件同时留在内存里。
pub fn probe(path: &Path) -> Option<CafMeta> {
    let meta = std::fs::metadata(path).ok()?;
    let file_len = meta.len();
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 8];
    f.read_exact(&mut head).ok()?;
    if &head[0..4] != b"caff" {
        return None;
    }

    let mut desc: Option<CafDesc> = None;
    let mut valid_frames = 0u64;
    let mut data_len = 0u64;
    let mut pos = 8u64;
    while pos + 12 <= file_len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 12];
        f.read_exact(&mut hdr).ok()?;
        let id = [hdr[0], hdr[1], hdr[2], hdr[3]];
        let size = i64::from_be_bytes(hdr[4..12].try_into().ok()?);
        let body_start = pos + 12;
        let body_end = if size < 0 {
            file_len
        } else {
            (body_start + size as u64).min(file_len)
        };
        match &id {
            b"desc" => {
                let mut b = [0u8; 32];
                f.read_exact(&mut b).ok()?;
                desc = Some(CafDesc {
                    sample_rate: f64::from_be_bytes(b[0..8].try_into().ok()?),
                    format: b[8..12].try_into().ok()?,
                    flags: u32::from_be_bytes(b[12..16].try_into().ok()?),
                    bytes_per_packet: u32::from_be_bytes(b[16..20].try_into().ok()?),
                    frames_per_packet: u32::from_be_bytes(b[20..24].try_into().ok()?),
                    channels: u32::from_be_bytes(b[24..28].try_into().ok()?),
                    bits_per_channel: u32::from_be_bytes(b[28..32].try_into().ok()?),
                });
            }
            b"pakt" => {
                let mut b = [0u8; 16];
                if f.read_exact(&mut b).is_ok() {
                    valid_frames = u64::from_be_bytes(b[8..16].try_into().ok()?);
                }
            }
            b"data" => {
                data_len = body_end.saturating_sub(body_start);
                // 不能 break：ALAC / AAC 的包表（pakt）通常排在 data 之后，
                // 这里一退出就读不到真实帧数，只能靠压缩比瞎猜——那正是
                // 「66 MB 的文件报 2196 MB」这种离谱估算的来源。
            }
            _ => {}
        }
        if body_end <= pos {
            break;
        }
        pos = body_end;
    }

    let d = desc?;
    let ch = (d.channels as u64).max(1);
    let decoded = match &d.format {
        b"lpcm" => {
            let width = (d.bits_per_channel as u64).div_ceil(8).max(1);
            let frames = data_len.saturating_sub(4) / (width * ch);
            frames * ch * 4
        }
        _ => {
            if valid_frames > 0 {
                valid_frames * ch * 4
            } else {
                // 真读不到包表时才走这里。宁可估大也不能估小：估小了门控会放行
                // 过量的解码，把机器打进 swap，比排队慢得多。
                file_len.saturating_mul(8)
            }
        }
    };
    Some(CafMeta {
        frames: match &d.format {
            b"lpcm" => {
                let width = (d.bits_per_channel as u64).div_ceil(8).max(1);
                data_len.saturating_sub(4) / (width * ch)
            }
            _ => valid_frames,
        },
        rate: d.sample_rate.round().max(0.0) as u32,
        channels: d.channels.max(1),
        bits: if d.bits_per_channel > 0 {
            d.bits_per_channel
        } else {
            // CAF 的 desc 对压缩格式经常把 bits 填 0，按 24bit 报，够 SFZ 用
            24
        },
        decoded_bytes: decoded,
        file_bytes: file_len,
    })
}

pub fn decode(caf: &CafFile, threads: usize) -> Result<AudioData> {
    match caf.codec() {
        CafCodec::Alac => decode_alac(caf, threads),
        CafCodec::Lpcm => decode_lpcm(caf),
        CafCodec::Aac => decode_aac(caf),
        CafCodec::Other(f) => bail!(
            "暂不支持 CAF 编码 {:?}（支持 alac / lpcm / aac）",
            String::from_utf8_lossy(&f)
        ),
    }
}

fn decode_lpcm(caf: &CafFile) -> Result<AudioData> {
    let d = &caf.desc;
    let channels = d.channels as usize;
    let bits = d.bits_per_channel;
    ensure!(channels > 0, "CAF 通道数为 0");
    let is_float = d.flags & 0x1 != 0;
    let big_endian = d.flags & 0x2 != 0;
    let non_interleaved = d.flags & 0x20 != 0;

    let width = (bits as usize).div_ceil(8);
    if is_float {
        ensure!(width == 4 || width == 8, "浮点 LPCM 只支持 32/64 位，实际 {bits} 位");
    } else {
        ensure!(
            matches!(width, 1 | 2 | 3 | 4 | 8),
            "不支持的 LPCM 位深 {bits}（{width} 字节/采样）"
        );
    }

    let data = caf.data.as_slice();
    let frame_bytes = width * channels;
    // 尾部可能不足一帧（截断或填充字节），只按完整帧计算
    let frames = data.len() / frame_bytes;

    // 取一个采样点：只读恰好 width 个字节，越界返回静音。
    // 注意不能把 `&data[off..]`（到末尾为止）直接 try_into 成定长数组——
    // 那样只要后面还有数据就会 TryFromSliceError。
    let sample_at = |off: usize| -> i32 {
        let Some(b) = data.get(off..off + width) else {
            return 0;
        };
        if is_float {
            let f = if width == 4 {
                let a = [b[0], b[1], b[2], b[3]];
                (if big_endian { f32::from_be_bytes(a) } else { f32::from_le_bytes(a) }) as f64
            } else {
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                if big_endian { f64::from_be_bytes(a) } else { f64::from_le_bytes(a) }
            };
            return (f * 8388608.0).clamp(-8388608.0, 8388607.0) as i32;
        }
        match width {
            // CAF 的 8 位 LPCM 是有符号的（WAV 才是无符号偏移 128）
            1 => b[0] as i8 as i32,
            2 => {
                let a = [b[0], b[1]];
                (if big_endian { i16::from_be_bytes(a) } else { i16::from_le_bytes(a) }) as i32
            }
            3 => {
                let v: i32 = if big_endian {
                    ((b[0] as i32) << 16) | ((b[1] as i32) << 8) | b[2] as i32
                } else {
                    ((b[2] as i32) << 16) | ((b[1] as i32) << 8) | b[0] as i32
                };
                (v << 8) >> 8
            }
            4 => {
                let a = [b[0], b[1], b[2], b[3]];
                if big_endian { i32::from_be_bytes(a) } else { i32::from_le_bytes(a) }
            }
            // 64 位整型：右移到 32 位量程
            _ => {
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                let v = if big_endian { i64::from_be_bytes(a) } else { i64::from_le_bytes(a) };
                (v >> 32) as i32
            }
        }
    };

    let mut out = vec![0i32; frames * channels];
    if non_interleaved {
        let plane = frames * width;
        for ch in 0..channels {
            let base = ch * plane;
            for f in 0..frames {
                out[f * channels + ch] = sample_at(base + f * width);
            }
        }
    } else {
        for f in 0..frames {
            let base = f * frame_bytes;
            for ch in 0..channels {
                out[f * channels + ch] = sample_at(base + ch * width);
            }
        }
    }

    Ok(AudioData {
        rate: d.sample_rate.round() as u32,
        channels,
        bits: if is_float { 24 } else { (width * 8).min(32) as u32 },
        frames,
        samples: out,
    })
}

/// 按包表裁掉编码器延迟（priming）与尾部填充（remainder）。
///
/// AAC 这类有损编码会在流前面塞 2112 帧编码器延迟（实测 Chinese Kit：
/// priming=2112、remainder=960、valid=23427072）。Logic 通过 ExtAudioFile 读这个文件时
/// 看到的是裁掉 priming 之后的音轨，**EXS 里 zone 的 start/end 就是基于这个时间轴**。
/// 不裁的话每个采样都会整体早 48 ms，打击乐的瞬态会被切掉。
fn apply_packet_window(samples: &mut Vec<i32>, ch: usize, priming: i64, valid: u64) {
    if ch == 0 {
        return;
    }
    let total = samples.len() / ch;
    let start = (priming.max(0) as usize).min(total);
    let end = if valid > 0 {
        start.saturating_add(valid as usize).min(total)
    } else {
        total
    };
    if start > 0 {
        samples.drain(..start * ch);
    }
    if end > start {
        samples.truncate((end - start) * ch);
    }
}

/// 从 CAF 的 `kuki` 取 AAC 的 AudioSpecificConfig。
///
/// Logic 写的是 MPEG-4 ESDS：`03 ES_Descriptor` → `04 DecoderConfigDescriptor`
/// → `05 DecoderSpecificInfo`，长度字段是 0x80 续位编码；也有直接放裸 ASC 的实现。
fn asc_from_cookie(cookie: &[u8]) -> Result<Vec<u8>> {
    ensure!(!cookie.is_empty(), "CAF AAC 缺少 kuki（AudioSpecificConfig）");
    if cookie[0] == 0x05 {
        // 整块就是 DecoderSpecificInfo
        let mut p = 1usize;
        let len = read_desc_len(cookie, &mut p).context("kuki 描述符长度损坏")?;
        let end = (p + len).min(cookie.len());
        ensure!(end > p, "kuki 里的 DecoderSpecificInfo 为空");
        return Ok(cookie[p..end].to_vec());
    }
    if cookie[0] != 0x03 && cookie[0] != 0x04 {
        return Ok(cookie.to_vec()); // 裸 ASC
    }
    find_descriptor(cookie, 0x05, 0).context("kuki 里找不到 DecoderSpecificInfo（AAC 配置）")
}

/// MPEG-4 描述符长度：每字节低 7 位，最高位表示还有后续
fn read_desc_len(b: &[u8], p: &mut usize) -> Option<usize> {
    let mut len = 0usize;
    for _ in 0..4 {
        let byte = *b.get(*p)?;
        *p += 1;
        len = (len << 7) | (byte & 0x7F) as usize;
        if byte & 0x80 == 0 {
            return Some(len);
        }
    }
    Some(len)
}

fn find_descriptor(b: &[u8], want: u8, depth: usize) -> Option<Vec<u8>> {
    if depth > 4 {
        return None;
    }
    let mut p = 0usize;
    while p < b.len() {
        let tag = b[p];
        p += 1;
        let len = read_desc_len(b, &mut p)?;
        let end = (p + len).min(b.len());
        let body = &b[p..end];
        if tag == want {
            return Some(body.to_vec());
        }
        // 只往这两种容器里递归
        let inner = match tag {
            0x03 => {
                // ES_Descriptor: ES_ID(2) + flags(1) + 可选依赖/URL/OCR
                let flags = *body.get(2)?;
                let mut q = 3usize;
                if flags & 0x80 != 0 {
                    q += 2;
                }
                if flags & 0x40 != 0 {
                    let l = *body.get(q)? as usize;
                    q += 1 + l;
                }
                if flags & 0x20 != 0 {
                    q += 2;
                }
                body.get(q..)
            }
            // DecoderConfigDescriptor: objectType(1)+streamType(1)+bufferSize(3)+max(4)+avg(4)
            0x04 => body.get(13..),
            _ => None,
        };
        if let Some(inner) = inner {
            if let Some(v) = find_descriptor(inner, want, depth + 1) {
                return Some(v);
            }
        }
        p = end;
    }
    None
}

/// AAC：CAF 的 data 里是裸 access unit，没有 ADTS 头，靠 kuki 里的 ASC 配置解码。
/// symphonia 的 AAC 解码器支持 AAC-LC、单/双声道（Logic 的压缩采样正是这种）。
fn decode_aac(caf: &CafFile) -> Result<AudioData> {
    let d = &caf.desc;
    let channels = d.channels as usize;
    ensure!(channels > 0, "CAF 通道数为 0");
    let pakt = caf.pakt.as_ref().context("AAC 需要 pakt 包表")?;
    let cookie = caf.cookie.as_ref().context("AAC 需要 kuki（AudioSpecificConfig）")?;
    let asc = asc_from_cookie(cookie)?;
    let rate = d.sample_rate.round() as u32;

    let mut params = symphonia::core::codecs::CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_AAC)
        .with_sample_rate(rate)
        .with_extra_data(asc.clone().into_boxed_slice());

    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .context("创建 AAC 解码器失败（当前只支持 AAC-LC 单/双声道）")?;

    let mut out: Vec<i32> = Vec::with_capacity(pakt.num_valid_frames as usize * channels);
    let mut out_ch = channels;
    let mut errors = 0usize;
    let mut last_err = String::new();
    for p in &pakt.packets {
        if p.len == 0 || p.offset + p.len > caf.data.len() {
            continue;
        }
        let packet = Packet::new_from_slice(
            0,
            p.start_frame,
            p.frames as u64,
            &caf.data[p.offset..p.offset + p.len],
        );
        let decoded = match decoder.decode(&packet) {
            Ok(b) => b,
            Err(e) => {
                errors += 1;
                last_err = e.to_string();
                continue;
            }
        };
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        if out.is_empty() {
            out_ch = decoded.spec().channels.count().max(1);
        }
        let mut sbuf = SampleBuffer::<i32>::new(frames as u64, *decoded.spec());
        sbuf.copy_interleaved_ref(decoded);
        // symphonia 给的是 32 位定点，AAC 源有效位深 16 位，右移还原
        out.extend(sbuf.samples().iter().map(|s| s >> 16));
    }

    ensure!(
        !out.is_empty(),
        "AAC 解码没有产出音频（{errors} 个包失败，最后一个错误: {last_err}）"
    );

    apply_packet_window(&mut out, out_ch, pakt.priming_frames as i64, pakt.num_valid_frames);

    let frames = out.len() / out_ch;
    Ok(AudioData {
        rate,
        channels: out_ch,
        bits: 16,
        frames,
        samples: out,
    })
}

fn decode_alac(caf: &CafFile, threads: usize) -> Result<AudioData> {
    let d = &caf.desc;
    let pakt = caf.pakt.as_ref().context("ALAC 需要 pakt 包表")?;
    let cookie = caf.cookie.as_ref().context("ALAC 需要 kuki 魔数 cookie")?;
    let channels = d.channels as usize;
    ensure!(channels > 0, "CAF 通道数为 0");

    // ALACSpecificConfig: frameLength, compatVer, bitDepth, pb, mb, kb, channels...
    let bit_depth = if cookie.len() > 5 { cookie[5] as u32 } else { d.bits_per_channel };
    let total_frames = pakt.num_valid_frames.max(
        pakt.packets.iter().map(|p| p.start_frame + p.frames as u64).max().unwrap_or(0),
    ) as usize;

    let mut params = symphonia::core::codecs::CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_ALAC)
        .with_sample_rate(d.sample_rate.round() as u32)
        .with_bits_per_sample(if bit_depth == 0 { 16 } else { bit_depth })
        .with_n_frames(total_frames as u64)
        .with_extra_data(cookie.clone().into_boxed_slice());

    let make_decoder = || -> Result<Box<dyn Decoder>> {
        symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .context("创建 ALAC 解码器失败")
    };

    let mut out = vec![0i32; total_frames * channels];
    let shift = 32u32.saturating_sub(if bit_depth == 0 { 16 } else { bit_depth });

    // 按帧数把包表切成若干组，组间并行（ALAC 帧彼此独立，可安全并行）
    let target = (threads.max(1) * 4).max(1);
    let total_pkt_frames: u64 = pakt.packets.iter().map(|p| p.frames as u64).sum();
    let per_group = (total_pkt_frames as usize / target).max(1);
    let mut groups: Vec<(usize, usize, u64, u64)> = Vec::new(); // (首个包, 包数, 起始帧, 帧数)
    let mut cur = (0usize, 0usize, 0u64, 0u64);
    for (i, p) in pakt.packets.iter().enumerate() {
        if cur.1 > 0 && cur.3 as usize >= per_group {
            groups.push(cur);
            cur = (i, 0, p.start_frame, 0);
        }
        if cur.1 == 0 {
            cur = (i, 0, p.start_frame, 0);
        }
        cur.1 += 1;
        cur.3 += p.frames as u64;
    }
    if cur.1 > 0 {
        groups.push(cur);
    }

    // 把输出缓冲按组切分
    let mut slices: Vec<&mut [i32]> = Vec::with_capacity(groups.len());
    let mut rest: &mut [i32] = &mut out;
    for g in &groups {
        let want = (g.3 as usize * channels).min(rest.len());
        let (head, tail) = rest.split_at_mut(want);
        slices.push(head);
        rest = tail;
    }

    let data = &caf.data;
    slices
        .into_par_iter()
        .zip(groups.into_par_iter())
        .for_each(|(dst, (first, count, _start_frame, _frames))| {
            let mut decoder = match make_decoder() {
                Ok(d) => d,
                Err(_) => return,
            };
            let mut written = 0usize;
            for idx in first..first + count {
                let p = pakt.packets[idx];
                if p.offset + p.len > data.len() {
                    break;
                }
                let packet = Packet::new_from_slice(0, p.start_frame, p.frames as u64, &data[p.offset..p.offset + p.len]);
                let decoded = match decoder.decode(&packet) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                let frames = p.frames as usize;
                let mut sbuf = SampleBuffer::<i32>::new(frames as u64, *decoded.spec());
                sbuf.copy_interleaved_ref(decoded);
                let src = sbuf.samples();
                let n = src.len().min(dst.len().saturating_sub(written));
                if shift == 0 {
                    dst[written..written + n].copy_from_slice(&src[..n]);
                } else {
                    for i in 0..n {
                        dst[written + i] = src[i] >> shift;
                    }
                }
                written += n;
            }
        });

    // 与 AAC 同一条规则：按 pakt 裁掉 priming/尾部填充，保持与 Logic 的时间轴一致
    apply_packet_window(&mut out, channels, pakt.priming_frames as i64, pakt.num_valid_frames);
    let frames = out.len() / channels;

    Ok(AudioData {
        rate: d.sample_rate.round() as u32,
        channels,
        bits: if bit_depth == 0 { d.bits_per_channel } else { bit_depth },
        frames,
        samples: out,
    })
}

/// 供其它模块参考：把任意 symphonia 缓冲区转成 (位深, 是否浮点)
pub fn describe_buffer(buf: &AudioBufferRef) -> (u32, bool) {
    match buf {
        AudioBufferRef::U8(_) | AudioBufferRef::S8(_) => (8, false),
        AudioBufferRef::U16(_) | AudioBufferRef::S16(_) => (16, false),
        AudioBufferRef::U24(_) | AudioBufferRef::S24(_) => (24, false),
        AudioBufferRef::U32(_) | AudioBufferRef::S32(_) => (32, false),
        AudioBufferRef::F32(_) | AudioBufferRef::F64(_) => (32, true),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 拼一个最小可用的 LPCM CAF：desc + data（data 块前 4 字节是 edit count）
    fn make_caf(rate: f64, bits: u32, flags: u32, channels: u32, pcm: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"caff");
        out.extend_from_slice(&1u16.to_be_bytes()); // version
        out.extend_from_slice(&0u16.to_be_bytes()); // flags

        let mut desc = Vec::new();
        desc.extend_from_slice(&rate.to_be_bytes());
        desc.extend_from_slice(b"lpcm");
        desc.extend_from_slice(&flags.to_be_bytes());
        desc.extend_from_slice(&0u32.to_be_bytes()); // bytes_per_packet
        desc.extend_from_slice(&0u32.to_be_bytes()); // frames_per_packet
        desc.extend_from_slice(&channels.to_be_bytes());
        desc.extend_from_slice(&bits.to_be_bytes());
        out.extend_from_slice(b"desc");
        out.extend_from_slice(&(desc.len() as i64).to_be_bytes());
        out.extend_from_slice(&desc);

        let mut data = Vec::new();
        data.extend_from_slice(&0u32.to_be_bytes()); // edit count
        data.extend_from_slice(pcm);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as i64).to_be_bytes());
        out.extend_from_slice(&data);
        out
    }

    fn decode_bytes(bytes: &[u8]) -> AudioData {
        let parsed = parse(bytes).expect("解析 CAF 失败");
        decode(&parsed, 1).expect("解码 CAF 失败")
    }

    /// 关键回归：16 位 LPCM 每一帧后面都还有数据，切片长度 != 2。
    /// 旧实现把 `&data[off..]` 直接 try_into::<[u8;2]>()，除最后一个采样外全部 panic。
    #[test]
    fn lpcm16_interleaved_no_panic() {
        let values: [i16; 6] = [0, 1, -1, 32767, -32768, 12345];
        let mut pcm = Vec::new();
        for v in values {
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let a = decode_bytes(&make_caf(44100.0, 16, 0, 2, &pcm));
        assert_eq!(a.frames, 3);
        assert_eq!(a.channels, 2);
        assert_eq!(a.bits, 16);
        assert_eq!(a.samples, vec![0, 1, -1, 32767, -32768, 12345]);
    }

    #[test]
    fn lpcm16_big_endian() {
        let values: [i16; 4] = [258, -258, 1, -1];
        let mut pcm = Vec::new();
        for v in values {
            pcm.extend_from_slice(&v.to_be_bytes());
        }
        let a = decode_bytes(&make_caf(48000.0, 16, 0x2, 1, &pcm));
        assert_eq!(a.frames, 4);
        assert_eq!(a.samples, vec![258, -258, 1, -1]);
    }

    #[test]
    fn lpcm24_signed_extension() {
        // +1 = FF FF 01? 不，24 位小端 +1 = 01 00 00；-1 = FF FF FF
        let pcm: Vec<u8> = vec![0x01, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x80];
        let a = decode_bytes(&make_caf(44100.0, 24, 0, 1, &pcm));
        assert_eq!(a.bits, 24);
        assert_eq!(a.samples, vec![1, -1, -8388608]);
    }

    #[test]
    fn lpcm8_is_signed() {
        let pcm: Vec<u8> = vec![0x00, 0x7F, 0x80, 0xFF];
        let a = decode_bytes(&make_caf(22050.0, 8, 0, 1, &pcm));
        assert_eq!(a.bits, 8);
        assert_eq!(a.samples, vec![0, 127, -128, -1]);
    }

    #[test]
    fn lpcm32_int() {
        let values: [i32; 3] = [0, i32::MAX, i32::MIN];
        let mut pcm = Vec::new();
        for v in values {
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let a = decode_bytes(&make_caf(44100.0, 32, 0, 1, &pcm));
        assert_eq!(a.bits, 32);
        assert_eq!(a.samples, values.to_vec());
    }

    #[test]
    fn lpcm32_float_scaled_to_24bit() {
        let values: [f32; 3] = [0.0, 0.5, -1.0];
        let mut pcm = Vec::new();
        for v in values {
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let a = decode_bytes(&make_caf(44100.0, 32, 0x1, 1, &pcm));
        assert_eq!(a.bits, 24);
        assert_eq!(a.samples, vec![0, 4194304, -8388608]);
    }

    /// data 块尾部多出半帧（截断/填充）时，只取完整帧，不能越界读。
    #[test]
    fn lpcm_truncated_tail_is_ignored() {
        let pcm: Vec<u8> = vec![0x01, 0x00, 0x02, 0x00, 0x03];
        let a = decode_bytes(&make_caf(44100.0, 16, 0, 1, &pcm));
        assert_eq!(a.frames, 2);
        assert_eq!(a.samples, vec![1, 2]);
    }

    /// 非交错（每声道连续存放）布局
    #[test]
    fn lpcm_non_interleaved() {
        let mut pcm = Vec::new();
        for v in [10i16, 20, 30] {
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        for v in [-10i16, -20, -30] {
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let a = decode_bytes(&make_caf(44100.0, 16, 0x20, 2, &pcm));
        assert_eq!(a.frames, 3);
        assert_eq!(a.samples, vec![10, -10, 20, -20, 30, -30]);
    }

    /// 真实 Logic 文件里的 kuki（MPEG-4 ESDS，39 字节，AAC-LC / 44.1k / mono）
    const REAL_ESDS: [u8; 39] = [
        0x03, 0x80, 0x80, 0x80, 0x22, 0x00, 0x00, 0x00, 0x04, 0x80, 0x80, 0x80, 0x14,
        0x40, 0x15, 0x00, 0x18, 0x00, 0x00, 0x03, 0x6e, 0x10, 0x00, 0x01, 0xf4, 0x00,
        0x05, 0x80, 0x80, 0x80, 0x02, 0x12, 0x08, 0x06, 0x80, 0x80, 0x80, 0x01, 0x02,
    ];

    #[test]
    fn asc_is_extracted_from_esds() {
        // 05 描述符里就是 AudioSpecificConfig：0x12 0x08 = AAC-LC / 44.1k / 单声道
        assert_eq!(asc_from_cookie(&REAL_ESDS).unwrap(), vec![0x12, 0x08]);
    }

    #[test]
    fn asc_accepts_bare_and_dsi_only_cookies() {
        assert_eq!(asc_from_cookie(&[0x12, 0x10]).unwrap(), vec![0x12, 0x10]);
        let dsi_only = [0x05, 0x80, 0x80, 0x80, 0x02, 0x12, 0x08];
        assert_eq!(asc_from_cookie(&dsi_only).unwrap(), vec![0x12, 0x08]);
        assert!(asc_from_cookie(&[]).is_err());
    }

    /// 真实 Logic AAC 文件（Chinese Kit，4 个包），验证 AAC 解码与 priming 裁剪。
    #[test]
    fn aac_lc_mono_decodes_and_trims_priming() {
        let bytes = include_bytes!("../../tests/data/aac_lc_mono.caf");
        let caf = parse(bytes).expect("解析 CAF");
        assert_eq!(caf.codec(), CafCodec::Aac);
        let a = decode(&caf, 1).expect("解码 AAC");
        // 4 包 × 1024 帧，priming 2112 → 1984
        assert_eq!(a.frames, 1984);
        assert_eq!(a.channels, 1);
        assert_eq!(a.bits, 16);
        let peak = a.samples.iter().map(|s| s.abs()).max().unwrap();
        assert!(peak > 100, "不该是静音，峰值 {peak}");
    }

    #[test]
    fn packet_window_trims_both_ends() {
        let mut v: Vec<i32> = (0..10).collect();
        apply_packet_window(&mut v, 1, 2, 5);
        assert_eq!(v, vec![2, 3, 4, 5, 6]);
        let mut v: Vec<i32> = (0..6).collect();
        apply_packet_window(&mut v, 2, 1, 0); // valid=0 表示不裁尾部
        assert_eq!(v, vec![2, 3, 4, 5]);
        let mut v: Vec<i32> = (0..4).collect();
        apply_packet_window(&mut v, 1, 0, 0); // 什么都不裁
        assert_eq!(v, vec![0, 1, 2, 3]);
    }

    /// 解码前估算体积：AAC 走包表的 valid_frames，LPCM 按 data 字节数算
    /// 回归：`data` 排在 `pakt` 之前是常态（Logic 和 ffmpeg 都这么写）。
    ///
    /// 旧实现遇到 `data` 就 `break`，读不到 `valid_frames`，只能按压缩比瞎猜，
    /// 把 66 MB 的 ALAC 估成 2196 MB。门控据此判定「一个音色要 2 GB」，
    /// 于是整批音色排队等额度 —— 用户看到的就是 CPU 0%、五个音色同时不动。
    #[test]
    fn estimate_reads_pakt_that_follows_data() {
        let mut out = Vec::new();
        out.extend_from_slice(b"caff");
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());

        let mut desc = Vec::new();
        desc.extend_from_slice(&44100f64.to_be_bytes());
        desc.extend_from_slice(b"alac");
        desc.extend_from_slice(&0u32.to_be_bytes());
        desc.extend_from_slice(&4096u32.to_be_bytes()); // bytes_per_packet
        desc.extend_from_slice(&4096u32.to_be_bytes()); // frames_per_packet
        desc.extend_from_slice(&2u32.to_be_bytes()); // channels
        desc.extend_from_slice(&16u32.to_be_bytes()); // bits
        out.extend_from_slice(b"desc");
        out.extend_from_slice(&(desc.len() as i64).to_be_bytes());
        out.extend_from_slice(&desc);

        // data 在前
        let data = vec![0u8; 4096];
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as i64).to_be_bytes());
        out.extend_from_slice(&data);

        // pakt 在 data 之后：2 个包，1,000,000 有效帧
        let mut pakt = Vec::new();
        pakt.extend_from_slice(&2u64.to_be_bytes());
        pakt.extend_from_slice(&1_000_000u64.to_be_bytes());
        pakt.extend_from_slice(&0i32.to_be_bytes());
        pakt.extend_from_slice(&0i32.to_be_bytes());
        pakt.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(b"pakt");
        out.extend_from_slice(&(pakt.len() as i64).to_be_bytes());
        out.extend_from_slice(&pakt);

        let path = std::env::temp_dir().join(format!(
            "exs2sfz-pakt-after-data-{}.caf",
            std::process::id()
        ));
        std::fs::write(&path, &out).unwrap();
        let (audio, file) = estimate_bytes(&path).expect("能估算 ALAC 的 CAF");
        assert_eq!(
            audio,
            1_000_000 * 2 * 4,
            "应该用 pakt 里的 1,000,000 有效帧（立体声 i32 = 8 字节/帧）"
        );
        assert_eq!(file, out.len() as u64);
        let _ = std::fs::remove_file(&path);
    }

    /// 连包表都没有时宁可估大：估小了门控会放行过量解码，把机器打进 swap。
    #[test]
    fn estimate_never_underestimates_without_pakt() {
        let mut out = Vec::new();
        out.extend_from_slice(b"caff");
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        let mut desc = Vec::new();
        desc.extend_from_slice(&44100f64.to_be_bytes());
        desc.extend_from_slice(b"aac ");
        desc.extend_from_slice(&0u32.to_be_bytes());
        desc.extend_from_slice(&0u32.to_be_bytes());
        desc.extend_from_slice(&1024u32.to_be_bytes());
        desc.extend_from_slice(&2u32.to_be_bytes());
        desc.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"desc");
        out.extend_from_slice(&(desc.len() as i64).to_be_bytes());
        out.extend_from_slice(&desc);
        let data = vec![7u8; 100_000];
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as i64).to_be_bytes());
        out.extend_from_slice(&data);

        let path = std::env::temp_dir().join(format!(
            "exs2sfz-no-pakt-{}.caf",
            std::process::id()
        ));
        std::fs::write(&path, &out).unwrap();
        let (audio, file) = estimate_bytes(&path).expect("能估算");
        assert!(
            audio >= file * 4,
            "没有包表时必须保守高估，实际 {audio} vs 文件 {file}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn estimate_bytes_reads_headers_only() {
        let p = Path::new("tests/data/aac_lc_mono.caf");
        let (audio, file) = estimate_bytes(p).expect("能估算 AAC 的 CAF");
        assert!(file > 0);
        assert!(audio >= 4 * 1024, "音频字节数估得太小: {audio}");

        // 造一个 16bit 单声道 LPCM，1000 帧
        let mut pcm = Vec::new();
        for i in 0..1000i16 {
            pcm.extend_from_slice(&i.to_le_bytes());
        }
        let bytes = make_caf(44100.0, 16, 0, 1, &pcm);
        let path = std::env::temp_dir().join(format!("exs2sfz-est-{}.caf", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let (audio, file) = estimate_bytes(&path).expect("能估算 LPCM 的 CAF");
        assert_eq!(audio, 1000 * 4);
        assert_eq!(file, bytes.len() as u64);
        let _ = std::fs::remove_file(&path);
    }
}
