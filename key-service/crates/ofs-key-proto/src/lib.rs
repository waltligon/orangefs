//! Wire protocol, AEAD helpers and OFSENC1 header support for the OrangeFS
//! key service.  Hot-path encoding is hand-written and allocation-light.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::fmt;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const PROTO_VERSION: u8 = 1;
/// Client frames may carry an export of the sealed KEK set.  1 MiB holds
/// several thousand versions.  Larger frames are rejected.
pub const MAX_FRAME: usize = 1024 * 1024;
pub const DEK_LEN: usize = 32;
pub const KEK_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const OID_LEN: usize = 16;
pub const KEK_ID_MAX: usize = 64;
pub const WRAP_LOCAL_LEN: usize = DEK_LEN + TAG_LEN; // 48
/// salt[16] || nonce[12] || ciphertext[32] || tag[16]
pub const WRAP_SALT_LEN: usize = 16;
pub const WRAP_KS_LEN: usize = WRAP_SALT_LEN + NONCE_LEN + DEK_LEN + TAG_LEN; // 76
pub const HDR_MAX: usize = 512;

pub const WRAP_LABEL: &[u8] = b"OFS-KEY-WRAP-v1";
pub const SEAL_LABEL: &[u8] = b"OFS-KEY-SEAL-v1";
pub const EXPORT_LABEL: &[u8] = b"OFS-KEY-EXPORT-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    CreateDek = 1,
    Unwrap = 2,
    BatchCreate = 3,
    BatchUnwrap = 4,
    Rewrap = 5,
    Rotate = 6,
    Export = 7,
    Restore = 8,
    Health = 9,
    ReplicaPrepare = 20,
    ReplicaCommit = 21,
    ReplicaFetch = 22,
    ReplicaRepair = 23,
    PurgeIdentity = 24,
    RaftRpc = 30,
    SetPolicy = 31,
    SetRevoked = 32,
    Retire = 33,
}

impl Op {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::CreateDek,
            2 => Self::Unwrap,
            3 => Self::BatchCreate,
            4 => Self::BatchUnwrap,
            5 => Self::Rewrap,
            6 => Self::Rotate,
            7 => Self::Export,
            8 => Self::Restore,
            9 => Self::Health,
            20 => Self::ReplicaPrepare,
            21 => Self::ReplicaCommit,
            22 => Self::ReplicaFetch,
            23 => Self::ReplicaRepair,
            24 => Self::PurgeIdentity,
            30 => Self::RaftRpc,
            31 => Self::SetPolicy,
            32 => Self::SetRevoked,
            33 => Self::Retire,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    Denied = 1,
    BadRequest = 2,
    Crypto = 3,
    NotFound = 4,
    RateLimited = 5,
    Unavailable = 6,
    Conflict = 7,
    Revoked = 8,
    AuditBackpressure = 9,
}

impl Status {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::Denied,
            2 => Self::BadRequest,
            3 => Self::Crypto,
            4 => Self::NotFound,
            5 => Self::RateLimited,
            6 => Self::Unavailable,
            7 => Self::Conflict,
            8 => Self::Revoked,
            9 => Self::AuditBackpressure,
            _ => Self::BadRequest,
        }
    }
}

#[derive(Debug)]
pub enum ProtoError {
    Truncated,
    TooLarge,
    BadVersion,
    BadOp,
    BadField,
    Crypto,
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Secret32(pub [u8; 32]);

impl Secret32 {
    pub fn random() -> Self {
        let mut b = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut b);
        Self(b)
    }
}

pub fn kek_id_valid(id: &str) -> bool {
    let b = id.as_bytes();
    if b.is_empty() || b.len() > KEK_ID_MAX {
        return false;
    }
    b.iter().all(|&c| {
        c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':' | b'/' | b'@')
    })
}

pub fn oid_from_handle(fs_id: u32, handle: u64) -> [u8; OID_LEN] {
    let mut oid = [0u8; OID_LEN];
    oid[0..4].copy_from_slice(&fs_id.to_le_bytes());
    oid[4..12].copy_from_slice(&handle.to_le_bytes());
    oid
}

fn put_lp(a: &mut Vec<u8>, field: &[u8]) {
    a.push(field.len() as u8);
    a.extend_from_slice(field);
}

