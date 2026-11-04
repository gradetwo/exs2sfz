//! 最小二进制 plist（`bplist00`）读取器。
//!
//! 只服务于 EXS 的 type 11 块：Logic 会把每个采样的 macOS 书签（`CFileRef_Bookmark_`）
//! 连同解析好的 `CFileRef_URL` 一起塞进这种块里。EXS 自己的 sample 块只存了
//! 「目录 + 文件名」两段定长字符串（有时目录被截断、文件名是空的），而书签里的
//! URL 是完整路径，正好用来兜底。
//!
//! 这里不追求完整的 plist 语义（日期、UID、集合都做成通用值），
//! 只求对 bplist00 的对象表解析正确、不 panic。

use anyhow::{bail, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Date(f64),
    Data(Vec<u8>),
    Str(String),
    Array(Vec<Value>),
    Dict(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Real(f) => Some(*f as i64),
            _ => None,
        }
    }
}

/// 解析一个完整的 bplist 文档，返回根对象。
pub fn parse(data: &[u8]) -> Result<Value> {
    if data.len() < 8 + 32 {
        bail!("bplist 太短");
    }
    if &data[..8] != b"bplist00" {
        bail!("不是 bplist00");
    }
    let trailer = &data[data.len() - 32..];
    let offset_size = trailer[6] as usize;
    let ref_size = trailer[7] as usize;
    let num_objects = be_u64(&trailer[8..16]) as usize;
    let top = be_u64(&trailer[16..24]) as usize;
    let table_off = be_u64(&trailer[24..32]) as usize;
    if offset_size == 0 || offset_size > 8 || ref_size == 0 || ref_size > 8 {
        bail!("bplist 偏移/引用宽度异常");
    }
    if num_objects == 0 || table_off + num_objects * offset_size > data.len() {
        bail!("bplist 对象表越界");
    }

    let mut offsets = Vec::with_capacity(num_objects);
    for i in 0..num_objects {
        let at = table_off + i * offset_size;
        offsets.push(be_uint(&data[at..at + offset_size]) as usize);
    }

    let parser = Parser {
        data,
        offsets,
        ref_size,
    };
    parser.object(top, 0)
}

struct Parser<'a> {
    data: &'a [u8],
    offsets: Vec<usize>,
    ref_size: usize,
}

impl Parser<'_> {
    fn object(&self, index: usize, depth: usize) -> Result<Value> {
        if depth > 32 {
            bail!("bplist 嵌套过深（可能有环）");
        }
        let at = *self
            .offsets
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("bplist 对象索引越界: {index}"))?;
        let body = self
            .data
            .get(at..)
            .ok_or_else(|| anyhow::anyhow!("bplist 对象偏移越界: {at}"))?;
        let marker = *body.first().ok_or_else(|| anyhow::anyhow!("bplist 截断"))?;
        let hi = marker >> 4;
        let lo = marker & 0x0F;
        match hi {
            0x0 => match marker {
                0x00 => Ok(Value::Null),
                0x08 => Ok(Value::Bool(false)),
                0x09 => Ok(Value::Bool(true)),
                _ => Ok(Value::Null),
            },
            0x1 => {
                let n = 1usize << lo;
                let raw = body.get(1..1 + n).ok_or_else(|| anyhow::anyhow!("bplist 整数截断"))?;
                Ok(Value::Int(be_uint_signed(raw)))
            }
            0x2 => {
                let n = 1usize << lo;
                let raw = body.get(1..1 + n).ok_or_else(|| anyhow::anyhow!("bplist 浮点截断"))?;
                let v = match n {
                    4 => f32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
                    8 => f64::from_be_bytes([
                        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                    ]),
                    _ => 0.0,
                };
                Ok(Value::Real(v))
            }
            0x3 => {
                let raw = body.get(1..9).ok_or_else(|| anyhow::anyhow!("bplist 日期截断"))?;
                Ok(Value::Date(f64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ])))
            }
            0x4..=0x6 => {
                let (count, hdr) = self.count(lo, body)?;
                let start = 1 + hdr;
                match hi {
                    0x4 => {
                        let bytes = body
                            .get(start..start + count)
                            .ok_or_else(|| anyhow::anyhow!("bplist data 截断"))?;
                        Ok(Value::Data(bytes.to_vec()))
                    }
                    0x5 => {
                        let bytes = body
                            .get(start..start + count)
                            .ok_or_else(|| anyhow::anyhow!("bplist 字符串截断"))?;
                        Ok(Value::Str(String::from_utf8_lossy(bytes).into_owned()))
                    }
                    _ => {
                        let bytes = body
                            .get(start..start + count * 2)
                            .ok_or_else(|| anyhow::anyhow!("bplist UTF-16 截断"))?;
                        let units: Vec<u16> = bytes
                            .chunks_exact(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        Ok(Value::Str(String::from_utf16_lossy(&units)))
                    }
                }
            }
            0x8 => {
                let n = lo as usize + 1;
                let raw = body.get(1..1 + n).ok_or_else(|| anyhow::anyhow!("bplist UID 截断"))?;
                Ok(Value::Int(be_uint(raw) as i64))
            }
            0xA..=0xC => {
                let (count, hdr) = self.count(lo, body)?;
                let mut out = Vec::with_capacity(count.min(4096));
                for i in 0..count {
                    let at = 1 + hdr + i * self.ref_size;
                    let r = self.obj_ref(body, at)?;
                    out.push(self.object(r, depth + 1)?);
                }
                Ok(Value::Array(out))
            }
            0xD => {
                let (count, hdr) = self.count(lo, body)?;
                let mut out = Vec::with_capacity(count.min(4096));
                for i in 0..count {
                    let kat = 1 + hdr + i * self.ref_size;
                    let vat = 1 + hdr + (count + i) * self.ref_size;
                    let k = self.obj_ref(body, kat)?;
                    let v = self.obj_ref(body, vat)?;
                    let key = match self.object(k, depth + 1)? {
                        Value::Str(s) => s,
                        other => format!("{other:?}"),
                    };
                    out.push((key, self.object(v, depth + 1)?));
                }
                Ok(Value::Dict(out))
            }
            _ => bail!("未知的 bplist 类型标记 0x{marker:02X}"),
        }
    }

    /// 解析「长度」字段：低 4 位是 0..14 直接当长度，0xF 表示后面跟一个整数对象。
    /// 返回 (长度, 长度字段占用的字节数)。
    fn count(&self, lo: u8, body: &[u8]) -> Result<(usize, usize)> {
        if lo != 0x0F {
            return Ok((lo as usize, 0));
        }
        let im = *body.get(1).ok_or_else(|| anyhow::anyhow!("bplist 长度截断"))?;
        if im >> 4 != 0x1 {
            bail!("bplist 长度字段类型异常: 0x{im:02X}");
        }
        let n = 1usize << (im & 0x0F);
        let raw = body
            .get(2..2 + n)
            .ok_or_else(|| anyhow::anyhow!("bplist 长度整数截断"))?;
        Ok((be_uint(raw) as usize, 1 + n))
    }

    fn obj_ref(&self, body: &[u8], at: usize) -> Result<usize> {
        let raw = body
            .get(at..at + self.ref_size)
            .ok_or_else(|| anyhow::anyhow!("bplist 引用越界"))?;
        Ok(be_uint(raw) as usize)
    }
}

