//! FLAC 编码。三种后端，按速度从快到慢自动选择：
//!
//! 1. `libflac` — 动态加载系统 libFLAC（C + NEON/SSE 汇编），最快、体积最小
//! 2. `cli`     — 调用 `flac` 可执行文件（同样内核，多一次进程启动）
//! 3. `builtin` — 纯 Rust flacenc，零依赖兜底
//!
//! 实测差距见 README「编码器基准」；默认 auto 会挑当前机器上最快的那个。

use std::sync::OnceLock;

use anyhow::Result;
use flacenc::component::BitRepr;
use flacenc::error::Verify;

use super::{flac_cli, flac_sys};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlacEffort {
    /// 最快：关闭 LPC 搜索
    Fast,
    /// 默认：与 flacenc 默认一致
    Normal,
    /// 最高压缩
    Best,
}

impl FlacEffort {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "fast" | "0" | "1" | "2" => Some(Self::Fast),
            "normal" | "default" | "3" | "4" | "5" | "6" => Some(Self::Normal),
            "best" | "max" | "7" | "8" => Some(Self::Best),
            _ => None,
        }
    }
}

/// 编码器后端
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// 自动挑最快的可用后端
    Auto,
    /// 动态加载的 libFLAC
    LibFlac,
    /// `flac` 命令行
    Cli,
    /// 内置纯 Rust
    Builtin,
}

impl Backend {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "libflac" | "lib" | "c" => Some(Self::LibFlac),
            "cli" | "flac" | "command" => Some(Self::Cli),
            "builtin" | "rust" | "internal" => Some(Self::Builtin),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::LibFlac => "libflac",
            Self::Cli => "cli",
            Self::Builtin => "builtin",
        }
    }

    /// 把 Auto 解析成具体后端
    fn resolve(self) -> Self {
        match self {
            Self::Auto => {
                if flac_sys::available() {
                    Self::LibFlac
                } else if flac_cli::available() {
                    Self::Cli
                } else {
                    Self::Builtin
                }
            }
            other => other,
        }
    }
}

static ACTIVE: OnceLock<Backend> = OnceLock::new();

/// 由 CLI 参数设定全局后端（进程内只设一次）
pub fn set_backend(b: Backend) {
    let _ = ACTIVE.set(b.resolve());
}

/// 当前实际使用的后端
pub fn active_backend() -> Backend {
    *ACTIVE.get_or_init(|| Backend::Auto.resolve())
}

/// 打印各后端可用性，用于 `--backends`
pub fn backend_report() -> String {
    let lib = if flac_sys::available() {
        "可用（最快）"
    } else {
        "不可用"
    };
    let cli = match flac_cli::find() {
        Some(p) => format!("可用（{p}）"),
        None => "不可用".to_string(),
    };
    format!(
        "libflac  : {lib}\ncli      : {cli}\nbuiltin  : 始终可用（纯 Rust 兜底）\n当前选用 : {}",
        active_backend().name()
    )
}

