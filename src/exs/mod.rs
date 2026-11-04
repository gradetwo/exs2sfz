//! Logic Pro EXS24 音色文件（.exs）解析：同时支持二进制与文本两种实现。

pub mod block;
pub mod bplist;
pub mod model;
pub mod params;
pub mod parse;
pub mod text;

use std::path::Path;

use anyhow::{Context, Result};

pub use model::{
    Envelope, ExsFile, Filter, FilterKind, Group, InstrumentParams, Lfo, LfoWave, ModSlot,
    SampleRef, SourceFormat, Zone,
};

/// 自动识别并解析 .exs（二进制优先，失败回退文本格式）。
pub fn load<P: AsRef<Path>>(path: P) -> Result<ExsFile> {
    let path = path.as_ref();
    let data = std::fs::read(path).with_context(|| format!("读取失败: {}", path.display()))?;
    let mut file = if looks_like_binary(&data) {
        parse::parse_exs(&data).with_context(|| format!("二进制 EXS 解析失败: {}", path.display()))?
    } else if looks_like_text(&data) {
        text::parse_exs(&data).with_context(|| format!("文本 EXS 解析失败: {}", path.display()))?
    } else {
        // 兜底：先按二进制试，再按文本试
        match parse::parse_exs(&data) {
            Ok(f) => f,
            Err(_) => text::parse_exs(&data)
                .with_context(|| format!("无法识别的 EXS 文件: {}", path.display()))?,
        }
    };
    if file.name == "Untitled" || file.name.is_empty() {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            file.name = stem.to_string();
        }
    }
    Ok(file)
}

fn looks_like_binary(data: &[u8]) -> bool {
    data.len() > block::HEADER_LEN + 8
        && matches!(data[0], 0 | 1)
        && matches!(&data[16..20], b"TBOS" | b"JBOS" | b"SOBT" | b"SOBJ")
}

fn looks_like_text(data: &[u8]) -> bool {
    let head = &data[..data.len().min(4096)];
    let printable = head
        .iter()
        .filter(|&&b| b == b'\n' || b == b'\r' || b == b'\t' || (0x20..0x7F).contains(&b) || b >= 0x80)
        .count();
    printable * 100 / head.len().max(1) > 95
}
