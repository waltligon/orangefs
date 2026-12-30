//! Client-side encrypted objects, format OFS-ENC-v1.
//!
//! This is a byte-for-byte port of libpvfs2's
//! src/common/security/pint-crypto-enc.{h,c} (the C reference used by
//! pvfs2-enc and the native clients), so an object written through either
//! side is read by the other with no copy or re-encryption.
//!
//! Layout: plaintext is cut into chunks of cs bytes; chunk i is stored at
//! offset i * (cs + 16) as AES-256-GCM ciphertext || 16-byte tag (the last
//! chunk may be short; an empty object has no chunks).  cs + 16 is the
//! directory's stripe size or an exact divisor of it (default cs = 65520 for
//! a 64 KiB stripe, on-disk chunks capped at 1 MiB by default, 16 MiB at
//! most); readers accept any cs in 4080..=16777200 from the header.
//!
//! Key schedule (per object, fresh random 32-byte DEK on every write):
//!   nk    = HKDF-SHA256(ikm = DEK, salt = "OFS-ENC-v1", info = "nonce-key"), 32 bytes
//!   nonce = HMAC-SHA256(nk, "OFS-ENC-v1" || oid[16] || u64le(i))[0..12]
//!   aad   = "OFS-ENC-v1" || oid[16] || u64le(i) || u64le(plaintext_size)
//!           || u32le(cs) || u8(i is the final chunk)
//! oid on 2.x = u32le(fs_id) || u64le(handle) || u32le(0) (16 bytes).
//!
//! The DEK is wrapped with AES-256-GCM under the KEK named kek_id, random
//! 12-byte nonce, AAD = "OFS-ENC-HDR-v1" || oid || header fields, and stored
//! in the xattr user.ofs.enc.hdr as canonical ASCII:
//!   OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<kek_id>;wrap=A256GCM;wn=<b64 nonce>;wd=<b64 wrapped DEK+tag>
//! (header fields = everything before ";wn=").  Only that exact encoding is
//! accepted; a trailing NUL (as the C writer stores it) is tolerated.
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use std::collections::HashMap;

pub const XATTR: &str = "user.ofs.enc.hdr";
/// Directory encryption policy (nearest ancestor wins; new subdirectories
/// inherit it).  Canonical format, identical to PINT_enc_policy_encode:
///   OFSENCPOL1;v=1;alg=A256GCM;cs=<cs>;kek=<kek_id>
pub const XATTR_POLICY: &str = "user.ofs.enc.policy";
pub const LABEL: &[u8] = b"OFS-ENC-v1";
pub const HDR_LABEL: &[u8] = b"OFS-ENC-HDR-v1";
pub const MAGIC: &str = "OFSENC1";
pub const POLICY_MAGIC: &str = "OFSENCPOL1";
pub const ALG: &str = "A256GCM";
pub const TAG: usize = 16;
pub const NONCE_LEN: usize = 12;
pub const DEK_LEN: usize = 32;
pub const WRAPPED_LEN: usize = DEK_LEN + TAG;
pub const KEK_ID_MAX: usize = 64;
/// Largest encoded header / policy (OFS_ENC_HDR_MAX, OFS_ENC_POLICY_MAX).
pub const HDR_MAX: usize = 512;
pub const POLICY_MAX: usize = 160;
/// On-disk chunk bounds (OFS_ENC_*_ON_DISK_CHUNK).
pub const MIN_ON_DISK_CHUNK: u64 = 4096;
pub const DEFAULT_MAX_ON_DISK_CHUNK: u64 = 1024 * 1024;
pub const MAX_ON_DISK_CEILING: u64 = 16 * 1024 * 1024;
/// Valid plaintext chunk sizes: 4080 ..= 16777200.
pub const MIN_CS: usize = MIN_ON_DISK_CHUNK as usize - TAG;
pub const MAX_CS: usize = MAX_ON_DISK_CEILING as usize - TAG;
/// OrangeFS default simple_stripe strip size and its chunk (65520).
pub const DEFAULT_STRIPE: u64 = 65536;
#[allow(dead_code)] // format constant (the pvfs2-enc default; used by tests)
pub const DEFAULT_CHUNK: usize = DEFAULT_STRIPE as usize - TAG;
/// Chunk size of objects written before cs followed the stripe.
pub const LEGACY_CHUNK: usize = 65536;
/// Stripe-size xattr OrangeFS keeps on directories.
pub const XATTR_DIST_PARAMS: &str = "user.pvfs2.dist_params";

pub type Oid = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncError(pub String);

impl std::fmt::Display for EncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn e<T>(m: impl Into<String>) -> Result<T, EncError> {
    Err(EncError(m.into()))
}

/// PINT_enc_oid_from_handle: u32le(fs_id) || u64le(handle) || u32le(0).
pub fn oid(fsid: u32, handle: u64) -> Oid {
    let mut o = [0u8; 16];
    o[0..4].copy_from_slice(&fsid.to_le_bytes());
    o[4..12].copy_from_slice(&handle.to_le_bytes());
    o
}

/// PINT_enc_kek_id_valid: 1..=64 of [A-Za-z0-9-_.:/@].
pub fn kek_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= KEK_ID_MAX
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/' | b'@'))
}

pub fn valid_cs(cs: usize) -> bool {
    (MIN_CS..=MAX_CS).contains(&cs)
}

