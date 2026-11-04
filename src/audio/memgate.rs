//! 解码内存门控。
//!
//! consolidated CAF 的体量和音频时长完全不成比例：一个 66 MB 的 24bit 立体声文件
//! 解码成 i32 交错缓冲就是 2.2 GB，而且解码过程中「原始字节 + 解码结果」两份同时在内存里。
//!
//! **关键教训（0.2.4 的 bug）**：许可必须在音频真正不再需要时才归还，而不是解码一完成就归还。
//! 早期版本解码完就 `drop(permit)`，但 `Arc<AudioData>` 还要被切片、编码阶段一直引用，
//! 于是门控以为内存空了、继续放行下一批，实际驻留内存远超预算 —— macOS 直接开始 swap，
//! 表现出来就是「整机 CPU 0%、一批音色同时卡住不动」。
//!
//! 现在用 [`Gated`] 把许可和数据绑在一起：只要还有一个 `Arc<Gated>` 活着就继续记账，
//! 最后一个引用消失时才真正归还。记账和实际占用严格一一对应。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

pub struct MemGate {
    budget: usize,
    used: Mutex<usize>,
    cv: Condvar,
    /// 因为超大而独占放行的次数（用于提示）
    oversized: AtomicU64,
    /// 正在排队等额度的线程数（诊断用：卡住时能直接看出是在等内存还是在等磁盘）
    waiting: AtomicUsize,
    /// 排队中最大的一笔请求（字节）
    waiting_bytes: AtomicU64,
}

/// 一份内存额度。可以 [`shrink`](Permit::shrink) 下调（预估 → 实际），`Drop` 时归还。
pub struct Permit {
    gate: Arc<MemGate>,
    bytes: AtomicUsize,
}

impl Permit {
    /// 把预估额度下调到实际占用。只能减小，不能借机多占。
    pub fn shrink(&self, bytes: usize) {
        let old = self.bytes.swap(bytes, Ordering::Relaxed);
        if old > bytes {
            self.gate.release(old - bytes);
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.gate.release(self.bytes.load(Ordering::Relaxed));
    }
}

/// 解码结果 + 它占的内存额度。
///
/// 用 `Arc<Gated>` 在缓存、切片表、编码任务之间传递：谁都不需要关心额度，
/// 最后一个引用被释放时额度自动还回门控 —— 这正是记账准确的前提。
pub struct Gated {
    data: super::AudioData,
    _permit: Permit,
}

impl Gated {
    pub fn new(data: super::AudioData, permit: Permit) -> Self {
        // 预估是「源文件 + 解码结果」，实际只剩了解码结果
        permit.shrink(data.bytes());
        Self { data, _permit: permit }
    }

    pub fn bytes(&self) -> usize {
        self.data.bytes()
    }
}

impl std::ops::Deref for Gated {
    type Target = super::AudioData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl std::fmt::Debug for Gated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Gated({} frames, {} ch)", self.data.frames, self.data.channels)
    }
}

impl MemGate {
    pub fn new(budget_mb: usize) -> Arc<Self> {
        Arc::new(Self {
            budget: budget_mb.saturating_mul(1024 * 1024),
            used: Mutex::new(0),
            cv: Condvar::new(),
            oversized: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
            waiting_bytes: AtomicU64::new(0),
        })
    }

    pub fn budget(&self) -> usize {
        self.budget
    }

    /// 申请 `bytes` 字节的解码许可，返回的 `Permit` 销毁时自动归还。
    ///
    /// **只能在没有持有其它锁的情况下调用**：这里会阻塞等待，如果调用方还握着
    /// 另一把会被别人需要的锁，就有死锁风险。
    pub fn acquire(self: &Arc<Self>, bytes: usize) -> Permit {
        let bytes = bytes.max(1);
        self.waiting.fetch_add(1, Ordering::Relaxed);
        self.waiting_bytes.fetch_max(bytes as u64, Ordering::Relaxed);
        {
            let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
            if bytes > self.budget {
                // 单个文件就超过总预算：独占跑，避免永远等不到
                while *used > 0 {
                    let (g, _) = self
                        .cv
                        .wait_timeout(used, std::time::Duration::from_millis(20))
                        .unwrap_or_else(|e| e.into_inner());
                    used = g;
                }
                self.oversized.fetch_add(1, Ordering::Relaxed);
            } else {
                while *used > 0 && *used + bytes > self.budget {
                    let (g, _) = self
                        .cv
                        .wait_timeout(used, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner());
                    used = g;
                }
            }
            *used += bytes;
        }
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        Permit {
            gate: Arc::clone(self),
            bytes: AtomicUsize::new(bytes),
        }
    }

