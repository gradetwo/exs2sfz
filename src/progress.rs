//! 进度登记 + 卡顿诊断。
//!
//! 批量转换时用户只看得到“每个音色跑完打一行”，一旦某个音色卡住（大文件解码、
//! 内存吃紧开始 swap、某个采样在慢盘上），屏幕就完全静止，无法判断卡在哪一步。
//!
//! 这里维护一张“当前在跑什么”的表：每个音色登记一个 slot，转换过程中不断更新阶段
//! 文字（解析 / 解码 xxx.caf / 编码 128/536 …）。后台看门狗线程发现“有一段时间
//! 没有任何进展”时，把这张表打出来——于是卡住的现场能直接看到文件名和阶段。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::audio::memgate::MemGate;

/// 全局内存门控（只用于诊断显示，不参与调度）
fn gate_registry() -> &'static Mutex<Option<Weak<MemGate>>> {
    static G: OnceLock<Mutex<Option<Weak<MemGate>>>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(None))
}

pub fn register_gate(g: &Arc<MemGate>) {
    let mut m = gate_registry().lock().unwrap_or_else(|e| e.into_inner());
    *m = Some(Arc::downgrade(g));
}

/// (已占, 预算, 排队线程数)
fn gate_snapshot() -> Option<(usize, usize, usize)> {
    let g = {
        let m = gate_registry().lock().ok()?;
        m.as_ref()?.upgrade()?
    };
    Some(g.snapshot())
}

struct Entry {
    label: String,
    stage: String,
    stage_at: Instant,
    started: Instant,
}

fn registry() -> &'static Mutex<BTreeMap<u64, Entry>> {
    static REG: OnceLock<Mutex<BTreeMap<u64, Entry>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// 一个音色的进度槽。克隆给并行任务共享；最后一个副本销毁时自动注销。
pub struct Slot(Arc<SlotInner>);

struct SlotInner {
    id: u64,
    label: String,
}

impl Slot {
    pub fn begin(label: impl Into<String>) -> Self {
        let id = next_id();
        let label = label.into();
        let now = Instant::now();
        if let Ok(mut m) = registry().lock() {
            m.insert(
                id,
                Entry {
                    label: label.clone(),
                    stage: "准备中".to_string(),
                    stage_at: now,
                    started: now,
                },
            );
        }
        Self(Arc::new(SlotInner { id, label }))
    }

    /// 更新当前阶段（并发安全，开销只是一次小 map 更新）
    pub fn stage(&self, stage: impl Into<String>) {
        if let Ok(mut m) = registry().lock() {
            if let Some(e) = m.get_mut(&self.0.id) {
                e.stage = stage.into();
                e.stage_at = Instant::now();
            }
        }
    }

    pub fn label(&self) -> &str {
        &self.0.label
    }
}

impl Drop for SlotInner {
    fn drop(&mut self) {
        if let Ok(mut m) = registry().lock() {
            m.remove(&self.id);
        }
    }
}

impl Clone for Slot {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// 当前在跑的音色及其阶段（按开始时间排序）
pub fn snapshot() -> Vec<String> {
    snapshot_at(Instant::now())
}

fn snapshot_at(now: Instant) -> Vec<String> {
    let Ok(m) = registry().lock() else { return Vec::new() };
    let mut items: Vec<(&u64, &Entry)> = m.iter().collect();
    items.sort_by_key(|(_, e)| e.started);
    items
        .into_iter()
        .map(|(_, e)| {
            format!(
                "{}　{}（本步 {:.1}s / 共 {:.1}s）",
                e.label,
                e.stage,
                now.duration_since(e.stage_at).as_secs_f64(),
                now.duration_since(e.started).as_secs_f64()
            )
        })
        .collect()
}

/// 距离最近一次阶段更新过了多久；没人在跑时返回 None
fn idle_for(now: Instant) -> Option<Duration> {
    let Ok(m) = registry().lock() else { return None };
    m.values()
        .map(|e| now.duration_since(e.stage_at))
        .max()
}

/// 进程累计 CPU 秒数（用于区分“在算”还是“在等磁盘”）
#[cfg(unix)]
fn cpu_seconds() -> Option<f64> {
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) != 0 {
            return None;
        }
        let u = ru.ru_utime.tv_sec as f64 + ru.ru_utime.tv_usec as f64 / 1e6;
        let s = ru.ru_stime.tv_sec as f64 + ru.ru_stime.tv_usec as f64 / 1e6;
        Some(u + s)
    }
}

#[cfg(not(unix))]
fn cpu_seconds() -> Option<f64> {
    None
}

/// 采样 0.3 秒，估算整机 CPU 占用百分比；估不出来返回 None
fn cpu_load_percent(cores: usize) -> Option<u32> {
    let a = cpu_seconds()?;
    std::thread::sleep(Duration::from_millis(300));
    let b = cpu_seconds()?;
    let cores = cores.max(1) as f64;
    let pct = (b - a) / 0.3 / cores * 100.0;
    Some(pct.clamp(0.0, 999.0) as u32)
}

