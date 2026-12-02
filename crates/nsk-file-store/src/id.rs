//! 文件缓存的 `fileId` 生成与校验。
//!
//! `fileId` 必须是密码学随机、不可预测的，长度固定，字符集不含易混淆字符
//! （Crockford Base32：去掉 `I` / `L` / `O` / `U`）。
//! 16 个字符 × 5 bit = 80 bit 熵，足以抵抗在线枚举。

use std::fmt;
use std::str::FromStr;

use crate::StoreError;

/// Crockford Base32 字母表，无 `I` / `L` / `O` / `U`。
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `fileId` 字符长度。
pub const FILE_ID_LEN: usize = 16;

/// 随机源字节数：10 字节 = 80 bit = 16 个 Base32 字符（无填充）。
const RANDOM_BYTES: usize = 10;

/// 文件缓存标识符。
///
/// 只能通过 [`FileId::generate`] 或 [`FileId::parse`] 构造，
/// 内部保证字符集与长度合法。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(String);

impl FileId {
    /// 生成一个新的随机 `fileId`。
    pub fn generate() -> Result<Self, StoreError> {
        let mut raw = [0u8; RANDOM_BYTES];
        getrandom::fill(&mut raw).map_err(|err| StoreError::Entropy(err.to_string()))?;
        Ok(Self(encode(&raw)))
    }

    /// 解析客户端传入的 `fileId`。
    ///
    /// 大小写不敏感（统一转大写），非法字符或长度不符直接拒绝，
    /// 不做任何“容错修正”，避免把畸形输入带进哈希表。
    pub fn parse(input: impl AsRef<str>) -> Result<Self, StoreError> {
        let raw = input.as_ref();
        if raw.len() != FILE_ID_LEN {
            return Err(StoreError::InvalidId(raw.to_string()));
        }

        let mut normalized = String::with_capacity(FILE_ID_LEN);
        for ch in raw.chars() {
            let upper = ch.to_ascii_uppercase();
            if !ALPHABET.contains(&(upper as u8)) {
                return Err(StoreError::InvalidId(raw.to_string()));
            }
            normalized.push(upper);
        }

        Ok(Self(normalized))
    }

    /// 借用为字符串切片。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for FileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileId({})", self.0)
    }
}

impl FromStr for FileId {
    type Err = StoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl AsRef<str> for FileId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl serde::Serialize for FileId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for FileId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(FILE_ID_LEN);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;

    for &byte in bytes {
        acc = (acc << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 0x1f) as usize] as char);
        }
    }

    if bits > 0 {
        out.push(ALPHABET[((acc << (5 - bits)) & 0x1f) as usize] as char);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_well_formed_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1024 {
            let id = FileId::generate().expect("entropy available");
            assert_eq!(id.as_str().len(), FILE_ID_LEN);
            assert!(id.as_str().bytes().all(|b| ALPHABET.contains(&b)));
            assert!(seen.insert(id.as_str().to_string()), "duplicate fileId");
        }
    }

    #[test]
    fn parse_is_case_insensitive() {
        let id = FileId::generate().unwrap();
        let lower = id.as_str().to_lowercase();
        assert_eq!(FileId::parse(&lower).unwrap(), id);
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(FileId::parse("short").is_err());
        assert!(FileId::parse("0123456789ABCDE-").is_err());
        assert!(FileId::parse("0123456789ABCDEFG").is_err());
        assert!(FileId::parse("").is_err());
    }
}
