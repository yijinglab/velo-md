//! 二进制差分更新引擎（`VDELTA01` 容器 + `qbsdiff` 纯 Rust bsdiff 4.x）与
//! Ed25519 / Minisign 非对称签名校验（`ed25519-dalek` `verify_strict`）。
//!
//! 设计特点：
//! - 100% 纯 Rust，零 OpenSSL / libbz2 C 工具链依赖；
//! - 差分补丁头内置 8 字节魔数 `VDELTA01`、源/目标精确字节长度与双 SHA-256 指纹，
//!   补丁应用前核验旧文件、应用后核验新文件，并强制 200 MiB 目标体积硬上限防内存炸弹；
//! - 非对称签名同时兼容标准 Minisign 纯 Ed25519（`RW...` 公钥 + `.minisig` 文件）与 Hex 格式，
//!   严格调用 `VerifyingKey::verify_strict` 抵御签名延展性攻击。

use std::fs;
use std::io::Cursor;
use std::path::Path;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use qbsdiff::{Bsdiff, Bspatch};

use crate::updater::Sha256;

/// 自校验二进制差分补丁魔数头。
pub const VDELTA_MAGIC: &[u8; 8] = b"VDELTA01";
/// 固定头部字节数：`8 (magic) + 8 (src_len) + 8 (dst_len) + 32 (src_sha) + 32 (dst_sha)`。
pub const VDELTA_HEADER_LEN: usize = 88;
/// 允许重建的目标安装包最大体积（200 MiB，与 `updater.rs` 一致，防解压/差分炸弹）。
pub const MAX_DELTA_TARGET_BYTES: u64 = 200 * 1024 * 1024;

/// Minisign 纯 Ed25519 算法标识（`"Ed"` = `[0x45, 0x64]`）。
const MINISIGN_ALG_ED: [u8; 2] = *b"Ed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaHeader {
    pub source_size: u64,
    pub target_size: u64,
    pub source_sha256: [u8; 32],
    pub target_sha256: [u8; 32],
}

impl DeltaHeader {
    #[allow(dead_code)]
    pub fn source_sha256_hex(&self) -> String {
        bytes_to_hex(&self.source_sha256)
    }

    #[allow(dead_code)]
    pub fn target_sha256_hex(&self) -> String {
        bytes_to_hex(&self.target_sha256)
    }
}

#[derive(Debug, Clone)]
pub struct DeltaBuildStats {
    pub source_size: u64,
    pub target_size: u64,
    pub delta_size: u64,
    pub source_sha256: String,
    pub target_sha256: String,
    pub delta_sha256: String,
}

#[derive(Debug, Clone)]
pub struct DeltaApplyStats {
    pub target_size: u64,
    pub target_sha256: String,
}

/// 解析并校验 `VDELTA01` 补丁头。
pub fn parse_delta_header(delta_bytes: &[u8]) -> Result<DeltaHeader, String> {
    if delta_bytes.len() < VDELTA_HEADER_LEN {
        return Err(format!(
            "差分补丁过短（{} B < {VDELTA_HEADER_LEN} B 头部长度）",
            delta_bytes.len()
        ));
    }
    if &delta_bytes[..8] != VDELTA_MAGIC {
        return Err("差分补丁魔数校验失败（期望 VDELTA01）".to_owned());
    }
    let source_size = u64::from_le_bytes(
        delta_bytes[8..16]
            .try_into()
            .map_err(|_| "解析 source_size 失败".to_owned())?,
    );
    let target_size = u64::from_le_bytes(
        delta_bytes[16..24]
            .try_into()
            .map_err(|_| "解析 target_size 失败".to_owned())?,
    );
    if target_size > MAX_DELTA_TARGET_BYTES {
        return Err(format!(
            "安全拦截：差分目标体积 ({target_size} B) 超过 200 MiB 硬上限"
        ));
    }
    let mut source_sha256 = [0u8; 32];
    let mut target_sha256 = [0u8; 32];
    source_sha256.copy_from_slice(&delta_bytes[24..56]);
    target_sha256.copy_from_slice(&delta_bytes[56..88]);
    Ok(DeltaHeader {
        source_size,
        target_size,
        source_sha256,
        target_sha256,
    })
}