/// 卡顿看门狗：超过 `stall` 没有任何阶段进展就打印现场，每 `stall` 秒重复一次。
pub struct Watchdog {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    /// `stall = 0` 表示不启用
    pub fn spawn(stall: Duration) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        if stall.is_zero() {
            return Self { stop, handle: None };
        }
        let handle = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("stall-watchdog".into())
                .spawn(move || {
                    let tick = Duration::from_millis(500);
                    let mut waited = Duration::ZERO;
                    // 真的卡死时别每 15 秒刷一遍：报告间隔逐次翻倍，最多 5 分钟一次
                    let mut threshold = stall;
                    loop {
                        {
                            let (lock, cv) = &*stop;
                            let Ok(guard) = lock.lock() else { return };
                            let (guard, _) = cv
                                .wait_timeout(guard, tick)
                                .unwrap_or_else(|e| e.into_inner());
                            if *guard {
                                return;
                            }
                        } // 释放锁再判断，避免和控制线程抢锁
                        waited += tick;
                        if waited < threshold {
                            continue;
                        }
                        let now = Instant::now();
                        let idle = idle_for(now).unwrap_or(Duration::ZERO);
                        if idle >= threshold {
                            let items = snapshot_at(now);
                            if items.is_empty() {
                                waited = Duration::ZERO;
                                continue;
                            }
                            // 等内存额度是正常限流，不是故障：只报一行摘要，
                            // 并且把下次提示的间隔拉长，免得每 15 秒刷一屏现场。
                            if let Some((used, budget, waiting)) = gate_snapshot() {
                                if waiting > 0 {
                                    eprintln!(
                                        "⏳ {:.0}s：{waiting} 个解码在等内存额度（已用 {} / {} MB）\
                                         —— 正常限流，前面的音色收尾后会继续",
                                        idle.as_secs_f64(),
                                        used / 1048576,
                                        budget / 1048576
                                    );
                                    threshold = (threshold * 4).min(Duration::from_secs(600));
                                    waited = Duration::ZERO;
                                    continue;
                                }
                            }
                            // 到这里才是真要人管的：卡磁盘，或者长时间在算
                            let cores = std::thread::available_parallelism()
                                .map(|n| n.get())
                                .unwrap_or(1);
                            let load = cpu_load_percent(cores);
                            eprintln!(
                                "⏳ {:.0}s 没有进展，仍在处理 {} 个：",
                                idle.as_secs_f64(),
                                items.len()
                            );
                            for it in items {
                                eprintln!("    · {it}");
                            }
                            match load {
                                Some(p) if p < 25 => eprintln!(
                                    "    诊断：整机 CPU {p}% → 基本空转，又不是在等内存，那就是卡在磁盘读取。\
                                     iCloud 未下载的占位文件、休眠的外置盘、网络卷都会这样一直等下去"
                                ),
                                Some(p) if p > 85 => eprintln!(
                                    "    诊断：整机 CPU {p}% → 在解码/编码，超大 consolidated 文件属正常，\
                                     可以让它继续跑（用 --stall-warn 0 关掉这条提示）"
                                ),
                                Some(p) => eprintln!("    诊断：整机 CPU {p}%"),
                                None => {}
                            }
                            eprintln!(
                                "    （卡太久可按 Ctrl-C 中止，再单独跑这个音色排查；加 --stall-warn 0 关闭此提示）"
                            );
                            threshold = (threshold * 2).min(Duration::from_secs(300));
                            waited = Duration::ZERO;
                            continue;
                        }
                        waited = Duration::ZERO;
                        threshold = stall;
                    }
                })
                .ok()
        };
        Self { stop, handle }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.stop;
            if let Ok(mut g) = lock.lock() {
                *g = true;
                cv.notify_all();
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_registers_and_unregisters() {
        // 测试并行跑，别的用例也会登记 slot，所以只断言自己这条
        let slot = Slot::begin("UnitTest");
        slot.stage("解码 a.caf");
        let items = snapshot();
        assert!(items.iter().any(|s| s.contains("UnitTest") && s.contains("解码 a.caf")));
        drop(slot);
        assert!(!snapshot().iter().any(|s| s.contains("UnitTest")));
    }

    #[test]
    fn clone_keeps_slot_alive_until_last_drop() {
        let slot = Slot::begin("Cloney");
        let c = slot.clone();
        drop(slot);
        assert!(snapshot().iter().any(|s| s.contains("Cloney")));
        drop(c);
        assert!(!snapshot().iter().any(|s| s.contains("Cloney")));
    }

    #[test]
    fn idle_reflects_stage_age() {
        let slot = Slot::begin("Idle");
        slot.stage("等");
        let later = Instant::now() + Duration::from_secs(5);
        let idle = idle_for(later).unwrap();
        assert!(idle >= Duration::from_secs(5));
        drop(slot);
    }

    #[test]
    fn zero_stall_watchdog_is_inert() {
        let w = Watchdog::spawn(Duration::ZERO);
        drop(w); // 不应阻塞或 panic
    }

    /// 卡住时看门狗要把「谁、卡在哪一步」打出来（用 --nocapture 可见）
    #[test]
    fn watchdog_reports_stalled_slot() {
        let slot = Slot::begin("Stalled");
        slot.stage("解码 big.caf");
        let w = Watchdog::spawn(Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(650));
        drop(w);
        drop(slot);
    }
}