/// Length-prefixed AAD.  Every variable field carries its length so the
/// encoding stays unambiguous if another field is added later.
pub fn wrap_aad(
    fs_id: u32,
    oid: &[u8; OID_LEN],
    kek_id: &str,
    version: u32,
    chunk_size: u32,
    alg: u8,
) -> Vec<u8> {
    let mut a = Vec::with_capacity(64 + kek_id.len());
    put_lp(&mut a, WRAP_LABEL);
    a.extend_from_slice(&fs_id.to_le_bytes());
    a.extend_from_slice(oid);
    put_lp(&mut a, kek_id.as_bytes());
    a.extend_from_slice(&version.to_le_bytes());
    a.extend_from_slice(&chunk_size.to_le_bytes());
    a.push(alg);
    a
}

/// Domain tag reserved for wrap-subkey derivation.  The KEK is never used
/// directly as an AES-GCM key, so this input space stays disjoint from GCM's
/// H = AES_K(0) and from any future direct use of the KEK.
pub const WRAP_KDF_DOMAIN: u8 = 0x57;

/// AES-based subkey derivation with a counter and a domain tag.
/// Input block: salt[0..14] || counter || WRAP_KDF_DOMAIN.
/// Measured faster than HKDF-SHA256 and XChaCha20-Poly1305 on this class of CPU.
fn wrap_subkey(kek: &[u8; KEK_LEN], salt: &[u8; WRAP_SALT_LEN]) -> Result<[u8; 32], ProtoError> {
    use aes::cipher::{BlockEncrypt, KeyInit};
    let cipher = aes::Aes256::new_from_slice(kek).map_err(|_| ProtoError::Crypto)?;
    let mut out = [0u8; 32];
    let mut b0 = [0u8; 16];
    let mut b1 = [0u8; 16];
    b0[..14].copy_from_slice(&salt[..14]);
    b0[14] = 0;
    b0[15] = WRAP_KDF_DOMAIN;
    b1[..14].copy_from_slice(&salt[..14]);
    b1[14] = 1;
    b1[15] = WRAP_KDF_DOMAIN;
    cipher.encrypt_block((&mut b0).into());
    cipher.encrypt_block((&mut b1).into());
    out[..16].copy_from_slice(&b0);
    out[16..].copy_from_slice(&b1);
    b0.zeroize();
    b1.zeroize();
    Ok(out)
}

/// Wrap a DEK under a per-wrap subkey derived from the KEK and a fresh salt.
/// The random salt removes the 2^32 birthday bound on a shared KEK.
pub fn wrap_dek(
    kek: &[u8; KEK_LEN],
    dek: &[u8; DEK_LEN],
    fs_id: u32,
    oid: &[u8; OID_LEN],
    kek_id: &str,
    version: u32,
    chunk_size: u32,
    alg: u8,
) -> Result<[u8; WRAP_KS_LEN], ProtoError> {
    let mut salt = [0u8; WRAP_SALT_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    let mut sub = wrap_subkey(kek, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&sub).map_err(|_| ProtoError::Crypto)?;
    sub.zeroize();
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let aad = wrap_aad(fs_id, oid, kek_id, version, chunk_size, alg);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: dek,
                aad: &aad,
            },
        )
        .map_err(|_| ProtoError::Crypto)?;
    if ct.len() != DEK_LEN + TAG_LEN {
        return Err(ProtoError::Crypto);
    }
    let mut out = [0u8; WRAP_KS_LEN];
    out[..WRAP_SALT_LEN].copy_from_slice(&salt);
    out[WRAP_SALT_LEN..WRAP_SALT_LEN + NONCE_LEN].copy_from_slice(&nonce);
    out[WRAP_SALT_LEN + NONCE_LEN..].copy_from_slice(&ct);
    Ok(out)
}

