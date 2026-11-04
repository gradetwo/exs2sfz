//! 交错 PCM 字节 → i32 采样（按原始位深）。
//!
//! WAV / AIFF 都只需要这一件事，差别只在字节序、有无符号和编码类型，
//! 所以抽出来共用，避免两处各写一遍再各自出错。

use crate::audio::AudioData;

/// 采样在文件里的表示方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmKind {
    /// 有符号整数，小端
    SignedLe,
    /// 有符号整数，大端
    SignedBe,
    /// 无符号整数（WAV 的 8 位就是这种，静音是 128）
    Unsigned,
    /// 32/64 位浮点，小端
    FloatLe,
    /// 32/64 位浮点，大端
    FloatBe,
    /// A-law
    ALaw,
    /// µ-law
    MuLaw,
}

/// 把原始字节解成交错 i32 采样。
///
/// `bits` 是**有效位深**（可能是 20、24，容器里按 3 字节存），浮点会归一到 24 位量程，
/// 与 CAF 的 LPCM 解码保持同一约定，这样下游写 FLAC 时位深不会被写错。
pub fn decode(
    data: &[u8],
    frames: usize,
    channels: usize,
    bits: u32,
    kind: PcmKind,
) -> Vec<i32> {
    let width = ((bits as usize).div_ceil(8)).max(1);
    let frame_bytes = width * channels;
    let mut out = vec![0i32; frames * channels];
    if channels == 0 || frame_bytes == 0 {
        return out;
    }

    match kind {
        PcmKind::Unsigned => {
            // 只有 8 位会走这里：0..255 以 128 为零点
            for (i, o) in out.iter_mut().enumerate() {
                let off = i * width;
                if let Some(b) = data.get(off) {
                    *o = *b as i32 - 128;
                }
            }
        }
        PcmKind::SignedLe | PcmKind::SignedBe => {
            let be = kind == PcmKind::SignedBe;
            for (i, o) in out.iter_mut().enumerate() {
                let off = i * width;
                let Some(b) = data.get(off..off + width) else {
                    continue;
                };
                *o = match width {
                    1 => b[0] as i8 as i32,
                    2 => {
                        let a = [b[0], b[1]];
                        (if be { i16::from_be_bytes(a) } else { i16::from_le_bytes(a) }) as i32
                    }
                    3 => {
                        let v = if be {
                            ((b[0] as i32) << 16) | ((b[1] as i32) << 8) | b[2] as i32
                        } else {
                            ((b[2] as i32) << 16) | ((b[1] as i32) << 8) | b[0] as i32
                        };
                        (v << 8) >> 8
                    }
                    4 => {
                        let a = [b[0], b[1], b[2], b[3]];
                        if be { i32::from_be_bytes(a) } else { i32::from_le_bytes(a) }
                    }
                    _ => {
                        let mut a = [0u8; 8];
                        a.copy_from_slice(b);
                        let v = if be { i64::from_be_bytes(a) } else { i64::from_le_bytes(a) };
                        (v >> 32) as i32
                    }
                };
            }
        }
        PcmKind::FloatLe | PcmKind::FloatBe => {
            let be = kind == PcmKind::FloatBe;
            for (i, o) in out.iter_mut().enumerate() {
                let off = i * width;
                let Some(b) = data.get(off..off + width) else {
                    continue;
                };
                let f = if width == 4 {
                    let a = [b[0], b[1], b[2], b[3]];
                    (if be { f32::from_be_bytes(a) } else { f32::from_le_bytes(a) }) as f64
                } else if width == 8 {
                    let mut a = [0u8; 8];
                    a.copy_from_slice(b);
                    if be { f64::from_be_bytes(a) } else { f64::from_le_bytes(a) }
                } else {
                    0.0
                };
                *o = (f * 8388608.0).clamp(-8388608.0, 8388607.0) as i32;
            }
        }
        PcmKind::ALaw | PcmKind::MuLaw => {
            for (i, o) in out.iter_mut().enumerate() {
                let Some(b) = data.get(i) else { continue };
                *o = if kind == PcmKind::ALaw {
                    alaw_decode(*b) as i32
                } else {
                    mulaw_decode(*b) as i32
                };
            }
        }
    }
    out
}

