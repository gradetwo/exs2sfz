//! EXS24 二进制解析。

use anyhow::Result;

use super::block::*;
use super::bplist;
use super::model::*;
use super::params;

pub fn parse_exs(data: &[u8]) -> Result<ExsFile> {
    let mut reader = BlockReader::new(data)?;
    let big_endian = reader.big_endian();
    let mut file = ExsFile {
        source_format: SourceFormat::Binary,
        ..Default::default()
    };

    let mut stats = BlockStats::default();
    // type 11 块：每个采样对应一个 macOS 书签 bplist，按块出现顺序收集
    let mut bookmarks: Vec<Option<String>> = Vec::new();
    while let Some(item) = reader.next_block() {
        let block = match item {
            Ok(b) => b,
            Err(e) => {
                file.warnings.push(format!("{e}"));
                break;
            }
        };
        stats.total += 1;
        let e = file.block_summary.entry(block.typ).or_insert((0, 0));
        e.0 += 1;
        e.1 += block.size;
        match block.typ {
            TYPE_INSTRUMENT => {
                if file.name.is_empty() {
                    file.name = block.name.clone();
                }
                parse_instrument(&block, &mut file);
            }
            TYPE_ZONE => match parse_zone(&block) {
                Ok(z) => file.zones.push(z),
                Err(e) => file.warnings.push(format!("Zone 块解析失败: {e}")),
            },
            TYPE_GROUP => match parse_group(&block) {
                Ok(g) => file.groups.push(g),
                Err(e) => file.warnings.push(format!("Group 块解析失败: {e}")),
            },
            TYPE_SAMPLE => match parse_sample(&block) {
                Ok(s) => file.samples.push(s),
                Err(e) => file.warnings.push(format!("Sample 块解析失败: {e}")),
            },
            TYPE_PARAMS => {
                if let Err(e) = parse_params(&block, &mut file) {
                    file.warnings.push(format!("参数块解析失败: {e}"));
                }
            }
            // 新格式中常见的“无害”块：直接跳过，不再当成错误
            TYPE_UNKNOWN_5 | TYPE_UNKNOWN_7 | TYPE_UNKNOWN_8 | TYPE_BPLIST_LAYOUT
            | TYPE_BPLIST_FILEINFO => {
                stats.skipped_known += 1;
                if block.typ == TYPE_UNKNOWN_7 && !block.name.is_empty() {
                    stats.articulation_names.push(block.name.clone());
                }
                if block.typ == TYPE_BPLIST_FILEINFO {
                    let p = if block.data.starts_with(b"bplist00") {
                        bplist::sample_path(block.data).map(|(p, _)| p)
                    } else {
                        None
                    };
                    bookmarks.push(p);
                }
            }
            other => {
                stats.unknown += 1;
                if stats.unknown <= 8 {
                    file.warnings.push(format!(
                        "{}（type=0x{other:02X} 未处理，已安全跳过）",
                        block.unknown_reason()
                    ));
                }
            }
        }
    }

    if file.name.is_empty() {
        file.name = "Untitled".to_string();
    }

    // 把 type 4 的原始参数解码成物理量（包络秒数、截止频率等）
    file.instrument = params::decode(&file.params);
    file.articulation_names = stats.articulation_names;
    attach_bookmarks(&mut file, &bookmarks);
    if !file.articulation_names.is_empty() {
        file.warnings.push(format!(
            "包含 {} 个音色显示名块（type 7，内容为空）：{}",
            file.articulation_names.len(),
            file.articulation_names
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(" / ")
        ));
    }

    // 某些 Logic 版本把所有 zone 的 sampleIndex 都写成 0，
    // 而 sample 块数量与 zone 数量一致、顺序对应，此时用序号兜底。
    if file.samples.len() > 1
        && file.samples.len() == file.zones.len()
        && file.zones.iter().all(|z| z.sample_index == 0)
    {
        file.warnings.push(format!(
            "所有 zone 的 sampleIndex 均为 0，已按块顺序（{} 个）配对样本",
            file.samples.len()
        ));
        for (i, z) in file.zones.iter_mut().enumerate() {
            z.sample_index = i as u32;
        }
    }

    if file.zones.is_empty() {
        file.warnings.push("文件中没有任何 zone".to_string());
    } else if stats.unknown > 8 {
        file.warnings
            .push(format!("共跳过 {} 个未识别块", stats.unknown));
    }
    if !big_endian {
        file.warnings.push("小端 EXS（Logic 常见变体）".to_string());
    }
    Ok(file)
}