pub fn unwrap_dek(
    kek: &[u8; KEK_LEN],
    wrapped: &[u8],
    fs_id: u32,
    oid: &[u8; OID_LEN],
    kek_id: &str,
    version: u32,
    chunk_size: u32,
    alg: u8,
) -> Result<[u8; DEK_LEN], ProtoError> {
    if wrapped.len() != WRAP_KS_LEN {
        return Err(ProtoError::Crypto);
    }
    let mut salt = [0u8; WRAP_SALT_LEN];
    salt.copy_from_slice(&wrapped[..WRAP_SALT_LEN]);
    let mut sub = wrap_subkey(kek, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&sub).map_err(|_| ProtoError::Crypto)?;
    sub.zeroize();
    let aad = wrap_aad(fs_id, oid, kek_id, version, chunk_size, alg);
    let nonce_at = WRAP_SALT_LEN;
    let pt = cipher
        .decrypt(
            Nonce::from_slice(&wrapped[nonce_at..nonce_at + NONCE_LEN]),
            Payload {
                msg: &wrapped[nonce_at + NONCE_LEN..],
                aad: &aad,
            },
        )
        .map_err(|_| ProtoError::Crypto)?;
    if pt.len() != DEK_LEN {
        return Err(ProtoError::Crypto);
    }
    let mut dek = [0u8; DEK_LEN];
    dek.copy_from_slice(&pt);
    Ok(dek)
}

/// Seal a record for storage.  AAD binds fs, key id, version and record kind.
pub fn seal_record(
    root: &[u8; 32],
    kind: u8,
    fs_id: u32,
    key_id: &str,
    version: u32,
    plaintext: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    let cipher = Aes256Gcm::new_from_slice(root).map_err(|_| ProtoError::Crypto)?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let aad = seal_aad(kind, fs_id, key_id, version);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| ProtoError::Crypto)?;
    let mut out = Vec::with_capacity(1 + NONCE_LEN + ct.len());
    out.push(kind);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn unseal_record(
    root: &[u8; 32],
    kind: u8,
    fs_id: u32,
    key_id: &str,
    version: u32,
    sealed: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    if sealed.len() < 1 + NONCE_LEN + TAG_LEN || sealed[0] != kind {
        return Err(ProtoError::Crypto);
    }
    let cipher = Aes256Gcm::new_from_slice(root).map_err(|_| ProtoError::Crypto)?;
    let aad = seal_aad(kind, fs_id, key_id, version);
    let mut pt = cipher
        .decrypt(
            Nonce::from_slice(&sealed[1..1 + NONCE_LEN]),
            Payload {
                msg: &sealed[1 + NONCE_LEN..],
                aad: &aad,
            },
        )
        .map_err(|_| ProtoError::Crypto)?;
    // Caller must zeroize the returned plaintext after copying the KEK.
    let out = pt.clone();
    pt.zeroize();
    Ok(out)
}

fn seal_aad(kind: u8, fs_id: u32, key_id: &str, version: u32) -> Vec<u8> {
    let mut a = Vec::with_capacity(SEAL_LABEL.len() + 16 + key_id.len());
    put_lp(&mut a, SEAL_LABEL);
    a.push(kind);
    a.extend_from_slice(&fs_id.to_le_bytes());
    put_lp(&mut a, key_id.as_bytes());
    a.extend_from_slice(&version.to_le_bytes());
    a
}

pub fn record_key(kind: u8, fs_id: u32, key_id: &str, version: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + 4 + 1 + key_id.len() + 4);
    k.push(kind);
    k.extend_from_slice(&fs_id.to_le_bytes());
    k.push(key_id.len() as u8);
    k.extend_from_slice(key_id.as_bytes());
    k.extend_from_slice(&version.to_le_bytes());
    k
}

pub const KIND_KEK: u8 = 1;
pub const KIND_POLICY: u8 = 2;
pub const KIND_META: u8 = 3;
pub const KIND_TOMBSTONE: u8 = 4;
pub const KIND_WRAP: u8 = 5;
pub const VK1_MAGIC: &[u8; 4] = b"VK1 ";

/* ---------------------------------------------------------------- frames */