/// 从 `old_bytes` 与 `new_bytes` 生成自校验 `VDELTA01` 二进制差分补丁。
pub fn make_delta(old_bytes: &[u8], new_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if new_bytes.len() as u64 > MAX_DELTA_TARGET_BYTES {
        return Err("目标文件体积超出 200 MiB 差分上限".to_owned());
    }
    let src_hash = sha256_bytes(old_bytes);
    let dst_hash = sha256_bytes(new_bytes);

    let mut patch_payload = Vec::with_capacity((new_bytes.len() / 8).clamp(1024, 8 * 1024 * 1024));
    Bsdiff::new(old_bytes, new_bytes)
        .compare(Cursor::new(&mut patch_payload))
        .map_err(|e| format!("bsdiff 差分计算失败: {e}"))?;

    let mut out = Vec::with_capacity(VDELTA_HEADER_LEN + patch_payload.len());
    out.extend_from_slice(VDELTA_MAGIC);
    out.extend_from_slice(&(old_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&(new_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&src_hash);
    out.extend_from_slice(&dst_hash);
    out.extend_from_slice(&patch_payload);
    Ok(out)
}

/// 将 `VDELTA01` 差分补丁应用到 `old_bytes`，并执行源/目标双重 SHA-256 严格核验。
pub fn apply_delta(old_bytes: &[u8], delta_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let hdr = parse_delta_header(delta_bytes)?;
    if old_bytes.len() as u64 != hdr.source_size {
        return Err(format!(
            "基准文件大小不匹配（当前 {} B，补丁期望 {} B）",
            old_bytes.len(),
            hdr.source_size
        ));
    }
    let actual_src_hash = sha256_bytes(old_bytes);
    if !constant_time_eq_32(&actual_src_hash, &hdr.source_sha256) {
        return Err("基准文件 SHA-256 与差分补丁不匹配（当前版本或构建不一致）".to_owned());
    }

    let payload = &delta_bytes[VDELTA_HEADER_LEN..];
    let patcher =
        Bspatch::new(payload).map_err(|e| format!("差分补丁流格式损坏 (bspatch): {e}"))?;
    let hint = patcher.hint_target_size();
    if hint > MAX_DELTA_TARGET_BYTES {
        return Err(format!(
            "安全拦截：bspatch 声明目标体积 ({hint} B) 超过 200 MiB 硬上限"
        ));
    }
    if hint != hdr.target_size {
        return Err(format!(
            "安全拦截：补丁头目标长度 ({}) 与 bspatch 元数据 ({hint}) 不一致",
            hdr.target_size
        ));
    }

    let mut target = Vec::with_capacity(hdr.target_size as usize);
    patcher
        .apply(old_bytes, Cursor::new(&mut target))
        .map_err(|e| format!("应用差分补丁失败: {e}"))?;

    if target.len() as u64 != hdr.target_size {
        return Err(format!(
            "重建产物长度异常（实际 {} B，期望 {} B）",
            target.len(),
            hdr.target_size
        ));
    }
    let actual_dst_hash = sha256_bytes(&target);
    if !constant_time_eq_32(&actual_dst_hash, &hdr.target_sha256) {
        return Err("安全拦截：差分重建产物的 SHA-256 校验未通过，补丁疑似损坏或被篡改".to_owned());
    }
    Ok(target)
}

/// CLI 工具接口：为磁盘上的旧版/新版文件生成 `.vdelta` 补丁。
pub fn make_delta_files(
    old_path: &Path,
    new_path: &Path,
    out_path: &Path,
) -> Result<DeltaBuildStats, String> {
    let old_bytes = fs::read(old_path)
        .map_err(|e| format!("读取旧版本文件 {} 失败: {e}", old_path.display()))?;
    let new_bytes = fs::read(new_path)
        .map_err(|e| format!("读取新版本文件 {} 失败: {e}", new_path.display()))?;
    let delta = make_delta(&old_bytes, &new_bytes)?;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
    }
    fs::write(out_path, &delta)
        .map_err(|e| format!("写入差分补丁 {} 失败: {e}", out_path.display()))?;
    Ok(DeltaBuildStats {
        source_size: old_bytes.len() as u64,
        target_size: new_bytes.len() as u64,
        delta_size: delta.len() as u64,
        source_sha256: bytes_to_hex(&sha256_bytes(&old_bytes)),
        target_sha256: bytes_to_hex(&sha256_bytes(&new_bytes)),
        delta_sha256: bytes_to_hex(&sha256_bytes(&delta)),
    })
}

/// CLI 工具接口：使用磁盘上的 `.vdelta` 补丁重建目标文件。
pub fn apply_delta_files(
    old_path: &Path,
    delta_path: &Path,
    out_path: &Path,
) -> Result<DeltaApplyStats, String> {
    let old_bytes = fs::read(old_path)
        .map_err(|e| format!("读取基准文件 {} 失败: {e}", old_path.display()))?;
    let delta_bytes = fs::read(delta_path)
        .map_err(|e| format!("读取差分补丁 {} 失败: {e}", delta_path.display()))?;
    let target = apply_delta(&old_bytes, &delta_bytes)?;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
    }
    fs::write(out_path, &target)
        .map_err(|e| format!("写入重建文件 {} 失败: {e}", out_path.display()))?;
    Ok(DeltaApplyStats {
        target_size: target.len() as u64,
        target_sha256: bytes_to_hex(&sha256_bytes(&target)),
    })
}

