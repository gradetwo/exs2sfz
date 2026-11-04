use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;

use exs2sfz::audio::flac::{self, Backend, FlacEffort};
use exs2sfz::convert::{self, AudioCache, AudioFormat, NameRegistry, Options, Report};
use exs2sfz::exs;
use exs2sfz::progress;
use exs2sfz::resolve::SampleResolver;

#[derive(Parser, Debug)]
#[command(
    name = "exs2sfz",
    version,
    about = "Logic Pro EXS24 (.exs) -> SFZ 转换器，采样并行转 FLAC",
    long_about = None
)]
struct Cli {
    /// .exs 文件或目录（目录会递归查找）
    #[arg(value_name = "INPUT")]
    inputs: Vec<PathBuf>,

    /// 输出目录
    #[arg(short, long, default_value = "sfz_out", value_name = "DIR")]
    out: PathBuf,

    /// 搜索采样的根目录，可重复；默认取输入目录与 .exs 所在目录向上 3 级祖先
    #[arg(long = "sample-root", value_name = "DIR")]
    sample_roots: Vec<PathBuf>,

    /// 输出音频格式
    #[arg(long, default_value = "flac", value_name = "flac|wav|copy")]
    format: String,

    /// FLAC 压缩力度
    #[arg(long, default_value = "normal", value_name = "fast|normal|best")]
    flac_effort: String,

    /// 并行线程数（默认 = CPU 核数）
    #[arg(short = 'j', long, value_name = "N")]
    jobs: Option<usize>,

    /// 采样与 sfz 放在同一层目录（默认放在 samples/ 子目录）
    #[arg(long)]
    flat: bool,

    /// 已解码音频缓存上限（MB），多个音色共用同一个 consolidated 文件时可加速
    #[arg(long, default_value_t = 2048, value_name = "MB")]
    cache_mb: usize,

    /// 同时解码的音频内存预算（MB），默认按物理内存自动取 1/3（2048–16384）。
    /// 超过预算的解码会排队而不是把机器打进 swap
    #[arg(long, value_name = "MB")]
    mem_mb: Option<usize>,

    /// 多久没有任何进展就打印「当前卡在哪」；0 关闭（默认 15 秒）
    #[arg(long, default_value_t = 15, value_name = "SEC")]
    stall_warn: u64,

    /// 单个音色超过这么多秒没跑完就放弃它、继续下一个；0 = 不限制（默认）
    ///
    /// 批量跑整晚时用：某个音色如果卡在慢盘/网络卷上，不至于把后面几百个一起拖死。
    #[arg(long, default_value_t = 0, value_name = "SEC")]
    instrument_timeout: u64,

    /// 只解析和统计，不写文件
    #[arg(long)]
    dry_run: bool,

    /// 写完后重新解码每个 FLAC 校验帧数（更慢但可确认没有写坏）
    #[arg(long)]
    verify: bool,

    /// 关闭轮循：同一键位有多个 group 时改为叠加播放（默认轮循）
    #[arg(long)]
    no_round_robin: bool,

    /// 跳过已经转换过的音色（断点续跑）
    #[arg(long)]
    skip_existing: bool,

    /// 不把包络/滤波器写进 SFZ（播放器不支持这些 opcode 时用）
    #[arg(long)]
    no_instrument_params: bool,

    /// 不输出排他组（group/off_by）；convertWithMoss 也不输出，需要逐音符对比时用
    #[arg(long)]
    no_choke: bool,

    /// 打印 .exs 的结构信息后退出
    #[arg(long)]
    inspect: bool,

    /// FLAC 编码后端：auto 会挑当前机器上最快的
    #[arg(long, default_value = "auto", value_name = "auto|libflac|cli|builtin")]
    backend: String,

    /// 列出各编码后端是否可用后退出
    #[arg(long)]
    backends: bool,

    /// 输出 JSON 报告路径
    #[arg(long, value_name = "FILE")]
    report: Option<PathBuf>,

    /// 全局 polyphony（写入 <global>），0 表示不写
    #[arg(long, default_value_t = 0)]
    polyphony: i32,

    /// 安静模式：只输出汇总
    #[arg(short, long)]
    quiet: bool,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();

