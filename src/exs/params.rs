//! EXS 乐器级参数（type 4 块）的解码。
//!
//! 参数以「ID → 16 位原始值」存放，不同参数的量纲完全不同：
//! 有的是半音、有的是毫秒、有的是 0..1000 的归一化值、有的是 0..127 的曲线索引。
//! 这里把它们统一换算成物理量（秒 / Hz / dB / 音分），供 SFZ 输出使用。
//!
//! 换算依据：
//! * 包络时间：`sec = 10 * (p/127)^4`。这是 convertWithMoss 用 Logic 参考音色标定出来的
//!   曲线（19→5ms、27→20ms、53→303ms、71→977ms、94→3s、127→10s，误差 <1%）。
//! * 滤波器：cutoff 0..1000 线性映射到 0..20kHz，resonance 0..1000 映射到 0..40dB，
//!   keytrack 1000 = 100%（每键 100 音分）。
//! * 力度灵敏度：`ENV1_VEL_SENS` 范围 -60..0，-60 即 100% 跟随。

use std::collections::BTreeMap;

use super::model::*;

// ---------- 全局 ----------
const MASTER_VOLUME: u32 = 0x07;
const MASTER_PAN: u32 = 0x160;
const VOLUME_KEYSCALE: u32 = 0x08;
const PITCH_BEND_UP: u32 = 0x03;
const PITCH_BEND_DOWN: u32 = 0x04;
const MONO_LEGATO: u32 = 0x0a;
const POLYPHONY_VOICES: u32 = 0x05;
const TRANSPOSE: u32 = 0x2d;
const COARSE_TUNE: u32 = 0x0e;
const FINE_TUNE: u32 = 0x0f;
const RANDOM_SAMPLE_SEL: u32 = 0xa3;

// ---------- 滤波器 ----------
const FILTER1_TOGGLE: u32 = 0x2c;
const FILTER1_TYPE: u32 = 0xf3;
const FILTER1_CUTOFF: u32 = 0x1e;
const FILTER1_RESO: u32 = 0x1d;
const FILTER1_KEYTRACK: u32 = 0x2e;

// ---------- LFO ----------
const LFO1_RATE: u32 = 0x3d;
const LFO1_SHAPE: u32 = 0x3e;
const LFO1_FADE: u32 = 0x3c;
const LFO1_KEY_TRIGGER: u32 = 0x14c;
const LFO2_RATE: u32 = 0x3f;
const LFO2_SHAPE: u32 = 0x40;
const LFO2_FADE: u32 = 0x151;
const LFO2_KEY_TRIGGER: u32 = 0x152;
const LFO3_RATE: u32 = 0xa7;
const LFO3_SHAPE: u32 = 0x158;
const LFO3_FADE: u32 = 0x157;
const LFO3_KEY_TRIGGER: u32 = 0x159;

// ---------- 包络 ----------
const ENV1_DELAY: u32 = 0x16d;
const ENV1_ATK_HI: u32 = 0x52;
const ENV1_ATK_LO: u32 = 0x53;
const ENV1_HOLD: u32 = 0x58;
const ENV1_DECAY: u32 = 0x54;
const ENV1_SUSTAIN: u32 = 0x51;
const ENV1_RELEASE: u32 = 0x55;
const ENV1_ATK_CURVE: u32 = 0x195;
const ENV1_VEL_SENS: u32 = 0x5a;

const ENV2_DELAY: u32 = 0x16c;
const ENV2_ATK_HI: u32 = 0x4c;
const ENV2_ATK_LO: u32 = 0x4d;
const ENV2_HOLD: u32 = 0x38;
const ENV2_DECAY: u32 = 0x4e;
const ENV2_SUSTAIN: u32 = 0x4f;
const ENV2_RELEASE: u32 = 0x50;
const ENV2_ATK_CURVE: u32 = 0x192;

// ---------- 调制矩阵 ----------
/// 槽 1..10 的 ID 是连续的，槽 11 跳到 0x19B
const MOD_SLOTS: [(u32, u32, u32, u32, u32, u32); 11] = [
    // (destination, source, via, amount_low, amount_high, bypass)
    (0xad, 0xae, 0xaf, 0xb0, 0xb1, 0xf4),
    (0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xf5),
    (0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xf6),
    (0xbf, 0xc0, 0xc1, 0xc2, 0xc3, 0xf7),
    (0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xf8),
    (0xcb, 0xcc, 0xcd, 0xce, 0xcf, 0xf9),
    (0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xfa),
    (0xd7, 0xd8, 0xd9, 0xda, 0xdb, 0xfb),
    (0xdd, 0xde, 0xdf, 0xe0, 0xe1, 0xfc),
    (0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xfd),
    (0x19b, 0x19c, 0x19d, 0x19e, 0x19f, 0x1a2),
];

