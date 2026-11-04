//! 文本格式 .exs（EXS24 的旧式文本导出 / 第三方音色库常见）解析。
//!
//! 该格式没有官方规范，这里按业界通行的行式写法做尽力解析：
//! `Instrument:`、`Group N`、`Zone N`、`Key Range 36-48`、`Vel Range 1-127`、`Sample: path` 等。
//! 名字一般写在 `Group`/`Zone` 行之后的那行注释里。

use anyhow::Result;

use super::model::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Awaiting {
    None,
    Group(usize),
    Zone(usize),
}

pub fn parse_exs(data: &[u8]) -> Result<ExsFile> {
    let raw = String::from_utf8_lossy(data);
    let mut file = ExsFile {
        source_format: SourceFormat::Text,
        ..Default::default()
    };

    let mut cur_group: Option<usize> = None;
    let mut awaiting = Awaiting::None;
    let mut last_comment: Option<String> = None;

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // 注释：优先用来给刚出现的 Group / Zone 命名
        if let Some(rest) = line.strip_prefix("//") {
            let text = rest.trim().to_string();
            if text.is_empty() {
                continue;
            }
            match awaiting {
                Awaiting::Group(i) => {
                    if let Some(g) = file.groups.get_mut(i) {
                        g.name = text.clone();
                    }
                    awaiting = Awaiting::None;
                }
                Awaiting::Zone(i) => {
                    if let Some(z) = file.zones.get_mut(i) {
                        z.name = text.clone();
                    }
                    awaiting = Awaiting::None;
                }
                Awaiting::None => last_comment = Some(text),
            }
            continue;
        }

        let (key, value) = split_kv(line);
        let lower = key.to_ascii_lowercase();
        let lower = lower.trim().to_string();

        match lower.as_str() {
            "instrument" | "instrument name" => {
                if !value.is_empty() {
                    file.name = value.to_string();
                } else if let Some(c) = last_comment.take() {
                    file.name = c;
                }
            }
            k if k.starts_with("group") => {
                let name = last_comment.take().unwrap_or_default();
                file.groups.push(Group { name, ..Default::default() });
                cur_group = Some(file.groups.len() - 1);
                awaiting = Awaiting::Group(file.groups.len() - 1);
            }
            k if k.starts_with("zone") => {
                let name = last_comment.take().unwrap_or_default();
                let z = Zone {
                    name,
                    group_index: cur_group.unwrap_or(0) as u32,
                    vel_low: 1,
                    vel_high: 127,
                    ..Default::default()
                };
                file.zones.push(z);
                awaiting = Awaiting::Zone(file.zones.len() - 1);
            }
            "key range" | "keyrange" => {
                if let Some(z) = file.zones.last_mut() {
                    if let Some((lo, hi)) = parse_range(value) {
                        z.key_low = lo;
                        z.key_high = hi;
                        if !(lo..=hi).contains(&z.key) {
                            z.key = lo;
                        }
                    }
                }
            }
            "vel range" | "velocity range" | "velrange" | "vel" | "velocity" => {
                if let Some(z) = file.zones.last_mut() {
                    if let Some((lo, hi)) = parse_range(value) {
                        z.vel_low = lo.max(1);
                        z.vel_high = hi.min(127);
                        z.vel_range_on = !(z.vel_low == 1 && z.vel_high == 127);
                    }
                }
            }
            "key" | "root key" | "rootkey" => {
                if let Some(z) = file.zones.last_mut() {
                    if let Ok(v) = value.parse::<i32>() {
                        z.key = v;
                    }
                }
            }
            "sample" | "file" => {
                let path = value.replace('\\', "/");
                let file_name = path.rsplit('/').next().unwrap_or(&path).to_string();
                let idx = file.samples.len() as u32;
                file.samples.push(SampleRef {
                    name: file_name.clone(),
                    file_path: path
                        .rsplit_once('/')
                        .map(|(p, _)| p.to_string())
                        .unwrap_or_default(),
                    file_name,
                    ..Default::default()
                });
                if let Some(z) = file.zones.last_mut() {
                    z.sample_index = idx;
                }
            }
            "loop start" => {
                if let Some(z) = file.zones.last_mut() {
                    z.loop_start = value.parse().unwrap_or(0);
                    z.loop_on = true;
                }
            }
            "loop end" => {
                if let Some(z) = file.zones.last_mut() {
                    z.loop_end = value.parse().unwrap_or(0);
                }
            }
            "loop on" => {
                if let Some(z) = file.zones.last_mut() {
                    z.loop_on = true;
                }
            }
            "loop off" => {
                if let Some(z) = file.zones.last_mut() {
                    z.loop_on = false;
                }
            }
            "tune" => {
                if let Some(z) = file.zones.last_mut() {
                    let v: f32 = value.parse().unwrap_or(0.0);
                    z.coarse_tune = v.trunc() as i32;
                    z.fine_tune = ((v - v.trunc()) * 100.0).round() as i32;
                }
            }
            "volume" => {
                if let Some(z) = file.zones.last_mut() {
                    z.gain_db = value.parse().unwrap_or(0.0);
                }
            }
            "pan" => {
                if let Some(z) = file.zones.last_mut() {
                    z.pan = value.parse::<f32>().unwrap_or(0.0).round() as i32;
                }
            }
            "one shot" | "oneshot" => {
                if let Some(z) = file.zones.last_mut() {
                    z.one_shot = true;
                }
            }
            _ => {}
        }
    }

    if file.name.is_empty() {
        file.name = "Untitled".to_string();
    }
    if file.groups.is_empty() {
        file.groups.push(Group::default());
    }
    Ok(file)
}

/// 兼容 `Key Range: 36-48` 与 `Key Range 36-48` 两种写法
fn split_kv(line: &str) -> (&str, &str) {
    if let Some((k, v)) = line.split_once(':') {
        return (k.trim(), v.trim());
    }
    match line.find(|c: char| c.is_ascii_digit() || c == '-' || c == '.') {
        Some(i) => (line[..i].trim(), line[i..].trim()),
        None => (line, ""),
    }
}

fn parse_range(v: &str) -> Option<(i32, i32)> {
    let v = v.trim();
    // 容忍 “36 - 48” 与 “36–48”
    let v = v.replace('–', "-");
    let (a, b) = v.split_once('-')?;
    let lo = a.trim().parse().ok()?;
    let hi = b.trim().parse().ok()?;
    Some((lo, hi))
}
