//! 转换流水线：EXS -> SFZ + (FLAC/WAV) 采样。
//!
//! 关键性能设计：
//! 1. consolidated 大文件只解码一次，按 zone 的 (start,end) 帧区间切片，避免“每个样本解码整文件”；
//! 2. ALAC 帧互相独立，按包表切块后多线程并行解码；
//! 3. 所有样本的 FLAC 编码 rayon 并行，重复区间自动去重；
//! 4. 跨音色共享已解码音频缓存（带内存预算淘汰）。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::Serialize;

use crate::audio::decode::DecodeOptions;
use crate::audio::flac::{self, FlacEffort};
use crate::audio::memgate::{Gated, MemGate};
use crate::audio;
use crate::exs;
use crate::progress::Slot;
use crate::resolve::{MatchKind, SampleResolver};
use crate::sfz::{self, GroupInfo, LoopMode, Region, SfzDoc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Flac,
    Wav,
    Copy,
}

impl AudioFormat {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "flac" => Some(Self::Flac),
            "wav" => Some(Self::Wav),
            "copy" | "keep" | "none" => Some(Self::Copy),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub out_dir: PathBuf,
    pub format: AudioFormat,
    pub effort: FlacEffort,
    pub threads: usize,
    pub flat: bool,
    pub dry_run: bool,
    pub polyphony: i32,
    /// 写完后再解码一遍，校验帧数与内容完整性
    pub verify: bool,
    /// 同键位多组时用轮循（seq_length/seq_position）而不是叠加
    pub round_robin: bool,
    /// 输出已存在且来源一致时跳过（断点续跑）
    pub skip_existing: bool,
    /// 把 EXS 的 group 排他组写成 SFZ 的 group/off_by（默认开）
    pub choke: bool,
    /// 把包络/滤波器/力度跟踪写进 SFZ 的 global 段（默认开）
    pub instrument_params: bool,
    /// 同时解码的音频内存预算（MB）
    pub mem_budget_mb: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            out_dir: PathBuf::from("sfz_out"),
            format: AudioFormat::Flac,
            effort: FlacEffort::Normal,
            threads: 4,
            flat: false,
            dry_run: false,
            polyphony: 0,
            verify: false,
            round_robin: true,
            skip_existing: false,
            choke: true,
            instrument_params: true,
            mem_budget_mb: 4096,
        }
    }
}

#[derive(Debug, Default, Serialize, Clone)]
pub struct Report {
    pub exs: String,
    pub instrument: String,
    pub out_sfz: String,
    pub zones: usize,
    pub regions: usize,
    pub unique_samples: usize,
    pub decoded_files: usize,
    pub written_bytes: u64,
    pub elapsed_ms: u128,
    pub missing: Vec<String>,
    /// 缺失采样按文件名归类：文件名 -> 被多少个 zone 引用（用来一眼看出「缺的是哪些文件」）
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub missing_files: BTreeMap<String, usize>,
    /// 缺失采样按 EXS 记录的目录归类：一眼看出是「哪个目录整块没装」而不是零散缺文件
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub missing_dirs: BTreeMap<String, usize>,
    pub warnings: Vec<String>,
    pub resolve_stats: BTreeMap<String, usize>,
    pub error: Option<String>,
    /// 因为输出已存在而跳过
    pub skipped: bool,
}

/// 输出目录名注册表：保证并行转换时同名音色不会互相覆盖。
pub struct NameRegistry {
    inner: Mutex<HashMap<String, String>>,
}

impl NameRegistry {
    /// 扫描已有输出目录里的标记文件，支持断点重跑时沿用原目录名。
    pub fn load(out_dir: &Path) -> Self {
        let mut map = HashMap::new();
        if let Ok(rd) = std::fs::read_dir(out_dir) {
            for e in rd.flatten() {
                let marker = e.path().join(".exs2sfz_source");
                if let Ok(src) = std::fs::read_to_string(&marker) {
                    if let Some(name) = e.file_name().to_str() {
                        map.insert(name.to_string(), src.trim().to_string());
                    }
                }
            }
        }
        Self { inner: Mutex::new(map) }
    }

    pub fn reserve(&self, base: &str, source: &str) -> String {
        let mut m = self.inner.lock().unwrap();
        match m.get(base) {
            None => {
                m.insert(base.to_string(), source.to_string());
                base.to_string()
            }
            Some(owner) if owner == source => base.to_string(),
            _ => {
                let mut n = 2;
                loop {
                    let cand = format!("{base}_{n}");
                    match m.get(&cand) {
                        None => {
                            m.insert(cand.clone(), source.to_string());
                            return cand;
                        }
                        Some(owner) if owner == source => return cand,
                        _ => n += 1,
                    }
                }
            }
        }
    }
}

/// 已解码音频缓存：按内存预算淘汰，被引用的 Arc 不会失效。
///
/// 解码前先按文件头估体积、向 `MemGate` 申请额度，避免几个 GB 级 consolidated
/// 文件同时展开——那会让整台机器陷入 swap，表现出来就是“卡住不动”。
pub struct AudioCache {
    inner: Mutex<CacheInner>,
    budget: usize,
    gate: Arc<MemGate>,
}

