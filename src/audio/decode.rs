//! 统一解码入口：CAF 用自研容器解析 + 并行 ALAC 解码，其它格式交给 symphonia。

use std::fs::File;
use std::path::Path;

use anyhow::{bail, Context, Result};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use super::{aiff, caf, wave, AudioData};

#[derive(Debug, Clone, Copy)]
pub struct DecodeOptions {
    pub threads: usize,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self { threads: 4 }
    }
}

/// 解码一个采样预计要占多少内存（解码后音频 + 原始文件两份同时存在时的峰值）。
///
/// 认不出的格式按「文件体积 × 4」粗估，宁可高估也不要让几个大文件同时把机器打满。
/// 不解码就能拿到的音频元信息。
#[derive(Debug, Clone, Copy)]
pub struct AudioMeta {
    pub frames: u64,
    pub rate: u32,
    pub channels: usize,
    pub bits: u32,
}

/// 只读文件头探测长度。认不出的格式返回 `None`（调用方按「长度未知」处理）。
pub fn probe_meta(path: &Path) -> Option<AudioMeta> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "caf" => {
            let m = caf::probe(path)?;
            Some(AudioMeta {
                frames: m.frames,
                rate: m.rate,
                channels: m.channels.max(1) as usize,
                bits: m.bits,
            })
        }
        "wav" => {
            let m = wave::probe(path).ok()?;
            m.kind()?;
            Some(AudioMeta {
                frames: m.frames(),
                rate: m.rate,
                channels: m.channels.max(1),
                bits: m.bits,
            })
        }
        "aif" | "aiff" | "aifc" => {
            let m = aiff::probe(path).ok()?;
            Some(AudioMeta {
                frames: m.frames,
                rate: m.rate,
                channels: m.channels.max(1),
                bits: m.bits,
            })
        }
        _ => None,
    }
}

pub fn estimate_decode_bytes(path: &Path) -> u64 {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "caf" {
        if let Some((audio, file)) = caf::estimate_bytes(path) {
            return audio.saturating_add(file);
        }
    }
    // WAV/AIFF 能读头：精确算「解码后 i32 缓冲 + 原始文件」两份并存时的峰值
    let meta = match ext.as_str() {
        "wav" => wave::probe(path).ok().map(|m| {
            (
                m.frames() * m.channels as u64 * 4,
                m.channels,
            )
        }),
        "aif" | "aiff" | "aifc" => aiff::probe(path).ok().map(|m| {
            (
                m.frames * m.channels as u64 * 4,
                m.channels,
            )
        }),
        _ => None,
    };
    if let Some((decoded, _)) = meta {
        if decoded > 0 {
            let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            return decoded.saturating_add(file_len);
        }
    }
    match std::fs::metadata(path) {
        Ok(m) => m.len().saturating_mul(4),
        Err(_) => 0,
    }
}

pub fn decode_file<P: AsRef<Path>>(path: P, opts: DecodeOptions) -> Result<AudioData> {
    let path = path.as_ref();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "caf" {
        let bytes = std::fs::read(path).with_context(|| format!("读取失败: {}", path.display()))?;
        let parsed = caf::parse(&bytes).with_context(|| format!("解析 CAF 失败: {}", path.display()))?;
        return caf::decode(&parsed, opts.threads)
            .with_context(|| format!("解码 CAF 失败: {}", path.display()));
    }

    // WAV / AIFF 先走自研解析：symphonia 会因为 SSND 的 blockSize 非 0、
    // 或 RIFF 里某个 chunk 长度越界而整份放弃，而这些文件在 Logic 的库里很常见。
    // 只有自研解不了（ADPCM、MP3 之类）才回退，且把两边的错误都带上，方便排查。
    let own: Option<Result<AudioData>> = match ext.as_str() {
        "wav" => Some(wave::decode(path)),
        "aif" | "aiff" | "aifc" => Some(aiff::decode(path)),
        _ => None,
    };
    if let Some(Ok(data)) = own {
        return Ok(data);
    }
    match decode_with_symphonia(path) {
        Ok(d) => Ok(d),
        Err(e) => {
            if let Some(Err(own_err)) = own {
                bail!(
                    "无法识别音频格式: {}（自研: {}；symphonia: {}）",
                    path.display(),
                    format!("{own_err:#}").lines().next().unwrap_or(""),
                    format!("{e:#}").lines().next().unwrap_or("")
                );
            }
            Err(e)
        }
    }
}

fn decode_with_symphonia(path: &Path) -> Result<AudioData> {
    let mut format = match probe_file(path) {
        Ok(f) => f,
        // symphonia 0.5 的探测逻辑在文件尾部 16 字节内撞到格式标记前缀时会误报 EOF，
        // 这里用“末尾补零的内存流”重试一次，规避该问题。
        Err(_) => probe_padded(path).with_context(|| format!("无法识别音频格式: {}", path.display()))?,
    };

    let track = format
        .default_track()
        .context("音频中没有可解码的轨道")?;
    let track_id = track.id;
    let rate = track.codec_params.sample_rate.unwrap_or(44100);
    let channels = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(2);
    let declared_bits = track.codec_params.bits_per_sample.unwrap_or(0);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .context("创建解码器失败")?;

    let mut out: Vec<i32> = Vec::new();
    let mut bits = 16u32;
    let mut shift = 16u32;
    let mut first = true;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => bail!("读取音频包失败: {e}"),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => bail!("解码失败: {e}"),
        };
        if first {
            let (buf_bits, is_float) = caf::describe_buffer(&decoded);
            // 解码缓冲区常常是 i32（左对齐），真实位深要看容器声明
            bits = if is_float {
                24
            } else if declared_bits > 0 {
                declared_bits
            } else {
                buf_bits
            };
            shift = if is_float { 8 } else { 32u32.saturating_sub(bits.min(32)) };
            first = false;
        }
        let frames = decoded.frames();
        let mut sbuf = SampleBuffer::<i32>::new(frames as u64, *decoded.spec());
        sbuf.copy_interleaved_ref(decoded);
        let src = sbuf.samples();
        if shift == 0 {
            out.extend_from_slice(src);
        } else {
            out.extend(src.iter().map(|s| s >> shift));
        }
    }

    let channels = channels.max(1);
    let frames = out.len() / channels;
    Ok(AudioData {
        rate,
        channels,
        bits,
        frames,
        samples: out,
    })
}

fn hint_for(path: &Path) -> Hint {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    hint
}

fn probe_file(path: &Path) -> Result<Box<dyn symphonia::core::formats::FormatReader>> {
    let file = File::open(path).with_context(|| format!("打开失败: {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = symphonia::default::get_probe().format(
        &hint_for(path),
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    Ok(probed.format)
}

/// 把文件读进内存并在末尾补 64 个 0，绕过探测器的越界读。
fn probe_padded(path: &Path) -> Result<Box<dyn symphonia::core::formats::FormatReader>> {
    let mut data = std::fs::read(path).with_context(|| format!("读取失败: {}", path.display()))?;
    data.extend_from_slice(&[0u8; 64]);
    let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(data)), Default::default());
    let probed = symphonia::default::get_probe().format(
        &hint_for(path),
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    Ok(probed.format)
}