// 调制源 / 目标（与 convertWithMoss 的 EXSModulator 一致）
pub const SRC_VELOCITY: i32 = -3;
pub const SRC_KEY: i32 = -4;
pub const SRC_LFO1: i32 = -12;
pub const SRC_LFO2: i32 = -11;
pub const SRC_LFO3: i32 = -10;
pub const SRC_ENV1: i32 = -13;
pub const SRC_ENV2: i32 = -14;

pub const DST_PITCH: i32 = 6;
pub const DST_FILTER1_CUTOFF: i32 = 8;
pub const DST_FILTER1_RESONANCE: i32 = 9;
pub const DST_VOLUME: i32 = 10;
pub const DST_PAN: i32 = 11;

/// 包络时间参数 → 秒。0..127 映射到 0..10 秒，四次方曲线。
pub fn env_time_sec(p: i32) -> f64 {
    if p <= 0 {
        return 0.0;
    }
    let n = (p.min(127) as f64) / 127.0;
    10.0 * n * n * n * n
}

fn get(p: &BTreeMap<u32, i32>, id: u32) -> Option<i32> {
    p.get(&id).copied()
}

fn get_f(p: &BTreeMap<u32, i32>, id: u32, default: i32) -> f64 {
    get(p, id).unwrap_or(default) as f64
}

pub fn decode(p: &BTreeMap<u32, i32>) -> InstrumentParams {
    let mut out = InstrumentParams {
        raw_count: p.len(),
        ..Default::default()
    };

    out.volume_db = get_f(p, MASTER_VOLUME, 0);
    out.pan = get_f(p, MASTER_PAN, 0) / 100.0;
    out.transpose = get(p, TRANSPOSE).unwrap_or(0);
    out.coarse_tune = get(p, COARSE_TUNE).unwrap_or(0);
    out.fine_tune = get(p, FINE_TUNE).unwrap_or(0);
    out.polyphony = get(p, POLYPHONY_VOICES).unwrap_or(0);
    out.mono_legato = get(p, MONO_LEGATO).unwrap_or(0) > 0;

    let up = get(p, PITCH_BEND_UP).unwrap_or(2).clamp(0, 24);
    out.bend_up_cents = up * 100;
    let down = get(p, PITCH_BEND_DOWN).unwrap_or(-1);
    out.bend_down_cents = if down == -1 { -up * 100 } else { -down.clamp(0, 24) * 100 };

    // ENV1_VEL_SENS: -60..0，-60 = 100% 跟随
    let vel_sens = get(p, ENV1_VEL_SENS).unwrap_or(0).clamp(-60, 0);
    out.amp_veltrack = -(vel_sens as f64) / 60.0 * 100.0;

    // VOLUME_KEYSCALE: 1000 = 100%。SFZ 的 amp_keytrack 单位是 dB/key，
    // 且 100% 键跟踪定义为 1 dB/key（与 convertWithMoss 的 SFZ 输出一致）。
    out.amp_keytrack = get(p, VOLUME_KEYSCALE).unwrap_or(0) as f64 / 1000.0;

    let (env1, raw1) = decode_env(p, 1);
    let (env2, raw2) = decode_env(p, 2);
    out.amp_env = env1;
    out.raw_env1 = raw1;
    out.filter_env = env2;
    out.raw_env2 = raw2;
    out.random_sample = get(p, RANDOM_SAMPLE_SEL).unwrap_or(0) > 0;

    out.mods = MOD_SLOTS
        .iter()
        .filter_map(|(dest, src, via, lo, _hi, bypass)| {
            let d = get(p, *dest)?;
            let s = get(p, *src)?;
            // 目标 0 = Off，源 -1 = Off：都是空槽
            if d == 0 || s == -1 {
                return None;
            }
            Some(ModSlot {
                source: s,
                via: get(p, *via).unwrap_or(-1),
                destination: d,
                amount: get(p, *lo).unwrap_or(0),
                bypass: get(p, *bypass).unwrap_or(0) != 0,
            })
        })
        .collect();

    // 滤波器
    if get(p, FILTER1_TOGGLE).unwrap_or(0) > 0 {
        let type_idx = get(p, FILTER1_TYPE).unwrap_or(0);
        let (kind, poles) = match type_idx {
            0 => (FilterKind::LowPass, 4),
            1 => (FilterKind::LowPass, 3),
            2 => (FilterKind::LowPass, 2),
            3 => (FilterKind::LowPass, 1),
            4 => (FilterKind::HighPass, 2),
            5 => (FilterKind::BandPass, 2),
            _ => (FilterKind::LowPass, 4),
        };
        let mut f = Filter {
            kind,
            poles,
            cutoff_raw: get(p, FILTER1_CUTOFF).unwrap_or(1000),
            resonance_raw: get(p, FILTER1_RESO).unwrap_or(0),
            keytrack_raw: get(p, FILTER1_KEYTRACK).unwrap_or(0),
            veltrack_cents: 0.0,
            env_depth_cents: 0.0,
        };
        // 旧版本用参数，新版本用调制矩阵
        if let Some(m) = modulated(&out.mods, SRC_VELOCITY, DST_FILTER1_CUTOFF) {
            f.veltrack_cents = m as f64 / 1000.0 * 9600.0;
        }
        if let Some(m) = modulated(&out.mods, SRC_ENV2, DST_FILTER1_CUTOFF) {
            f.env_depth_cents = m as f64 / 1000.0 * 9600.0;
        }
        out.filter = Some(f);
    }

    // LFO（rate 无可靠标定，保留原始值）
    out.lfos = vec![
        Lfo {
            rate_raw: get(p, LFO1_RATE).unwrap_or(98),
            wave: wave_of(get(p, LFO1_SHAPE).unwrap_or(0)),
            fade_raw: get(p, LFO1_FADE).unwrap_or(0),
            key_trigger: get(p, LFO1_KEY_TRIGGER).unwrap_or(0) > 0,
        },
        Lfo {
            rate_raw: get(p, LFO2_RATE).unwrap_or(98),
            wave: wave_of(get(p, LFO2_SHAPE).unwrap_or(0)),
            fade_raw: get(p, LFO2_FADE).unwrap_or(0),
            key_trigger: get(p, LFO2_KEY_TRIGGER).unwrap_or(0) > 0,
        },
        Lfo {
            rate_raw: get(p, LFO3_RATE).unwrap_or(98),
            wave: wave_of(get(p, LFO3_SHAPE).unwrap_or(0)),
            fade_raw: get(p, LFO3_FADE).unwrap_or(0),
            key_trigger: get(p, LFO3_KEY_TRIGGER).unwrap_or(0) > 0,
        },
    ];

    // 记录没见过的 ID，便于后续逆向
    out.unknown_ids = p
        .keys()
        .copied()
        .filter(|id| !KNOWN_IDS.contains(id))
        .collect();
    out
}