struct CacheInner {
    cells: HashMap<PathBuf, Arc<Mutex<Option<Arc<Gated>>>>>,
    /// 每条路径当前计入的体积（重复解码同一路径时只算一次）
    sizes: HashMap<PathBuf, usize>,
    order: VecDeque<PathBuf>,
    used: usize,
}

impl AudioCache {
    pub fn new(budget_mb: usize, mem_budget_mb: usize) -> Self {
        let gate = MemGate::new(mem_budget_mb);
        crate::progress::register_gate(&gate);
        // 缓存和门控必须共用同一笔账，而且缓存只能占一半：另一半留给「正在解码的数据」
        // 和「音色正在编码、还没写完的切片」。
        //
        // 若缓存预算大于门控预算，缓存会把额度吃满却永远不淘汰（它的淘汰只看自己的
        // 预算），于是后到的解码全部永久排队 —— 现象和 0.2.4 的「卡住不动」一模一样，
        // 只是这次 CPU 空转的原因从线程池死锁变成了额度被缓存在押。
        let cache_budget = budget_mb
            .saturating_mul(1024 * 1024)
            .min(gate.budget() / 2)
            .max(32 * 1024 * 1024);
        Self {
            inner: Mutex::new(CacheInner {
                cells: HashMap::new(),
                sizes: HashMap::new(),
                order: VecDeque::new(),
                used: 0,
            }),
            budget: cache_budget,
            gate,
        }
    }

    /// 缓存实际生效的上限（MB），供启动时提示
    pub fn cache_budget_mb(&self) -> usize {
        self.budget / (1024 * 1024)
    }

    /// 解码（或取缓存）。返回的 `Arc<Gated>` 只要还有引用，这块内存就一直算在门控账上。
    pub fn get(&self, path: &Path, threads: usize) -> Result<Arc<Gated>> {
        // 快路径：已经解过就直接给。这里只短暂持锁，绝不跨 acquire 调用。
        if let Some(a) = self.lookup(path) {
            return Ok(a);
        }
        let cell = self.cell(path);
        // 同一路径并发解码在这里串行化：后到的线程直接拿前一个的结果
        let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = guard.as_ref() {
            return Ok(a.clone());
        }
        // 未命中：先按文件头估体积、拿许可，再解码。
        // 许可跟着数据走 —— 编码阶段还在引用这块内存，此刻绝不能归还。
        let need = audio::decode::estimate_decode_bytes(path) as usize;
        let permit = self.gate.acquire(need);
        let data = audio::decode::decode_file(path, DecodeOptions { threads })
            .with_context(|| format!("解码采样失败: {}", path.display()))?;
        let arc = Arc::new(Gated::new(data, permit));
        *guard = Some(arc.clone());
        drop(guard);
        self.record(path, arc.bytes());
        Ok(arc)
    }

    fn cell(&self, path: &Path) -> Arc<Mutex<Option<Arc<Gated>>>> {
        // 容忍毒化：某个采样解码时 panic 过，不该让之后所有引用它的音色一起失败
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cells
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    fn lookup(&self, path: &Path) -> Option<Arc<Gated>> {
        let cell = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.cells.get(path)?.clone()
        };
        let guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().cloned()
    }

    pub fn gate(&self) -> &Arc<MemGate> {
        &self.gate
    }

