//! EXS 数据模型（与容器格式无关，文本格式 .exs 也复用）。

use std::collections::BTreeMap;

#[derive(Debug, Default, Clone)]
pub struct ExsFile {
    pub name: String,
    pub zones: Vec<Zone>,
    pub groups: Vec<Group>,
    pub samples: Vec<SampleRef>,
    /// 全局参数（ID -> 原始值），含包络/滤波器等
    pub params: BTreeMap<u32, i32>,
    /// 解析过程中的诊断信息
    pub warnings: Vec<String>,
    pub source_format: SourceFormat,
    /// 乐器级参数（包络/滤波器/弯音/调制矩阵等），来自 type 4 块
    pub instrument: InstrumentParams,
    /// type 7 块的显示名（Logic 用来给鼓件/articulation 命名，块内容为空）
    pub articulation_names: Vec<String>,
    /// 块类型 -> (个数, 总字节数)，用于 `--inspect` 诊断格式版本
    pub block_summary: BTreeMap<u8, (usize, usize)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    #[default]
    Binary,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    LowPass,
    HighPass,
    BandPass,
}

/// EXS 的滤波器（乐器级，全局只有一个）
#[derive(Debug, Clone)]
pub struct Filter {
    pub kind: FilterKind,
    pub poles: u8,
    /// 0..1000 → 0..20 kHz（线性，与 convertWithMoss 的映射一致）
    pub cutoff_raw: i32,
    /// 0..1000 → 0..40 dB
    pub resonance_raw: i32,
    /// 0..1000（1000 = 100%，即每键 100 音分）
    pub keytrack_raw: i32,
    /// 力度对截止频率的调制（音分）
    pub veltrack_cents: f64,
    /// 滤波包络对截止频率的调制深度（音分）
    pub env_depth_cents: f64,
}