/// PINT_enc_chunk_count.
pub fn chunk_count(ps: u64, cs: usize) -> u64 {
    if cs == 0 {
        0
    } else {
        ps.div_ceil(cs as u64)
    }
}

/// PINT_enc_disk_size: stored (ciphertext) length of ps plaintext bytes.
pub fn ct_len(ps: u64, cs: usize) -> u64 {
    ps + chunk_count(ps, cs) * TAG as u64
}

/// PINT_enc_chunk_plain_len: plaintext length of chunk idx (0 past the end).
pub fn chunk_plain_len(ps: u64, cs: usize, idx: u64) -> usize {
    let n = chunk_count(ps, cs);
    if idx >= n {
        0
    } else if idx + 1 < n {
        cs
    } else {
        (ps - idx * cs as u64) as usize
    }
}

/// PINT_enc_stripe_to_chunk: plaintext chunk for a stripe, on-disk chunks
/// capped at max_on_disk (0 = 1 MiB default; clamped to [4 KiB, 16 MiB]).
/// The stripe itself when 4 KiB <= stripe <= cap; a larger stripe is cut into
/// equal sub-chunks that divide it exactly; a stripe below 4 KiB or with no
/// such divisor falls back to 64 KiB (still within the cap).
pub fn stripe_to_plaintext_chunk(stripe: u64, max_on_disk: u64) -> usize {
    let max = if max_on_disk == 0 { DEFAULT_MAX_ON_DISK_CHUNK } else { max_on_disk }.clamp(MIN_ON_DISK_CHUNK, MAX_ON_DISK_CEILING);
    let mut on_disk = if stripe < MIN_ON_DISK_CHUNK {
        DEFAULT_STRIPE
    } else if stripe <= max {
        stripe
    } else if stripe.is_multiple_of(max) {
        max
    } else {
        let mut k = stripe.div_ceil(max);
        let mut found = 0;
        while stripe / k >= MIN_ON_DISK_CHUNK {
            if stripe.is_multiple_of(k) {
                found = stripe / k;
                break;
            }
            k += 1;
        }
        if found == 0 {
            DEFAULT_STRIPE
        } else {
            found
        }
    };
    if on_disk > max {
        on_disk = max;
    }
    on_disk as usize - TAG
}

/// PINT_enc_stripe_from_dist_params: "strip_size:<N>" out of a
/// user.pvfs2.dist_params value (',' ';' ' ' separated name:value pairs).
pub fn parse_strip_size(v: &[u8]) -> Option<u64> {
    const KEY: &[u8] = b"strip_size:";
    let len = v.len();
    let mut i = 0;
    while i < len && v[i] != 0 {
        while i < len && matches!(v[i], b',' | b';' | b' ') {
            i += 1;
        }
        if i + KEY.len() < len && &v[i..i + KEY.len()] == KEY {
            let (mut val, mut j, mut nd) = (0u64, i + KEY.len(), 0);
            while j < len && v[j].is_ascii_digit() && nd < 19 {
                val = val * 10 + (v[j] - b'0') as u64;
                j += 1;
                nd += 1;
            }
            if nd > 0 && val > 0 && (j == len || matches!(v[j], 0 | b',' | b';' | b' ')) {
                return Some(val);
            }
            return None;
        }
        while i < len && !matches!(v[i], 0 | b',' | b';') {
            i += 1;
        }
    }
    None
}

/// Per-object data key: DEK, derived nonce key, and the values every chunk's
/// AAD binds (object id, plaintext size, chunk size).
pub struct ObjectKey {
    cipher: Aes256Gcm,
    dek: [u8; DEK_LEN],
    nonce_key: [u8; 32],
    pub oid: Oid,
    /// total plaintext size of the object
    pub ps: u64,
    /// plaintext chunk size
    pub cs: usize,
}

impl Drop for ObjectKey {
    fn drop(&mut self) {
        self.dek.iter_mut().for_each(|b| *b = 0);
        self.nonce_key.iter_mut().for_each(|b| *b = 0);
    }
}

impl ObjectKey {
    /// New random DEK for an object of exactly ps plaintext bytes.
    pub fn generate(oid: Oid, ps: u64, cs: usize) -> ObjectKey {
        assert!(valid_cs(cs), "invalid chunk size {cs}");
        let mut dek = [0u8; DEK_LEN];
        rand::rngs::OsRng.fill_bytes(&mut dek);
        Self::from_dek(dek, oid, ps, cs)
    }