// ------------------------------------------------------------------ Ed25519 / Minisign 非对称签名校验

#[derive(Debug, Clone)]
pub struct ParsedPublicKey {
    pub key_id: Option<[u8; 8]>,
    pub verifying_key: VerifyingKey,
}

#[derive(Debug, Clone)]
pub struct ParsedSignature {
    pub key_id: Option<[u8; 8]>,
    pub signature: Signature,
}

/// 解析公钥：支持标准 Minisign `RW...` Base64（42 字节 = `Ed` + 8B key_id + 32B pubkey）或 64 位 Hex Ed25519 公钥。
pub fn parse_public_key(raw: &str) -> Result<ParsedPublicKey, String> {
    let candidate = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:") && !l.starts_with('#'))
        .ok_or_else(|| "公钥内容为空".to_owned())?;

    if candidate.len() == 64 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex_to_bytes(candidate)?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "Ed25519 公钥长度必须为 32 字节".to_owned())?;
        let verifying_key =
            VerifyingKey::from_bytes(&arr).map_err(|e| format!("非法 Ed25519 公钥: {e}"))?;
        return Ok(ParsedPublicKey {
            key_id: None,
            verifying_key,
        });
    }

    let decoded = base64_decode(candidate)?;
    if decoded.len() == 42 && decoded[0..2] == MINISIGN_ALG_ED {
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&decoded[2..10]);
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&decoded[10..42]);
        let verifying_key =
            VerifyingKey::from_bytes(&pk).map_err(|e| format!("非法 Minisign Ed25519 公钥: {e}"))?;
        return Ok(ParsedPublicKey {
            key_id: Some(key_id),
            verifying_key,
        });
    }
    if decoded.len() == 32 {
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&decoded);
        let verifying_key =
            VerifyingKey::from_bytes(&pk).map_err(|e| format!("非法 Base64 Ed25519 公钥: {e}"))?;
        return Ok(ParsedPublicKey {
            key_id: None,
            verifying_key,
        });
    }

    Err("无法识别公钥格式（支持 Minisign RW... 或 64 位 Hex Ed25519 公钥）".to_owned())
}

/// 解析离线签名：支持标准 Minisign `.minisig`（74 字节 = `Ed` + 8B key_id + 64B sig）、
/// `velo-ed25519-v1:<128-hex>`、原始 128 位 Hex 或 Base64 64 字节签名。
pub fn parse_signature(raw: &str) -> Result<ParsedSignature, String> {
    let candidate = raw
        .lines()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && !l.starts_with("untrusted comment:")
                && !l.starts_with("trusted comment:")
                && !l.starts_with('#')
        })
        .ok_or_else(|| "签名内容为空".to_owned())?;

    let hex_body = candidate
        .strip_prefix("velo-ed25519-v1:")
        .unwrap_or(candidate);
    if hex_body.len() == 128 && hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex_to_bytes(hex_body)?;
        let arr: [u8; 64] = bytes
            .try_into()
            .map_err(|_| "Ed25519 签名长度必须为 64 字节".to_owned())?;
        return Ok(ParsedSignature {
            key_id: None,
            signature: Signature::from_bytes(&arr),
        });
    }

    let decoded = base64_decode(candidate)?;
    if decoded.len() == 74 {
        if decoded[0..2] != MINISIGN_ALG_ED {
            return Err(format!(
                "不支持的 Minisign 算法标识 {:?}（当前支持纯 Ed25519 \"Ed\" 模式）",
                &decoded[0..2]
            ));
        }
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&decoded[2..10]);
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&decoded[10..74]);
        return Ok(ParsedSignature {
            key_id: Some(key_id),
            signature: Signature::from_bytes(&sig),
        });
    }
    if decoded.len() == 64 {
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&decoded);
        return Ok(ParsedSignature {
            key_id: None,
            signature: Signature::from_bytes(&sig),
        });
    }

    Err("无法识别签名格式（支持 Minisign .minisig 或 Ed25519 Hex/Base64 签名）".to_owned())
}

