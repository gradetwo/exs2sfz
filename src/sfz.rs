//! SFZ 文本生成。

use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopMode {
    NoLoop,
    OneShot,
    Continuous,
    /// 循环到松键为止（对应 EXS 的 loopPlayToEndOnRelease）
    Sustain,
}

impl LoopMode {
    fn as_str(&self) -> &'static str {
        match self {
            LoopMode::NoLoop => "no_loop",
            LoopMode::OneShot => "one_shot",
            LoopMode::Continuous => "loop_continuous",
            LoopMode::Sustain => "loop_sustain",
        }
    }
}

/// 乐器级（`<global>` 段）设置
#[derive(Debug, Clone, Default)]
pub struct GlobalSettings {
    /// 振幅包络（EXS 的 ENV1）
    pub amp_env: Option<AmpEnv>,
    /// 滤波器
    pub filter: Option<FilterOut>,
    /// 滤波包络（EXS 的 ENV2）
    pub filter_env: Option<AmpEnv>,
    pub bend_up: i32,
    pub bend_down: i32,
    /// 半音
    pub transpose: i32,
    /// 音分
    pub tune_cents: f64,
    /// -100..100
    pub amp_veltrack: f64,
    /// dB/key
    pub amp_keytrack: f64,
    pub polyphony: i32,
    /// 无法精确映射、只写进注释的说明
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct AmpEnv {
    pub delay: f64,
    pub attack: f64,
    pub hold: f64,
    pub decay: f64,
    /// 0..1
    pub sustain: f64,
    pub release: f64,
    /// 低力度下 attack 更长的量（秒）
    pub vel2attack: f64,
    /// -1..1，SFZ 里写 slope*10
    pub attack_slope: f64,
}

impl AmpEnv {
    pub fn is_default(&self) -> bool {
        self.delay == 0.0
            && self.attack == 0.0
            && self.hold == 0.0
            && self.decay == 0.0
            && self.sustain >= 0.999
            && self.release == 0.0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FilterOut {
    pub kind: &'static str,
    pub cutoff_hz: f64,
    pub resonance_db: f64,
    pub keytrack_cents: f64,
    pub veltrack_cents: f64,
    pub env_depth_cents: f64,
    /// cutoff 已到上限（视为全开）
    pub wide_open: bool,
}

#[derive(Debug, Clone)]
pub struct Region {
    pub sample: String,
    pub key_low: i32,
    pub key_high: i32,
    pub key_center: i32,
    pub vel_low: i32,
    pub vel_high: i32,
    /// 半音+音分的总调音（cents）
    pub tune_cents: f64,
    pub volume_db: f64,
    pub pan: f64,
    pub loop_mode: LoopMode,
    pub loop_start: u32,
    pub loop_end: u32,
    pub loop_crossfade_sec: f64,
    pub pitch_keytrack: bool,
    pub reverse: bool,
    /// 参考原始文件时的偏移（keep 模式）
    pub offset: Option<u32>,
    pub end: Option<u32>,
    /// 分组（用于 <group> 段）
    pub group_id: usize,
    /// 排他组（choke），0 表示无
    pub choke: u8,
    pub comment: String,
    /// 轮循（同一键位有多个 articulation/取样变体时，交替播放而不是叠加）
    pub seq_position: u32,
    pub seq_length: u32,
    /// 松键触发（EXS 的 release trigger）
    pub trigger_release: bool,
    /// 交替循环（EXS loopDirection = 2）
    pub loop_alternate: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GroupInfo {
    pub label: String,
    pub volume_db: f64,
    pub pan: f64,
    pub choke: u8,
    pub polyphony: i32,
    /// 组级包络覆盖（EXS 的 group Env1 偏移），None = 沿用 `<global>`
    pub amp_env: Option<AmpEnv>,
    /// 组级滤波覆盖（EXS 的 group cutoff/resonance 偏移）
    pub cutoff_hz: Option<f64>,
    pub resonance_db: Option<f64>,
}

pub struct SfzDoc {
    pub title: String,
    pub source: String,
    pub comment_lines: Vec<String>,
    pub default_path: String,
    pub groups: Vec<GroupInfo>,
    pub regions: Vec<Region>,
    pub polyphony: i32,
    pub global: GlobalSettings,
}

impl SfzDoc {
    pub fn render(&self, version: &str) -> String {
        let mut s = String::with_capacity(1024 + self.regions.len() * 200);
        let _ = writeln!(s, "// {}.sfz", self.title);
        let _ = writeln!(s, "// 由 exs2sfz {version} 从 Logic Pro EXS24 音色转换");
        let _ = writeln!(s, "// 源文件: {}", self.source);
        for c in &self.comment_lines {
            let _ = writeln!(s, "// {c}");
        }
        let _ = writeln!(
            s,
            "// regions: {} / groups: {}",
            self.regions.len(),
            self.groups.len()
        );
        s.push('\n');

        // 注意：不要同时写 default_path 和带目录的 sample=，否则路径会被拼两次
        if !self.default_path.is_empty() {
            let _ = writeln!(s, "<control>");
            let _ = writeln!(s, "default_path={}", self.default_path);
            s.push('\n');
        }

        let g = &self.global;
        let mut glines: Vec<String> = Vec::new();
        if self.polyphony > 0 {
            glines.push(format!("polyphony={}", self.polyphony));
        }
        if g.transpose != 0 {
            glines.push(format!("transpose={}", g.transpose));
        }
        if g.tune_cents.abs() > 0.01 {
            glines.push(format!("tune={}", fmt_f(g.tune_cents)));
        }
        if g.bend_up > 0 {
            glines.push(format!("bend_up={}", g.bend_up));
        }
        if g.bend_down < 0 {
            glines.push(format!("bend_down={}", g.bend_down));
        }
        if g.amp_veltrack.abs() > 0.01 && g.amp_veltrack < 99.99 {
            glines.push(format!("amp_veltrack={}", fmt_f(g.amp_veltrack)));
        }
        if g.amp_keytrack.abs() > 0.01 {
            glines.push(format!("amp_keytrack={}", fmt_f(g.amp_keytrack)));
        }

        if let Some(env) = &g.amp_env {
            if !env.is_default() {
                glines.push(format!("ampeg_delay={}", fmt_f(env.delay)));
                glines.push(format!("ampeg_attack={}", fmt_f(env.attack)));
                if env.hold > 0.0 {
                    glines.push(format!("ampeg_hold={}", fmt_f(env.hold)));
                }
                glines.push(format!("ampeg_decay={}", fmt_f(env.decay)));
                glines.push(format!("ampeg_sustain={}", fmt_f(env.sustain * 100.0)));
                glines.push(format!("ampeg_release={}", fmt_f(env.release)));
                if env.vel2attack.abs() > 0.0005 {
                    glines.push(format!("ampeg_vel2attack={}", fmt_f(env.vel2attack)));
                }
                if env.attack_slope.abs() > 0.01 {
                    glines.push(format!("ampeg_attack_shape={}", fmt_f(env.attack_slope * 10.0)));
                }
            }
        }

        if let Some(f) = &g.filter {
            glines.push(format!("fil_type={}", f.kind));
            if !f.wide_open {
                glines.push(format!("cutoff={}", fmt_f(f.cutoff_hz)));
            }
            if f.resonance_db > 0.01 {
                glines.push(format!("resonance={}", fmt_f(f.resonance_db)));
            }
            if f.keytrack_cents.abs() > 0.01 {
                glines.push(format!("fil_keytrack={}", fmt_f(f.keytrack_cents)));
            }
            if f.veltrack_cents.abs() > 0.01 {
                glines.push(format!("fil_veltrack={}", fmt_f(f.veltrack_cents)));
            }
        }

        if let Some(env) = &g.filter_env {
            // EXS 的 ENV2 只有在调制矩阵里被路由到 cutoff 时才参与滤波，
            // 否则写 fileg 会把 cutoff 拉到 sustain 电平（常见于 ENV2 全 0 的音色）。
            if g.filter.as_ref().map(|f| f.env_depth_cents.abs() > 0.01).unwrap_or(false)
                && !env.is_default()
            {
                glines.push(format!("fileg_delay={}", fmt_f(env.delay)));
                glines.push(format!("fileg_attack={}", fmt_f(env.attack)));
                if env.hold > 0.0 {
                    glines.push(format!("fileg_hold={}", fmt_f(env.hold)));
                }
                glines.push(format!("fileg_decay={}", fmt_f(env.decay)));
                glines.push(format!("fileg_sustain={}", fmt_f(env.sustain * 100.0)));
                glines.push(format!("fileg_release={}", fmt_f(env.release)));
                if let Some(f) = &g.filter {
                    if f.env_depth_cents.abs() > 0.01 {
                        glines.push(format!("fileg_depth={}", fmt_f(f.env_depth_cents)));
                    }
                }
            }
        }

        if !glines.is_empty() || !g.notes.is_empty() {
            let _ = writeln!(s, "<global>");
            for n in &g.notes {
                let _ = writeln!(s, "// {n}");
            }
            for l in &glines {
                let _ = writeln!(s, "{l}");
            }
            s.push('\n');
        }

        // 按 group 顺序输出，同一 group 的 region 聚在一起
        let mut order: Vec<usize> = self.groups.iter().enumerate().map(|(i, _)| i).collect();
        for r in &self.regions {
            if !order.contains(&r.group_id) {
                order.push(r.group_id);
            }
        }
        for gid in order {
            let regions: Vec<&Region> = self.regions.iter().filter(|r| r.group_id == gid).collect();
            if regions.is_empty() {
                continue;
            }
            let info = self.groups.get(gid).cloned().unwrap_or_default();
            let _ = writeln!(s, "// ---------------- group {gid}");
            let _ = writeln!(s, "<group>");
            if !info.label.is_empty() {
                let _ = writeln!(s, "group_label={}", quote(&info.label));
            }
            if info.choke > 0 {
                let _ = writeln!(s, "group={}", info.choke);
                let _ = writeln!(s, "off_by={}", info.choke);
            }
            if info.polyphony > 0 && info.polyphony < 128 {
                let _ = writeln!(s, "polyphony={}", info.polyphony);
            }
            // 组级包络/滤波覆盖：EXS 的 group offsets，写在 <group> 里作为该组 region 的默认值
            if let Some(env) = &info.amp_env {
                let _ = writeln!(s, "ampeg_delay={}", fmt_f(env.delay));
                let _ = writeln!(s, "ampeg_attack={}", fmt_f(env.attack));
                if env.hold > 0.0 {
                    let _ = writeln!(s, "ampeg_hold={}", fmt_f(env.hold));
                }
                let _ = writeln!(s, "ampeg_decay={}", fmt_f(env.decay));
                let _ = writeln!(s, "ampeg_sustain={}", fmt_f(env.sustain * 100.0));
                let _ = writeln!(s, "ampeg_release={}", fmt_f(env.release));
                if env.vel2attack.abs() > 0.0005 {
                    let _ = writeln!(s, "ampeg_vel2attack={}", fmt_f(env.vel2attack));
                }
            }
            if let Some(c) = info.cutoff_hz {
                let _ = writeln!(s, "cutoff={}", fmt_f(c));
            }
            if let Some(r) = info.resonance_db {
                let _ = writeln!(s, "resonance={}", fmt_f(r));
            }
            s.push('\n');

            for r in regions {
                let mut line = String::with_capacity(240);
                let _ = write!(line, "<region> sample={}", r.sample);
                if let Some(off) = r.offset {
                    let _ = write!(line, " offset={off}");
                }
                if let Some(end) = r.end {
                    let _ = write!(line, " end={end}");
                }
                let _ = write!(line, " lokey={} hikey={}", r.key_low, r.key_high);
                let _ = write!(line, " pitch_keycenter={}", r.key_center);
                let _ = write!(line, " lovel={} hivel={}", r.vel_low, r.vel_high);
                if r.tune_cents.abs() > 0.01 {
                    let _ = write!(line, " tune={}", fmt_f(r.tune_cents));
                }
                // 必须每条都写：group 段不提供 volume 兜底，省略会被当成 0 dB
                let _ = write!(line, " volume={}", fmt_f(r.volume_db));
                if r.pan.abs() > 0.01 {
                    let _ = write!(line, " pan={}", fmt_f(r.pan));
                }
                if !r.pitch_keytrack {
                    let _ = write!(line, " pitch_keytrack=0");
                }
                if r.reverse {
                    let _ = write!(line, " direction=reverse");
                }
                if r.trigger_release {
                    let _ = write!(line, " trigger=release");
                }
                if r.loop_alternate
                    && matches!(r.loop_mode, LoopMode::Continuous | LoopMode::Sustain)
                {
                    let _ = write!(line, " loop_type=alternate");
                }
                if r.seq_length > 1 {
                    let _ = write!(
                        line,
                        " seq_length={} seq_position={}",
                        r.seq_length, r.seq_position
                    );
                }
                if r.loop_mode != LoopMode::NoLoop {
                    let _ = write!(line, " loop_mode={}", r.loop_mode.as_str());
                    if matches!(r.loop_mode, LoopMode::Continuous | LoopMode::Sustain) {
                        let _ = write!(line, " loop_start={} loop_end={}", r.loop_start, r.loop_end);
                        if r.loop_crossfade_sec > 0.0005 {
                            let _ = write!(line, " loop_crossfade={}", fmt_f(r.loop_crossfade_sec));
                        }
                    }
                }
                if !r.comment.is_empty() {
                    let _ = write!(line, " // {}", r.comment);
                }
                let _ = writeln!(s, "{line}");
            }
            s.push('\n');
        }
        s
    }
}

fn fmt_f(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s
    }
}

fn quote(s: &str) -> String {
    if s.contains(' ') || s.contains('=') || s.contains('"') {
        format!("\"{}\"", s.replace('"', "'"))
    } else {
        s.to_string()
    }
}