#[derive(Default)]
struct BlockStats {
    total: usize,
    skipped_known: usize,
    unknown: usize,
    /// type 7 块的名字（Logic 存的音色/articulation 显示名，内容为空）
    articulation_names: Vec<String>,
}

/// 把书签路径挂到对应的 sample 上。
///
/// Logic 12 里 type 11 块和 sample 块基本是一一对应的，但实测会多出 1 个
/// （548 个 sample / 549 个书签），所以先按「文件名对得上几个」挑一个起点，
/// 再逐条挂上去；对不上的条目留空，不影响后面按文件名兜底。
fn attach_bookmarks(file: &mut ExsFile, bookmarks: &[Option<String>]) {
    let samples = file.samples.len();
    if samples == 0 || bookmarks.is_empty() {
        return;
    }
    let base_name = |p: &str| -> String {
        p.rsplit('/')
            .next()
            .unwrap_or(p)
            .trim()
            .to_lowercase()
    };

    let mut best_shift: Option<(usize, usize)> = None; // (命中数, 起点偏移)
    let max_shift = bookmarks.len().saturating_sub(samples).min(2);
    for shift in 0..=max_shift {
        let mut hits = 0;
        for (i, s) in file.samples.iter().enumerate() {
            let Some(Some(b)) = bookmarks.get(i + shift) else {
                continue;
            };
            if !s.file_name.is_empty()
                && base_name(b) == s.file_name.trim().to_lowercase()
            {
                hits += 1;
            }
        }
        if best_shift.map(|(h, _)| hits > h).unwrap_or(true) {
            best_shift = Some((hits, shift));
        }
    }
    let shift = match best_shift {
        Some((hits, shift)) if hits > 0 => shift,
        // 一个都对不上（文件名是空的），退回 1:1 顺序
        _ => 0,
    };

    let mut filled = 0;
    for (i, s) in file.samples.iter_mut().enumerate() {
        if let Some(Some(p)) = bookmarks.get(i + shift) {
            if !p.is_empty() {
                s.bookmark_path = Some(p.clone());
                filled += 1;
            }
        }
    }
    if filled > 0 && filled < samples {
        file.warnings.push(format!(
            "{}/{} 个采样带 type 11 书签（其余没有），已按文件名对齐使用",
            filled, samples
        ));
    }
}

fn parse_instrument(block: &Block, file: &mut ExsFile) {
    let c = block.data;
    let be = block.big_endian;
    if c.len() >= 20 {
        let zone_blocks = read_u32(&c[4..], be);
        let group_blocks = read_u32(&c[8..], be);
        let sample_blocks = read_u32(&c[12..], be);
        // 与真实解析结果做交叉校验，仅作诊断
        if zone_blocks as usize != file.zones.len() && !file.zones.is_empty() {
            file.warnings.push(format!(
                "instrument 声明 {} 个 zone，实际解析 {} 个",
                zone_blocks,
                file.zones.len()
            ));
        }
        let _ = (group_blocks, sample_blocks);
    }
}

fn parse_zone(block: &Block) -> Result<Zone> {
    let c = block.data;
    anyhow::ensure!(c.len() >= 96, "zone 块过短（{} 字节）", c.len());
    let be = block.big_endian;
    let opts = c[0];
    let mut z = Zone {
        name: block.name.clone(),
        pitch_tracking: opts & 0b10 == 0,
        one_shot: opts & 0b1 != 0,
        reverse: opts & 0b100 != 0,
        vel_range_on: opts & 0b1000 != 0,
        key: c[1] as i32,
        fine_tune: c[2] as i8 as i32,
        pan: c[3] as i8 as i32,
        gain_db: c[4] as i8 as f32,
        volume_scale: c[5] as i32,
        key_low: c[6] as i32,
        key_high: c[7] as i32,
        vel_low: c[9] as i32,
        vel_high: c[10] as i32,
        start: read_u32(&c[12..], be),
        end: read_u32(&c[16..], be),
        loop_start: read_u32(&c[20..], be),
        loop_end: read_u32(&c[24..], be),
        loop_crossfade_ms: read_u32(&c[28..], be),
        loop_tune: c[32] as i8 as i32,
        loop_on: c[33] & 0b1 != 0,
        loop_equal_power: c[33] & 0b10 != 0,
        loop_to_end_on_release: c[33] & 0b100 != 0,
        loop_dir: c[34],
        // 77 flexOptions, 78 flexSpeed, 79 tailTune, 80 coarseTuning, 81 保留, 82 output
        flex_speed: if c.len() > 78 { c[78] as i8 as i32 } else { 0 },
        tail_tune: if c.len() > 79 { c[79] as i8 as i32 } else { 0 },
        coarse_tune: c[80] as i8 as i32,
        output: if opts & 0b100_0000 != 0 { c[82] as i8 as i32 } else { -1 },
        group_index: read_u32(&c[88..], be),
        sample_index: read_u32(&c[92..], be),
    };
    if z.key_low > z.key_high {
        std::mem::swap(&mut z.key_low, &mut z.key_high);
    }
    if !z.vel_range_on {
        z.vel_low = 1;
        z.vel_high = 127;
    }
    if z.vel_low < 1 {
        z.vel_low = 1;
    }
    if z.vel_high > 127 || z.vel_high < 1 {
        z.vel_high = 127;
    }
    Ok(z)
}