fn be_u64(b: &[u8]) -> u64 {
    be_uint(b)
}

fn be_uint(b: &[u8]) -> u64 {
    let mut v: u64 = 0;
    for &x in b.iter().take(8) {
        v = (v << 8) | x as u64;
    }
    v
}

fn be_uint_signed(b: &[u8]) -> i64 {
    let n = b.len();
    let u = be_uint(b);
    if n < 8 {
        let sign = 1u64 << (n * 8 - 1);
        if u & sign != 0 {
            return (u as i64) - (1i64 << (n * 8));
        }
    }
    u as i64
}

/// 从 EXS 的 type 11 块里取出采样文件的绝对路径。
///
/// 优先用 bplist 里已经解析好的 `CFileRef_URL`；没有时退回到
/// `CFileRef_Bookmark_` 数据块里出现的第一个绝对路径（bookmark 内部也带路径）。
pub fn sample_path(data: &[u8]) -> Option<(String, &'static str)> {
    if let Ok(root) = parse(data) {
        if let Some(url) = root.get("CFileRef_URL").and_then(|v| v.as_str()) {
            if let Some(p) = file_url_to_path(url) {
                return Some((p, "URL"));
            }
        }
        if let Some(Value::Data(blob)) = root.get("CFileRef_Bookmark_") {
            if let Some(p) = scan_path_in_bookmark(blob) {
                return Some((p, "bookmark"));
            }
        }
    }
    // 兜底：直接在块里找 "/..." 开头的可打印串
    scan_path_in_bookmark(data).map(|p| (p, "raw"))
}

/// `file:///Library/Application%20Support/x.caf` → `/Library/Application Support/x.caf`
pub fn file_url_to_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    // file:///path 与 file://localhost/path 两种写法
    let path = if let Some(p) = rest.strip_prefix('/') {
        format!("/{p}")
    } else if let Some(p) = rest.strip_prefix("localhost/") {
        format!("/{p}")
    } else {
        return None;
    };
    let decoded = percent_decode(&path);
    if decoded.is_empty() {
        return None;
    }
    Some(decoded)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = hex_val(b[i + 1]);
            let l = hex_val(b[i + 2]);
            if let (Some(h), Some(l)) = (h, l) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// bookmark 二进制里路径是「长度前缀 + UTF-8」的连串段，