/// 组级滤波偏移：cutoff / resonance 都是 0..1000 的归一化值，偏移是一个字节（-128..127）。
/// 返回 (cutoff_hz, resonance_db)。
pub fn filter_with_offset(f: &Filter, cutoff_off: i32, reso_off: i32) -> Option<(f64, f64)> {
    if cutoff_off == 0 && reso_off == 0 {
        return None;
    }
    let c = (f.cutoff_raw + cutoff_off).clamp(0, 1000) as f64 / 1000.0 * 20_000.0;
    let r = (f.resonance_raw + reso_off).clamp(0, 1000) as f64 / 1000.0 * 40.0;
    Some((c, r))
}

fn wave_of(v: i32) -> LfoWave {
    match v {
        1 => LfoWave::Sine,
        2 => LfoWave::Square,
        3 => LfoWave::SawUp,
        4 => LfoWave::SawDown,
        5 => LfoWave::Random,
        _ => LfoWave::Triangle,
    }
}

fn modulated(mods: &[ModSlot], src: i32, dst: i32) -> Option<i32> {
    mods.iter()
        .find(|m| !m.bypass && m.source == src && m.destination == dst)
        .map(|m| m.amount)
}

fn decode_env(p: &BTreeMap<u32, i32>, index: u8) -> (Envelope, EnvRaw) {
    let (delay, atk_hi, atk_lo, hold, decay, sustain, release, curve) = if index == 1 {
        (
            ENV1_DELAY, ENV1_ATK_HI, ENV1_ATK_LO, ENV1_HOLD, ENV1_DECAY, ENV1_SUSTAIN,
            ENV1_RELEASE, ENV1_ATK_CURVE,
        )
    } else {
        (
            ENV2_DELAY, ENV2_ATK_HI, ENV2_ATK_LO, ENV2_HOLD, ENV2_DECAY, ENV2_SUSTAIN,
            ENV2_RELEASE, ENV2_ATK_CURVE,
        )
    };
    let hi = get(p, atk_hi).unwrap_or(0);
    let lo = get(p, atk_lo).unwrap_or(hi);
    let raw = EnvRaw {
        atk_hi: hi,
        atk_lo: lo,
        decay: get(p, decay).unwrap_or(0),
        sustain: get(p, sustain).unwrap_or(127),
        release: get(p, release).unwrap_or(0),
    };
    let atk = env_time_sec(raw.atk_hi);
    let atk_low = env_time_sec(raw.atk_lo);
    let env = Envelope {
        delay_sec: env_time_sec(get(p, delay).unwrap_or(0)),
        attack_sec: atk,
        hold_sec: env_time_sec(get(p, hold).unwrap_or(0)),
        decay_sec: env_time_sec(raw.decay),
        sustain: raw.sustain.clamp(0, 127) as f64 / 127.0,
        release_sec: env_time_sec(raw.release),
        vel2attack_sec: atk_low - atk,
        attack_slope: get(p, curve).unwrap_or(0) as i16 as f64 / 99.0,
    };
    (env, raw)
}