fn parse_group(block: &Block) -> Result<Group> {
    let c = block.data;
    anyhow::ensure!(c.len() >= 76, "group 块过短（{} 字节）", c.len());
    let opts = c[3];
    let mut g = Group {
        name: block.name.clone(),
        gain_db: c[0] as i8 as f32,
        pan: c[1] as i8 as i32,
        polyphony: c[2] as i32,
        mute: opts & 0x10 != 0,
        exclusive: c[4],
        min_vel: c[5] as i32,
        max_vel: c[6] as i32,
        sample_select_random: c[7] as i32,
        cutoff_offset: if c.len() > 41 { c[41] as i8 as i32 } else { 0 },
        resonance_offset: if c.len() > 43 { c[43] as i8 as i32 } else { 0 },
        release_trigger: c[73] != 0,
        output: c[74] as i8 as i32,
        ..Default::default()
    };
    if c.len() >= 92 {
        let be = block.big_endian;
        let env_off = |off: usize| read_u32(&c[off..], be) as i32;
        g.env_attack_offset = env_off(56);
        g.env_decay_offset = env_off(60);
        g.env_sustain_offset = env_off(64);
        g.env_release_offset = env_off(68);
        g.round_robin_pos = read_u32(&c[80..], be) as i32;
        let enable_type = c[84];
        g.enable_by_note = enable_type == 1;
        g.enable_by_round_robin = enable_type == 2;
        g.start_note = c[88] as i32;
        g.end_note = c[89] as i32;
    }
    Ok(g)
}

fn parse_sample(block: &Block) -> Result<SampleRef> {
    let c = block.data;
    anyhow::ensure!(c.len() >= 40, "sample 块过短（{} 字节）", c.len());
    let be = block.big_endian;
    let mut s = SampleRef {
        name: block.name.clone(),
        data_start: read_u32(&c[0..], be),
        length_frames: read_u32(&c[4..], be),
        sample_rate: read_u32(&c[8..], be),
        bits: read_u32(&c[12..], be),
        channels: read_u32(&c[16..], be),
        compressed: read_u32(&c[36..], be) > 0,
        ..Default::default()
    };
    if c.len() >= 336 {
        s.file_path = decode_mac_roman(&c[80..336]);
    }
    if c.len() >= 592 {
        s.file_name = decode_mac_roman(&c[336..592]);
    }
    if s.file_name.is_empty() {
        s.file_name = s.name.clone();
    }
    Ok(s)
}

fn parse_params(block: &Block, file: &mut ExsFile) -> Result<()> {
    let c = block.data;
    let be = block.big_endian;
    anyhow::ensure!(c.len() >= 4, "参数块过短");
    let count = read_u32(&c[0..], be) as usize;
    let need = count.saturating_mul(3);
    if 4 + need > c.len() {
        return Ok(());
    }
    let body = &c[4..4 + need];
    for i in 0..count {
        let id = body[i] as u32;
        if id == 0 {
            continue;
        }
        let off = count + 2 * i;
        let v = read_u16(&body[off..], be) as i16 as i32;
        file.params.insert(id, v);
    }
    // 新参数（ID > 0xFF）
    let rest = &c[4 + need..];
    if rest.len() >= 4 {
        let count2 = read_u32(rest, be) as usize;
        let need2 = count2.saturating_mul(4);
        if 4 + need2 <= rest.len() {
            let body2 = &rest[4..4 + need2];
            for i in 0..count2 {
                let id = read_u16(&body2[i * 4..], be) as u32;
                if id == 0 {
                    continue;
                }
                let v = read_u16(&body2[i * 4 + 2..], be) as i32;
                file.params.insert(id, v);
            }
        }
    }
    Ok(())
}
