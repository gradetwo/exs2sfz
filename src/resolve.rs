//! 采样定位：EXS 里记录的是 macOS 绝对路径，实际样本常在别的目录。
//! 这里对给定的一组根目录做一次索引，然后用
//! “书签路径 -> 精确 -> 换扩展名 -> 规范化 -> 模糊”依次匹配。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use crate::exs::SampleRef;

const AUDIO_EXTS: &[&str] = &["caf", "aif", "aiff", "aifc", "wav", "flac", "mp3", "m4a", "sd2"];

/// 单次 resolve 里最多做多少次编辑距离计算。
///
/// 一个音色动辄上千个 zone，全部指向同一个找不到的文件时，如果每次都把整个索引
/// 扫一遍算 Levenshtein，光这一项就能把转换拖成好几分钟——批量跑 892 个音色时
/// 看起来就是“卡住不动”。
const MAX_FUZZY_EVALS: usize = 3000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    /// type 11 书签里的绝对路径直接命中
    Bookmark,
    Exact,
    ExtensionSwap,
    Normalized,
    Fuzzy,
}

impl MatchKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchKind::Bookmark => "书签路径",
            MatchKind::Exact => "精确",
            MatchKind::ExtensionSwap => "换扩展名",
            MatchKind::Normalized => "规范化",
            MatchKind::Fuzzy => "模糊",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub path: PathBuf,
    pub kind: MatchKind,
}

#[derive(Default)]
pub struct SampleResolver {
    by_file_name: HashMap<String, Vec<PathBuf>>,
    by_stem: HashMap<String, Vec<PathBuf>>,
    by_norm: HashMap<String, Vec<PathBuf>>,
    /// (exs 目录, 引用特征) -> 结果；同一音色里上千个 zone 往往指向同一个文件
    memo: Mutex<HashMap<String, Option<Resolved>>>,
    pub roots: Vec<PathBuf>,
    pub files_indexed: usize,
}