/// 把组级偏移加到**原始曲线索引**上再换算。
///
/// 一定要在 0..127 上相加：曲线是 `10*(p/127)^4`，release=0 → 21 是从 0 秒变 0.05 秒，
/// 而 100 → 121 只是 3.1 秒变 7.4 秒，直接加秒会完全错位。
pub fn env_with_offset(base: &EnvRaw, off: &GroupEnvOffset) -> Option<Envelope> {
    if !off.any() {
        return None;
    }
    let atk = env_time_sec(base.atk_hi + off.attack);
    let atk_lo = env_time_sec(base.atk_lo + off.attack);
    Some(Envelope {
        delay_sec: 0.0,
        attack_sec: atk,
        hold_sec: 0.0,
        decay_sec: env_time_sec(base.decay + off.decay),
        sustain: (base.sustain + off.sustain).clamp(0, 127) as f64 / 127.0,
        release_sec: env_time_sec(base.release + off.release),
        vel2attack_sec: atk_lo - atk,
        attack_slope: 0.0,
    })
}

/// 已识别的参数 ID（用于诊断未识别项）
const KNOWN_IDS: &[u32] = &[
    MASTER_VOLUME, MASTER_PAN, VOLUME_KEYSCALE, PITCH_BEND_UP, PITCH_BEND_DOWN, MONO_LEGATO,
    POLYPHONY_VOICES, TRANSPOSE, COARSE_TUNE, FINE_TUNE, RANDOM_SAMPLE_SEL, FILTER1_TOGGLE,
    FILTER1_TYPE, FILTER1_CUTOFF, FILTER1_RESO, FILTER1_KEYTRACK, LFO1_RATE, LFO1_SHAPE,
    LFO1_FADE, LFO1_KEY_TRIGGER, LFO2_RATE, LFO2_SHAPE, LFO2_FADE, LFO2_KEY_TRIGGER, LFO3_RATE,
    LFO3_SHAPE, LFO3_FADE, LFO3_KEY_TRIGGER, ENV1_DELAY, ENV1_ATK_HI, ENV1_ATK_LO, ENV1_HOLD,
    ENV1_DECAY, ENV1_SUSTAIN, ENV1_RELEASE, ENV1_ATK_CURVE, ENV1_VEL_SENS, ENV2_DELAY,
    ENV2_ATK_HI, ENV2_ATK_LO, ENV2_HOLD, ENV2_DECAY, ENV2_SUSTAIN, ENV2_RELEASE, ENV2_ATK_CURVE,
    // 其余已知但暂不映射的
    0x0a, 0x14, 0x48, 0x49, 0xaa, 0x174, 0x186, 0x177, 0x178, 0x179, 0x173, 0x17a, 0x14d,
    0x14e, 0x14f, 0x150, 0x187, 0x153, 0x154, 0x155, 0x156, 0x188, 0x15a, 0x15b, 0x15c,
    0x15d, 0x189, 0x16a, 0x17d, 0x192, 0x5b, 0x6b, 0x59, 0x183, 0x5f, 0xa4, 0x62, 0x61,
    0xa5, 0xab, 0xa6, 0xac, 0x116, 0x11a, 0x16c, 0x4c, 0x4d, 0x38, 0x4e, 0x4f, 0x50, 0x16d,
    0x52, 0x53, 0x58, 0x54, 0x51, 0x55, 0x195, 0x5a, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0xa7,
    0x151, 0x152, 0x157, 0x158, 0x159, 0x14c, 0x2c, 0xf3, 0x1e, 0x1d, 0x2e, 0x07, 0x160,
    0x08, 0x03, 0x04, 0x05, 0x2d, 0x0e, 0x0f, 0xa3, 0x173, 0x17a, 0x177, 0x178, 0x179,
    // 已知但语义未标定（不写进 SFZ，避免映射错误）
    0x4b, 0x5c, 0xfe, 0xad, 0xae, 0xaf, 0xb0, 0xb1, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7,
    0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xbf, 0xc0, 0xc1, 0xc2, 0xc3, 0xc5, 0xc6, 0xc7,
    0xc8, 0xc9, 0xcb, 0xcc, 0xcd, 0xce, 0xcf, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd7,
    0xd8, 0xd9, 0xda, 0xdb, 0xdd, 0xde, 0xdf, 0xe0, 0xe1, 0xe3, 0xe4, 0xe5, 0xe6,
    0xe7, 0x19b, 0x19c, 0x19d, 0x19e, 0x19f, 0xe9, 0xea, 0xeb, 0xec, 0xed, 0xee,
    0xef, 0xf0, 0xf1, 0xf2, 0xb2, 0xb8, 0xbe, 0xc4, 0xca, 0xd0, 0xd6, 0xdc, 0xe2,
    0xe8, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0x1a0, 0x1a1,
    0x1a2,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_global_and_filter() {
        let mut p = BTreeMap::new();
        p.insert(0x05, 32); // polyphony
        p.insert(0x03, 2); // bend up 2 semitones
        p.insert(0x04, -1); // down 与 up 联动
        p.insert(0x5a, -60); // 100% 力度跟随
        p.insert(0x08, 500); // 50% 音量键跟踪
        p.insert(0x2c, 1); // filter on
        p.insert(0xf3, 0); // LP 4pole
        p.insert(0x1e, 500); // cutoff 50%
        p.insert(0x1d, 250); // reso 25%
        p.insert(0x2e, 1000); // 100% keytrack
        p.insert(0x54, 53); // decay = 303ms
        p.insert(0x51, 64); // sustain 50%
        p.insert(0x55, 71); // release = 977ms

        let i = decode(&p);
        assert_eq!(i.polyphony, 32);
        assert_eq!(i.bend_up_cents, 200);
        assert_eq!(i.bend_down_cents, -200);
        assert!((i.amp_veltrack - 100.0).abs() < 0.01);
        assert!((i.amp_keytrack - 0.5).abs() < 0.001);
        assert!((i.amp_env.decay_sec - 0.303).abs() < 0.01);
        assert!((i.amp_env.release_sec - 0.977).abs() < 0.01);
        assert!((i.amp_env.sustain - 64.0 / 127.0).abs() < 1e-6);

        let f = i.filter.expect("filter 应被识别");
        assert_eq!(f.sfz_type(), "lpf_4p");
        assert!((f.cutoff_hz() - 10_000.0).abs() < 1.0);
        assert!((f.resonance_db() - 10.0).abs() < 0.01);
        assert!((f.keytrack_cents() - 100.0).abs() < 0.01);
    }

    #[test]
    fn empty_mod_slots_are_dropped() {
        let mut p = BTreeMap::new();
        p.insert(0xad, 0); // destination Off
        p.insert(0xae, -1); // source Off
        p.insert(0xb3, 8); // dest = filter cutoff
        p.insert(0xb4, -3); // src = velocity
        p.insert(0xb6, 500);
        let i = decode(&p);
        assert_eq!(i.mods.len(), 1);
        assert_eq!(i.mods[0].destination, 8);
        assert_eq!(i.mods[0].source, -3);
    }

    #[test]
    fn envelope_curve_matches_reference_points() {
        // convertWithMoss 用 Logic 参考音色标定的点
        for (p, expect) in [(19, 0.005), (27, 0.020), (53, 0.303), (71, 0.977), (94, 3.0), (127, 10.0)] {
            let got = env_time_sec(p);
            let err = (got - expect).abs() / expect;
            // 四次方曲线是拟合，参考点本身有 ±1% 的读数误差，这里用 3% 容差
            assert!(err < 0.03, "p={p} got={got} expect={expect}");
        }
        assert_eq!(env_time_sec(0), 0.0);
    }
}
