//! `flac` 命令行后端：用管道传原始 PCM，不落临时文件。
//!
//! 当系统里没有可动态加载的 libFLAC、但有 `flac` 可执行文件时使用。
//! 相比 libFLAC 动态加载，每个采样多一次进程启动开销（macOS 上约 2–4 ms），
//! 但编码内核同样是 libFLAC，速度差别只在启动成本。

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

static FLAC_BIN: OnceLock<Option<String>> = OnceLock::new();

/// 找一个可用的 flac 可执行文件（PATH + 常见 Homebrew 位置）
pub fn find() -> Option<&'static str> {
    FLAC_BIN
        .get_or_init(|| {
            let mut candidates: Vec<String> = vec!["flac".to_string()];
            if cfg!(target_os = "macos") {
                candidates.push("/opt/homebrew/bin/flac".into());
                candidates.push("/usr/local/bin/flac".into());
            }
            candidates.into_iter().find(|c| {
                Command::new(c)
                    .arg("--version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            })
        })
        .as_deref()
}

pub fn available() -> bool {
    find().is_some()
}

/// 把交错 i32 转成小端裸 PCM 字节
fn pack_pcm(samples: &[i32], bits: u32) -> Vec<u8> {
    let bytes_per_sample = (bits as usize).div_ceil(8);
    let mut out = Vec::with_capacity(samples.len() * bytes_per_sample);
    match bytes_per_sample {
        1 => out.extend(samples.iter().map(|s| (*s as i8) as u8)),
        2 => {
            for &s in samples {
                out.extend_from_slice(&(s as i16).to_le_bytes());
            }
        }
        3 => {
            for &s in samples {
                let b = s.to_le_bytes();
                out.extend_from_slice(&b[0..3]);
            }
        }
        _ => {
            for &s in samples {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
    out
}

/// 用 `flac` 子进程编码
pub fn encode(
    samples: &[i32],
    channels: usize,
    bits: u32,
    rate: u32,
    level: u32,
) -> Result<Vec<u8>, String> {
    let bin = find().ok_or_else(|| "找不到 flac 可执行文件".to_string())?;
    let channels = channels.clamp(1, 8);
    let bits = bits.clamp(4, 32);
    if samples.is_empty() {
        return Err("没有可编码的样本".into());
    }
    let pcm = pack_pcm(samples, bits);

    let mut child = Command::new(bin)
        .args([
            "--silent",
            "--force",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            &format!("--channels={channels}"),
            &format!("--bps={bits}"),
            &format!("--sample-rate={rate}"),
            &format!("-{}", level.min(8)),
            "--no-padding",
        ])
        .arg("-c")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 flac 失败: {e}"))?;

    // 必须并发读写，否则管道缓冲区（64 KB）写满会互相等待死锁
    let mut stdin = child.stdin.take().ok_or("无法写入 flac stdin")?;
    let writer = std::thread::spawn(move || {
        let r = stdin.write_all(&pcm);
        drop(stdin);
        r
    });

    let mut out = Vec::with_capacity(samples.len() * 2);
    let mut stdout = child.stdout.take().ok_or("无法读取 flac stdout")?;
    stdout
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 flac 输出失败: {e}"))?;

    writer
        .join()
        .map_err(|_| "写入 flac 的线程 panic".to_string())?
        .map_err(|e| format!("写入 flac stdin 失败: {e}"))?;

    let status = child.wait().map_err(|e| format!("等待 flac 失败: {e}"))?;
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        return Err(format!("flac 退出码 {status}: {}", err.trim()));
    }
    Ok(out)
}