    fn from_dek(dek: [u8; DEK_LEN], oid: Oid, ps: u64, cs: usize) -> ObjectKey {
        let mut nonce_key = [0u8; 32];
        hkdf::Hkdf::<Sha256>::new(Some(LABEL), &dek)
            .expand(b"nonce-key", &mut nonce_key)
            .expect("32-byte HKDF-SHA256 output");
        ObjectKey { cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&dek)), dek, nonce_key, oid, ps, cs }
    }

    /// On-disk chunk size (cs + tag).
    pub fn ct_chunk(&self) -> usize {
        self.cs + TAG
    }

    pub fn chunks(&self) -> u64 {
        chunk_count(self.ps, self.cs)
    }

    /// chunk_nonce: HMAC-SHA256(nk, label || oid || u64le(idx))[0..12].
    pub fn nonce(&self, idx: u64) -> [u8; NONCE_LEN] {
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&self.nonce_key).expect("HMAC accepts any key length");
        m.update(LABEL);
        m.update(&self.oid);
        m.update(&idx.to_le_bytes());
        let d = m.finalize().into_bytes();
        let mut n = [0u8; NONCE_LEN];
        n.copy_from_slice(&d[..NONCE_LEN]);
        n
    }

    /// chunk_aad: label || oid || u64le(idx) || u64le(ps) || u32le(cs) || u8(final).
    pub fn aad(&self, idx: u64) -> [u8; 47] {
        let mut a = [0u8; 47];
        a[..10].copy_from_slice(LABEL);
        a[10..26].copy_from_slice(&self.oid);
        a[26..34].copy_from_slice(&idx.to_le_bytes());
        a[34..42].copy_from_slice(&self.ps.to_le_bytes());
        a[42..46].copy_from_slice(&(self.cs as u32).to_le_bytes());
        a[46] = u8::from(idx + 1 == self.chunks());
        a
    }

    /// PINT_enc_encrypt_chunk: plain must be exactly chunk idx's length.
    pub fn seal_chunk(&self, idx: u64, plain: &[u8]) -> Result<Vec<u8>, EncError> {
        if idx >= self.chunks() || plain.len() != chunk_plain_len(self.ps, self.cs, idx) {
            return e(format!("chunk {idx}: plaintext length {} does not match the object layout", plain.len()));
        }
        let aad = self.aad(idx);
        self.cipher
            .encrypt(Nonce::from_slice(&self.nonce(idx)), Payload { msg: plain, aad: &aad })
            .map_err(|_| EncError("AES-GCM encryption failed".into()))
    }

    /// PINT_enc_decrypt_chunk: ct is ciphertext || tag of chunk idx; a
    /// short or long chunk is a truncation/extension and fails.
    pub fn open_chunk(&self, idx: u64, ct: &[u8]) -> Result<Vec<u8>, EncError> {
        if ct.len() < TAG || idx >= self.chunks() || ct.len() - TAG != chunk_plain_len(self.ps, self.cs, idx) {
            return e(format!("chunk {idx}: authentication failed (bad ciphertext length {})", ct.len()));
        }
        let aad = self.aad(idx);
        self.cipher
            .decrypt(Nonce::from_slice(&self.nonce(idx)), Payload { msg: ct, aad: &aad })
            .map_err(|_| EncError(format!("chunk {idx}: authentication failed (tampered, reordered, truncated or bound to another object)")))
    }
}

/// user.ofs.enc.hdr (PINT_enc_header).  Never holds a plaintext key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// plaintext chunk size (cs)
    pub cs: u32,
    /// plaintext size (ps)
    pub ps: u64,
    pub kek_id: String,
    pub wrap_nonce: [u8; NONCE_LEN],
    /// AES-256-GCM(KEK, DEK) || tag
    pub wrapped_dek: [u8; WRAPPED_LEN],
}

impl Header {
    /// header_fields: the canonical prefix the DEK wrap authenticates.
    pub fn fields(&self) -> String {
        format!("{MAGIC};alg={ALG};cs={};ps={};kek={};wrap={ALG}", self.cs, self.ps, self.kek_id)
    }

    /// PINT_enc_header_encode (without the NUL terminator).
    pub fn encode(&self) -> String {
        format!("{};wn={};wd={}", self.fields(), B64.encode(self.wrap_nonce), B64.encode(self.wrapped_dek))
    }

    /// xattr value exactly as pvfs2-enc stores it (NUL-terminated).
    pub fn to_xattr(&self) -> Vec<u8> {
        let mut v = self.encode().into_bytes();
        v.push(0);
        v
    }

    /// PINT_enc_header_decode: canonical encoding only; trailing NULs
    /// (as stored by the C writer) are tolerated.
    pub fn decode(buf: &[u8]) -> Result<Header, EncError> {
        let mut len = buf.len();
        while len > 0 && buf[len - 1] == 0 {
            len -= 1;
        }
        let buf = &buf[..len];
        if len == 0 || len > HDR_MAX || buf.contains(&0) {
            return e("malformed encryption header");
        }
        let s = std::str::from_utf8(buf).map_err(|_| EncError("malformed encryption header".into()))?;
        let mut it = s.split(';');
        if it.next() != Some(MAGIC) {
            return e("malformed encryption header (not OFSENC1)");
        }
        let (mut cs, mut ps, mut kek, mut wn, mut wd) = (None, None, None, None, None);
        let (mut alg, mut wrap) = (false, false);
        for f in it {
            let Some((k, v)) = f.split_once('=') else { return e("malformed encryption header field") };
            let dup = match k {
                "alg" if v == ALG => std::mem::replace(&mut alg, true),
                "wrap" if v == ALG => std::mem::replace(&mut wrap, true),
                "cs" => cs.replace(v).is_some(),
                "ps" => ps.replace(v).is_some(),
                "kek" => kek.replace(v).is_some(),
                "wn" => wn.replace(v).is_some(),
                "wd" => wd.replace(v).is_some(),
                _ => return e(format!("malformed encryption header field {k:?}")),
            };
            if dup {
                return e(format!("duplicate encryption header field {k:?}"));
            }
        }
        let (Some(cs), Some(ps), Some(kek), Some(wn), Some(wd), true, true) = (cs, ps, kek, wn, wd, alg, wrap) else {
            return e("incomplete encryption header");
        };
        let cs: u32 = cs.parse().map_err(|_| EncError("bad cs".into()))?;
        let ps: u64 = ps.parse().map_err(|_| EncError("bad ps".into()))?;
        if !valid_cs(cs as usize) || !kek_id_valid(kek) {
            return e("encryption header cs or kek out of range");
        }
        if wn.len() != 16 || wd.len() != 64 {
            return e("bad wrap nonce / wrapped key length");
        }
        let n = B64.decode(wn).map_err(|_| EncError("bad wn".into()))?;
        let d = B64.decode(wd).map_err(|_| EncError("bad wd".into()))?;
        let (Ok(wrap_nonce), Ok(wrapped_dek)) = (<[u8; NONCE_LEN]>::try_from(n), <[u8; WRAPPED_LEN]>::try_from(d)) else {
            return e("bad wrap nonce / wrapped key length");
        };
        let h = Header { cs, ps, kek_id: kek.to_owned(), wrap_nonce, wrapped_dek };
        // accept only the canonical encoding (no leading zeros, field order, ...)
        if h.encode().as_bytes() != buf {
            return e("non-canonical encryption header");
        }
        Ok(h)
    }
}