    fn record(&self, path: &Path, bytes: usize) {
        // 单个文件超过缓存一半就不留：它一进来就会把预算吃光，逼得其它音色反复重解码，
        // 而且这种文件通常只被一个音色用到，缓存它没有收益。
        if bytes * 2 > self.budget {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = inner.sizes.remove(path) {
                inner.used = inner.used.saturating_sub(old);
            }
            inner.cells.remove(path);
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = inner.sizes.insert(path.to_path_buf(), bytes) {
            inner.used = inner.used.saturating_sub(old);
        }
        inner.used += bytes;
        inner.order.push_back(path.to_path_buf());
        while inner.used > self.budget {
            let Some(old) = inner.order.pop_front() else { break };
            if let Some(size) = inner.sizes.remove(&old) {
                inner.used = inner.used.saturating_sub(size);
                inner.cells.remove(&old);
            }
        }
    }
}

/// 并行解码一组文件，保持输入顺序返回结果。
///
/// **为什么不用 rayon**：解码前要等内存额度（`MemGate::acquire`），那是一次可能
/// 持续几十秒的阻塞等待。rayon 的 worker 一旦阻塞就无法再偷取任务，几个大文件
/// 同时等就会让整个线程池瘫痪 —— 现象就是「整机 CPU 0%、一批音色同时不动」。
/// 这里改用独立 OS 线程：阻塞在条件变量上的系统线程不消耗 CPU，也不影响任何人。
/// EXS 记录的路径是否落在「Logic 可选附加内容」的安装位置。
///
/// 这些目录由 Logic 的「下载附加内容」单独安装，没装的时候整套采样都不在硬盘上，
/// 表现出来就是几百个 zone 一起「找不到采样」。把它和「库里有、但名字对不上」区分开，
/// 用户才知道该去点下载，而不是怀疑工具。
fn is_optional_content(path: &str) -> bool {
    const PREFIXES: [&str; 4] = [
        "/Library/Application Support/com.apple.musicapps.legacycontent",
        "/Library/Application Support/Logic",
        "/Library/Application Support/GarageBand",
        "/Library/Audio/Apple Loops",
    ];
    PREFIXES.iter().any(|p| path.starts_with(p))
}

/// 把「记录路径 + 文件名」压成一个便于归并的目录（去掉文件名，保留最后两级）。
fn summarize_dir(path: &str, file_name: &str) -> String {
    let dir = path.trim_end_matches('/');
    let dir = if dir.ends_with(file_name) {
        dir.trim_end_matches(file_name).trim_end_matches('/')
    } else {
        dir
    };
    let parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    let n = parts.len();
    if n == 0 {
        return "<未知目录>".to_string();
    }
    // 保留最后两级，够定位又不至于把 /Library/Application Support 这种没信息量的前缀占满屏
    if n >= 2 {
        format!("{}/{}", parts[n - 2], parts[n - 1])
    } else {
        parts[0].to_string()
    }
}

/// 切出 `task` 需要的区间并编码写盘。
///
/// 解出来的整块音频只在这里用一下就被丢弃 —— 这是「内存不再随文件数累积」的关键。
fn encode_task(
    t: &Task,
    audio: Option<&Gated>,
    sample_dir: &Path,
    opts: &Options,
) -> Result<u64> {
    let file = sample_dir.join(format!("{}.{}", t.base, t.ext));
    let Some((s, e)) = t.cut else {
        // Copy 模式：整文件复制，不解码
        std::fs::copy(&t.path, &file)
            .with_context(|| format!("复制失败: {}", t.path.display()))?;
        return Ok(std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0));
    };
    let a = audio.with_context(|| format!("缺少解码数据: {}", t.path.display()))?;
    let slice = a.slice_frames(s as usize, e as usize);
    let bytes = match opts.format {
        AudioFormat::Flac => flac::encode(slice, a.channels, a.bits, a.rate, opts.effort)?,
        _ => flac::write_wav(slice, a.channels, a.bits, a.rate),
    };
    std::fs::write(&file, &bytes)
        .with_context(|| format!("写入失败: {}", file.display()))?;
    if opts.verify && opts.format == AudioFormat::Flac {
        let back = audio::decode::decode_file(&file, DecodeOptions { threads: 1 })?;
        let expect = (e - s) as usize;
        if back.frames != expect {
            anyhow::bail!(
                "校验失败: {} 帧数 {} != 期望 {}",
                file.display(),
                back.frames,
                expect
            );
        }
    }
    Ok(bytes.len() as u64)
}

#[derive(Clone)]
struct Plan {    zone_idx: usize,
    group_id: usize,
    path: Option<PathBuf>,
    match_kind: Option<MatchKind>,
    /// EXS 中记录的绝对帧区间
    start: u32,
    end: u32,
    name_hint: String,
    key: i32,
    vel_low: i32,
    vel_high: i32,
    /// sample 块里记录的长度，探测不到文件头时用它兜底
    declared_frames: u32,
}

struct Task {
    path: PathBuf,
    base: String,
    ext: String,
    /// 需要写出的帧区间（Copy 模式为 None，表示整文件复制）
    cut: Option<(u32, u32)>,
}