pub fn encode_frame(op: Op, req_id: u32, payload: &[u8]) -> Vec<u8> {
    let body_len = 1 + 1 + 4 + payload.len();
    let mut out = Vec::with_capacity(4 + body_len);
    out.extend_from_slice(&(body_len as u32).to_le_bytes());
    out.push(PROTO_VERSION);
    out.push(op as u8);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn encode_response(req_id: u32, status: Status, payload: &[u8]) -> Vec<u8> {
    let body_len = 1 + 1 + 4 + payload.len();
    let mut out = Vec::with_capacity(4 + body_len);
    out.extend_from_slice(&(body_len as u32).to_le_bytes());
    out.push(PROTO_VERSION);
    out.push(status as u8);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub struct Frame<'a> {
    pub version: u8,
    pub op_or_status: u8,
    pub req_id: u32,
    pub payload: &'a [u8],
}

/// Parse one length-prefixed frame from `buf`.  Returns (frame, consumed).
pub fn parse_frame(buf: &[u8]) -> Result<Option<(Frame<'_>, usize)>, ProtoError> {
    parse_frame_limit(buf, MAX_FRAME)
}

pub fn parse_frame_limit(buf: &[u8], max: usize) -> Result<Option<(Frame<'_>, usize)>, ProtoError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let body_len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    if body_len < 6 || body_len > max {
        return Err(ProtoError::TooLarge);
    }
    if buf.len() < 4 + body_len {
        return Ok(None);
    }
    let body = &buf[4..4 + body_len];
    if body[0] != PROTO_VERSION {
        return Err(ProtoError::BadVersion);
    }
    let req_id = u32::from_le_bytes(body[2..6].try_into().unwrap());
    Ok(Some((
        Frame {
            version: body[0],
            op_or_status: body[1],
            req_id,
            payload: &body[6..],
        },
        4 + body_len,
    )))
}

pub struct Cursor<'a> {
    pub b: &'a [u8],
    pub i: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }
    pub fn rest(&self) -> usize {
        self.b.len().saturating_sub(self.i)
    }
    pub fn u8(&mut self) -> Result<u8, ProtoError> {
        if self.i >= self.b.len() {
            return Err(ProtoError::Truncated);
        }
        let v = self.b[self.i];
        self.i += 1;
        Ok(v)
    }
    pub fn u16(&mut self) -> Result<u16, ProtoError> {
        if self.rest() < 2 {
            return Err(ProtoError::Truncated);
        }
        let v = u16::from_le_bytes(self.b[self.i..self.i + 2].try_into().unwrap());
        self.i += 2;
        Ok(v)
    }
    pub fn u32(&mut self) -> Result<u32, ProtoError> {
        if self.rest() < 4 {
            return Err(ProtoError::Truncated);
        }
        let v = u32::from_le_bytes(self.b[self.i..self.i + 4].try_into().unwrap());
        self.i += 4;
        Ok(v)
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.rest() < n {
            return Err(ProtoError::Truncated);
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    pub fn oid(&mut self) -> Result<[u8; OID_LEN], ProtoError> {
        let s = self.take(OID_LEN)?;
        let mut o = [0u8; OID_LEN];
        o.copy_from_slice(s);
        Ok(o)
    }
    pub fn kek_id(&mut self) -> Result<&'a str, ProtoError> {
        let n = self.u8()? as usize;
        let s = self.take(n)?;
        let id = std::str::from_utf8(s).map_err(|_| ProtoError::BadField)?;
        if !kek_id_valid(id) {
            return Err(ProtoError::BadField);
        }
        Ok(id)
    }
}

pub fn put_kek_id(out: &mut Vec<u8>, id: &str) {
    out.push(id.len() as u8);
    out.extend_from_slice(id.as_bytes());
}