/// wrap_aad: "OFS-ENC-HDR-v1" || oid || header fields.
fn wrap_aad(h: &Header, oid: &Oid) -> Vec<u8> {
    let f = h.fields();
    let mut a = Vec::with_capacity(HDR_LABEL.len() + 16 + f.len());
    a.extend_from_slice(HDR_LABEL);
    a.extend_from_slice(oid);
    a.extend_from_slice(f.as_bytes());
    a
}

/// Key-encryption keys: one active KEK for new objects plus older ones
/// still accepted for reading (rotation).
pub struct KeyRing {
    active: String,
    keks: HashMap<String, Aes256Gcm>,
}

impl KeyRing {
    pub fn new(active_id: &str, active: [u8; 32], older: Vec<(String, [u8; 32])>) -> Result<KeyRing, EncError> {
        if !kek_id_valid(active_id) {
            return e("kek_id must be 1-64 characters of A-Z a-z 0-9 - _ . : / @");
        }
        let mut keks = HashMap::new();
        keks.insert(active_id.to_owned(), Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&active)));
        for (id, k) in older {
            if !kek_id_valid(&id) || keks.contains_key(&id) {
                return e(format!("invalid or duplicate previous kek id {id:?}"));
            }
            keks.insert(id, Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&k)));
        }
        Ok(KeyRing { active: active_id.to_owned(), keks })
    }

    /// PINT_enc_kek_load: exactly 32 raw bytes, or 64 hex digits
    /// (whitespace ignored).  The file must be mode 0600 or stricter.
    pub fn load_kek_file(path: &std::path::Path) -> anyhow::Result<[u8; 32]> {
        use std::os::unix::fs::PermissionsExt;
        let md = std::fs::metadata(path)?;
        if md.permissions().mode() & 0o077 != 0 {
            anyhow::bail!("KEK file {} must not be group/world accessible (chmod 600)", path.display());
        }
        let raw = std::fs::read(path)?;
        if raw.len() == 32 {
            let mut k = [0u8; 32];
            k.copy_from_slice(&raw);
            return Ok(k);
        }
        let hex: Vec<u8> = raw.iter().copied().filter(|b| !matches!(b, b' ' | b'\n' | b'\r' | b'\t')).collect();
        let k = hex::decode(&hex).ok().and_then(|v| <[u8; 32]>::try_from(v).ok());
        k.ok_or_else(|| anyhow::anyhow!("KEK file {} must hold 32 raw bytes or 64 hex digits", path.display()))
    }

    pub fn active_id(&self) -> &str {
        &self.active
    }

    pub fn has_kek(&self, id: &str) -> bool {
        self.keks.contains_key(id)
    }

    /// Wraps the object's DEK under the active KEK.
    #[cfg(test)]
    pub fn wrap(&self, key: &ObjectKey) -> Vec<u8> {
        self.wrap_with(&self.active.clone(), key).expect("active kek")
    }

    /// PINT_enc_ctx_create's wrap: the header (xattr value, NUL-terminated
    /// like pvfs2-enc writes it) for key under KEK kek_id.
    pub fn wrap_with(&self, kek_id: &str, key: &ObjectKey) -> Result<Vec<u8>, EncError> {
        let Some(kek) = self.keks.get(kek_id) else { return e(format!("unknown KEK {kek_id:?}")) };
        let mut h = Header { cs: key.cs as u32, ps: key.ps, kek_id: kek_id.to_owned(), wrap_nonce: [0; NONCE_LEN], wrapped_dek: [0; WRAPPED_LEN] };
        rand::rngs::OsRng.fill_bytes(&mut h.wrap_nonce);
        let aad = wrap_aad(&h, &key.oid);
        let ct = kek
            .encrypt(Nonce::from_slice(&h.wrap_nonce), Payload { msg: &key.dek, aad: &aad })
            .map_err(|_| EncError("AES-GCM wrap failed".into()))?;
        h.wrapped_dek.copy_from_slice(&ct);
        Ok(h.to_xattr())
    }

    /// PINT_enc_ctx_open for object expect_oid whose stored size is stored.
    /// Fails closed on any mismatch.
    pub fn unwrap(&self, hdr: &[u8], expect_oid: &Oid, stored: u64) -> Result<(Header, ObjectKey), EncError> {
        let h = Header::decode(hdr)?;
        if ct_len(h.ps, h.cs as usize) != stored {
            return e(format!("stored size {stored} does not match encrypted size for {} plaintext bytes (truncated or extended)", h.ps));
        }
        let Some(kek) = self.keks.get(&h.kek_id) else {
            return e(format!("object is encrypted under unknown KEK {:?}", h.kek_id));
        };
        let aad = wrap_aad(&h, expect_oid);
        let dek = kek
            .decrypt(Nonce::from_slice(&h.wrap_nonce), Payload { msg: &h.wrapped_dek, aad: &aad })
            .map_err(|_| EncError("cannot unwrap the object key (wrong KEK, tampered header or another object's header)".into()))?;
        let dek: [u8; DEK_LEN] = dek.try_into().map_err(|_| EncError("bad DEK length".into()))?;
        let k = ObjectKey::from_dek(dek, *expect_oid, h.ps, h.cs as usize);
        Ok((h, k))
    }
}