fn alaw_decode(a: u8) -> i16 {
    let a = a ^ 0x55;
    let mut t = (a & 0x0f) as i32;
    let seg = ((a & 0x70) >> 4) as i32;
    if seg == 0 {
        t = (t << 4) + 8;
    } else {
        t = ((t << 4) + 0x108) << (seg - 1);
    }
    if a & 0x80 != 0 {
        t as i16
    } else {
        (-t) as i16
    }
}

fn mulaw_decode(u: u8) -> i16 {
    let u = !u;
    let sign = u & 0x80;
    let exp = ((u >> 4) & 0x07) as i32;
    let mant = (u & 0x0f) as i32;
    let t = (((mant << 3) + 0x84) << exp) - 0x84;
    if sign != 0 {
        (-t) as i16
    } else {
        t as i16
    }
}

/// 组装 AudioData：浮点统一报 24 位（已归一到 24 位量程），整数报有效位深。
pub fn build(rate: u32, channels: usize, bits: u32, kind: PcmKind, samples: Vec<i32>) -> AudioData {
    let channels = channels.max(1);
    let frames = samples.len() / channels;
    AudioData {
        rate,
        channels,
        bits: if matches!(kind, PcmKind::FloatLe | PcmKind::FloatBe) {
            24
        } else if matches!(kind, PcmKind::ALaw | PcmKind::MuLaw) {
            16
        } else {
            bits.clamp(8, 32)
        },
        frames,
        samples,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed16_little_and_big_endian_agree() {
        let le = [0x00, 0x80, 0xff, 0x7f]; // -32768, 32767
        assert_eq!(decode(&le, 2, 1, 16, PcmKind::SignedLe), vec![-32768, 32767]);
        let be = [0x80, 0x00, 0x7f, 0xff];
        assert_eq!(decode(&be, 2, 1, 16, PcmKind::SignedBe), vec![-32768, 32767]);
    }

    #[test]
    fn unsigned8_centers_on_128() {
        let d = [0u8, 128, 255];
        assert_eq!(decode(&d, 3, 1, 8, PcmKind::Unsigned), vec![-128, 0, 127]);
    }

    #[test]
    fn signed24_sign_extends() {
        // 0x7FFFFF = +8388607，0x800000 = -8388608，0xFFFFFF = -1
        let d = [0xff, 0xff, 0x7f, 0x00, 0x00, 0x80, 0xff, 0xff, 0xff];
        assert_eq!(
            decode(&d, 3, 1, 24, PcmKind::SignedLe),
            vec![8388607, -8388608, -1]
        );
    }

    #[test]
    fn float_is_normalized_to_24_bits() {
        let d: Vec<u8> = [0.0f32, 0.5, -1.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        assert_eq!(decode(&d, 3, 1, 32, PcmKind::FloatLe), vec![0, 4194304, -8388608]);
    }

    #[test]
    fn truncated_tail_is_silence_not_panic() {
        // 声称 4 帧，只给了 2.5 帧
        let d = [0x01, 0x00, 0x02, 0x00, 0x03];
        let v = decode(&d, 4, 1, 16, PcmKind::SignedLe);
        assert_eq!(v, vec![1, 2, 0, 0]);
    }

    #[test]
    fn alaw_and_mulaw_match_reference_values() {
        // 标准测试向量：0xD5 是 A-law 的 +8，0xFF 是 µ-law 的 0
        assert_eq!(alaw_decode(0xD5), 8);
        assert_eq!(mulaw_decode(0xFF), 0);
        assert_eq!(alaw_decode(0x55), -8);
    }
}