    let backend = Backend::parse(&cli.backend)
        .with_context(|| format!("未知编码后端: {}（可选 auto/libflac/cli/builtin）", cli.backend))?;
    flac::set_backend(backend);

    if cli.backends {
        println!("{}", flac::backend_report());
        return Ok(ExitCode::SUCCESS);
    }

    if cli.inputs.is_empty() {
        anyhow::bail!("请给出至少一个 .exs 文件或目录（用 --help 查看用法）");
    }

    // macOS 默认把工作线程提到 user-initiated QoS：否则系统可能把它们丢到能效核
    // 并按后台任务降频，M 系列芯片上实测吞吐差 20% 以上。
    #[cfg(target_os = "macos")]
    unsafe {
        let _ = libc::pthread_set_qos_class_self_np(
            libc::qos_class_t::QOS_CLASS_USER_INITIATED,
            0,
        );
    }

    let threads = cli.jobs.unwrap_or_else(default_threads);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();

    let format = AudioFormat::parse(&cli.format)
        .with_context(|| format!("未知输出格式: {}（可选 flac/wav/copy）", cli.format))?;
    let effort = FlacEffort::parse(&cli.flac_effort)
        .with_context(|| format!("未知压缩力度: {}", cli.flac_effort))?;

    let exs_files = collect_exs(&cli.inputs)?;
    if exs_files.is_empty() {
        anyhow::bail!("没有找到任何 .exs 文件");
    }

