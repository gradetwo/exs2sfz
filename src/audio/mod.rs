//! 音频解码 / 切片 / 编码。

pub mod aiff;
pub mod caf;
pub mod decode;
pub mod flac;
pub mod flac_cli;
pub mod flac_sys;
pub mod memgate;
pub mod pcm;
pub mod wave;

/// 解码后的音频：交错存储、以“原始位深”的整数值表示（16bit 即 -32768..32767）。
#[derive(Debug, Clone)]
pub struct AudioData {
    pub rate: u32,
    pub channels: usize,
    pub bits: u32,
    pub frames: usize,
    pub samples: Vec<i32>,
}

impl AudioData {
    pub fn duration_secs(&self) -> f64 {
        if self.rate == 0 {
            0.0
        } else {
            self.frames as f64 / self.rate as f64
        }
    }

    /// 取出 [start, end) 帧区间的交错样本（越界自动裁剪）。
    pub fn slice_frames(&self, start: usize, end: usize) -> &[i32] {
        let ch = self.channels;
        let start = start.min(self.frames);
        let end = end.min(self.frames).max(start);
        &self.samples[start * ch..end * ch]
    }

    pub fn bytes(&self) -> usize {
        self.samples.len() * std::mem::size_of::<i32>()
    }
}