/* ------------------------------------------------ OFSENC1 KS1 header */

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push(B64[((n >> 6) & 63) as usize] as char);
        out.push(B64[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = data.len() - i;
    if rem == 1 {
        let n = (data[i] as u32) << 16;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push(B64[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

pub fn b64_decode_exact(s: &str, want: usize) -> Option<Vec<u8>> {
    let expect = (want + 2) / 3 * 4;
    if s.len() != expect {
        return None;
    }
    if want % 3 == 0 {
        // fall through to the unpadded decoder below after stripping nothing
    } else {
        return b64_decode_padded(s, want);
    }
    let mut out = Vec::with_capacity(want);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let mut n = 0u32;
        for k in 0..4 {
            let v = match bytes[i + k] {
                b'A'..=b'Z' => bytes[i + k] - b'A',
                b'a'..=b'z' => bytes[i + k] - b'a' + 26,
                b'0'..=b'9' => bytes[i + k] - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            n = (n << 6) | v as u32;
        }
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    if out.len() != want {
        return None;
    }
    Some(out)
}

fn b64_val(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => (c - b'A') as u32,
        b'a'..=b'z' => (c - b'a' + 26) as u32,
        b'0'..=b'9' => (c - b'0' + 52) as u32,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

fn b64_decode_padded(s: &str, want: usize) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(want);
    let mut i = 0;
    while i < bytes.len() {
        let pad = bytes[i + 2] == b'=' || bytes[i + 3] == b'=';
        let a = b64_val(bytes[i])?;
        let b = b64_val(bytes[i + 1])?;
        let c = if bytes[i + 2] == b'=' { 0 } else { b64_val(bytes[i + 2])? };
        let d = if bytes[i + 3] == b'=' { 0 } else { b64_val(bytes[i + 3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((n >> 16) as u8);
        if bytes[i + 2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if bytes[i + 3] != b'=' {
            out.push(n as u8);
        }
        if pad && i + 4 != bytes.len() {
            return None;
        }
        i += 4;
    }
    if out.len() != want {
        return None;
    }
    Some(out)
}

#[derive(Debug, Clone)]
pub struct KsHeader {
    pub chunk_size: u32,
    pub plaintext_size: u64,
    pub kek_id: String,
    pub version: u32,
    pub wrapped: [u8; WRAP_KS_LEN],
}

pub fn encode_ks_header(h: &KsHeader) -> Option<String> {
    if !kek_id_valid(&h.kek_id) || h.chunk_size < 4080 || h.chunk_size > 16_777_200 {
        return None;
    }
    let s = format!(
        "OFSENC1;alg=A256GCM;cs={};ps={};kek={};wrap=KS1;kv={};wd={}",
        h.chunk_size,
        h.plaintext_size,
        h.kek_id,
        h.version,
        b64_encode(&h.wrapped)
    );
    if s.len() > HDR_MAX {
        return None;
    }
    Some(s)
}

pub fn decode_ks_header(buf: &str) -> Option<KsHeader> {
    let buf = buf.trim_end_matches('\0');
    if buf.len() > HDR_MAX {
        return None;
    }
    let mut cs = None;
    let mut ps = None;
    let mut kek = None;
    let mut kv = None;
    let mut wd = None;
    let mut wrap_ks = false;
    let mut first = true;
    for tok in buf.split(';') {
        if first {
            if tok != "OFSENC1" {
                return None;
            }
            first = false;
            continue;
        }
        let (k, v) = tok.split_once('=')?;
        match k {
            "alg" if v == "A256GCM" => {}
            "cs" => cs = v.parse().ok(),
            "ps" => ps = v.parse().ok(),
            "kek" if kek_id_valid(v) => kek = Some(v.to_string()),
            "wrap" if v == "KS1" => wrap_ks = true,
            "wrap" if v == "A256GCM" => return None,
            "kv" => kv = v.parse().ok(),
            "wd" => wd = b64_decode_exact(v, WRAP_KS_LEN),
            _ => return None,
        }
    }
    if !wrap_ks {
        return None;
    }
    let mut wrapped = [0u8; WRAP_KS_LEN];
    wrapped.copy_from_slice(&wd?);
    let h = KsHeader {
        chunk_size: cs?,
        plaintext_size: ps?,
        kek_id: kek?,
        version: kv?,
        wrapped,
    };
    // canonical
    if encode_ks_header(&h)?.as_str() != buf {
        return None;
    }
    Some(h)
}

pub fn fingerprint(cert_der: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(cert_der);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_roundtrip_and_binding() {
        let kek = [7u8; 32];
        let dek = [9u8; 32];
        let oid = oid_from_handle(1, 42);
        let w = wrap_dek(&kek, &dek, 1, &oid, "org/a", 3, 65520, 1).unwrap();
        let got = unwrap_dek(&kek, &w, 1, &oid, "org/a", 3, 65520, 1).unwrap();
        assert_eq!(got, dek);
        assert!(unwrap_dek(&kek, &w, 2, &oid, "org/a", 3, 65520, 1).is_err());
        let mut oid2 = oid;
        oid2[0] ^= 1;
        assert!(unwrap_dek(&kek, &w, 1, &oid2, "org/a", 3, 65520, 1).is_err());
        assert!(unwrap_dek(&kek, &w, 1, &oid, "org/b", 3, 65520, 1).is_err());
        assert!(unwrap_dek(&kek, &w, 1, &oid, "org/a", 4, 65520, 1).is_err());
        assert!(unwrap_dek(&kek, &w, 1, &oid, "org/a", 3, 65521, 100).is_err());
        assert!(unwrap_dek(&kek, &w, 1, &oid, "org/a", 3, 65520, 2).is_err());
        let mut tampered = w;
        tampered[20] ^= 1;
        assert!(unwrap_dek(&kek, &tampered, 1, &oid, "org/a", 3, 65520, 1).is_err());
    }

    #[test]
    fn kdf_domain_separation() {
        let kek = [7u8; 32];
        let mut salt = [0u8; WRAP_SALT_LEN];
        salt[0] = 9;
        let sub = wrap_subkey(&kek, &salt).unwrap();
        // Direct AES of the raw salt (the old derivation) must not match.
        use aes::cipher::{BlockEncrypt, KeyInit};
        let cipher = aes::Aes256::new_from_slice(&kek).unwrap();
        let mut raw = salt;
        cipher.encrypt_block((&mut raw).into());
        assert_ne!(&sub[..16], &raw);
        // A different domain tag yields a different subkey.
        let mut other = [0u8; 16];
        other[..14].copy_from_slice(&salt[..14]);
        other[14] = 0;
        other[15] = WRAP_KDF_DOMAIN ^ 1;
        let cipher = aes::Aes256::new_from_slice(&kek).unwrap();
        cipher.encrypt_block((&mut other).into());
        assert_ne!(&sub[..16], &other);
        assert_eq!(WRAP_KDF_DOMAIN, 0x57);
    }

    #[test]
    fn seal_binding() {
        let root = [1u8; 32];
        let sealed = seal_record(&root, KIND_KEK, 7, "k", 1, b"secret-kek-bytes-32-xxxxxxxxxxxx").unwrap();
        let pt = unseal_record(&root, KIND_KEK, 7, "k", 1, &sealed).unwrap();
        assert_eq!(pt, b"secret-kek-bytes-32-xxxxxxxxxxxx");
        assert!(unseal_record(&root, KIND_KEK, 8, "k", 1, &sealed).is_err());
        assert!(unseal_record(&root, KIND_KEK, 7, "other", 1, &sealed).is_err());
        assert!(unseal_record(&root, KIND_KEK, 7, "k", 2, &sealed).is_err());
        let mut bad = sealed.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(unseal_record(&root, KIND_KEK, 7, "k", 1, &bad).is_err());
    }

    #[test]
    fn frame_roundtrip() {
        let f = encode_frame(Op::Unwrap, 99, b"abc");
        let (fr, n) = parse_frame(&f).unwrap().unwrap();
        assert_eq!(n, f.len());
        assert_eq!(fr.req_id, 99);
        assert_eq!(fr.op_or_status, Op::Unwrap as u8);
        assert_eq!(fr.payload, b"abc");
    }

    #[test]
    fn ks_header_canonical() {
        let h = KsHeader {
            chunk_size: 65520,
            plaintext_size: 100,
            kek_id: "org/eureka".into(),
            version: 2,
            wrapped: [3u8; WRAP_KS_LEN],
        };
        let s = encode_ks_header(&h).unwrap();
        let d = decode_ks_header(&s).unwrap();
        assert_eq!(d.version, 2);
        assert_eq!(d.kek_id, "org/eureka");
        assert!(decode_ks_header(&(s.clone() + "x")).is_none());
    }

    #[test]
    fn fuzz_parser_briefly() {
        let mut seed = 1u64;
        for _ in 0..20000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let n = (seed % 64) as usize;
            let mut buf = vec![0u8; n];
            for b in &mut buf {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *b = (seed >> 33) as u8;
            }
            let _ = parse_frame(&buf);
            let s = String::from_utf8_lossy(&buf);
            let _ = decode_ks_header(&s);
        }
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse_frame(&[0, 0, 0, 0]).is_err());
        assert!(parse_frame(&[1, 0, 0, 0, 1]).is_err());
        assert!(parse_frame(&[10, 0, 0, 0, 1]).unwrap().is_none());
        let mut huge = vec![0xff, 0xff, 0xff, 0x7f];
        huge.extend_from_slice(&[0; 8]);
        assert!(parse_frame(&huge).is_err());
    }
}