/// 使用 `VerifyingKey::verify_strict` 对任意载荷执行抗延展性 Ed25519 严格验签。
pub fn verify_ed25519_detached(
    payload: &[u8],
    sig_text: &str,
    pubkey_text: &str,
) -> Result<(), String> {
    let pk = parse_public_key(pubkey_text)?;
    let sig = parse_signature(sig_text)?;
    if let (Some(pk_id), Some(sig_id)) = (pk.key_id, sig.key_id) {
        if pk_id != sig_id {
            return Err("安全拦截：签名 Key ID 与官方固定公钥不匹配".to_owned());
        }
    }
    pk.verifying_key
        .verify_strict(payload, &sig.signature)
        .map_err(|_| "安全拦截：Ed25519 非对称签名校验失败，清单或产物疑似被篡改！".to_owned())
}

/// 从 32 字节 Hex 或 Base64 私钥种子解析 `SigningKey`，生成标准 Minisign `.minisig` 文本与对应 `RW...` 公钥。
pub fn sign_ed25519_minisig(
    payload: &[u8],
    secret_seed_raw: &str,
    comment: &str,
) -> Result<(String, String), String> {
    let seed = parse_secret_seed(secret_seed_raw)?;
    let signing_key = SigningKey::from_bytes(&seed);
    let verifying_key = signing_key.verifying_key();
    let pk_bytes = verifying_key.to_bytes();
    let key_id = derive_key_id(&pk_bytes);

    let sig = signing_key.sign(payload);
    let mut sig_blob = Vec::with_capacity(74);
    sig_blob.extend_from_slice(&MINISIGN_ALG_ED);
    sig_blob.extend_from_slice(&key_id);
    sig_blob.extend_from_slice(&sig.to_bytes());

    let mut pk_blob = Vec::with_capacity(42);
    pk_blob.extend_from_slice(&MINISIGN_ALG_ED);
    pk_blob.extend_from_slice(&key_id);
    pk_blob.extend_from_slice(&pk_bytes);

    let clean_comment = comment.replace(['\r', '\n'], " ");
    let minisig = format!(
        "untrusted comment: {clean_comment}\n{}\n",
        base64_encode(&sig_blob)
    );
    let minisign_pub = base64_encode(&pk_blob);
    Ok((minisig, minisign_pub))
}

fn parse_secret_seed(raw: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex_to_bytes(trimmed)?;
        return bytes
            .try_into()
            .map_err(|_| "Ed25519 私钥种子必须为 32 字节".to_owned());
    }
    let decoded = base64_decode(trimmed)?;
    if decoded.len() == 32 {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&decoded);
        return Ok(seed);
    }
    Err("Ed25519 私钥种子格式错误（需 64 位 Hex 或 32 字节 Base64）".to_owned())
}

fn derive_key_id(pubkey: &[u8; 32]) -> [u8; 8] {
    let h = sha256_bytes(pubkey);
    let mut id = [0u8; 8];
    id.copy_from_slice(&h[..8]);
    id
}

// ------------------------------------------------------------------ 内部轻量编解码辅助

pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