impl Filter {
    pub fn cutoff_hz(&self) -> f64 {
        (self.cutoff_raw.clamp(0, 1000) as f64) / 1000.0 * 20_000.0
    }
    pub fn resonance_db(&self) -> f64 {
        (self.resonance_raw.clamp(0, 1000) as f64) / 1000.0 * 40.0
    }
    pub fn keytrack_cents(&self) -> f64 {
        self.keytrack_raw as f64 / 1000.0 * 100.0
    }
    pub fn sfz_type(&self) -> &'static str {
        // SFZ 只支持 1/2/4/6 极；EXS 的 3 极用 4 极近似
        match (self.kind, self.poles) {
            (FilterKind::LowPass, 1) => "lpf_1p",
            (FilterKind::LowPass, 3 | 4) => "lpf_4p",
            (FilterKind::LowPass, _) => "lpf_2p",
            (FilterKind::HighPass, _) => "hpf_2p",
            (FilterKind::BandPass, _) => "bpf_2p",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LfoWave {
    #[default]
    Triangle,
    Sine,
    Square,
    SawUp,
    SawDown,
    Random,
}

impl LfoWave {
    pub fn sfz_name(&self) -> &'static str {
        match self {
            LfoWave::Triangle => "triangle",
            LfoWave::Sine => "sine",
            LfoWave::Square => "square",
            LfoWave::SawUp => "saw",
            LfoWave::SawDown => "saw_down",
            LfoWave::Random => "random",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Lfo {
    /// 0..127 原始值（未标定，故不直接写进 SFZ）
    pub rate_raw: i32,
    pub wave: LfoWave,
    pub fade_raw: i32,
    pub key_trigger: bool,
}

/// EXS 包络（AHDSR）
#[derive(Debug, Clone, Default)]
pub struct Envelope {
    pub delay_sec: f64,
    pub attack_sec: f64,
    pub hold_sec: f64,
    pub decay_sec: f64,
    /// 0..1
    pub sustain: f64,
    pub release_sec: f64,
    /// 低力度下 attack 更长（秒，负值表示高力度 attack 更长）
    pub vel2attack_sec: f64,
    /// -1..1
    pub attack_slope: f64,
}

/// 包络的原始 0..127 参数值。
///
/// 组级「包络偏移」是加在这些**原始参数**上的，不能加在秒上（曲线是四次方，
/// 同 1 个单位在不同区间的秒差差几十倍），所以要把原值留一份。
#[derive(Debug, Clone, Copy, Default)]
pub struct EnvRaw {
    /// 高力度下的 attack（曲线索引）
    pub atk_hi: i32,
    /// 低力度下的 attack（曲线索引），与 atk_hi 的差就是力度对 attack 的调制
    pub atk_lo: i32,
    pub decay: i32,
    pub sustain: i32,
    pub release: i32,
}

#[derive(Debug, Clone)]
pub struct ModSlot {
    pub source: i32,
    pub via: i32,
    pub destination: i32,
    /// -1000..1000
    pub amount: i32,
    pub bypass: bool,
}

/// 乐器级参数解码结果（原始 ID → 可用的物理量）
#[derive(Debug, Clone, Default)]
pub struct InstrumentParams {
    pub volume_db: f64,
    pub pan: f64,
    pub transpose: i32,
    pub coarse_tune: i32,
    pub fine_tune: i32,
    pub polyphony: i32,
    pub mono_legato: bool,
    pub bend_up_cents: i32,
    pub bend_down_cents: i32,
    /// -100..100（力度对音量的调制百分比）
    pub amp_veltrack: f64,
    /// dB/key（SFZ 的 amp_keytrack 单位）
    pub amp_keytrack: f64,
    pub amp_env: Envelope,
    pub filter_env: Envelope,
    /// ENV1 / ENV2 的原始曲线索引（组级偏移用）
    pub raw_env1: EnvRaw,
    pub raw_env2: EnvRaw,
    pub filter: Option<Filter>,
    pub lfos: Vec<Lfo>,
    pub mods: Vec<ModSlot>,
    pub random_sample: bool,
    /// 解析出的参数个数（诊断）
    pub raw_count: usize,
    /// 未能识别的参数 ID
    pub unknown_ids: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct Zone {
    pub name: String,
    /// false = 关闭音高跟随（任何键同音高播放）
    pub pitch_tracking: bool,
    pub one_shot: bool,
    pub reverse: bool,
    /// 根音（原样，用于 pitch_keycenter）
    pub key: i32,
    pub fine_tune: i32,
    pub coarse_tune: i32,
    pub pan: i32,
    pub gain_db: f32,
    pub volume_scale: i32,
    pub key_low: i32,
    pub key_high: i32,
    pub vel_low: i32,
    pub vel_high: i32,
    pub vel_range_on: bool,
    pub start: u32,
    pub end: u32,
    pub loop_start: u32,
    pub loop_end: u32,
    pub loop_crossfade_ms: u32,
    pub loop_tune: i32,
    pub loop_on: bool,
    pub loop_dir: u8,
    /// 等功率交叉淡化（EXS loopOptions bit1）
    pub loop_equal_power: bool,
    /// 松键后继续播到结尾（EXS loopOptions bit2）
    pub loop_to_end_on_release: bool,
    /// Flex Time 速度（0 = 关闭）
    pub flex_speed: i32,
    /// 尾音微调（音分）
    pub tail_tune: i32,
    pub group_index: u32,
    pub sample_index: u32,
    pub output: i32,
}

impl Default for Zone {
    fn default() -> Self {
        Self {
            name: String::new(),
            pitch_tracking: true,
            one_shot: false,
            reverse: false,
            key: 60,
            fine_tune: 0,
            coarse_tune: 0,
            pan: 0,
            gain_db: 0.0,
            volume_scale: 0,
            key_low: 0,
            key_high: 127,
            vel_low: 1,
            vel_high: 127,
            vel_range_on: false,
            start: 0,
            end: 0,
            loop_start: 0,
            loop_end: 0,
            loop_crossfade_ms: 0,
            loop_tune: 0,
            loop_on: false,
            loop_dir: 0,
            loop_equal_power: false,
            loop_to_end_on_release: false,
            flex_speed: 0,
            tail_tune: 0,
            group_index: 0,
            sample_index: 0,
            output: -1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub gain_db: f32,
    pub pan: i32,
    pub polyphony: i32,
    pub exclusive: u8,
    pub mute: bool,
    pub min_vel: i32,
    pub max_vel: i32,
    pub output: i32,
    pub release_trigger: bool,
    pub round_robin_pos: i32,
    pub enable_by_round_robin: bool,
    pub enable_by_note: bool,
    pub start_note: i32,
    pub end_note: i32,
    /// 组内随机选择采样（>0 时启用）
    pub sample_select_random: i32,
    /// 组级滤波器偏移（加到乐器级 0..1000 参数上）
    pub cutoff_offset: i32,
    pub resonance_offset: i32,
    /// 组级包络时间偏移（加到 0..127 参数上）
    pub env_attack_offset: i32,
    pub env_decay_offset: i32,
    pub env_sustain_offset: i32,
    pub env_release_offset: i32,
}

/// 组级包络偏移的四个字段，用来一次性传递
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupEnvOffset {
    pub attack: i32,
    pub decay: i32,
    pub sustain: i32,
    pub release: i32,
}

impl GroupEnvOffset {
    pub fn any(&self) -> bool {
        self.attack != 0 || self.decay != 0 || self.sustain != 0 || self.release != 0
    }
}

impl Group {
    /// 组级包络偏移。
    ///
    /// 字段位置（56/60/64/68，u32）用三份真实音色核对过：
    /// Logic 9/10 时代的 120 字节 group 与 10.4+ 的 140 字节 group 里，
    /// 偏移 80 的 roundRobin(-1)、88/89 的 startNote/endNote(0/127) 都落在同一位置，
    /// 说明两个版本的 group 结构在这段是一致的。
    ///
    /// 但**取值不一定合法**：Logic 12 会把 210（0xD2）写进 release 字段，
    /// 26 个组全是同一个值，而 attack/decay/sustain 都是 0 —— 这不是一个
    /// 0..127 的偏移量，更像是未使用的脏数据。所以这里只接受 -127..=127，
    /// 越界的字段一律当成“未设置”，避免把整条包络算飞。
    pub fn env_offsets(&self) -> GroupEnvOffset {
        let sane = |v: i32| if (-127..=127).contains(&v) { v } else { 0 };
        GroupEnvOffset {
            attack: sane(self.env_attack_offset),
            decay: sane(self.env_decay_offset),
            sustain: sane(self.env_sustain_offset),
            release: sane(self.env_release_offset),
        }
    }

    /// 原始字段里是否存在越界值（用于 `--inspect` 提示）
    pub fn env_offsets_out_of_range(&self) -> bool {
        [
            self.env_attack_offset,
            self.env_decay_offset,
            self.env_sustain_offset,
            self.env_release_offset,
        ]
        .iter()
        .any(|v| !(-127..=127).contains(v))
    }
}

impl Default for Group {
    fn default() -> Self {
        Self {
            name: String::new(),
            gain_db: 0.0,
            pan: 0,
            polyphony: 0,
            exclusive: 0,
            mute: false,
            min_vel: 0,
            max_vel: 127,
            output: 0,
            release_trigger: false,
            round_robin_pos: -1,
            enable_by_round_robin: false,
            enable_by_note: false,
            start_note: 0,
            end_note: 127,
            sample_select_random: 0,
            cutoff_offset: 0,
            resonance_offset: 0,
            env_attack_offset: 0,
            env_decay_offset: 0,
            env_sustain_offset: 0,
            env_release_offset: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SampleRef {
    pub name: String,
    /// EXS 内记录的绝对路径（macOS）
    pub file_path: String,
    /// 文件名
    pub file_name: String,
    /// type 11 块里的书签解析出的完整路径（Logic 12 才有）
    pub bookmark_path: Option<String>,
    pub length_frames: u32,
    pub sample_rate: u32,
    pub bits: u32,
    pub channels: u32,
    /// 样本是否被压缩/合并（consolidated），此时 start/end 是文件内的绝对帧位置
    pub compressed: bool,
    pub data_start: u32,
}

impl ExsFile {
    pub fn group(&self, idx: u32) -> Option<&Group> {
        self.groups.get(idx as usize)
    }
}
