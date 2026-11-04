//! 编码后端口径基准：对同一份 PCM 分别用内置 flacenc 与外部 flac 命令，比较耗时与体积。
//! 用法： cargo run --release --example bench_enc -- /tmp/bench24.wav

use std::time::Instant;

use exs2sfz::audio::decode::{decode_file, DecodeOptions};
use exs2sfz::audio::flac::{encode, FlacEffort};

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("需要 wav 路径");
    let t = Instant::now();
    let a = decode_file(&path, DecodeOptions { threads: 8 })?;
    println!(
        "解码 {} 帧 {}ch {}bit {}Hz 用时 {:.2}s",
        a.frames,
        a.channels,
        a.bits,
        a.rate,
        t.elapsed().as_secs_f64()
    );
    let seconds = a.frames as f64 / a.rate as f64;
    println!("音频时长 {:.1}s", seconds);

    for (name, effort) in [
        ("fast", FlacEffort::Fast),
        ("normal", FlacEffort::Normal),
        ("best", FlacEffort::Best),
    ] {
        let t = Instant::now();
        let out = encode(&a.samples, a.channels, a.bits, a.rate, effort)?;
        let e = t.elapsed().as_secs_f64();
        println!(
            "内置 flacenc/{name:<6} {:>6.2}s  {:>7.2} MB  {:>6.1}x 实时  {:>5.1} MB/s",
            e,
            out.len() as f64 / 1048576.0,
            seconds / e,
            out.len() as f64 / 1048576.0 / e
        );
    }
    Ok(())
}