pub(crate) fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn hex_to_bytes(hex: &str) -> Result<Vec<u8>, String> {
    if hex.len() % 2 != 0 {
        return Err("十六进制字符串长度必须为偶数".to_owned());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0]).ok_or_else(|| "非法十六进制字符".to_owned())?;
        let lo = hex_nibble(pair[1]).ok_or_else(|| "非法十六进制字符".to_owned())?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() || clean.len() % 4 != 0 {
        return Err("Base64 长度非法".to_owned());
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for quad in clean.chunks_exact(4) {
        let a = val(quad[0]).ok_or_else(|| "Base64 含非法字符".to_owned())?;
        let b = val(quad[1]).ok_or_else(|| "Base64 含非法字符".to_owned())?;
        let c_pad = quad[2] == b'=';
        let d_pad = quad[3] == b'=';
        let c = if c_pad {
            0
        } else {
            val(quad[2]).ok_or_else(|| "Base64 含非法字符".to_owned())?
        };
        let d = if d_pad {
            0
        } else {
            val(quad[3]).ok_or_else(|| "Base64 含非法字符".to_owned())?
        };
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        if !c_pad {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if !d_pad {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vdelta_roundtrip_compresses_binary_and_reconstructs_exact_target() {
        // 构造 256 KiB 伪可执行镜像（含 MZ 头与确定性伪随机代码段）
        let mut old_bin = Vec::with_capacity(256 * 1024);
        old_bin.extend_from_slice(b"MZ\x90\x00");
        let mut x = 0x1234_5678u32;
        for _ in 4..(256 * 1024) {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            old_bin.push((x >> 24) as u8);
        }

        // 模拟版本升级：替换若干函数片段并插入一段新特性代码
        let mut new_bin = old_bin.clone();
        for i in 0..128 {
            new_bin[4096 + i] ^= 0x5A;
        }
        new_bin.splice(100_000..100_064, vec![0xCC; 512]);
        new_bin.extend_from_slice(b"VELO-MD-NEW-FEATURE-PAYLOAD");

        let delta = make_delta(&old_bin, &new_bin).expect("make_delta");
        assert!(delta.starts_with(VDELTA_MAGIC));
        assert!(
            delta.len() < new_bin.len() / 10,
            "delta ({} B) should be <10% of full binary ({} B)",
            delta.len(),
            new_bin.len()
        );

        let rebuilt = apply_delta(&old_bin, &delta).expect("apply_delta");
        assert_eq!(rebuilt, new_bin);
    }

    #[test]
    fn vdelta_rejects_wrong_base_tampered_payload_and_oversized_header() {
        let old_a = b"MZ_OLD_VERSION_BINARY_0001_ABCDEFGH";
        let new_b = b"MZ_NEW_VERSION_BINARY_0002_ABCDEFGH_EXTRA";
        let delta = make_delta(old_a, new_b).expect("make_delta");

        // 1) 错误基线文件必须拒绝
        let mut wrong_base = old_a.to_vec();
        wrong_base[10] ^= 0x01;
        assert!(apply_delta(&wrong_base, &delta).is_err());

        // 2) 篡改补丁字节必须被拦截
        let mut tampered = delta.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(apply_delta(old_a, &tampered).is_err());

        // 3) 伪造超大目标体积头（>200 MiB）必须在分配前拦截
        let mut bomb = delta.clone();
        let huge: u64 = 512 * 1024 * 1024;
        bomb[16..24].copy_from_slice(&huge.to_le_bytes());
        assert!(parse_delta_header(&bomb).is_err());
    }

    #[test]
    fn ed25519_rfc8032_vector_and_minisign_strict_verification() {
        // RFC 8032 Section 7.1 TEST 1 (empty message)
        let rfc_pub_hex = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        let rfc_sig_hex = concat!(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155",
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        );
        assert!(verify_ed25519_detached(b"", rfc_sig_hex, rfc_pub_hex).is_ok());
        assert!(verify_ed25519_detached(b"tampered", rfc_sig_hex, rfc_pub_hex).is_err());

        // Minisign 生成 -> 严格验签 -> 防篡改 / 防换钥
        let seed_hex = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let manifest = br#"{"repo":"yijinglab/velo-md","tag":"v1.2.0","assets":[]}"#;
        let (minisig, minisign_pub) =
            sign_ed25519_minisig(manifest, seed_hex, "signature from velo-md release CI")
                .expect("sign minisig");
        assert!(minisign_pub.starts_with("RW"));
        assert!(verify_ed25519_detached(manifest, &minisig, &minisign_pub).is_ok());

        // 1-byte tampering fails
        let mut tampered_manifest = manifest.to_vec();
        tampered_manifest[10] = b'X';
        assert!(verify_ed25519_detached(&tampered_manifest, &minisig, &minisign_pub).is_err());

        // Different keypair fails
        let other_seed = "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb";
        let (_, other_pub) = sign_ed25519_minisig(manifest, other_seed, "other").unwrap();
        assert!(verify_ed25519_detached(manifest, &minisig, &other_pub).is_err());
    }
}