pub fn convert_one(
    exs_path: &Path,
    opts: &Options,
    resolver: &SampleResolver,
    cache: &AudioCache,
    names: &NameRegistry,
) -> Result<Report> {
    let started = Instant::now();
    let slot = Slot::begin(
        exs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string(),
    );
    let mut report = Report {
        exs: exs_path.display().to_string(),
        ..Default::default()
    };

    slot.stage("解析 EXS");
    let file = exs::load(exs_path)?;
    // 0 个 zone 的音色转出来是空 SFZ，等于假成功；直接当失败报出来，
    // 免得 892 个音色里混进几个“成功但什么都没有”的结果。
    anyhow::ensure!(
        !file.zones.is_empty() || !file.samples.is_empty(),
        "EXS 里没有任何 zone / sample（文件可能被截断或损坏）"
    );
    report.instrument = file.name.clone();
    report.zones = file.zones.len();
    report.warnings.extend(file.warnings.clone());

    let source_key = std::fs::canonicalize(exs_path)
        .unwrap_or_else(|_| exs_path.to_path_buf())
        .display()
        .to_string();
    let inst_name = names.reserve(&sanitize_component(&file.name, "Instrument"), &source_key);
    let out_root = opts.out_dir.join(&inst_name);
    let sample_dir = if opts.flat { out_root.clone() } else { out_root.join("samples") };
    let sfz_path = out_root.join(format!("{inst_name}.sfz"));
    report.out_sfz = sfz_path.display().to_string();

    if opts.skip_existing && !opts.dry_run && sfz_path.is_file() {
        report.skipped = true;
        report.elapsed_ms = started.elapsed().as_millis();
        return Ok(report);
    }

    let exs_dir = exs_path.parent().unwrap_or(Path::new("."));

    // ---------- 1) 规划：每个 zone 用哪个采样文件的哪个区间 ----------
    slot.stage(format!("定位采样（{} zone）", file.zones.len()));
    let mut plans: Vec<Plan> = Vec::with_capacity(file.zones.len());
    let mut missing: Vec<String> = Vec::new();
    let mut missing_files: BTreeMap<String, usize> = BTreeMap::new();
    let mut missing_dirs: BTreeMap<String, usize> = BTreeMap::new();
    for (i, z) in file.zones.iter().enumerate() {
        // 0xFFFFFFFF 是「这个 zone 没有挂采样」的占位标记（Logic 自己也这么写），
        // 不是「引用了不存在的块」，不该记进缺失统计里。
        if z.sample_index == u32::MAX {
            continue;
        }
        let sample = file.samples.get(z.sample_index as usize);
        let mut resolved_path = None;
        let mut kind = None;

        if let Some(s) = sample {
            let direct = direct_candidate(exs_dir, s);
            if let Some(p) = direct {
                resolved_path = Some(p);
                kind = Some(MatchKind::Exact);
            } else if let Some(hit) = resolver.resolve(exs_dir, s) {
                resolved_path = Some(hit.path);
                kind = Some(hit.kind);
            } else {
                missing.push(format!(
                    "zone {i}: 找不到采样 {:?}（EXS 记录路径: {}{}）",
                    s.file_name,
                    s.file_path,
                    if is_optional_content(&s.file_path) {
                        "；这套属于 Logic 的附加内容（legacy content），未下载时文件本来就不在硬盘上"
                    } else {
                        ""
                    }
                ));
                *missing_files.entry(s.file_name.clone()).or_default() += 1;
                *missing_dirs
                    .entry(summarize_dir(&s.file_path, &s.file_name))
                    .or_default() += 1;
            }
        } else {
            missing.push(format!("zone {i}: 引用了不存在的 sample 块 #{}", z.sample_index));
            *missing_files
                .entry(format!("<sample 块 #{} 越界>", z.sample_index))
                .or_default() += 1;
        }

        plans.push(Plan {
            zone_idx: i,
            group_id: z.group_index as usize,
            path: resolved_path,
            match_kind: kind,
            start: z.start,
            end: if z.end > z.start { z.end } else { 0 },
            name_hint: group_short_name(&file, z.group_index, z),
            key: z.key,
            vel_low: z.vel_low,
            vel_high: z.vel_high,
            declared_frames: sample.map(|s| s.length_frames).unwrap_or(0),
        });
    }
    report.missing = missing;
    for p in &plans {
        if let Some(k) = p.match_kind {
            *report.resolve_stats.entry(k.as_str().to_string()).or_default() += 1;
        }
    }

    // ---------- 2) 只读文件头：拿长度/声道，先不解码 ----------
    // 一个 389 MB 的 bass consolidated 能解出 3.8 GB，把所有文件同时留在内存里，
    // 6 个音色并发就是十几 GB。这里只读 desc/pakt（毫秒级），把长度和区间先定下来，
    // 真正的解码放到第 4 步：一个文件解完立刻切片、编码、释放。
    let unique_paths: Vec<PathBuf> = plans
        .iter()
        .filter_map(|p| p.path.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let meta_map: HashMap<PathBuf, audio::decode::AudioMeta> = unique_paths
        .par_iter()
        .filter_map(|p| audio::decode::probe_meta(p).map(|m| (p.clone(), m)))
        .collect();

    // 统计每个采样文件被多少个 zone 共用（用于识别“没有给出区间”的危险情况）
    let mut file_use: HashMap<PathBuf, usize> = HashMap::new();
    for p in plans.iter().filter_map(|p| p.path.as_ref()) {
        *file_use.entry(p.clone()).or_default() += 1;
    }

    // ---------- 3) 规划切片任务并去重 ----------
    let mut tasks: Vec<Task> = Vec::new();
    let mut task_index: HashMap<(PathBuf, u32, u32), usize> = HashMap::new();
    // zone -> (task, 绝对起, 绝对止)
    let mut region_plan: Vec<Option<(usize, u32, u32)>> = vec![None; plans.len()];
    let mut used_names: BTreeSet<String> = BTreeSet::new();

    for (pi, p) in plans.iter().enumerate() {
        let Some(path) = &p.path else { continue };
        // 长度：文件头 > sample 块自报 > 未知（0）
        let frames = meta_map
            .get(path)
            .map(|m| m.frames as u32)
            .filter(|f| *f > 0)
            .or(Some(p.declared_frames).filter(|f| *f > 0))
            .unwrap_or(0);
        let shared = file_use.get(path).copied().unwrap_or(1);
        if p.start == 0 && p.end == 0 && shared > 1 {
            report.warnings.push(format!(
                "zone {} 没有给出采样区间，但 {} 被 {} 个 zone 共用，无法确定切片，已跳过",
                p.zone_idx,
                path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                shared
            ));
            continue;
        }
        let start = if frames > 0 { p.start.min(frames) } else { p.start };
        let mut end = if p.end == 0 {
            frames
        } else if frames > 0 {
            p.end.min(frames)
        } else {
            p.end
        };
        if end <= start {
            end = if frames > 0 { frames } else { p.end.max(start + 1) };
        }
        if (frames > 0 && start >= frames) || end <= start {
            report.warnings.push(format!(
                "zone {} 的区间 [{}, {}) 超出音频长度 {} 帧，已跳过",
                p.zone_idx, start, end, frames
            ));
            continue;
        }

        // Copy 模式不裁剪，同一个源文件只复制一次
        let key = match opts.format {
            AudioFormat::Copy => (path.clone(), 0u32, frames),
            _ => (path.clone(), start, end),
        };
        let idx = if let Some(i) = task_index.get(&key) {
            *i
        } else {
            let base = unique_name(
                &mut used_names,
                format!(
                    "{:04}_{}_k{}_{}-{}",
                    tasks.len() + 1,
                    p.name_hint,
                    p.key,
                    p.vel_low,
                    p.vel_high
                ),
            );
            let ext = match opts.format {
                AudioFormat::Flac => "flac".to_string(),
                AudioFormat::Wav => "wav".to_string(),
                AudioFormat::Copy => path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("wav")
                    .to_lowercase(),
            };
            tasks.push(Task {
                path: path.clone(),
                base,
                ext,
                cut: match opts.format {
                    AudioFormat::Copy => None,
                    _ => Some((start, end)),
                },
            });
            task_index.insert(key, tasks.len() - 1);
            tasks.len() - 1
        };
        region_plan[pi] = Some((idx, start, end));
    }

    // ---------- 4) 解码 → 切片 → 编码：逐文件，编完即释放 ----------
    let written = AtomicU64::new(0);
    // 哪个 task 真的写出去了。写失败/解码失败的 task 不能再留在 SFZ 里——
    // 否则 SFZ 会指向一个不存在的文件，播放器报的是「找不到文件」而不是「这里没采样」。
    let ok_tasks: Vec<AtomicBool> = tasks.iter().map(|_| AtomicBool::new(false)).collect();
    let mut decode_errors: Vec<(String, String)> = Vec::new();
    let decoded_count: usize;
    if !opts.dry_run {
        std::fs::create_dir_all(&sample_dir)
            .with_context(|| format!("创建目录失败: {}", sample_dir.display()))?;

        // 按文件分组：一个文件解一次，服务它的所有切片
        let mut by_file: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, t) in tasks.iter().enumerate() {
            by_file.entry(t.path.clone()).or_default().push(i);
        }
        let groups: Vec<(PathBuf, Vec<usize>)> = by_file.into_iter().collect();
        // 固定 worker 数，而不是「每个文件一个线程」。
        //
        // 一个音色动辄上千个采样文件，逐文件 spawn 会让同时打开的文件描述符数量跟着
        // 文件数涨，macOS 默认 soft limit 只有 256，跑几十个音色后就会
        // `Too many open files (os error 24)` —— 连写 SFZ 都会失败。
        // worker 数还有第二重意义：它同时就是「同时在内存里的解码缓冲个数」。
        let workers = opts.threads.clamp(1, 8).min(groups.len().max(1));
        let inner_threads = (opts.threads / workers).max(1);

        let done = AtomicUsize::new(0);
        let total = tasks.len();
        let errors: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let next = AtomicUsize::new(0);
        let decoded_n = AtomicUsize::new(0);

        std::thread::scope(|sc| {
            let written = &written;
            let sample_dir = &sample_dir;
            for _ in 0..workers {
                let done = &done;
                let errors = &errors;
                let tasks = &tasks;
                let groups = &groups;
                let next = &next;
                let ok_tasks = &ok_tasks;
                let decoded_n = &decoded_n;
                let slot = slot.clone();
                sc.spawn(move || loop {
                    let gi = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, jobs)) = groups.get(gi) else { break };

                    // Copy 模式只复制文件，完全不需要解码
                    let audio = if tasks[jobs[0]].cut.is_none() {
                        None
                    } else {
                        match cache.get(path, inner_threads) {
                            Ok(a) => {
                                decoded_n.fetch_add(1, Ordering::Relaxed);
                                Some(a)
                            }
                            Err(e) => {
                                let name = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("<未知文件>")
                                    .to_string();
                                errors
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((name, format!("{e:#}")));
                                continue;
                            }
                        }
                    };
                    for &i in jobs {
                        let t = &tasks[i];
                        match encode_task(t, audio.as_deref(), sample_dir, opts) {
                            Ok(n) => {
                                written.fetch_add(n, Ordering::Relaxed);
                                ok_tasks[i].store(true, Ordering::Relaxed);
                            }
                            Err(e) => errors
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push((
                                    path.file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("?")
                                        .to_string(),
                                    format!("{e:#}"),
                                )),
                        }
                        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                        if n.is_multiple_of(16) || n == total {
                            slot.stage(format!("编码 {n}/{total} {}", t.base));
                        }
                    }
                });
            }
        });
        decode_errors = errors.into_inner().unwrap_or_else(|e| e.into_inner());
        decoded_count = decoded_n.load(Ordering::Relaxed);
    } else {
        decoded_count = meta_map.len();
        for (i, t) in tasks.iter().enumerate() {
            ok_tasks[i].store(true, Ordering::Relaxed);
            let frames = t.cut.map(|(s, e)| (e - s) as u64).unwrap_or(0);
            let ch = meta_map.get(&t.path).map(|m| m.channels).unwrap_or(2) as u64;
            written.fetch_add(frames * ch * 3, Ordering::Relaxed);
        }
    }
    for (name, msg) in decode_errors {
        *missing_files.entry(name).or_default() += 1;
        report.missing.push(msg);
    }
    report.decoded_files = decoded_count;
    report.missing_files = missing_files;
    report.missing_dirs = missing_dirs;
    report.written_bytes = written.load(Ordering::Relaxed);
    // 只统计真正写出去的切片：解码/写盘失败的 task 不该算进「写出 N 个采样」
    report.unique_samples = ok_tasks
        .iter()
        .filter(|f| f.load(Ordering::Relaxed))
        .count();

    // ---------- 5) 生成 SFZ ----------
    let mut doc = SfzDoc {
        title: inst_name.clone(),
        source: exs_path.display().to_string(),
        comment_lines: Vec::new(),
        default_path: String::new(),
        groups: Vec::new(),
        regions: Vec::new(),
        polyphony: opts.polyphony,
        global: Default::default(),
    };
    if file.source_format == exs::SourceFormat::Text {
        doc.comment_lines
            .push("源文件为文本格式 EXS（字段解析为尽力而为）".to_string());
    }

    // ---------- 乐器级参数：包络 / 滤波器 / 弯音 / 复音 ----------
    let ip = &file.instrument;
    let mut notes: Vec<String> = Vec::new();
    if ip.volume_db.abs() > 0.05 {
        notes.push(format!(
            "Logic master volume {} dB 未写入（SFZ 里会与 region 音量叠加规则冲突），需要时手动调 volume",
            fmt_num(ip.volume_db)
        ));
    }
    for (i, l) in ip.lfos.iter().enumerate() {
        let routed = ip.mods.iter().any(|m| {
            !m.bypass && m.source == -(12 - i as i32) && m.amount != 0
        });
        if routed {
            notes.push(format!(
                "LFO{} 参与了调制但未写入：EXS 的 rate 是 0..127 曲线索引（raw={}，wave={:?}），\n// 没有可靠标定，按原值手动设 lfo0{}_rate 更安全",
                i + 1,
                l.rate_raw,
                l.wave,
                i + 1
            ));
        }
    }
    if ip.mono_legato {
        notes.push("Mono Legato：SFZ 无 portamento/legato opcode，已用 polyphony=1 近似".to_string());
    }
    doc.polyphony = if opts.polyphony > 0 {
        opts.polyphony
    } else if ip.mono_legato {
        // SFZ 没有 portamento/legato opcode，单音连奏只能用 1 复音近似
        1
    } else {
        ip.polyphony.clamp(0, 99)
    };
    let advanced = opts.instrument_params;
    if !advanced {
        // 只保留与开关无关的说明（master volume 提示）
        notes.retain(|n| n.starts_with("Logic master volume"));
    }
    doc.global = sfz::GlobalSettings {
        amp_env: if advanced { Some(sfz::AmpEnv {
            delay: ip.amp_env.delay_sec,
            attack: ip.amp_env.attack_sec,
            hold: ip.amp_env.hold_sec,
            decay: ip.amp_env.decay_sec,
            sustain: ip.amp_env.sustain,
            release: ip.amp_env.release_sec,
            vel2attack: ip.amp_env.vel2attack_sec,
            attack_slope: ip.amp_env.attack_slope,
        }) } else { None },
        filter: if advanced { ip.filter.as_ref().map(|f| sfz::FilterOut {
            kind: f.sfz_type(),
            cutoff_hz: f.cutoff_hz(),
            resonance_db: f.resonance_db(),
            keytrack_cents: f.keytrack_cents(),
            veltrack_cents: f.veltrack_cents,
            env_depth_cents: f.env_depth_cents,
            wide_open: f.cutoff_raw >= 995,
        }) } else { None },
        filter_env: if advanced { Some(sfz::AmpEnv {
            delay: ip.filter_env.delay_sec,
            attack: ip.filter_env.attack_sec,
            hold: ip.filter_env.hold_sec,
            decay: ip.filter_env.decay_sec,
            sustain: ip.filter_env.sustain,
            release: ip.filter_env.release_sec,
            vel2attack: ip.filter_env.vel2attack_sec,
            attack_slope: ip.filter_env.attack_slope,
        }) } else { None },
        bend_up: ip.bend_up_cents,
        bend_down: ip.bend_down_cents,
        transpose: ip.transpose,
        tune_cents: (ip.coarse_tune * 100 + ip.fine_tune) as f64,
        amp_veltrack: if advanced { ip.amp_veltrack } else { 0.0 },
        amp_keytrack: if advanced { ip.amp_keytrack } else { 0.0 },
        polyphony: 0,
        notes,
    };
    for g in &file.groups {
        // 组级包络/滤波偏移：直接算成该组的绝对值，写进 <group> 段
        let off = g.env_offsets();
        let amp_env = if advanced {
            exs::params::env_with_offset(&ip.raw_env1, &off).map(|e| sfz::AmpEnv {
                delay: e.delay_sec,
                attack: e.attack_sec,
                hold: e.hold_sec,
                decay: e.decay_sec,
                sustain: e.sustain,
                release: e.release_sec,
                vel2attack: e.vel2attack_sec,
                attack_slope: e.attack_slope,
            })
        } else {
            None
        };
        let (cutoff_hz, resonance_db) = if advanced {
            match ip.filter.as_ref() {
                Some(f) => match exs::params::filter_with_offset(f, g.cutoff_offset, g.resonance_offset)
                {
                    Some((c, r)) => (Some(c), Some(r)),
                    None => (None, None),
                },
                None => (None, None),
            }
        } else {
            (None, None)
        };
        doc.groups.push(GroupInfo {
            label: g.name.clone(),
            volume_db: g.gain_db as f64,
            pan: (g.pan as f64 * 2.0).clamp(-100.0, 100.0),
            choke: if opts.choke { g.exclusive } else { 0 },
            polyphony: g.polyphony,
            amp_env,
            cutoff_hz,
            resonance_db,
        });
    }
    if doc.groups.is_empty() {
        doc.groups.push(GroupInfo::default());
    }
    if advanced {
        let bad: Vec<&exs::Group> = file
            .groups
            .iter()
            .filter(|g| g.env_offsets_out_of_range())
            .collect();
        if let Some(g) = bad.first() {
            doc.global.notes.push(format!(
                "{} 个组的包络偏移字段越界（例：{}/{}/{}/{}），已按“未设置”忽略；\
                 Logic 12 会在 release 字段写常量 210，那不是可用的偏移量",
                bad.len(),
                g.env_attack_offset,
                g.env_decay_offset,
                g.env_sustain_offset,
                g.env_release_offset
            ));
        }
        let over = file
            .groups
            .iter()
            .filter(|g| {
                g.env_offsets().any() || g.cutoff_offset != 0 || g.resonance_offset != 0
            })
            .count();
        if over > 0 {
            doc.global.notes.push(format!(
                "{over} 个组带组级包络/滤波偏移，已换算成绝对值写进对应 <group> 段"
            ));
        }
    }

    let mut skipped = 0usize;
    for (pi, p) in plans.iter().enumerate() {
        let Some((task_idx, start, end)) = region_plan[pi] else {
            skipped += 1;
            continue;
        };
        // 规划时算出了区间，但真到写盘时这个采样没成功（解码失败 / 写盘失败）。
        // 留着 region 只会让 SFZ 指向不存在的文件，直接丢掉。
        if !opts.dry_run && !ok_tasks[task_idx].load(Ordering::Relaxed) {
            skipped += 1;
            continue;
        }
        let z = &file.zones[p.zone_idx];
        let t = &tasks[task_idx];
        let sample_rel = if opts.flat {
            format!("{}.{}", t.base, t.ext)
        } else {
            format!("samples/{}.{}", t.base, t.ext)
        };

        let len = end.saturating_sub(start).max(1);

        // SFZ 里 group 段的 opcode 是「默认值」，region 写了同名 opcode 会**覆盖**而不是叠加。
        // EXS 的音量/声像是 group 与 zone 两级相加的，所以这里必须先合计算好，
        // 再由 region 显式写出；group 段不再输出 volume/pan（否则会出现“看着像叠加、
        // 实际被覆盖”的错位，实测差 12 dB）。
        let (g_vol, g_pan) = doc
            .groups
            .get(p.group_id)
            .map(|g| (g.volume_db, g.pan))
            .unwrap_or((0.0, 0.0));
        let (loop_mode, loop_start, loop_end, crossfade) = build_loop(z, start, end);

        let (offset, sfz_end) = match opts.format {
            AudioFormat::Copy => (Some(start), Some(end.saturating_sub(1))),
            _ => (None, None),
        };

        doc.regions.push(Region {
            sample: sample_rel,
            key_low: z.key_low.clamp(0, 127),
            key_high: z.key_high.clamp(0, 127),
            key_center: z.key.clamp(0, 127),
            vel_low: z.vel_low.clamp(1, 127),
            vel_high: z.vel_high.clamp(1, 127),
            tune_cents: (z.coarse_tune * 100 + z.fine_tune) as f64,
            volume_db: g_vol + z.gain_db as f64,
            pan: (g_pan + z.pan as f64 * 2.0).clamp(-100.0, 100.0),
            loop_mode,
            loop_start,
            loop_end,
            loop_crossfade_sec: crossfade,
            pitch_keytrack: z.pitch_tracking,
            reverse: z.reverse,
            offset,
            end: sfz_end,
            group_id: p.group_id.min(doc.groups.len().saturating_sub(1)),
            choke: if opts.choke {
                file.group(z.group_index).map(|g| g.exclusive).unwrap_or(0)
            } else {
                0
            },
            comment: String::new(),
            seq_position: 0,
            seq_length: 0,
            trigger_release: file
                .group(z.group_index)
                .map(|g| g.release_trigger)
                .unwrap_or(false),
            loop_alternate: z.loop_dir == 2,
        });
        let _ = len;
    }

    if opts.round_robin {
        apply_round_robin(&mut doc.regions);
    }
    report.regions = doc.regions.len();
    if skipped > 0 {
        report.warnings.push(format!("{skipped} 个 zone 因采样缺失/区间无效被跳过"));
    }

    if !opts.dry_run {
        slot.stage("写 SFZ");
        std::fs::create_dir_all(&out_root)
            .with_context(|| format!("创建目录失败: {}", out_root.display()))?;
        std::fs::write(&sfz_path, doc.render(env!("CARGO_PKG_VERSION")))
            .with_context(|| format!("写入 SFZ 失败: {}", sfz_path.display()))?;
        let _ = std::fs::write(out_root.join(".exs2sfz_source"), &source_key);
    }

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