    /// 不做任何等待的尝试：拿不到就返回 `None`。
    pub fn try_acquire(self: &Arc<Self>, bytes: usize) -> Option<Permit> {
        let bytes = bytes.max(1);
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if bytes > self.budget {
            if *used > 0 {
                return None;
            }
            self.oversized.fetch_add(1, Ordering::Relaxed);
        } else if *used > 0 && *used + bytes > self.budget {
            return None;
        }
        *used += bytes;
        Some(Permit {
            gate: Arc::clone(self),
            bytes: AtomicUsize::new(bytes),
        })
    }

    fn release(&self, bytes: usize) {
        {
            // 容忍毒化：某个解码 panic 过，也要把额度还回去，否则后面全部排队
            let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
            *used = used.saturating_sub(bytes);
        }
        self.cv.notify_all();
    }

    pub fn used_bytes(&self) -> usize {
        *self.used.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn oversized_count(&self) -> u64 {
        self.oversized.load(Ordering::Relaxed)
    }

    /// (已占字节, 总预算, 排队线程数)
    pub fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.used_bytes(),
            self.budget,
            self.waiting.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_release_on_drop() {
        let g = MemGate::new(1);
        {
            let _p = g.acquire(512 * 1024);
            assert_eq!(g.used_bytes(), 512 * 1024);
        }
        assert_eq!(g.used_bytes(), 0);
    }

    #[test]
    fn oversized_request_runs_alone_but_does_not_hang() {
        let g = MemGate::new(1); // 预算 1 MB
        let p = g.acquire(8 * 1024 * 1024); // 要 8 MB，独占放行
        assert_eq!(g.used_bytes(), 8 * 1024 * 1024);
        assert_eq!(g.oversized_count(), 1);
        drop(p);
        assert_eq!(g.used_bytes(), 0);
    }

    #[test]
    fn concurrent_acquires_stay_within_budget() {
        let g = MemGate::new(4);
        let peak = Arc::new(AtomicU64::new(0));
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let g = Arc::clone(&g);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let _p = g.acquire(1024 * 1024);
                        let now = g.used_bytes() as u64;
                        peak.fetch_max(now, Ordering::Relaxed);
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert!(peak.load(Ordering::Relaxed) <= 4 * 1024 * 1024);
        assert_eq!(g.used_bytes(), 0);
    }

    /// 回归：0.2.4 的 bug 就是「解码完成即归还」，导致记账远低于实际占用。
    /// 现在额度跟着数据走，数据还在就必须还算在账上。
    #[test]
    fn permit_is_held_while_data_is_alive() {
        let g = MemGate::new(16);
        let data = super::super::AudioData {
            rate: 44100,
            channels: 2,
            bits: 24,
            frames: 1000,
            samples: vec![0; 2000],
        };
        let size = data.bytes();
        let held = Arc::new(Gated::new(data, g.acquire(size * 2)));
        assert_eq!(g.used_bytes(), size, "预估额度应下调到实际占用");

        let clone = Arc::clone(&held);
        drop(held);
        assert_eq!(g.used_bytes(), size, "还有引用活着就不能归还");

        drop(clone);
        assert_eq!(g.used_bytes(), 0, "最后一个引用消失才归还");
    }

    #[test]
    fn try_acquire_never_blocks() {
        let g = MemGate::new(1);
        let p = g.try_acquire(768 * 1024).expect("首次应成功");
        assert!(g.try_acquire(768 * 1024).is_none(), "超预算应立刻失败而不是等待");
        drop(p);
        assert!(g.try_acquire(768 * 1024).is_some());
    }

    #[test]
    fn waiting_threads_are_counted() {
        let g = MemGate::new(1);
        let hold = g.acquire(1024 * 1024);
        let g2 = Arc::clone(&g);
        let h = std::thread::spawn(move || {
            let _p = g2.acquire(1024 * 1024);
        });
        // 等它真的进入等待
        for _ in 0..200 {
            if g.snapshot().2 == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(g.snapshot().2, 1, "排队线程应被计入诊断");
        drop(hold);
        h.join().unwrap();
        assert_eq!(g.snapshot().2, 0);
    }
}
