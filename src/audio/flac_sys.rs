//! 通过 dlopen 动态加载系统 libFLAC 做编码。
//!
//! 为什么不用纯 Rust 编码器：libFLAC 有手写 NEON/SSE 汇编、wasted-bits 检测、
//! 更好的立体声去相关和 rice 参数搜索。实测（见 README 基准）在同样的 24bit
//! 立体声素材上，libFLAC 比 flacenc 快 2–6 倍，输出体积小 2–4 倍。
//!
//! 用动态加载而不是链接期依赖，好处是：
//!   * 用户没装 flac 时二进制照样能跑（自动回退到 flac 命令行 / 内置编码器）
//!   * 不引入 C 构建依赖，`cargo build` 不需要 cmake / libFLAC-dev
//!   * 同一个二进制能用在 macOS（brew 的 libFLAC.dylib）、Linux、Windows 上

use std::ffi::c_void;
use std::sync::OnceLock;

/// libFLAC 的压缩级别（0 = 最快，8 = 最小）
pub fn level_for_effort(effort: super::flac::FlacEffort) -> u32 {
    match effort {
        super::flac::FlacEffort::Fast => 0,
        super::flac::FlacEffort::Normal => 5,
        super::flac::FlacEffort::Best => 8,
    }
}

#[allow(non_snake_case, clippy::type_complexity)]
struct Api {
    new: unsafe extern "C" fn() -> *mut c_void,
    delete: unsafe extern "C" fn(*mut c_void),
    set_channels: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    set_bits: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    set_rate: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    set_level: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    set_total: unsafe extern "C" fn(*mut c_void, u64) -> i32,
    set_md5: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    init_stream: unsafe extern "C" fn(
        *mut c_void,
        Option<WriteCb>,
        Option<unsafe extern "C" fn()>,
        Option<unsafe extern "C" fn()>,
        Option<unsafe extern "C" fn()>,
        *mut c_void,
    ) -> i32,
    process: unsafe extern "C" fn(*mut c_void, *const i32, u32) -> i32,
    finish: unsafe extern "C" fn(*mut c_void) -> i32,
    /// 保留 Library 所有权，防止句柄被卸载
    _lib: libloading::Library,
}

// 函数指针 + Library 只在进程内共享，libFLAC 本身是线程安全的（每个 encoder 独立）
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

type WriteCb = unsafe extern "C" fn(
    *const c_void,
    *const u8,
    usize,
    u32,
    u32,
    *mut c_void,
) -> i32;

/// libFLAC 的 write 回调状态：把编码输出直接追加到 Vec
struct Sink {
    buf: Vec<u8>,
}

unsafe extern "C" fn write_cb(
    _enc: *const c_void,
    buffer: *const u8,
    bytes: usize,
    _samples: u32,
    _current_frame: u32,
    client_data: *mut c_void,
) -> i32 {
    if client_data.is_null() || buffer.is_null() {
        return 1; // FLAC__STREAM_ENCODER_WRITE_STATUS_FATAL_ERROR
    }
    let sink = &mut *(client_data as *mut Sink);
    sink.buf
        .extend_from_slice(std::slice::from_raw_parts(buffer, bytes));
    0 // OK
}

/// 各平台常见的库文件名，按优先级尝试
fn candidate_names() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &[
            "libFLAC.14.dylib",
            "libFLAC.12.dylib",
            "libFLAC.dylib",
            "/opt/homebrew/lib/libFLAC.dylib",
            "/usr/local/lib/libFLAC.dylib",
            "/opt/homebrew/opt/flac/lib/libFLAC.dylib",
        ]
    }
    #[cfg(target_os = "windows")]
    {
        &["libFLAC.dll", "FLAC.dll"]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        &[
            "libFLAC.so.14",
            "libFLAC.so.12",
            "libFLAC.so.8",
            "libFLAC.so",
            "/usr/lib/x86_64-linux-gnu/libFLAC.so.12",
            "/usr/lib/aarch64-linux-gnu/libFLAC.so.12",
        ]
    }
}

static API: OnceLock<Option<Api>> = OnceLock::new();

fn api() -> Option<&'static Api> {
    API.get_or_init(|| unsafe { load().ok() }).as_ref()
}