/// Header parse for listings (sizes only; no key material needed).
pub fn parse_header(hdr: &[u8]) -> Result<Header, EncError> {
    Header::decode(hdr)
}

/// How a new object is encrypted: KEK id and plaintext chunk size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncChoice {
    pub kek: String,
    pub cs: usize,
}

/// What the directories above a new object say about encryption.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncTarget {
    /// nearest-ancestor user.ofs.enc.policy
    pub policy: Option<DirPolicy>,
    /// nearest-ancestor strip_size from user.pvfs2.dist_params
    pub stripe: Option<u64>,
}

/// Explicit plaintext opt-out marker a directory can carry.
pub const POLICY_NONE: &str = "OFSENCPOL1;v=1;alg=NONE";

/// True if a user.ofs.enc.policy value is the explicit opt-out marker.
pub fn is_opt_out(v: &[u8]) -> bool {
    let mut len = v.len();
    while len > 0 && v[len - 1] == 0 {
        len -= 1;
    }
    &v[..len] == POLICY_NONE.as_bytes()
}

/// Parsed user.ofs.enc.policy (PINT_enc_policy, version 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirPolicy {
    pub kek: String,
    /// plaintext chunk size for files written under the policy
    pub cs: usize,
}

/// PINT_enc_policy_encode.
pub fn dir_policy(kek_id: &str, cs: usize) -> String {
    format!("{POLICY_MAGIC};v=1;alg={ALG};cs={cs};kek={kek_id}")
}

/// PINT_enc_policy_decode: canonical encoding only (a trailing NUL is
/// tolerated).  Anything else is rejected and callers fail closed.
pub fn parse_dir_policy(v: &[u8]) -> Result<DirPolicy, EncError> {
    let mut len = v.len();
    while len > 0 && v[len - 1] == 0 {
        len -= 1;
    }
    let v = &v[..len];
    let pre = format!("{POLICY_MAGIC};v=1;alg={ALG};cs=");
    let bad = || EncError(format!("invalid encryption policy {:?} (expected {POLICY_MAGIC};v=1;alg={ALG};cs=<n>;kek=<id>)", String::from_utf8_lossy(v)));
    if len <= pre.len() || len > POLICY_MAX || v.contains(&0) || !v.starts_with(pre.as_bytes()) {
        return Err(bad());
    }
    let s = std::str::from_utf8(&v[pre.len()..]).map_err(|_| bad())?;
    let (num, kek) = s.split_once(";kek=").ok_or_else(bad)?;
    let cs: usize = num.parse().map_err(|_| bad())?;
    if !valid_cs(cs) || !kek_id_valid(kek) || dir_policy(kek, cs).as_bytes() != v {
        return Err(bad());
    }
    Ok(DirPolicy { kek: kek.to_owned(), cs })
}

/// Streaming sealer for an object of a declared plaintext size: plaintext
/// in, ciphertext chunks out (in order).  More or fewer bytes than declared
/// is an error (the size is bound into every chunk and the header).
pub struct Sealer {
    pub key: ObjectKey,
    buf: Vec<u8>,
    idx: u64,
    plain_len: u64,
}

impl Sealer {
    pub fn new(key: ObjectKey) -> Sealer {
        let cap = (key.cs as u64).min(key.ps) as usize;
        Sealer { key, buf: Vec::with_capacity(cap), idx: 0, plain_len: 0 }
    }