/// 同一个键位上出现多个 group 时（例如 Logic 的 `s1`/`s3` 取样变体或 articulation），
/// 直接并列会让播放器把它们同时叠加（音量翻倍、相位打架）。
/// 这里改成轮循：同键位的组依次获得 seq_position，播放器每次只触发其中一个。
fn apply_round_robin(regions: &mut [Region]) {
    use std::collections::BTreeMap;
    let mut by_key: BTreeMap<(i32, i32), Vec<(usize, usize)>> = BTreeMap::new();
    for (i, r) in regions.iter().enumerate() {
        by_key
            .entry((r.key_low, r.key_high))
            .or_default()
            .push((i, r.group_id));
    }
    for (_, items) in by_key {
        let mut groups: Vec<usize> = items.iter().map(|(_, g)| *g).collect();
        groups.sort_unstable();
        groups.dedup();
        if groups.len() < 2 {
            continue;
        }
        let len = groups.len() as u32;
        for (idx, gid) in items {
            let pos = groups.iter().position(|g| *g == gid).unwrap_or(0) as u32 + 1;
            regions[idx].seq_length = len;
            regions[idx].seq_position = pos;
        }
    }
}

fn build_loop(z: &exs::Zone, start: u32, end: u32) -> (LoopMode, u32, u32, f64) {
    let len = end.saturating_sub(start).max(1);
    if z.loop_on && z.loop_end > z.loop_start && z.loop_start >= start {
        let ls = z.loop_start - start;
        let le = z.loop_end - start;
        if le > ls && ls < len {
            let crossfade = (z.loop_crossfade_ms as f64 / 1000.0).min((le - ls) as f64 / 2000.0);
            // EXS 的 "play to end on release" 等价于 SFZ 的 loop_sustain：
            // 松键前一直循环，松键后停止循环并走 release。
            let mode = if z.loop_to_end_on_release {
                LoopMode::Sustain
            } else {
                LoopMode::Continuous
            };
            return (mode, ls, (le - 1).min(len - 1), crossfade);
        }
    }
    if z.one_shot {
        (LoopMode::OneShot, 0, 0, 0.0)
    } else {
        (LoopMode::NoLoop, 0, 0, 0.0)
    }
}

