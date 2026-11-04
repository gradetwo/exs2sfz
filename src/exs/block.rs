//! EXS24 二进制容器：块读取（大小端双支持）+ MacRoman 名字解码。

use anyhow::{bail, Result};

pub const TYPE_INSTRUMENT: u8 = 0x00;
pub const TYPE_ZONE: u8 = 0x01;
pub const TYPE_GROUP: u8 = 0x02;
pub const TYPE_SAMPLE: u8 = 0x03;
pub const TYPE_PARAMS: u8 = 0x04;
/// 未知块：48 字节，名字为音色名，内容全 0（Logic 新格式，旧版 convertWithMoss 会报错）。
pub const TYPE_UNKNOWN_5: u8 = 0x05;
pub const TYPE_UNKNOWN_7: u8 = 0x07;
pub const TYPE_UNKNOWN_8: u8 = 0x08;
pub const TYPE_BPLIST_LAYOUT: u8 = 0x0A;
pub const TYPE_BPLIST_FILEINFO: u8 = 0x0B;

/// 块头固定 84 字节：4(version/flags) + 4(size) + 4(index) + 4(flags) + 4(magic) + 64(name)
pub const HEADER_LEN: usize = 84;

#[derive(Debug, Clone)]
pub struct Block<'a> {
    /// true = 大端（魔数 SOBT/SOBJ），false = 小端（TBOS/JBOS）
    pub big_endian: bool,
    /// 块类型（低 4 位）
    pub typ: u8,
    /// 原始类型字节（含 0x40/0x80 标志位）
    pub type_and_flags: u8,
    pub size: usize,
    pub index: u32,
    pub flags: u32,
    pub name: String,
    pub data: &'a [u8],
}

impl Block<'_> {
    pub fn unknown_reason(&self) -> String {
        format!(
            "跳过未知块 type={} (0x{:02X}) name={:?} size={}",
            self.typ, self.type_and_flags, self.name, self.size
        )
    }
}

pub struct BlockReader<'a> {
    data: &'a [u8],
    pos: usize,
    big_endian: bool,
}

impl<'a> BlockReader<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() < HEADER_LEN {
            bail!("文件太小（{} 字节），不是 EXS24 二进制文件", data.len());
        }
        let be = match data[0] {
            0 => true,
            1 => false,
            other => bail!("未知的 EXS 字节序标记 0x{other:02X}"),
        };
        Ok(Self { data, pos: 0, big_endian: be })
    }

    pub fn big_endian(&self) -> bool {
        self.big_endian
    }

    /// 读取下一个块；遇到截断返回 Err，正常结束返回 None。
    pub fn next_block(&mut self) -> Option<Result<Block<'a>>> {
        if self.pos + HEADER_LEN > self.data.len() {
            return None;
        }
        let start = self.pos;
        let d = self.data;
        let be = self.big_endian;
        let type_and_flags = d[start + 3];
        let raw_size = read_u32(&d[start + 4..], be) as usize;
        let index = read_u32(&d[start + 8..], be);
        let flags = read_u32(&d[start + 12..], be);

        let magic = &d[start + 16..start + 20];
        let magic_ok = match magic {
            b"TBOS" | b"JBOS" => !be,
            b"SOBT" | b"SOBJ" => be,
            _ => false,
        };
        if !magic_ok {
            return Some(Err(anyhow::anyhow!(
                "块魔数异常 @{}: {:?}（期望 {} 端序）",
                start,
                String::from_utf8_lossy(magic),
                if be { "大" } else { "小" }
            )));
        }

        // 大端变体把 size 的 bit15 当作标志位
        let mut size = raw_size;
        if type_and_flags & 0x80 != 0 {
            size &= 0x7FFF;
        }

        let name = decode_mac_roman(&d[start + 20..start + 84]);
        let body_start = start + HEADER_LEN;
        let body_end = body_start.saturating_add(size);
        if body_end > d.len() {
            return Some(Err(anyhow::anyhow!(
                "块 @{} 声明长度 {} 超出文件范围（name={:?}）",
                start,
                size,
                name
            )));
        }

        self.pos = body_end;
        Some(Ok(Block {
            big_endian: be,
            typ: type_and_flags & 0x0F,
            type_and_flags,
            size,
            index,
            flags,
            name,
            data: &d[body_start..body_end],
        }))
    }
}

pub fn read_u32(b: &[u8], be: bool) -> u32 {
    let a = [
        *b.first().unwrap_or(&0),
        *b.get(1).unwrap_or(&0),
        *b.get(2).unwrap_or(&0),
        *b.get(3).unwrap_or(&0),
    ];
    if be {
        u32::from_be_bytes(a)
    } else {
        u32::from_le_bytes(a)
    }
}

pub fn read_u16(b: &[u8], be: bool) -> u16 {
    let a = [*b.first().unwrap_or(&0), *b.get(1).unwrap_or(&0)];
    if be {
        u16::from_be_bytes(a)
    } else {
        u16::from_le_bytes(a)
    }
}

/// 以 64 字节固定长度存名字，遇 0 截断；非 UTF-8 时按 MacRoman 解码。
pub fn decode_mac_roman(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let raw = &raw[..end];
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.trim_end().to_string();
    }
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b < 0x80 {
            out.push(b as char);
        } else {
            out.push(MAC_ROMAN[(b - 0x80) as usize]);
        }
    }
    out.trim_end().to_string()
}

const MAC_ROMAN: [char; 128] = [
    'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è', //
    'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü', //
    '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø', //
    '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø', //
    '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', '\u{a0}', 'À', 'Ã', 'Õ', 'Œ', 'œ', //
    '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ', //
    '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó', 'Ô', //
    '\u{f8ff}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛', 'ˇ',
];