    if cli.inspect {
        for f in &exs_files {
            inspect(f)?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    // 采样根目录：显式指定 > 输入目录 > .exs 所在目录及向上 3 级祖先（取最浅的一个）
    let mut roots: Vec<PathBuf> = cli.sample_roots.clone();
    if roots.is_empty() {
        roots = default_roots(&exs_files, &cli.inputs);
    }
    roots.sort();
    roots.dedup();

    if !cli.quiet {
        eprintln!(
            "发现 {} 个 .exs；采样根目录 {} 个；线程 {}；输出 {:?}；编码器 {}",
            exs_files.len(),
            roots.len(),
            threads,
            format,
            flac::active_backend().name()
        );
    }
    let resolver = SampleResolver::build(&roots);
    if !cli.quiet {
        eprintln!("采样索引完成：{} 个音频文件", resolver.files_indexed);
    }

    let mem_mb = cli.mem_mb.unwrap_or_else(auto_mem_mb).max(256);
    let opts = Arc::new(Options {
        out_dir: cli.out.clone(),
        format,
        effort,
        threads,
        flat: cli.flat,
        dry_run: cli.dry_run,
        polyphony: cli.polyphony,
        verify: cli.verify,
        round_robin: !cli.no_round_robin,
        skip_existing: cli.skip_existing,
        choke: !cli.no_choke,
        instrument_params: !cli.no_instrument_params,
        mem_budget_mb: mem_mb,
    });
    let cache = Arc::new(AudioCache::new(cli.cache_mb, mem_mb));
    if !cli.quiet {
        eprintln!(
            "内存预算 {} MB（并行解码总量上限），缓存上限 {} MB",
            mem_mb,
            cache.cache_budget_mb()
        );
    }
    let names = Arc::new(NameRegistry::load(&cli.out));
    let resolver = Arc::new(resolver);
    let timeout = (cli.instrument_timeout > 0)
        .then(|| std::time::Duration::from_secs(cli.instrument_timeout));

    // 卡顿看门狗：批量跑几十分钟时，屏幕静止是最难受的状态——一旦超过 --stall-warn
    // 没有进展，就把每个音色当前的阶段打出来（解码哪个文件、编码到第几个）。
    let watchdog = if cli.quiet || cli.dry_run {
        progress::Watchdog::spawn(std::time::Duration::ZERO)
    } else {
        progress::Watchdog::spawn(std::time::Duration::from_secs(cli.stall_warn))
    };

    let done = AtomicUsize::new(0);
    let total = exs_files.len();
    let results: Mutex<Vec<Report>> = Mutex::new(Vec::with_capacity(total));

    // 分批并发：既让多核吃满，又限制同时解码的音频数量（控制峰值内存）。
    // 音色级并发用独立 OS 线程，不用 rayon：音色内部还要解码（会被内存门控阻塞）、
    // 还要做 ALAC 分组并行和编码并行。三层 rayon 嵌套 + 中间阻塞等待，等于把线程池
    // 自己锁死——0.2.4 里那批「CPU 0%、五个音色同时卡住」就是这么来的。
    let wave = (threads / 2).clamp(1, 6);
    let cursor = AtomicUsize::new(0);
    let print_lock = Mutex::new(());
    std::thread::scope(|s| {
        for _ in 0..wave {
            s.spawn(|| loop {
                let i = cursor.fetch_add(1, Ordering::Relaxed);
                if i >= total {
                    break;
                }
                let report = run_one_isolated(&exs_files[i], &opts, &resolver, &cache, &names, timeout);
                if !cli.quiet {
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    // 多线程同时往 stderr 写会把行写串，统一在一把锁里输出
                    let _g = print_lock.lock().unwrap_or_else(|e| e.into_inner());
                    print_progress(n, total, &report);
                }
                results.lock().unwrap_or_else(|e| e.into_inner()).push(report);
            });
        }
    });

    let results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    drop(watchdog);
    summarize(&results, cli.quiet, cli.dry_run);

    if let Some(path) = &cli.report {
        let json = serde_json::to_string_pretty(&results)?;
        std::fs::write(path, json).with_context(|| format!("写报告失败: {}", path.display()))?;
        if !cli.quiet {
            eprintln!("报告已写入 {}", path.display());
        }
    }

    let failed = results.iter().filter(|r| r.error.is_some()).count();
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// 单个音色的转换入口：把 panic 也当成「这一个音色失败」，不让它波及整批。
///
/// rayon 的 worker 线程 panic 后会沿 join 冒泡，直接带走整批 892 个音色；
/// 大批量转换里这很致命——一个畸形采样不值得毁掉一晚上的工作。
///
/// 给了 `timeout` 时再套一层：跑在独立线程里，超时就直接放弃它继续下一个。
/// 卡在慢盘 / 网络卷 / iCloud 占位文件上的读取是没法中断的，只能把它丢下。
fn run_one_isolated(
    path: &Path,
    opts: &Arc<Options>,
    resolver: &Arc<SampleResolver>,
    cache: &Arc<AudioCache>,
    names: &Arc<NameRegistry>,
    timeout: Option<std::time::Duration>,
) -> Report {
    let Some(limit) = timeout else {
        return run_guarded(path, opts, resolver, cache, names);
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = (
        path.to_path_buf(),
        Arc::clone(opts),
        Arc::clone(resolver),
        Arc::clone(cache),
        Arc::clone(names),
    );
    let spawned = std::thread::Builder::new()
        .name(format!("exs-{}", path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")))
        .spawn(move || {
            let (p, o, r, c, n) = owned;
            let _ = tx.send(run_guarded(&p, &o, &r, &c, &n));
        });
    if spawned.is_err() {
        return run_guarded(path, opts, resolver, cache, names);
    }
    match rx.recv_timeout(limit) {
        Ok(report) => report,
        Err(_) => Report {
            exs: path.display().to_string(),
            error: Some(format!(
                "超过 {}s 没有跑完，已放弃这个音色继续后面的（多半卡在磁盘读取；\
                 可用 --instrument-timeout 调整，或单独跑它排查）",
                limit.as_secs()
            )),
            ..Default::default()
        },
    }
}

fn run_guarded(
    path: &Path,
    opts: &Options,
    resolver: &SampleResolver,
    cache: &AudioCache,
    names: &NameRegistry,
) -> Report {
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        convert::convert_one(path, opts, resolver, cache, names)
    }));
    match out {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Report {
            exs: path.display().to_string(),
            error: Some(format!("{e:#}")),
            ..Default::default()
        },
        Err(payload) => Report {
            exs: path.display().to_string(),
            error: Some(format!(
                "内部错误，已跳过该音色（其余音色继续）: {}",
                panic_message(payload.as_ref())
            )),
            ..Default::default()
        },
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知 panic".to_string()
    }
}

fn print_progress(n: usize, total: usize, r: &Report) {
    if r.skipped {
        eprintln!("[{n}/{total}] 跳过（已存在）{}", r.instrument);
        return;
    }
    if let Some(e) = &r.error {
        eprintln!("[{n}/{total}] x {}: {e}", r.exs);
        return;
    }
    eprintln!(
        "[{n}/{total}] {} -> {} regions, {} 采样, {} KB, {:.2}s{}",
        r.instrument,
        r.regions,
        r.unique_samples,
        r.written_bytes / 1024,
        r.elapsed_ms as f64 / 1000.0,
        if r.missing.is_empty() {
            String::new()
        } else {
            format!(", 缺失 {}", r.missing.len())
        }
    );
    // 缺失只报个数字等于没说：必须当场给出来是哪几个文件 / 哪个 zone
    if !r.missing.is_empty() {
        if r.regions == 0 {
            eprintln!("    └ 没有可用区域，原因：");
        }
        for m in r.missing.iter().take(2) {
            eprintln!("    └ {m}");
        }
        if r.missing.len() > 2 {
            eprintln!(
                "    └ …… 另有 {} 处（跑完看汇总，或加 --report 输出全文）",
                r.missing.len() - 2
            );
        }
    }
}

fn summarize(results: &[Report], quiet: bool, dry_run: bool) {
    let ok: Vec<&Report> = results
        .iter()
        .filter(|r| r.error.is_none() && !r.skipped)
        .collect();
    let skipped = results.iter().filter(|r| r.skipped).count();
    let failed = results.iter().filter(|r| r.error.is_some()).count();
    let zones: usize = ok.iter().map(|r| r.zones).sum();
    let regions: usize = ok.iter().map(|r| r.regions).sum();
    let samples: usize = ok.iter().map(|r| r.unique_samples).sum();
    let bytes: u64 = ok.iter().map(|r| r.written_bytes).sum();
    let missing: usize = ok.iter().map(|r| r.missing.len()).sum();
    let elapsed: u128 = results.iter().map(|r| r.elapsed_ms).sum();

    if !quiet {
        eprintln!();
        eprintln!("================ 汇总 ================");
        eprintln!(
            "音色: {} 个成功 / {failed} 个失败 / {skipped} 个已存在跳过",
            ok.len()
        );
        eprintln!("zone: {zones}，region: {regions}，写出采样: {samples} 个");
        eprintln!(
            "输出体积: {:.2} MB{}",
            bytes as f64 / 1024.0 / 1024.0,
            if dry_run { "（--dry-run 未压缩估算）" } else { "" }
        );
        if missing > 0 {
            eprintln!("缺失采样引用: {missing} 处");
            // 按文件名归并：一眼看出「到底缺的是哪几个文件」，而不是 900 个音色各报 10 条
            let mut agg: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
            for r in &ok {
                for (name, cnt) in &r.missing_files {
                    *agg.entry(name.as_str()).or_default() += cnt;
                }
            }
            let mut v: Vec<(&str, usize)> = agg.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            if !v.is_empty() {
                eprintln!("缺失的文件（按引用的 zone 数排序）：");
                for (name, cnt) in v.iter().take(20) {
                    eprintln!("  - {name}　{cnt} 个 zone");
                }
                if v.len() > 20 {
                    eprintln!("  …… 另有 {} 个文件，见 --report 的 JSON", v.len() - 20);
                }
            }

            // 按目录再看一遍：整目录缺失（附加内容没装）和零散缺文件，处理方式完全不同
            let mut dagg: std::collections::BTreeMap<&str, usize> =
                std::collections::BTreeMap::new();
            for r in &ok {
                for (dir, cnt) in &r.missing_dirs {
                    *dagg.entry(dir.as_str()).or_default() += cnt;
                }
            }
            let mut dv: Vec<(&str, usize)> = dagg.into_iter().collect();
            dv.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            if !dv.is_empty() {
                eprintln!("缺失集中在这些目录（按 zone 数排序）：");
                for (dir, cnt) in dv.iter().take(10) {
                    eprintln!("  - {dir}　{cnt} 个 zone");
                }
                if dv.len() > 10 {
                    eprintln!("  …… 另有 {} 个目录", dv.len() - 10);
                }
                eprintln!(
                    "  注：EXS 里若指向 Library/Application Support/com.apple.musicapps.legacycontent 或\n      Library/Application Support/Logic，那是 Logic 的可选附加内容，需要在 Logic 里\n      「下载附加内容」装上，或者用 --sample-root 指向它的实际位置。"
                );
            }
        }
        // 0 区域 = 这个音色白转了，单独列出来，不然会被 892 行进度刷过去
        let empty: Vec<&Report> = ok.iter().copied().filter(|r| r.regions == 0).collect();
        if !empty.is_empty() {
            eprintln!("0 区域的音色: {} 个", empty.len());
            for r in empty.iter().take(15) {
                let why = r.missing.first().map(|s| s.as_str()).unwrap_or("EXS 里没有 zone");
                eprintln!("  - {}：{why}", r.instrument);
            }
            if empty.len() > 15 {
                eprintln!("  …… 其余 {} 个见 --report 输出的 JSON", empty.len() - 15);
            }
        }
        let failed_list: Vec<&Report> = results.iter().filter(|r| r.error.is_some()).collect();
        if !failed_list.is_empty() {
            eprintln!("失败音色: {} 个", failed_list.len());
            for r in failed_list.iter().take(15) {
                let name = if r.instrument.is_empty() { &r.exs } else { &r.instrument };
                eprintln!("  - {name}：{}", r.error.as_deref().unwrap_or(""));
            }
            if failed_list.len() > 15 {
                eprintln!("  …… 其余 {} 个见 --report 输出的 JSON", failed_list.len() - 15);
            }
        }
        eprintln!("累计耗时（各音色相加）: {:.1}s", elapsed as f64 / 1000.0);
    }
}

/// 默认线程数：用满全部物理核（M 系列的性能核 + 能效核一起上，总吞吐最高）
fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

/// 物理内存的 1/3，夹在 2048–16384 MB。
///
/// 预算给太小会把并发解码全卡在排队上（每个 kit 解码后就是 1–2 GB），
/// 给太大则会把机器打进 swap —— 而 swap 起来以后整机 CPU 会掉到 0%，
/// 看起来就像「卡死」，比排队慢得多。
fn auto_mem_mb() -> usize {
    let total = physical_memory_bytes().unwrap_or(8u64 << 30);
    ((total / 3) / 1048576).clamp(2048, 16384) as usize
}

fn physical_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        return String::from_utf8_lossy(&out.stdout).trim().parse().ok();
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb * 1024);
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

fn collect_exs(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {

    let mut out = Vec::new();
    for input in inputs {
        if input.is_file() {
            out.push(input.clone());
            continue;
        }
        if !input.exists() {
            anyhow::bail!("输入不存在: {}", input.display());
        }
        for entry in walkdir::WalkDir::new(input)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| !is_junk_dir(e.path()))
            .filter_map(|e| e.ok())
        {
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("exs"))
                    .unwrap_or(false)
            {
                out.push(entry.path().to_path_buf());
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn inspect(path: &Path) -> Result<()> {
    let file = exs::load(path)?;
    println!("=== {}", path.display());
    println!(
        "  名称: {}  格式: {:?}  zone: {}  group: {}  sample: {}  参数项: {}",
        file.name,
        file.source_format,
        file.zones.len(),
        file.groups.len(),
        file.samples.len(),
        file.params.len()
    );

    let ip = &file.instrument;
    println!("  --- 乐器级参数 ---");
    println!(
        "  volume={} dB  pan={}  transpose={}  tune={}semi{:+}cent  polyphony={}  mono_legato={}",
        ip.volume_db,
        ip.pan,
        ip.transpose,
        ip.coarse_tune,
        ip.fine_tune,
        ip.polyphony,
        ip.mono_legato
    );
    println!(
        "  bend_up={}cent  bend_down={}cent  amp_veltrack={}%  amp_keytrack={} dB/key",
        ip.bend_up_cents, ip.bend_down_cents, ip.amp_veltrack, ip.amp_keytrack
    );
    println!("  ENV1 (amp)   : {}", desc_env(&ip.amp_env));
    println!("  ENV2 (filter): {}", desc_env(&ip.filter_env));
    match &ip.filter {
        Some(f) => println!(
            "  filter: {} cutoff={:.0} Hz (raw {}‰) reso={:.1} dB keytrack={:.0} cent/key env_depth={:.0} cent veltrack={:.0} cent",
            f.sfz_type(),
            f.cutoff_hz(),
            f.cutoff_raw,
            f.resonance_db(),
            f.keytrack_cents(),
            f.env_depth_cents,
            f.veltrack_cents
        ),
        None => println!("  filter: 关闭"),
    }
    for (i, l) in ip.lfos.iter().enumerate() {
        println!(
            "  LFO{}: wave={:?} rate_raw={} fade_raw={} key_trigger={}",
            i + 1,
            l.wave,
            l.rate_raw,
            l.fade_raw,
            l.key_trigger
        );
    }
    if !ip.mods.is_empty() {
        println!("  调制矩阵 ({} 条):", ip.mods.len());
        for m in &ip.mods {
            println!(
                "    src={} via={} -> dst={} amount={} bypass={}",
                m.source, m.via, m.destination, m.amount, m.bypass
            );
        }
    }
    println!("  --- 块类型 ---");
    for (t, (count, bytes)) in &file.block_summary {
        println!("  type {t:2} (0x{t:02X}): {count:5} 个 / {bytes:9} 字节  {}", block_meaning(*t));
    }
    if !file.articulation_names.is_empty() {
        println!(
            "  type 7 显示名 {} 个: {}",
            file.articulation_names.len(),
            file.articulation_names.join(" | ")
        );
    }
    if !ip.unknown_ids.is_empty() {
        println!(
            "  未映射参数 ID: {}",
            ip.unknown_ids
                .iter()
                .map(|v| format!("0x{v:02X}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }

    for (i, g) in file.groups.iter().take(50).enumerate() {
        let env = if g.env_offsets_out_of_range() {
            format!(
                "{}/{}/{}/{}(越界，已忽略)",
                g.env_attack_offset, g.env_decay_offset, g.env_sustain_offset, g.env_release_offset
            )
        } else {
            format!(
                "{}/{}/{}/{}",
                g.env_attack_offset, g.env_decay_offset, g.env_sustain_offset, g.env_release_offset
            )
        };
        println!(
            "  group {i}: {:?} vol={} pan={} excl={} poly={} release={} rnd={} cutoff_raw={} reso_raw={} env_raw={}",
            g.name,
            g.gain_db,
            g.pan,
            g.exclusive,
            g.polyphony,
            g.release_trigger,
            g.sample_select_random,
            g.cutoff_offset,
            g.resonance_offset,
            env
        );
    }
    let with_bookmark = file.samples.iter().filter(|s| s.bookmark_path.is_some()).count();
    if with_bookmark > 0 {
        println!(
            "  书签路径: {}/{} 个采样有 type 11 书签，例: {:?}",
            with_bookmark,
            file.samples.len(),
            file.samples
                .iter()
                .find_map(|s| s.bookmark_path.as_deref())
                .unwrap_or("")
        );
    }
    for (i, s) in file.samples.iter().take(10).enumerate() {
        println!(
            "  sample {i}: {:?} path={:?} {}Hz {}bit {}ch {}frames compressed={}",
            s.file_name, s.file_path, s.sample_rate, s.bits, s.channels, s.length_frames, s.compressed
        );
        if let Some(b) = &s.bookmark_path {
            println!("            书签: {b}");
        }
    }
    for z in file.zones.iter().take(10) {
        println!(
            "  zone: key={} range={}-{} vel={}-{} start={} end={} loop={} ({}-{}) dir={} eqpow={} to_end={} tune={}/{} gain={} pan={} grp={} smp={}",
            z.key,
            z.key_low,
            z.key_high,
            z.vel_low,
            z.vel_high,
            z.start,
            z.end,
            z.loop_on,
            z.loop_start,
            z.loop_end,
            z.loop_dir,
            z.loop_equal_power,
            z.loop_to_end_on_release,
            z.coarse_tune,
            z.fine_tune,
            z.gain_db,
            z.pan,
            z.group_index,
            z.sample_index
        );
    }
    if !file.warnings.is_empty() {
        println!("  警告:");
        for w in file.warnings.iter().take(20) {
            println!("    - {w}");
        }
    }
    Ok(())
}

fn block_meaning(t: u8) -> &'static str {
    match t {
        0 => "instrument 头",
        1 => "zone 采样映射",
        2 => "group 组",
        3 => "sample 文件引用",
        4 => "乐器参数（包络/滤波/调制）",
        5 => "tagged records（浮点，不参与多采样）",
        7 => "音色显示名（内容为空，已识别）",
        8 => "group 文件夹标记（4 字节，已识别）",
        10 => "bplist：Sampler 布局",
        11 => "bplist：macOS 文件书签（含采样真实路径）",
        _ => "未识别",
    }
}

fn desc_env(e: &exs::Envelope) -> String {
    format!(
        "delay={:.4}s attack={:.4}s hold={:.4}s decay={:.4}s sustain={:.1}% release={:.4}s vel2atk={:+.4}s slope={:+.2}",
        e.delay_sec,
        e.attack_sec,
        e.hold_sec,
        e.decay_sec,
        e.sustain * 100.0,
        e.release_sec,
        e.vel2attack_sec,
        e.attack_slope
    )
}

/// 默认采样根目录：输入目录 + 每个 .exs 所在目录及其向上 3 级祖先，
/// 最后只保留最浅的若干个（避免重复遍历同一棵树）。
/// 跳过明显的垃圾目录，避免在用户主目录上递归时白扫
fn is_junk_dir(p: &Path) -> bool {
    let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        name,
        ".git" | ".svn" | ".Trash" | "node_modules" | "__MACOSX" | ".Spotlight-V100"
            | ".DocumentRevisions-V100" | ".TemporaryItems"
    )
}

/// Logic Pro 的采样可能所在的标准位置。
///
/// Logic Pro 12 起，Apple 把工厂音色库合并成 `~/Music/Logic Pro Library.bundle`
/// （本质上是目录，内部是 `Plug-In Settings/Sampler/` + `Samples/`）。
/// 旧版本则散落在 `Audio Music Apps` / `Application Support/Logic`。
fn logic_library_roots() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        v.push(home.join("Music/Logic Pro Library.bundle"));
        v.push(home.join("Music/Audio Music Apps"));
        v.push(home.join("Library/Application Support/Logic"));
        v.push(home.join("Library/Application Support/com.apple.musicapps.content"));
    }
    v.push(PathBuf::from("/Library/Application Support/Logic"));
    v.retain(|p| p.exists());
    v
}

fn default_roots(exs_files: &[PathBuf], inputs: &[PathBuf]) -> Vec<PathBuf> {
    const BLOCKLIST: &[&str] = &["/", "/tmp", "/mnt", "/media", "/Volumes", "/Users", "/home", "/root", "/var"];
    let mut cands: Vec<PathBuf> = Vec::new();
    for input in inputs {
        if input.is_dir() {
            cands.push(input.clone());
        }
    }
    for f in exs_files {
        let mut cur = f.parent();
        let mut level = 0;
        while let Some(d) = cur {
            if level > 3 {
                break;
            }
            let s = d.to_string_lossy().to_string();
            let depth = d.components().count();
            if depth >= 2 && !BLOCKLIST.contains(&s.as_str()) {
                cands.push(d.to_path_buf());
            }
            cur = d.parent();
            level += 1;
        }
    }
    // 用户没显式给 --sample-root 时，补上 Logic 的标准库位置，
    // 这样 `~/Music/Logic Pro Library.bundle` 里的采样也能自动找到。
    cands.extend(logic_library_roots());

    // 去掉被其它候选目录包含的（只保留最浅的一层）
    cands.sort_by_key(|p| (p.components().count(), p.clone()));
    let mut kept: Vec<PathBuf> = Vec::new();
    for c in cands {
        if !kept.iter().any(|k| c.starts_with(k)) {
            kept.push(c);
        }
    }
    kept
}