impl SampleResolver {
    pub fn build(roots: &[PathBuf]) -> Self {
        let mut r = SampleResolver {
            roots: roots.to_vec(),
            ..Default::default()
        };
        for root in roots {
            for entry in WalkDir::new(root)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !AUDIO_EXTS.contains(&ext.as_str()) {
                    continue;
                }
                r.index_file(p);
            }
        }
        r
    }

    fn index_file(&mut self, p: &Path) {
        // macOS 的文件系统返回 NFD（e + 组合重音），而 EXS 里可能存 NFC。
        // 统一归一化成 NFC + 小写，否则 "Café" 这类名字在 mac 上会永远匹配不上。
        let file_name = nfc_lower(p.file_name().and_then(|s| s.to_str()).unwrap_or(""));
        if file_name.is_empty() {
            return;
        }
        let stem = nfc_lower(p.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
        self.by_file_name.entry(file_name).or_default().push(p.to_path_buf());

        // 文件名与“去掉 _consolidated 之类后缀”的别名都登记，便于双向匹配
        let alias = base_stem(&stem);
        self.by_stem.entry(stem.clone()).or_default().push(p.to_path_buf());
        if alias != stem {
            self.by_stem.entry(alias.clone()).or_default().push(p.to_path_buf());
        }
        for cand in [&stem, &alias] {
            let norm = normalize(cand);
            if !norm.is_empty() {
                self.by_norm.entry(norm).or_default().push(p.to_path_buf());
            }
        }
        self.files_indexed += 1;
    }

    /// 解析一个 EXS 样本引用（结果按「exs 目录 + 引用特征」记忆化）。
    pub fn resolve(&self, exs_dir: &Path, sample: &SampleRef) -> Option<Resolved> {
        let key = format!(
            "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
            exs_dir.display(),
            sample.bookmark_path.as_deref().unwrap_or(""),
            sample.file_name,
            sample.name,
            sample.file_path
        );
        if let Ok(m) = self.memo.lock() {
            if let Some(hit) = m.get(&key) {
                return hit.clone();
            }
        }
        let out = self.resolve_uncached(exs_dir, sample);
        if let Ok(mut m) = self.memo.lock() {
            // 批量里同一引用重复几千次很常见，键的规模仍然很小
            if m.len() < 100_000 {
                m.insert(key, out.clone());
            }
        }
        out
    }

    fn resolve_uncached(&self, exs_dir: &Path, sample: &SampleRef) -> Option<Resolved> {
        // 0) type 11 书签：Logic 12 的 sample 块只把目录塞进 256 字节字段，
        //    文件名常常是空的或被截断，书签里的 URL 才是完整路径。
        if let Some(bp) = &sample.bookmark_path {
            let p = Path::new(bp);
            if p.is_file() {
                return Some(Resolved {
                    path: p.to_path_buf(),
                    kind: MatchKind::Bookmark,
                });
            }
            // 样本目录被整体搬走时，按路径尾部（2..5 级）在给定根目录下找
            if let Some(hit) = self.match_by_tail(p) {
                return Some(Resolved {
                    path: hit,
                    kind: MatchKind::Bookmark,
                });
            }
        }

        let mut candidates: Vec<String> = Vec::new();
        if let Some(bp) = &sample.bookmark_path {
            if let Some(last) = bp.rsplit('/').next() {
                if !last.is_empty() {
                    candidates.push(last.to_string());
                }
            }
        }
        if !sample.file_name.is_empty() {
            candidates.push(sample.file_name.clone());
        }
        if !sample.name.is_empty() && sample.name != sample.file_name {
            candidates.push(sample.name.clone());
        }
        // macOS 路径末段也作为候选
        if let Some(last) = sample.file_path.rsplit('/').next() {
            if !last.is_empty() {
                candidates.push(last.to_string());
            }
        }

        for name in &candidates {
            let lower = nfc_lower(name);
            // 1) 精确文件名
            if let Some(v) = self.by_file_name.get(&lower) {
                if let Some(p) = pick(v, exs_dir, &self.roots) {
                    return Some(Resolved { path: p, kind: MatchKind::Exact });
                }
            }
            // 2) 换扩展名 / 去 "_consolidated" 后缀
            let stem = Path::new(&lower)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&lower)
                .to_string();
            for variant in stem_variants(&stem) {
                if let Some(v) = self.by_stem.get(&variant) {
                    if let Some(p) = pick(v, exs_dir, &self.roots) {
                        return Some(Resolved { path: p, kind: MatchKind::ExtensionSwap });
                    }
                }
            }
            // 3) 规范化（只保留字母数字）
            let norm = normalize(&stem);
            if !norm.is_empty() {
                if let Some(v) = self.by_norm.get(&norm) {
                    if let Some(p) = pick(v, exs_dir, &self.roots) {
                        return Some(Resolved { path: p, kind: MatchKind::Normalized });
                    }
                }
            }
        }

        // 4) 模糊匹配（编辑距离 <= 2），仅在未命中时使用
        let mut evals = 0usize;
        for name in &candidates {
            let lowered = nfc_lower(name);
            let stem = Path::new(&lowered)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or(lowered);
            let norm = normalize(&stem);
            if norm.len() < 4 {
                continue;
            }
            let mut best: Option<(usize, &PathBuf)> = None;
            for (k, v) in &self.by_norm {
                if k.len().abs_diff(norm.len()) > 2 {
                    continue;
                }
                if evals >= MAX_FUZZY_EVALS {
                    break;
                }
                evals += 1;
                let d = levenshtein(&norm, k);
                if d <= 2 && best.map(|(bd, _)| d < bd).unwrap_or(true) {
                    best = Some((d, &v[0]));
                }
            }
            if let Some((_, p)) = best {
                return Some(Resolved { path: p.clone(), kind: MatchKind::Fuzzy });
            }
            // 预算用完就放弃模糊匹配，别让一个找不到的采样拖垮整批
            if evals >= MAX_FUZZY_EVALS {
                break;
            }
        }
        None
    }

    /// 用绝对路径的尾部若干级去各根目录下试拼，处理「音色库整体搬家」的情况。
    /// 从最后 2 级开始试，命中即止，最多试到 5 级。
    fn match_by_tail(&self, p: &Path) -> Option<PathBuf> {
        let parts: Vec<&std::ffi::OsStr> = p.iter().skip(1).collect();
        if parts.len() < 2 {
            return None;
        }
        for take in 2..=parts.len().min(5) {
            let tail: PathBuf = parts[parts.len() - take..].iter().collect();
            for root in &self.roots {
                let cand = root.join(&tail);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }
}

fn pick(candidates: &[PathBuf], exs_dir: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }
    // 优先同一目录，其次同一根目录下更短的路径
    if let Some(p) = candidates.iter().find(|p| p.parent() == Some(exs_dir)) {
        return Some(p.clone());
    }
    let mut best = &candidates[0];
    let mut best_score = usize::MAX;
    for p in candidates {
        let depth = p.components().count();
        let in_root = roots.iter().any(|r| p.starts_with(r));
        let score = depth + if in_root { 0 } else { 1000 };
        if score < best_score {
            best_score = score;
            best = p;
        }
    }
    Some(best.clone())
}

fn stem_variants(stem: &str) -> Vec<String> {
    let base = base_stem(stem);
    let mut v = vec![stem.to_string(), base.clone()];
    for suffix in ["_consolidated", " consolidated", "-consolidated"] {
        v.push(format!("{base}{suffix}"));
        v.push(format!("{stem}{suffix}"));
    }
    let trimmed = stem.trim();
    if trimmed != stem {
        v.push(trimmed.to_string());
    }
    v.dedup();
    v
}

/// 去掉 Logic 导出时附加的 “_consolidated” 之类后缀
fn base_stem(stem: &str) -> String {
    let mut s = stem.trim().to_string();
    loop {
        let mut changed = false;
        for suffix in ["_consolidated", " consolidated", "-consolidated", "_consolidat"] {
            if let Some(t) = s.strip_suffix(suffix) {
                s = t.trim().to_string();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    s
}

/// NFC 归一化 + 小写：抹平 macOS(NFD) 与 Windows/Linux(NFC) 的表示差异
fn nfc_lower(s: &str) -> String {
    s.nfc().collect::<String>().to_lowercase()
}

fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !c.is_ascii() && c.is_alphanumeric() {
            out.push(c);
        }
    }
    out
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}