/// 把交错 i32（原始位深）样本编码为 FLAC 字节流。
pub fn encode(
    samples: &[i32],
    channels: usize,
    bits: u32,
    rate: u32,
    effort: FlacEffort,
) -> Result<Vec<u8>> {
    let bits = bits.clamp(4, 32);
    let channels = channels.max(1);

    // FLAC 对极短信号不友好（最小块 16 帧），用静音补齐，避免子进程 / 编码器报错
    let min_frames = 16usize;
    let frames = samples.len() / channels;
    let padded;
    let src: &[i32] = if frames < min_frames {
        padded = {
            let mut v = samples.to_vec();
            v.resize(min_frames * channels, 0);
            v
        };
        &padded
    } else {
        samples
    };

    // 越界样本钳制：libFLAC 对超出位深的样本是未定义行为
    let max = if bits >= 32 {
        i32::MAX
    } else {
        (1i32 << (bits - 1)) - 1
    };
    let min = if bits >= 32 {
        i32::MIN
    } else {
        -(1i32 << (bits - 1))
    };
    let owned;
    let src = if src.iter().any(|&s| s > max || s < min) {
        owned = src.iter().map(|&s| s.clamp(min, max)).collect::<Vec<_>>();
        &owned[..]
    } else {
        src
    };

    let backend = active_backend();
    let level = flac_sys::level_for_effort(effort);

    let result = match backend {
        Backend::LibFlac => flac_sys::encode(src, channels, bits, rate, level),
        Backend::Cli => flac_cli::encode(src, channels, bits, rate, level),
        _ => return encode_builtin(src, channels, bits, rate, effort),
    };

    match result {
        Ok(bytes) => {
            let mut bytes = bytes;
            normalize_streaminfo(&mut bytes);
            Ok(bytes)
        }
        Err(e) => {
            // 运行时失败（比如库版本不匹配）时退回内置实现，不让整批转换失败
            eprintln!("警告: {backend_name} 编码失败（{e}），本次改用内置编码器", backend_name = backend.name());
            encode_builtin(src, channels, bits, rate, effort)
        }
    }
}

/// 纯 Rust 兜底实现
pub fn encode_builtin(
    samples: &[i32],
    channels: usize,
    bits: u32,
    rate: u32,
    effort: FlacEffort,
) -> Result<Vec<u8>> {
    let mut config = flacenc::config::Encoder::default();
    config.multithread = false;
    match effort {
        FlacEffort::Fast => {
            config.subframe_coding.use_lpc = false;
            config.block_size = 2048;
        }
        FlacEffort::Normal => {}
        FlacEffort::Best => {
            config.subframe_coding.use_lpc = true;
            config.block_size = 4096;
        }
    }
    let config = config
        .into_verified()
        .map_err(|e| anyhow::anyhow!("FLAC 配置无效: {e:?}"))?;

    let source = flacenc::source::MemSource::from_samples(samples, channels, bits as usize, rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| anyhow::anyhow!("FLAC 编码失败: {e:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| anyhow::anyhow!("写出 FLAC 比特流失败: {e:?}"))?;
    let mut out = sink.as_slice().to_vec();
    normalize_streaminfo(&mut out);
    Ok(out)
}

/// flacenc 会把 STREAMINFO 的 min block size 写成最后一帧的块长，
/// 而 libFLAC 对“定长块流”的惯例是 min == max。部分解码器（如 symphonia）依赖这个约定，
/// 遇到 min != max 会按变长块流解析并失败，这里统一修正。
fn normalize_streaminfo(data: &mut [u8]) {
    if data.len() < 12 || &data[0..4] != b"fLaC" {
        return;
    }
    // 第一个元数据块必须是 STREAMINFO（类型 0）
    if data[4] & 0x7F != 0 {
        return;
    }
    let min_block = u16::from_be_bytes([data[8], data[9]]);
    let max_block = u16::from_be_bytes([data[10], data[11]]);
    if min_block != max_block {
        data[8..10].copy_from_slice(&max_block.to_be_bytes());
    }
}

/// 简单 WAV 写出（16/24/32bit PCM），用于 `--format wav`
pub fn write_wav(samples: &[i32], channels: usize, bits: u32, rate: u32) -> Vec<u8> {
    let bytes_per_sample = (bits as usize).div_ceil(8);
    let data_len = samples.len() * bytes_per_sample;
    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * channels as u32 * bytes_per_sample as u32).to_le_bytes());
    out.extend_from_slice(&((channels * bytes_per_sample) as u16).to_le_bytes());
    out.extend_from_slice(&(bits as u16).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for &s in samples {
        match bytes_per_sample {
            1 => out.push(((s >> 24) as u8).wrapping_add(128)),
            2 => out.extend_from_slice(&(s as i16).to_le_bytes()),
            3 => {
                let v = s.to_le_bytes();
                out.extend_from_slice(&v[0..3]);
            }
            _ => out.extend_from_slice(&s.to_le_bytes()),
        }
    }
    out
}