unsafe fn load() -> Result<Api, Box<dyn std::error::Error>> {
    let mut last_err: Option<Box<dyn std::error::Error>> = None;
    for name in candidate_names() {
        let lib = match unsafe { libloading::Library::new(name) } {
            Ok(l) => l,
            Err(e) => {
                last_err = Some(Box::new(e));
                continue;
            }
        };
        match unsafe { open(lib) } {
            Ok(api) => return Ok(api),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| "找不到 libFLAC".into()))
}

/// 取一个符号并解引用成函数指针
unsafe fn sym<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<T, Box<dyn std::error::Error>> {
    let s: libloading::Symbol<T> = unsafe { lib.get(name)? };
    Ok(*s)
}

unsafe fn open(lib: libloading::Library) -> Result<Api, Box<dyn std::error::Error>> {
    unsafe {
        Ok(Api {
            new: sym(&lib, b"FLAC__stream_encoder_new\0")?,
            delete: sym(&lib, b"FLAC__stream_encoder_delete\0")?,
            set_channels: sym(&lib, b"FLAC__stream_encoder_set_channels\0")?,
            set_bits: sym(&lib, b"FLAC__stream_encoder_set_bits_per_sample\0")?,
            set_rate: sym(&lib, b"FLAC__stream_encoder_set_sample_rate\0")?,
            set_level: sym(&lib, b"FLAC__stream_encoder_set_compression_level\0")?,
            set_total: sym(&lib, b"FLAC__stream_encoder_set_total_samples_estimate\0")?,
            set_md5: sym(&lib, b"FLAC__stream_encoder_set_do_md5\0")?,
            init_stream: sym(&lib, b"FLAC__stream_encoder_init_stream\0")?,
            process: sym(&lib, b"FLAC__stream_encoder_process_interleaved\0")?,
            finish: sym(&lib, b"FLAC__stream_encoder_finish\0")?,
            _lib: lib,
        })
    }
}

/// libFLAC 是否可用
pub fn available() -> bool {
    api().is_some()
}

/// 用 libFLAC 编码。samples 为交错 i32（值域 ±2^(bits-1)）。
pub fn encode(
    samples: &[i32],
    channels: usize,
    bits: u32,
    rate: u32,
    level: u32,
) -> Result<Vec<u8>, String> {
    let api = api().ok_or_else(|| "libFLAC 未加载".to_string())?;
    let channels = channels.clamp(1, 8) as u32;
    let bits = bits.clamp(4, 32);
    let frames = samples.len() / channels as usize;
    if frames == 0 {
        return Err("没有可编码的样本".into());
    }

    unsafe {
        let enc = (api.new)();
        if enc.is_null() {
            return Err("FLAC__stream_encoder_new 失败".into());
        }
        // 用一个小守卫确保任何提前返回都会释放 encoder
        struct Guard<'a>(*mut c_void, &'a Api);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                unsafe { (self.1.delete)(self.0) }
            }
        }
        let guard = Guard(enc, api);

        (api.set_channels)(enc, channels);
        (api.set_bits)(enc, bits);
        (api.set_rate)(enc, rate);
        (api.set_level)(enc, level.min(8));
        (api.set_total)(enc, frames as u64);
        // MD5 对完整性校验有用，libFLAC 的实现在 ARM/x86 上都有加速，保留
        (api.set_md5)(enc, 1);

        let mut sink = Sink {
            buf: Vec::with_capacity(frames * channels as usize * 2),
        };
        let status = (api.init_stream)(
            enc,
            Some(write_cb),
            None,
            None,
            None,
            &mut sink as *mut Sink as *mut c_void,
        );
        if status != 0 {
            return Err(format!("FLAC__stream_encoder_init_stream 失败: {status}"));
        }
        let ok = (api.process)(enc, samples.as_ptr(), frames as u32);
        let fin = (api.finish)(enc);
        drop(guard);
        if ok == 0 {
            return Err("FLAC__stream_encoder_process_interleaved 失败".into());
        }
        if fin == 0 {
            return Err("FLAC__stream_encoder_finish 失败".into());
        }
        Ok(sink.buf)
    }
}