/// 这里找最长的一段以 `/` 开头、且包含 `.caf/.wav/...` 的可打印串。
fn scan_path_in_bookmark(data: &[u8]) -> Option<String> {
    const EXTS: &[&str] = &[".caf", ".aif", ".aiff", ".wav", ".flac", ".mp3", ".m4a", ".sd2"];
    let mut best: Option<String> = None;
    let mut cur: Vec<u8> = Vec::new();
    let flush = |cur: &mut Vec<u8>, best: &mut Option<String>| {
        if cur.len() >= 4 {
            let s = String::from_utf8_lossy(cur).into_owned();
            let lower = s.to_ascii_lowercase();
            if s.starts_with('/')
                && EXTS.iter().any(|e| lower.ends_with(e))
                && best.as_ref().map(|b| s.len() > b.len()).unwrap_or(true)
            {
                *best = Some(s);
            }
        }
        cur.clear();
    };
    for &byte in data {
        if (0x20..0x7F).contains(&byte) {
            cur.push(byte);
        } else {
            flush(&mut cur, &mut best);
        }
    }
    flush(&mut cur, &mut best);
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用真实 EXS 里那种结构的最小 bplist 测一遍：
    /// {"CFileRef_Bookmark_": <data>, "CSFPS_FileIndex": 3, "CFileRef_URL": "file:///..."}
    fn build_fixture() -> Vec<u8> {
        // 手工拼 bplist：对象依次为 dict / "CFileRef_Bookmark_" / "CSFPS_FileIndex" /
        // "CFileRef_URL" / data / int / url 字符串
        let mut objs: Vec<Vec<u8>> = Vec::new();
        let url = "file:///Library/Application%20Support/Logic/Samples/Drums%20&%20Percussion/Conga%20Bright.caf";
        let bookmark_blob = b"\x0c\x00\x00\x00\x01\x01\x00\x00Macintosh HD".to_vec();

        // 0: dict, 3 对
        objs.push(vec![0xD3, 1, 2, 3, 4, 5, 6]);
        // 1: key
        objs.push(ascii("CFileRef_Bookmark_"));
        // 2: key
        objs.push(ascii("CSFPS_FileIndex"));
        // 3: key
        objs.push(ascii("CFileRef_URL"));
        // 4: data
        objs.push(data_obj(&bookmark_blob));
        // 5: int 3
        objs.push(vec![0x10, 3]);
        // 6: url
        objs.push(ascii(url));

        let mut out = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for o in &objs {
            offsets.push(out.len());
            out.extend_from_slice(o);
        }
        let table_off = out.len();
        for o in &offsets {
            out.push(*o as u8);
        }
        let mut trailer = vec![0u8; 6];
        trailer.push(1); // offset size
        trailer.push(1); // ref size
        trailer.extend_from_slice(&(objs.len() as u64).to_be_bytes());
        trailer.extend_from_slice(&0u64.to_be_bytes());
        trailer.extend_from_slice(&(table_off as u64).to_be_bytes());
        out.extend_from_slice(&trailer);
        out
    }

    fn ascii(s: &str) -> Vec<u8> {
        let mut v = vec![0x50 | (s.len() as u8 & 0x0F)];
        if s.len() > 14 {
            v[0] = 0x5F;
            v.push(0x10);
            v.push(s.len() as u8);
        }
        v.extend_from_slice(s.as_bytes());
        v
    }

    fn data_obj(b: &[u8]) -> Vec<u8> {
        let mut v = vec![0x40 | (b.len() as u8 & 0x0F)];
        if b.len() > 14 {
            v[0] = 0x4F;
            v.push(0x10);
            v.push(b.len() as u8);
        }
        v.extend_from_slice(b);
        v
    }

    #[test]
    fn parses_dict_and_url() {
        let data = build_fixture();
        let root = parse(&data).expect("应能解析");
        assert_eq!(root.get("CSFPS_FileIndex").and_then(|v| v.as_i64()), Some(3));
        assert_eq!(
            root.get("CFileRef_URL").and_then(|v| v.as_str()),
            Some("file:///Library/Application%20Support/Logic/Samples/Drums%20&%20Percussion/Conga%20Bright.caf")
        );
        let (p, how) = sample_path(&data).expect("应取到路径");
        assert_eq!(how, "URL");
        assert_eq!(
            p,
            "/Library/Application Support/Logic/Samples/Drums & Percussion/Conga Bright.caf"
        );
    }

    #[test]
    fn url_decoding() {
        assert_eq!(
            file_url_to_path("file:///a%20b/c%2Bd.wav").as_deref(),
            Some("/a b/c+d.wav")
        );
        assert!(file_url_to_path("http://x/y").is_none());
        assert_eq!(
            file_url_to_path("file://localhost/Users/x/y.aif").as_deref(),
            Some("/Users/x/y.aif")
        );
    }

    #[test]
    fn falls_back_to_scanning_bookmark() {
        let blob = b"\x00\x00\x00\x01\x01\x00\x00Macintosh HD\x00\x00/Library/Samples/A B.wav\xff\xff";
        let (p, how) = sample_path(blob).expect("应能扫出路径");
        assert_eq!(how, "raw");
        assert_eq!(p, "/Library/Samples/A B.wav");
    }
}
