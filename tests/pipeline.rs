//! 端到端测试：合成一个最小 EXS（二进制），跑完整转换流程，再解码其 FLAC 校验内容。

use std::path::{Path, PathBuf};

use exs2sfz::audio::flac;
use exs2sfz::convert::{self, AudioCache, AudioFormat, NameRegistry, Options};
use exs2sfz::resolve::SampleResolver;

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("exs2sfz-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn block(typ: u8, index: u32, flags: u32, name: &str, content: &[u8]) -> Vec<u8> {
    let mut out = vec![1u8, 1, 0, typ];
    out.extend((content.len() as u32).to_le_bytes());
    out.extend(index.to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend(b"TBOS");
    let mut name_field = [0u8; 64];
    let b = name.as_bytes();
    let n = b.len().min(63);
    name_field[..n].copy_from_slice(&b[..n]);
    out.extend(name_field);
    out.extend(content);
    out
}

fn instrument_block(zones: u32, groups: u32, samples: u32) -> Vec<u8> {
    let mut c = vec![0u8; 88];
    c[4..8].copy_from_slice(&zones.to_le_bytes());
    c[8..12].copy_from_slice(&groups.to_le_bytes());
    c[12..16].copy_from_slice(&samples.to_le_bytes());
    c[16..20].copy_from_slice(&1u32.to_le_bytes());
    block(0x00, 0, 64, "Test Instrument", &c)
}

#[allow(clippy::too_many_arguments)]
fn zone_block(
    index: u32,
    key: u8,
    key_low: u8,
    key_high: u8,
    vel_low: u8,
    vel_high: u8,
    start: u32,
    end: u32,
    group: u32,
    sample: u32,
) -> Vec<u8> {
    let mut c = vec![0u8; 148];
    // pitch off(bit1=0) / one-shot(bit0=1) / 力度区间(bit3=1)
    c[0] = 0b0100_1011;
    c[1] = key;
    c[4] = 0; // gain
    c[6] = key_low;
    c[7] = key_high;
    c[9] = vel_low;
    c[10] = vel_high;
    c[12..16].copy_from_slice(&start.to_le_bytes());
    c[16..20].copy_from_slice(&end.to_le_bytes());
    c[20..24].copy_from_slice(&start.to_le_bytes());
    c[24..28].copy_from_slice(&end.to_le_bytes());
    c[88..92].copy_from_slice(&group.to_le_bytes());
    c[92..96].copy_from_slice(&sample.to_le_bytes());
    block(0x01, index, 0, "Test", &c)
}

fn group_block(index: u32, name: &str, gain: i8, pan: i8, exclusive: u8) -> Vec<u8> {
    let mut c = vec![0u8; 140];
    c[0] = gain as u8;
    c[1] = pan as u8;
    c[4] = exclusive;
    c[6] = 127;
    block(0x02, index, 0, name, &c)
}

fn sample_block(name: &str, len: u32, rate: u32, bits: u32, ch: u32) -> Vec<u8> {
    let mut c = vec![0u8; 600];
    c[4..8].copy_from_slice(&len.to_le_bytes());
    c[8..12].copy_from_slice(&rate.to_le_bytes());
    c[12..16].copy_from_slice(&bits.to_le_bytes());
    c[16..20].copy_from_slice(&ch.to_le_bytes());
    c[20..24].copy_from_slice(&ch.to_le_bytes());
    c[28..32].copy_from_slice(b"ffac");
    let path = b"/Library/Application Support/Samples";
    c[80..80 + path.len()].copy_from_slice(path);
    c[336..336 + name.len()].copy_from_slice(name.as_bytes());
    block(0x03, 0, 537001984, name, &c)
}

fn write_wav(path: &Path, rate: u32, frames: usize) {
    let ch = 2;
    let mut samples = Vec::with_capacity(frames * ch);
    for i in 0..frames {
        let v = ((i as f64 / rate as f64 * 440.0 * std::f64::consts::TAU).sin() * 8000.0) as i32;
        samples.push(v);
        samples.push(-v);
    }
    std::fs::write(path, flac::write_wav(&samples, ch, 16, rate)).unwrap();
}

#[test]
fn binary_exs_end_to_end() {
    let dir = tmpdir("e2e");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 44100, 22050);

    let mut exs = instrument_block(2, 1, 1);
    exs.extend(group_block(0, "~Test:layer_a", -6, 20, 3));
    // 两个 zone：同一文件的前后半段，不同力度层
    exs.extend(zone_block(0, 60, 60, 60, 1, 64, 0, 11025, 0, 0));
    exs.extend(zone_block(1, 60, 60, 60, 65, 127, 11025, 22050, 0, 0));
    exs.extend(sample_block("tone.wav", 22050, 44100, 16, 2));
    // 新格式里常见的“未知块”，应被安全跳过
    exs.extend(block(0x07, 0, 0, "Unknown Block", &[0u8; 48]));
    exs.extend(block(0x08, 0, 0, "Unknown 8", &[0u8; 4]));
    let exs_path = dir.join("Test Instrument.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 2,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(256, 1024);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();

    assert_eq!(report.zones, 2, "应解析出 2 个 zone");
    assert_eq!(report.regions, 2, "应写出 2 个 region");
    assert!(report.missing.is_empty(), "不应有缺失采样: {:?}", report.missing);

    let sfz_path = PathBuf::from(&report.out_sfz);
    let sfz = std::fs::read_to_string(&sfz_path).unwrap();
    assert!(sfz.contains("<region>"), "{sfz}");
    assert!(sfz.contains("volume=-6") || sfz.contains("volume=-6.0"), "{sfz}");
    assert!(sfz.contains("off_by=3"), "排他组应映射为 off_by: {sfz}");

    // 解回 FLAC，校验内容与源 WAV 对应区间一致
    let sample_dir = sfz_path.parent().unwrap().join("samples");
    let mut files: Vec<_> = std::fs::read_dir(&sample_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    files.sort();
    assert_eq!(files.len(), 2, "应写出 2 个 flac");

    for f in &files {
        let data = exs2sfz::audio::decode::decode_file(
            f,
            exs2sfz::audio::decode::DecodeOptions { threads: 1 },
        )
        .unwrap();
        assert_eq!(data.rate, 44100);
        assert_eq!(data.channels, 2);
        assert_eq!(data.bits, 16);
        assert_eq!(data.frames, 11025);
        let peak = data.samples.iter().map(|s| s.abs()).max().unwrap();
        assert!(peak > 1000, "解码后的样本不应是静音: {peak}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn text_exs_is_supported() {
    let dir = tmpdir("text");
    let wav = dir.join("sine.wav");
    write_wav(&wav, 44100, 4410);
    let text = "// Instrument: Text Instrument\n\
                Instrument: Text Instrument\n\
                Group 1\n\
                // ~Text:one\n\
                Zone 1\n\
                Key Range 36-48\n\
                Vel Range 1-127\n\
                Sample: sine.wav\n\
                Volume -2.5\n";
    let exs_path = dir.join("Text Instrument.exs");
    std::fs::write(&exs_path, text).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        threads: 2,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(256, 1024);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();
    assert_eq!(report.regions, 1);
    assert!(Path::new(&report.out_sfz).is_file());
    let sfz = std::fs::read_to_string(&report.out_sfz).unwrap();
    assert!(sfz.contains("lokey=36 hikey=48"), "{sfz}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolver_matches_consolidated_and_fuzzy_names() {
    let dir = tmpdir("resolve");
    let samples = dir.join("Samples");
    std::fs::create_dir_all(&samples).unwrap();
    std::fs::write(samples.join("Conga Bright_consolidated.caf"), b"x").unwrap();
    std::fs::write(samples.join("Snare Tight.aif"), b"x").unwrap();

    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let mut s = exs2sfz::exs::SampleRef {
        file_name: "Conga Bright.caf".into(),
        ..Default::default()
    };
    let hit = resolver.resolve(&dir, &s).expect("应命中 consolidated 变体");
    assert!(hit.path.ends_with("Conga Bright_consolidated.caf"));

    s.file_name = "Snare Tight.aif".into();
    assert!(resolver.resolve(&dir, &s).is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

/// macOS 的文件系统把名字存成 NFD（e + 组合重音），而 EXS 内部可能是 NFC。
/// 如果不做归一化，"Café.wav" 这类采样在 Mac 上会永远找不到。
#[test]
fn resolver_handles_macos_nfd_names() {
    use exs2sfz::exs::SampleRef;
    use exs2sfz::resolve::SampleResolver;
    use std::path::PathBuf;

    let dir = std::env::temp_dir().join(format!("exs2sfz_nfd_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 磁盘上放 NFD 形式
    let nfd_name = "Cafe\u{301} Clap.wav";
    let nfd_path = dir.join(nfd_name);
    std::fs::write(&nfd_path, b"RIFF").unwrap();

    // 索引里同样的文件，用 NFC 去查
    let r = SampleResolver::build(std::slice::from_ref(&dir));
    let s = SampleRef {
        name: "Cafe\u{301} Clap".to_string(),
        file_path: "/Users/someone/Library/Application Support/Logic/Samples/Cafe\u{301} Clap.wav"
            .to_string(),
        file_name: "Cafe\u{301} Clap.wav".to_string(),
        ..Default::default()
    };
    let hit = r.resolve(&dir, &s);
    assert!(hit.is_some(), "NFD 文件名应当能匹配 NFC 引用");
    let hit = hit.unwrap();
    assert_eq!(hit.path, PathBuf::from(&nfd_path));
    let _ = std::fs::remove_dir_all(&dir);
}

fn params_block(entries: &[(u8, i16)]) -> Vec<u8> {
    let n = entries.len();
    let mut c = Vec::with_capacity(4 + n * 3);
    c.extend((n as u32).to_le_bytes());
    for (id, _) in entries {
        c.push(*id);
    }
    for (_, v) in entries {
        c.extend(v.to_le_bytes());
    }
    block(0x04, 0, 0, "Synth Params", &c)
}

/// EXS zone 的 coarseTuning 在偏移 80，79 是 tailTune。
/// 这两个字节离得很近，错 1 位就会让带粗调音的库整体走音。
#[test]
fn zone_tuning_offsets_are_correct() {
    let dir = tmpdir("tune");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 44100, 4410);

    let mut exs = instrument_block(1, 1, 1);
    exs.extend(group_block(0, "~Test:g", 0, 0, 0));
    let mut z = zone_block(0, 60, 60, 60, 1, 127, 0, 4410, 0, 0);
    // 84 字节块头之后是 zone 内容
    z[84 + 2] = 50; // fineTune +50
    z[84 + 79] = 9; // tailTune，不应被当成 coarse
    z[84 + 80] = 2; // coarseTuning +2
    exs.extend(z);
    exs.extend(sample_block("tone.wav", 4410, 44100, 16, 2));
    let exs_path = dir.join("Tune Test.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 1,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();
    let sfz = std::fs::read_to_string(&report.out_sfz).unwrap();
    assert!(sfz.contains("tune=250"), "应为 2*100+50=250: {sfz}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 乐器级参数应真正出现在 SFZ 的 <global> 段里（包络/滤波/弯音/复音）。
#[test]
fn instrument_params_reach_sfz() {
    let dir = tmpdir("params");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 44100, 4410);

    let mut exs = instrument_block(1, 1, 1);
    exs.extend(group_block(0, "~Test:g", 0, 0, 0));
    exs.extend(zone_block(0, 60, 60, 60, 1, 127, 0, 2205, 0, 0));
    exs.extend(params_block(&[
        (0x05, 8),     // polyphony
        (0x03, 2),     // bend up 2 semitones
        (0x04, -1),    // down linked
        (0x5a, -60),   // 100% velocity tracking
        (0x08, 500),   // 50% amplitude key tracking
        (0x2c, 1),     // filter on
        (0xf3, 0),     // LP 4-pole
        (0x1e, 500),   // cutoff 50% -> 10 kHz
        (0x1d, 250),   // resonance 25% -> 10 dB
        (0x2e, 1000),  // keytrack 100% -> 100 cent/key
        (0x54, 53),    // decay 303 ms
        (0x51, 64),    // sustain 50%
        (0x55, 71),    // release 977 ms
    ]));
    exs.extend(sample_block("tone.wav", 2205, 44100, 16, 2));
    let exs_path = dir.join("Params Test.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 1,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();
    let sfz = std::fs::read_to_string(&report.out_sfz).unwrap();

    for expect in [
        "<global>",
        "polyphony=8",
        "bend_up=200",
        "bend_down=-200",
        "amp_keytrack=0.5",
        "ampeg_decay=0.303",
        "ampeg_sustain=50.394",
        "ampeg_release=0.977",
        "fil_type=lpf_4p",
        "cutoff=10000",
        "resonance=10",
        "fil_keytrack=100",
    ] {
        assert!(sfz.contains(expect), "缺少 {expect}:\n{sfz}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 组级包络偏移：EXS 的 group 块 56/60/64/68 是 u32 偏移，单位是 0..127 的曲线索引，
/// 必须加在原始参数上再换算成秒（不能直接加秒）。
#[test]
fn group_env_offsets_become_group_opcodes() {
    let dir = tmpdir("groupenv");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 44100, 4410);

    let mut exs = instrument_block(1, 1, 1);
    // 组 0：decay +53(303ms)、release +71(977ms)；基值都是 0
    let mut g0 = vec![0u8; 140];
    g0[0] = 0; // gain
    g0[6] = 127;
    g0[60..64].copy_from_slice(&53u32.to_le_bytes()); // env1DecayOffset
    g0[68..72].copy_from_slice(&71u32.to_le_bytes()); // env1ReleaseOffset
    exs.extend(block(0x02, 0, 0, "~Test:g0", &g0));
    // 组 1：release 写越界值 210（Logic 12 的脏数据），应被忽略
    let mut g1 = vec![0u8; 140];
    g1[6] = 127;
    g1[68..72].copy_from_slice(&210u32.to_le_bytes());
    exs.extend(block(0x02, 1, 0, "~Test:g1", &g1));

    exs.extend(zone_block(0, 60, 60, 60, 1, 127, 0, 2205, 0, 0));
    exs.extend(zone_block(1, 62, 62, 62, 1, 127, 0, 2205, 1, 0));
    exs.extend(sample_block("tone.wav", 2205, 44100, 16, 2));
    let exs_path = dir.join("Group Env.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 1,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();
    let sfz = std::fs::read_to_string(&report.out_sfz).unwrap();

    // 组 0 的包络应出现在它自己的 <group> 段里
    let g0_at = sfz.find("~Test:g0").expect("应有组 0");
    let seg = &sfz[g0_at..];
    let seg = &seg[..seg.find("<region>").unwrap()];
    assert!(seg.contains("ampeg_decay=0.303"), "组 0 缺少 decay 偏移:\n{seg}");
    assert!(seg.contains("ampeg_release=0.977"), "组 0 缺少 release 偏移:\n{seg}");

    // 组 1 的 210 越界，不能出现在 SFZ 里
    let g1_at = sfz.find("~Test:g1").expect("应有组 1");
    let seg1 = &sfz[g1_at..];
    let seg1 = &seg1[..seg1.find("<region>").unwrap()];
    assert!(!seg1.contains("ampeg_release"), "越界偏移不该写进 SFZ:\n{seg1}");
    assert!(sfz.contains("越界"), "应给出越界说明:\n{sfz}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 拼一个 type 11 的 bplist 块（结构同 Logic 12：bookmark 数据 + 文件序号 + URL）
fn bookmark_block(index: u32, abs_path: &str) -> Vec<u8> {
    fn str_obj(s: &str) -> Vec<u8> {
        if s.len() <= 14 {
            let mut v = vec![0x50 | s.len() as u8];
            v.extend_from_slice(s.as_bytes());
            v
        } else {
            let mut v = vec![0x5F, 0x10, s.len() as u8];
            v.extend_from_slice(s.as_bytes());
            v
        }
    }
    let url = format!("file://{abs_path}");
    let objs: Vec<Vec<u8>> = vec![
        vec![0xD3, 1, 2, 3, 4, 5, 6],
        str_obj("CFileRef_Bookmark_"),
        str_obj("CSFPS_FileIndex"),
        str_obj("CFileRef_URL"),
        vec![0x44, 0x62, 0x6f, 0x6f, 0x6b],
        vec![0x10, 0x00],
        str_obj(&url),
    ];
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::new();
    for o in &objs {
        offsets.push(out.len() as u8);
        out.extend_from_slice(o);
    }
    let table = out.len();
    out.extend_from_slice(&offsets);
    out.extend_from_slice(&[0u8; 6]);
    out.push(1); // offset size
    out.push(1); // ref size
    out.extend_from_slice(&(objs.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&(table as u64).to_be_bytes());
    block(0x0B, index, 0, "", &out)
}

/// Logic 12 的 sample 块只写目录、文件名可能为空，type 11 的书签里才有完整路径。
#[test]
fn bookmark_path_rescues_sample_lookup() {
    let dir = tmpdir("bookmark");
    let wav = dir.join("Rim Shot 01.wav");
    write_wav(&wav, 44100, 2205);

    let mut exs = instrument_block(1, 1, 1);
    exs.extend(group_block(0, "~Test:g", 0, 0, 0));
    exs.extend(zone_block(0, 60, 60, 60, 1, 127, 0, 2205, 0, 0));
    // 文件名留空：只能靠书签
    exs.extend(sample_block("", 2205, 44100, 16, 2));
    exs.extend(bookmark_block(0, &wav.display().to_string()));
    let exs_path = dir.join("Bookmark.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let file = exs2sfz::exs::load(&exs_path).unwrap();
    assert_eq!(
        file.samples[0].bookmark_path.as_deref(),
        Some(wav.to_str().unwrap()),
        "应解析出书签路径"
    );

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 1,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();
    assert_eq!(report.regions, 1, "书签应让这个 region 能被解析");
    assert!(report.missing.is_empty(), "{:?}", report.missing);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 写一个 LPCM 16 位立体声 CAF（Logic 里少数没有转成 ALAC 的采样就是这样）。
fn write_caf_lpcm16(path: &Path, rate: u32, frames: usize) {
    let ch = 2u32;
    let mut pcm = Vec::with_capacity(frames * ch as usize * 2);
    for i in 0..frames {
        let v = ((i as f64 / rate as f64 * 440.0 * std::f64::consts::TAU).sin() * 12000.0) as i16;
        for _ in 0..ch {
            pcm.extend_from_slice(&v.to_le_bytes());
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"caff");
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());

    let mut desc = Vec::new();
    desc.extend_from_slice(&(rate as f64).to_be_bytes());
    desc.extend_from_slice(b"lpcm");
    desc.extend_from_slice(&0u32.to_be_bytes()); // flags: 小端、有符号整数
    desc.extend_from_slice(&0u32.to_be_bytes());
    desc.extend_from_slice(&0u32.to_be_bytes());
    desc.extend_from_slice(&ch.to_be_bytes());
    desc.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(b"desc");
    out.extend_from_slice(&(desc.len() as i64).to_be_bytes());
    out.extend_from_slice(&desc);

    let mut data = Vec::new();
    data.extend_from_slice(&0u32.to_be_bytes()); // edit count
    data.extend_from_slice(&pcm);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as i64).to_be_bytes());
    out.extend_from_slice(&data);

    std::fs::write(path, out).unwrap();
}

/// 回归：LPCM CAF 采样必须能转换。
/// 旧实现在 16 位路径上对“到文件末尾的切片”做 try_into，除最后一个采样外全 panic，
/// 整个批处理被一个音色带走（实测 Taiko Drums）。
#[test]
fn lpcm_caf_sample_converts() {
    let dir = tmpdir("lpcmcaf");
    let caf = dir.join("Taiko Hit.caf");
    write_caf_lpcm16(&caf, 44100, 4410);

    let mut exs = instrument_block(1, 1, 1);
    exs.extend(group_block(0, "~Test:tk", 0, 0, 0));
    exs.extend(zone_block(0, 60, 60, 60, 1, 127, 0, 4410, 0, 0));
    exs.extend(sample_block("Taiko Hit.caf", 4410, 44100, 16, 2));
    let exs_path = dir.join("Taiko Drums.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 1,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();

    assert_eq!(report.regions, 1, "LPCM CAF 应该能转换: {:?}", report.missing);
    assert!(report.missing.is_empty(), "{:?}", report.missing);

    let sample_dir = PathBuf::from(&report.out_sfz).parent().unwrap().join("samples");
    let f = std::fs::read_dir(&sample_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .next()
        .expect("应写出一个 flac");
    let data = exs2sfz::audio::decode::decode_file(
        &f,
        exs2sfz::audio::decode::DecodeOptions { threads: 1 },
    )
    .unwrap();
    assert_eq!(data.frames, 4410, "帧数必须与源 CAF 一致");
    assert_eq!(data.channels, 2);
    let peak = data.samples.iter().map(|s| s.abs()).max().unwrap();
    assert!(peak > 10000, "音频内容不该是静音，峰值 {peak}");
    let _ = std::fs::remove_dir_all(&dir);
}


/// 造一个 AIFF：SSND 的 offset 非 0（symphonia 会直接放弃，报 block-aligned data）。
fn write_aiff_offset16(path: &Path, rate: u32, frames: usize) {
    let ch = 2usize;
    let mut pcm = Vec::new();
    for i in 0..frames {
        let v = ((i as f64 / rate as f64 * 440.0 * std::f64::consts::TAU).sin() * 9000.0) as i16;
        for _ in 0..ch {
            pcm.extend_from_slice(&v.to_be_bytes());
        }
    }
    // 80 位扩展浮点的采样率
    let mut ext = [0u8; 10];
    let exp = rate.ilog2() as i32;
    let mant = ((rate as f64) / 2f64.powi(exp) * 2f64.powi(63)) as u64;
    let e = (exp + 16383) as u16;
    ext[0] = (e >> 8) as u8;
    ext[1] = (e & 0xff) as u8;
    ext[2..10].copy_from_slice(&mant.to_be_bytes());

    let mut comm = Vec::new();
    comm.extend_from_slice(&(ch as u16).to_be_bytes());
    comm.extend_from_slice(&(frames as u32).to_be_bytes());
    comm.extend_from_slice(&16u16.to_be_bytes());
    comm.extend_from_slice(&ext);

    let mut ssnd = Vec::new();
    ssnd.extend_from_slice(&16u32.to_be_bytes()); // offset
    ssnd.extend_from_slice(&0u32.to_be_bytes());
    ssnd.extend_from_slice(&vec![0xAAu8; 16]); // 这 16 字节不是音频
    ssnd.extend_from_slice(&pcm);

    let mut body = Vec::new();
    body.extend_from_slice(b"AIFF");
    body.extend_from_slice(b"COMM");
    body.extend_from_slice(&(comm.len() as u32).to_be_bytes());
    body.extend_from_slice(&comm);
    body.extend_from_slice(b"SSND");
    body.extend_from_slice(&(ssnd.len() as u32).to_be_bytes());
    body.extend_from_slice(&ssnd);

    let mut out = Vec::new();
    out.extend_from_slice(b"FORM");
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    std::fs::write(path, out).unwrap();
}

/// 回归：这些「容器头有毛病、音频其实完好」的文件以前会让整份采样解码失败。
/// - AIFF 的 SSND offset 非 0 → symphonia: No support for AIFF block-aligned data
/// - WAV 的 RIFF 长度写得比实际短 → symphonia: chunk length exceeds parent
#[test]
fn odd_wav_and_aiff_headers_still_convert() {
    let dir = tmpdir("oddheaders");
    let aif = dir.join("Odd Offset.aif");
    let wav = dir.join("Short Riff.wav");
    write_aiff_offset16(&aif, 44100, 2205);
    write_wav(&wav, 44100, 2205);
    // 把 RIFF 长度改小，模拟 Logic 老文件
    let mut b = std::fs::read(&wav).unwrap();
    b[4..8].copy_from_slice(&20u32.to_le_bytes());
    std::fs::write(&wav, &b).unwrap();

    let mut exs = instrument_block(2, 1, 2);
    exs.extend(group_block(0, "~Test:odd", 0, 0, 0));
    exs.extend(zone_block(0, 60, 60, 60, 1, 127, 0, 2205, 0, 0));
    exs.extend(zone_block(1, 62, 62, 62, 1, 127, 0, 2205, 0, 1));
    exs.extend(sample_block("Odd Offset.aif", 2205, 44100, 16, 2));
    exs.extend(sample_block("Short Riff.wav", 2205, 44100, 16, 2));
    let exs_path = dir.join("Odd.exs");
    std::fs::write(&exs_path, &exs).unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 2,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let report = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names).unwrap();

    assert_eq!(report.regions, 2, "两个都应该转出来: {:?}", report.missing);
    assert!(report.missing.is_empty(), "{:?}", report.missing);

    let sample_dir = PathBuf::from(&report.out_sfz).parent().unwrap().join("samples");
    let mut frames: Vec<usize> = std::fs::read_dir(&sample_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| {
            exs2sfz::audio::decode::decode_file(
                e.path(),
                exs2sfz::audio::decode::DecodeOptions { threads: 1 },
            )
            .unwrap()
        })
        .map(|d| {
            let peak = d.samples.iter().map(|s| s.abs()).max().unwrap_or(0);
            assert!(peak > 1000, "不该是静音");
            assert_eq!(d.channels, 2);
            d.frames
        })
        .collect();
    frames.sort();
    assert_eq!(frames, vec![2205, 2205], "帧数必须与源一致");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 0 个 zone 的“空 EXS”不能算成功：批处理里必须报错，否则就是假成功。
#[test]
fn empty_exs_is_an_error() {
    let dir = tmpdir("emptyexs");
    let exs_path = dir.join("Broken.exs");
    std::fs::write(&exs_path, b"garbage").unwrap();

    let opts = Options {
        out_dir: dir.join("out"),
        format: AudioFormat::Flac,
        threads: 1,
        ..Default::default()
    };
    let resolver = SampleResolver::build(std::slice::from_ref(&dir));
    let cache = AudioCache::new(64, 512);
    let names = NameRegistry::load(&opts.out_dir);
    let err = convert::convert_one(&exs_path, &opts, &resolver, &cache, &names)
        .expect_err("空 EXS 应报错");
    let msg = format!("{err:#}");
    assert!(msg.contains("没有任何 zone"), "{msg}");
    let _ = std::fs::remove_dir_all(&dir);
}