fn direct_candidate(exs_dir: &Path, s: &exs::SampleRef) -> Option<PathBuf> {
    if s.file_path.is_empty() && s.file_name.is_empty() {
        return None;
    }
    // 文本格式：直接给出完整路径
    if s.file_path.contains('/') || s.file_path.contains('\\') {
        let p = PathBuf::from(&s.file_path);
        if p.is_file() {
            return Some(p);
        }
        if !p.is_absolute() {
            let joined = exs_dir.join(&p);
            if joined.is_file() {
                return Some(joined);
            }
        }
    }
    if s.file_path.starts_with('/') {
        let p = PathBuf::from(&s.file_path).join(&s.file_name);
        if p.is_file() {
            return Some(p);
        }
        // macOS 绝对路径在别的机器上不存在时，尝试用末两级目录拼到 exs 目录下
        if let Some(name) = p.file_name() {
            let alt = exs_dir.join(name);
            if alt.is_file() {
                return Some(alt);
            }
        }
    }
    None
}

fn unique_name(used: &mut BTreeSet<String>, base: String) -> String {
    let base = sanitize_component(&base, "sample");
    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2;
    loop {
        let cand = format!("{base}_{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
        n += 1;
    }
}

/// `~Conga Bright Low:tb_basstone` -> `tb_basstone`
fn group_short_name(file: &exs::ExsFile, group_index: u32, z: &exs::Zone) -> String {
    let raw = file
        .group(group_index)
        .map(|g| g.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| z.name.clone());
    let tail = raw.rsplit(':').next().unwrap_or(&raw);
    let tail = tail.trim_start_matches('~').trim();
    let s = sanitize_component(tail, "sample");
    s.chars().take(40).collect()
}

pub fn sanitize_component(s: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_us = false;
    for c in s.chars() {
        if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c);
            last_us = false;
        } else if !last_us && !out.is_empty() {
            out.push('_');
            last_us = true;
        }
    }
    let out = out.trim_matches(|c| c == '_' || c == '.').trim().to_string();
    let out = out.replace("..", ".");
    if out.is_empty() {
        fallback.to_string()
    } else {
        out.chars().take(80).collect()
    }
}

/// 把浮点数格式化得短一些，用于注释
fn fmt_num(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}