    /// Appends plaintext; appends the ciphertext of every chunk completed.
    pub fn push(&mut self, mut data: &[u8], out: &mut Vec<u8>) -> Result<(), EncError> {
        if self.plain_len + data.len() as u64 > self.key.ps {
            return e(format!("body is longer than the declared {} bytes", self.key.ps));
        }
        self.plain_len += data.len() as u64;
        while !data.is_empty() {
            let want = chunk_plain_len(self.key.ps, self.key.cs, self.idx);
            let take = (want - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == want {
                out.extend_from_slice(&self.key.seal_chunk(self.idx, &self.buf)?);
                self.idx += 1;
                self.buf.clear();
            }
        }
        Ok(())
    }

    /// Checks that exactly the declared size was sealed; returns it.
    pub fn finish(&self) -> Result<u64, EncError> {
        if self.plain_len != self.key.ps || !self.buf.is_empty() || self.idx != self.key.chunks() {
            return e(format!("body is {} bytes, declared {}", self.plain_len, self.key.ps));
        }
        Ok(self.plain_len)
    }
}

/// Ciphertext byte range [ct_start, ct_end) and first chunk index covering
/// plaintext [start, end) of an object of size plaintext bytes.
pub fn ct_range(start: u64, end: u64, size: u64, cs: usize) -> (u64, u64, u64) {
    let (c, ct) = (cs as u64, (cs + TAG) as u64);
    let c0 = start / c;
    let c1 = end.saturating_sub(1) / c; // inclusive
    let ct_start = c0 * ct;
    let ct_end = ((c1 + 1) * ct).min(ct_len(size, cs));
    (ct_start, ct_end, c0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring() -> KeyRing {
        KeyRing::new("kek-test", [7u8; 32], vec![("kek-old".into(), [9u8; 32])]).unwrap()
    }

    fn seal_all(k: ObjectKey, data: &[u8]) -> (Vec<u8>, ObjectKey) {
        let mut s = Sealer::new(k);
        let mut out = Vec::new();
        for piece in data.chunks(10_007) {
            s.push(piece, &mut out).unwrap();
        }
        assert_eq!(s.finish().unwrap(), data.len() as u64);
        (out, s.key)
    }

    fn open_range(k: &ObjectKey, ct: &[u8], start: u64, end: u64, size: u64) -> Vec<u8> {
        let (cs, ce, c0) = ct_range(start, end, size, k.cs);
        let mut plain = Vec::new();
        for (i, c) in ct[cs as usize..ce as usize].chunks(k.ct_chunk()).enumerate() {
            plain.extend(k.open_chunk(c0 + i as u64, c).unwrap());
        }
        let skip = (start - c0 * k.cs as u64) as usize;
        plain[skip..skip + (end - start) as usize].to_vec()
    }

    fn roundtrip(cs: usize) {
        let r = ring();
        for size in [0usize, 1, cs - 1, cs, cs + 1, 3 * cs + 12345] {
            let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let o = oid(7, 0x1122_3344_5566);
            let (ct, k) = seal_all(ObjectKey::generate(o, size as u64, cs), &data);
            assert_eq!(ct.len() as u64, ct_len(size as u64, cs));
            if size > 0 {
                assert_ne!(&ct[..size.min(32)], &data[..size.min(32)]);
            }
            let hdr = r.wrap(&k);
            assert_eq!(hdr.last(), Some(&0), "stored NUL-terminated like pvfs2-enc");
            assert!(!String::from_utf8_lossy(&hdr).contains(&hex::encode(k.dek)));
            let (h, k2) = r.unwrap(&hdr, &o, ct.len() as u64).unwrap();
            assert_eq!((h.ps, h.cs as usize, k2.cs), (size as u64, cs, cs));
            // without the NUL too
            assert!(r.unwrap(&hdr[..hdr.len() - 1], &o, ct.len() as u64).is_ok());
            if size > 0 {
                assert_eq!(open_range(&k2, &ct, 0, size as u64, size as u64), data);
                let (a, b) = (size as u64 / 3, (size as u64 * 2 / 3).max(size as u64 / 3 + 1));
                assert_eq!(open_range(&k2, &ct, a, b, size as u64), data[a as usize..b as usize]);
                let tail = (size as u64).saturating_sub(7);
                assert_eq!(open_range(&k2, &ct, tail, size as u64, size as u64), data[tail as usize..]);
            }
        }
    }

    #[test]
    fn roundtrip_default_chunk_is_exact_64k_on_disk() {
        assert_eq!(DEFAULT_CHUNK, 65520);
        assert_eq!(DEFAULT_CHUNK + TAG, 65536);
        assert_eq!((MIN_CS, MAX_CS), (4080, 16_777_200));
        roundtrip(DEFAULT_CHUNK);
    }

    #[test]
    fn roundtrip_other_chunk_sizes_including_legacy_65536() {
        for cs in [MIN_CS, 65536, 262_128, 1_048_560] {
            roundtrip(cs);
        }
    }

    /// Vectors written by libpvfs2's pint-crypto-enc.c (pvfs2-enc's code):
    /// header parse, DEK unwrap, HKDF nonce key, HMAC nonces and the full
    /// chunk AAD must all match byte for byte for these to decrypt.
    #[test]
    fn decrypts_c_reference_vectors() {
        let kek: [u8; 32] = std::array::from_fn(|i| i as u8);
        let r = KeyRing::new("kat-kek", kek, vec![]).unwrap();
        let text = include_str!("../test/vectors/ofs-enc-v1-c.txt");
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines.len(), 9);
        for v in lines.chunks(3) {
            let mut ids = v[0].split(' ');
            let fs: u32 = ids.next().unwrap().parse().unwrap();
            let handle: u64 = ids.next().unwrap().parse().unwrap();
            let ct = hex::decode(v[2]).unwrap();
            let o = oid(fs, handle);
            let (h, k) = r.unwrap(v[1].as_bytes(), &o, ct.len() as u64).unwrap();
            assert_eq!(Header::decode(v[1].as_bytes()).unwrap().encode(), v[1]);
            let cs = h.cs as usize;
            let mut off = 0;
            for i in 0..k.chunks() {
                let l = chunk_plain_len(h.ps, cs, i);
                let p = k.open_chunk(i, &ct[off..off + l + TAG]).unwrap();
                for (j, b) in p.iter().enumerate() {
                    assert_eq!(*b as u64, ((i * cs as u64 + j as u64) * 31) % 251);
                }
                // and re-sealing under the same DEK reproduces C's bytes
                assert_eq!(k.seal_chunk(i, &p).unwrap(), &ct[off..off + l + TAG]);
                off += l + TAG;
            }
            assert_eq!(off, ct.len());
            // wrong object id, wrong KEK, edited size all fail closed
            assert!(r.unwrap(v[1].as_bytes(), &oid(fs, handle ^ 1), ct.len() as u64).is_err());
            assert!(KeyRing::new("kat-kek", [1u8; 32], vec![]).unwrap().unwrap(v[1].as_bytes(), &o, ct.len() as u64).is_err());
        }
    }

    /// Writes a Rust-sealed vector for the C harness (run with --ignored and
    /// OFS_ENC_EMIT=<dir>; enc-kat check verifies it with pint-crypto-enc.c).
    #[test]
    #[ignore]
    fn emit_vector_for_c() {
        let dir = std::env::var("OFS_ENC_EMIT").expect("OFS_ENC_EMIT");
        let kek: [u8; 32] = std::array::from_fn(|i| i as u8);
        let r = KeyRing::new("kat-kek", kek, vec![]).unwrap();
        for (name, fs, handle, ps, cs) in [("a", 7u32, 0x1122_3344_5566u64, 200_000u64, 65_520usize), ("b", 1, 9, 0, 4080), ("c", u32::MAX, u64::MAX, 4080, 4080)] {
            let data: Vec<u8> = (0..ps).map(|x| (((x / cs as u64) * cs as u64 + x % cs as u64) * 31 % 251) as u8).collect();
            let (ct, k) = seal_all(ObjectKey::generate(oid(fs, handle), ps, cs), &data);
            let hdr = r.wrap(&k);
            std::fs::write(format!("{dir}/{name}.hdr"), &hdr[..hdr.len() - 1]).unwrap();
            std::fs::write(format!("{dir}/{name}.ct"), hex::encode(&ct)).unwrap();
            std::fs::write(format!("{dir}/{name}.id"), format!("{fs} {handle}")).unwrap();
        }
    }

    #[test]
    fn stripe_to_chunk_rule_matches_c() {
        // (stripe, cap) -> cs, as printed by PINT_enc_stripe_to_chunk
        let c: &[(u64, u64, usize)] = &[
            (65536, 0, 65520), (65536, 4096, 4080), (262_144, 0, 262_128), (262_144, 65536, 65520),
            (1 << 20, 0, 1_048_560), (4 << 20, 0, 1_048_560), (4 << 20, 4 << 20, 4_194_288),
            (1_572_864, 0, 786_416), (1_572_864, 4 << 20, 1_572_848), (5_000_000, 0, 999_984),
            (5_000_000, 65536, 62_484), (5_000_000, 4 << 20, 2_499_984), (5_000_000, 1 << 30, 4_999_984),
            (1000, 0, 65520), (1000, 4096, 4080), (1_048_583, 0, 65520), (1_048_583, 4 << 20, 1_048_567),
            (64 << 20, 0, 1_048_560), (64 << 20, 4096, 4080), (64 << 20, 1 << 30, 16_777_200),
        ];
        for &(s, m, want) in c {
            assert_eq!(stripe_to_plaintext_chunk(s, m), want, "stripe {s} cap {m}");
        }
        for stripe in [65536u64, 262_144, 1 << 20, 3 << 20, 1_572_864, 64 << 20, 5_000_000] {
            let on_disk = (stripe_to_plaintext_chunk(stripe, DEFAULT_MAX_ON_DISK_CHUNK) + TAG) as u64;
            assert!(stripe.is_multiple_of(on_disk), "on-disk chunk divides the stripe {stripe}");
        }
    }

    #[test]
    fn strip_size_parsing_matches_c() {
        assert_eq!(parse_strip_size(b"strip_size:262144"), Some(262_144));
        assert_eq!(parse_strip_size(b"strip_size:1048576\0"), Some(1 << 20));
        assert_eq!(parse_strip_size(b"foo:1,strip_size:65536"), Some(65536));
        assert_eq!(parse_strip_size(b"foo:1; strip_size:65536;bar:2"), Some(65536));
        assert_eq!(parse_strip_size(b"strip_size:abc"), None);
        assert_eq!(parse_strip_size(b"strip_size:0"), None);
        assert_eq!(parse_strip_size(b"strip_size=65536"), None);
        assert_eq!(parse_strip_size(b""), None);
    }

    #[test]
    fn tamper_and_binding_detected() {
        let r = ring();
        let o = oid(1, 42);
        let cs = DEFAULT_CHUNK;
        let ctc = cs + TAG;
        let data = vec![5u8; 2 * cs + 10];
        let (mut ct, k) = seal_all(ObjectKey::generate(o, data.len() as u64, cs), &data);
        let hdr = r.wrap(&k);
        let (_, k2) = r.unwrap(&hdr, &o, ct.len() as u64).unwrap();
        assert!(k2.open_chunk(1, &ct[ctc..2 * ctc]).is_ok());
        assert!(k2.open_chunk(0, &ct[ctc..2 * ctc]).is_err(), "chunk swap");
        assert!(k2.open_chunk(2, &ct[2 * ctc..2 * ctc + 10]).is_err(), "truncated final chunk");
        ct[ctc + 3] ^= 1;
        assert!(k2.open_chunk(1, &ct[ctc..2 * ctc]).is_err());
        assert!(r.unwrap(&hdr, &oid(1, 43), ct.len() as u64).is_err(), "other object");
        assert!(r.unwrap(&hdr, &oid(2, 42), ct.len() as u64).is_err(), "other fs");
        assert!(r.unwrap(&hdr, &o, ct.len() as u64 - ctc as u64).is_err(), "truncated object");
        let mut h = Header::decode(&hdr).unwrap();
        // edited size or chunk size: the wrap AAD covers every header field
        for edit in [
            Header { ps: h.ps - 10, ..h.clone() },
            Header { cs: 65536, ..h.clone() },
            Header { kek_id: "kek-old".into(), ..h.clone() },
        ] {
            assert!(r.unwrap(edit.encode().as_bytes(), &o, ct_len(edit.ps, edit.cs as usize)).is_err());
        }
        h.wrapped_dek[0] ^= 1;
        assert!(r.unwrap(h.encode().as_bytes(), &o, ct.len() as u64).is_err());
        let other = KeyRing::new("kek-other", [8u8; 32], vec![]).unwrap();
        assert!(other.unwrap(&hdr, &o, ct.len() as u64).is_err());
        // KEK rotation: objects under an older KEK still open
        let old = KeyRing::new("kek-old", [9u8; 32], vec![]).unwrap();
        assert!(r.unwrap(&old.wrap(&k), &o, ct_len(data.len() as u64, cs)).is_ok());
        // a sealer refuses more or fewer bytes than declared
        let mut s = Sealer::new(ObjectKey::generate(o, 10, cs));
        let mut out = Vec::new();
        assert!(s.push(&[0u8; 11], &mut out).is_err());
        s.push(&[0u8; 9], &mut out).unwrap();
        assert!(s.finish().is_err());
    }

    #[test]
    fn header_canonical_encoding_only() {
        let r = ring();
        let k = ObjectKey::generate(oid(1, 2), 100, DEFAULT_CHUNK);
        let hdr = r.wrap(&k);
        let s = std::str::from_utf8(&hdr[..hdr.len() - 1]).unwrap().to_owned();
        assert!(s.starts_with("OFSENC1;alg=A256GCM;cs=65520;ps=100;kek=kek-test;wrap=A256GCM;wn="));
        assert!(Header::decode(s.as_bytes()).is_ok());
        assert!(Header::decode(format!("{s}\0\0").as_bytes()).is_ok());
        let bad = [
            s.replace("ps=100", "ps=0100"),
            s.replace("cs=65520", "cs=+65520"),
            s.replace(";alg=A256GCM;cs=65520", ";cs=65520;alg=A256GCM"),
            s.replace("wrap=A256GCM", "wrap=A128GCM"),
            s.replace("OFSENC1", "OFSENC2"),
            format!("{s};x=1"),
            format!("{s};"),
            format!("{s}\n"),
            s.replace(";wrap=A256GCM", ""),
            s.replace("kek=kek-test", "kek=kek test"),
            s.replace("cs=65520", "cs=4079"),
            s.replace("cs=65520", "cs=16777201"),
            format!("{s};ps=100"),
            "{\"v\":1}".to_owned(),
        ];
        for b in bad {
            assert!(Header::decode(b.as_bytes()).is_err(), "{b}");
        }
        assert!(Header::decode(&[b'O'; 600]).is_err());
    }

    #[test]
    fn directory_policy_matches_c() {
        let p = parse_dir_policy(dir_policy("kek-a", 65536).as_bytes()).unwrap();
        assert_eq!((p.kek.as_str(), p.cs), ("kek-a", 65536));
        assert_eq!(parse_dir_policy(b"OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=kek-b\0").unwrap(), DirPolicy { kek: "kek-b".into(), cs: 262_128 });
        assert_eq!(parse_dir_policy(b"OFSENCPOL1;v=1;alg=A256GCM;cs=1048560;kek=org/one:k@2").unwrap().cs, 1_048_560);
        for bad in [
            &b"OFSENCPOL2;v=1;alg=A256GCM;cs=65536;kek=k"[..],
            b"OFSENCPOL1;v=2;alg=A256GCM;cs=65536;kek=k",
            b"OFSENCPOL1;v=1;alg=XTS;cs=65536;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=4079;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=16777201;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=065536;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=lots;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=auto;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=0;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=a;kek=b",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=k;x=1",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=k\n",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=has space",
        ] {
            assert!(parse_dir_policy(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        let r = ring();
        let k = ObjectKey::generate(oid(1, 2), 0, DEFAULT_CHUNK);
        assert!(r.wrap_with("kek-old", &k).is_ok());
        assert!(r.wrap_with("kek-missing", &k).is_err());
    }

    #[test]
    fn oid_nonce_aad_layout() {
        assert_eq!(oid(0x0102_0304, 0x1122_3344_5566_7788), [4, 3, 2, 1, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0, 0, 0, 0]);
        let k = ObjectKey::generate(oid(3, 9), 3 * 4080 + 1, 4080);
        assert_eq!(k.nonce(0), k.nonce(0));
        assert_ne!(k.nonce(0), k.nonce(1));
        let a = k.aad(3);
        assert_eq!(&a[..10], LABEL);
        assert_eq!(&a[26..34], &3u64.to_le_bytes());
        assert_eq!(&a[34..42], &(3u64 * 4080 + 1).to_le_bytes());
        assert_eq!(&a[42..46], &4080u32.to_le_bytes());
        assert_eq!((k.aad(2)[46], a[46]), (0, 1), "final-chunk flag");
        assert!(kek_id_valid("kek-a") && kek_id_valid("org.one/k:2@x_y") && !kek_id_valid("") && !kek_id_valid(&"k".repeat(65)) && !kek_id_valid("a;b"));
    }
}
