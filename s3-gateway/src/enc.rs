//! Optional client-side style encrypted objects (format OFS-ENC-v1).
//!
//! Layout of an encrypted object's data in OrangeFS:
//!   plaintext is split into chunks of `cs` bytes; chunk i is stored at offset
//!   i * (cs + 16) as AES-256-GCM `ciphertext || 16-byte tag` (the last chunk
//!   may be short).  The default cs is 65520, so each on-disk chunk is exactly
//!   65536 bytes and never straddles a 64 KiB OrangeFS stripe; with stripe
//!   auto-detection cs = on_disk - 16 where on_disk is the stripe size, or an
//!   exact divisor of it no larger than the configured cap (default 1 MiB).
//!   cs is recorded in every object's header, so readers are self-describing.  The per-chunk nonce and AAD are deterministic:
//!     aad   = "OFS-ENC-v1" || object_id (16 bytes, LE) || chunk_index (u64 LE)
//!     nonce = SHA-256(aad)[0..12]
//!   object_id on 2.10/2.11 = fsid (u32 LE) || handle (u64 LE) || u32 0, so the
//!   same bytes decrypt identically through libpvfs2 clients and this gateway
//!   with no copy or re-encryption.
//!
//! Every object gets a fresh random 32-byte DEK.  Only the DEK wrapped under
//! a KEK is stored, in the `user.ofs.enc.hdr` xattr (JSON).  The wrap is
//! AES-256-GCM with a random 12-byte IV and
//!     wrap_aad = "OFS-ENC-v1-wrap" || kek_id || 0x00 || object_id || plaintext_size (u64 LE)
//! so the header cannot be moved to another object or have its size edited
//! (truncation and extension are detected).  A deterministic nonce is safe
//! because a DEK is never reused: S3 objects are immutable and every PUT,
//! part and multipart assembly creates a new file with a new DEK.
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub const XATTR: &str = "user.ofs.enc.hdr";
/// Directory encryption policy; objects created below a directory carrying
/// it (nearest ancestor wins) are encrypted under its KEK.  New
/// subdirectories inherit it.  Format:
///   OFSENCPOL1;v=1;alg=A256GCM[;cs=<n>|auto|0];kek=<kek_id>
/// (cs omitted / auto / 0 = derive from the directory's stripe size).
pub const XATTR_POLICY: &str = "user.ofs.enc.policy";
pub const LABEL: &[u8] = b"OFS-ENC-v1";
pub const WRAP_LABEL: &[u8] = b"OFS-ENC-v1-wrap";
pub const TAG: usize = 16;
/// Default plaintext chunk: 64 KiB on disk including the tag.
pub const DEFAULT_CHUNK: usize = 65536 - TAG;
/// Valid plaintext chunk sizes (readers accept any of these).
/// 4080 = smallest stripe-derived chunk (4 KiB on disk); explicit cs values
/// in policies are documented as 4096..=16 MiB but 4080 is accepted too.
pub const MIN_CS: usize = 4096 - TAG;
pub const MAX_CS: usize = 16 * 1024 * 1024;
/// On-disk chunk bounds for stripe-derived chunk sizes.
pub const MIN_ON_DISK_CHUNK: u64 = 4096;
pub const DEFAULT_MAX_ON_DISK_CHUNK: u64 = 1024 * 1024;
pub const MAX_ON_DISK_CEILING: u64 = 16 * 1024 * 1024;
/// OrangeFS default simple_stripe strip size.
pub const DEFAULT_STRIPE: u64 = 65536;
const FALLBACK_ON_DISK: u64 = 65536;
/// Divisor search bound for large non-power-of-two stripes.
const MAX_DIVISOR_SEARCH: u64 = 4096;
pub const ALG: &str = "AES-256-GCM";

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

/// 2.10/2.11 object id: fsid u32 LE || handle u64 LE || u32 0.
pub fn oid(fsid: u32, handle: u64) -> Oid {
    let mut o = [0u8; 16];
    o[0..4].copy_from_slice(&fsid.to_le_bytes());
    o[4..12].copy_from_slice(&handle.to_le_bytes());
    o
}

pub fn chunk_aad(oid: &Oid, idx: u64) -> [u8; 34] {
    let mut a = [0u8; 34];
    a[..10].copy_from_slice(LABEL);
    a[10..26].copy_from_slice(oid);
    a[26..34].copy_from_slice(&idx.to_le_bytes());
    a
}

pub fn chunk_nonce(oid: &Oid, idx: u64) -> [u8; 12] {
    let d = Sha256::digest(chunk_aad(oid, idx));
    let mut n = [0u8; 12];
    n.copy_from_slice(&d[..12]);
    n
}

pub fn valid_cs(cs: usize) -> bool {
    (MIN_CS..=MAX_CS).contains(&cs)
}

/// Plaintext chunk size whose on-disk chunk (cs + 16) sits strictly inside
/// one stripe: the stripe itself when it is <= `max_on_disk`, otherwise the
/// smallest exact sub-division of the stripe that fits under the cap (so a
/// chunk never crosses an I/O server boundary and read amplification and
/// buffers stay bounded).  `max_on_disk` is clamped to [4 KiB, 16 MiB].
pub fn stripe_to_plaintext_chunk(stripe_size: u64, max_on_disk: u64) -> usize {
    let max = max_on_disk.clamp(MIN_ON_DISK_CHUNK, MAX_ON_DISK_CEILING);
    let on_disk = if stripe_size < MIN_ON_DISK_CHUNK {
        FALLBACK_ON_DISK
    } else if stripe_size <= max {
        stripe_size
    } else if stripe_size.is_multiple_of(max) {
        max
    } else {
        let start = stripe_size.div_ceil(max);
        (start..start.saturating_add(MAX_DIVISOR_SEARCH))
            .find(|k| stripe_size.is_multiple_of(*k) && stripe_size / k >= MIN_ON_DISK_CHUNK)
            .map(|k| stripe_size / k)
            .unwrap_or(FALLBACK_ON_DISK)
    };
    let cs = (on_disk as usize).saturating_sub(TAG);
    if valid_cs(cs) {
        cs
    } else {
        DEFAULT_CHUNK
    }
}

/// strip_size from a `user.pvfs2.dist_params` value ("strip_size:262144",
/// possibly with other comma/semicolon/space separated parameters).
pub fn parse_strip_size(v: &[u8]) -> Option<u64> {
    let s = String::from_utf8_lossy(v);
    s.split(|c: char| c == ',' || c == ';' || c == '\0' || c.is_whitespace())
        .filter_map(|tok| tok.strip_prefix("strip_size:").or_else(|| tok.strip_prefix("strip_size=")))
        .find_map(|n| n.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
}

/// Stored (ciphertext) length of a plaintext of `size` bytes in `cs` chunks.
pub fn ct_len(size: u64, cs: usize) -> u64 {
    let cs = cs as u64;
    let full = size / cs;
    let rem = size % cs;
    full * (cs + TAG as u64) + if rem > 0 { rem + TAG as u64 } else { 0 }
}

/// Per-object data key, bound to the object id.
pub struct ObjectKey {
    cipher: Aes256Gcm,
    dek: [u8; 32],
    pub oid: Oid,
    /// plaintext chunk size
    pub cs: usize,
}

impl Drop for ObjectKey {
    fn drop(&mut self) {
        self.dek.iter_mut().for_each(|b| *b = 0);
    }
}

impl ObjectKey {
    pub fn generate(oid: Oid, cs: usize) -> ObjectKey {
        assert!(valid_cs(cs), "invalid chunk size {cs}");
        let mut dek = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut dek);
        Self::from_dek(dek, oid, cs)
    }

    fn from_dek(dek: [u8; 32], oid: Oid, cs: usize) -> ObjectKey {
        ObjectKey { cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&dek)), dek, oid, cs }
    }

    /// On-disk chunk size (cs + tag).
    pub fn ct_chunk(&self) -> usize {
        self.cs + TAG
    }

    pub fn seal_chunk(&self, idx: u64, plain: &[u8]) -> Vec<u8> {
        debug_assert!(plain.len() <= self.cs && !plain.is_empty());
        let aad = chunk_aad(&self.oid, idx);
        self.cipher
            .encrypt(Nonce::from_slice(&chunk_nonce(&self.oid, idx)), Payload { msg: plain, aad: &aad })
            .expect("AES-GCM encryption cannot fail for chunk-sized input")
    }

    pub fn open_chunk(&self, idx: u64, ct: &[u8]) -> Result<Vec<u8>, EncError> {
        if ct.len() <= TAG || ct.len() > self.ct_chunk() {
            return e(format!("chunk {idx}: bad ciphertext length {}", ct.len()));
        }
        let aad = chunk_aad(&self.oid, idx);
        self.cipher
            .decrypt(Nonce::from_slice(&chunk_nonce(&self.oid, idx)), Payload { msg: ct, aad: &aad })
            .map_err(|_| EncError(format!("chunk {idx}: authentication failed (tampered or wrong key)")))
    }
}

/// JSON stored in user.ofs.enc.hdr.  Never contains a plaintext key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub v: u32,
    pub alg: String,
    /// plaintext chunk size (cs); on-disk chunk = chunk + 16
    pub chunk: u32,
    pub kek_id: String,
    /// hex object id the chunks and wrap are bound to
    pub oid: String,
    /// plaintext size in bytes
    pub size: u64,
    /// base64 wrap IV (12 bytes)
    pub iv: String,
    /// base64 wrapped DEK: AES-256-GCM(KEK, DEK) = 32 + 16 bytes
    pub dek: String,
}

fn wrap_aad(kek_id: &str, oid: &Oid, size: u64) -> Vec<u8> {
    let mut a = Vec::with_capacity(48 + kek_id.len());
    a.extend_from_slice(WRAP_LABEL);
    a.extend_from_slice(kek_id.as_bytes());
    a.push(0);
    a.extend_from_slice(oid);
    a.extend_from_slice(&size.to_le_bytes());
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
        let valid = |id: &str| !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic());
        if !valid(active_id) {
            return e("kek_id must be 1-128 printable ASCII characters");
        }
        let mut keks = HashMap::new();
        keks.insert(active_id.to_owned(), Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&active)));
        for (id, k) in older {
            if !valid(&id) || keks.contains_key(&id) {
                return e(format!("invalid or duplicate previous kek id {id:?}"));
            }
            keks.insert(id, Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&k)));
        }
        Ok(KeyRing { active: active_id.to_owned(), keks })
    }

    pub fn load_kek_file(path: &std::path::Path) -> anyhow::Result<[u8; 32]> {
        use std::os::unix::fs::PermissionsExt;
        let md = std::fs::metadata(path)?;
        if md.permissions().mode() & 0o077 != 0 {
            anyhow::bail!("KEK file {} must not be group/world accessible (chmod 600)", path.display());
        }
        let text = std::fs::read_to_string(path)?;
        let raw = hex::decode(text.trim()).map_err(|_| anyhow::anyhow!("KEK file {} is not hex", path.display()))?;
        let k: [u8; 32] = raw.try_into().map_err(|_| anyhow::anyhow!("KEK in {} must be exactly 32 bytes (64 hex chars)", path.display()))?;
        Ok(k)
    }

    pub fn active_id(&self) -> &str {
        &self.active
    }

    pub fn has_kek(&self, id: &str) -> bool {
        self.keks.contains_key(id)
    }

    /// Wraps the object's DEK under the active KEK.
    #[cfg(test)]
    pub fn wrap(&self, key: &ObjectKey, size: u64) -> Vec<u8> {
        self.wrap_with(&self.active.clone(), key, size).expect("active kek")
    }

    /// Wraps the object's DEK under KEK `kek_id` for a finished object of
    /// `size` plaintext bytes.
    pub fn wrap_with(&self, kek_id: &str, key: &ObjectKey, size: u64) -> Result<Vec<u8>, EncError> {
        let Some(kek) = self.keks.get(kek_id) else { return e(format!("unknown KEK {kek_id:?}")) };
        let mut iv = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut iv);
        let aad = wrap_aad(kek_id, &key.oid, size);
        let ct = kek
            .encrypt(Nonce::from_slice(&iv), Payload { msg: &key.dek, aad: &aad })
            .expect("AES-GCM wrap");
        let h = Header {
            v: 1,
            alg: ALG.into(),
            chunk: key.cs as u32,
            kek_id: kek_id.to_owned(),
            oid: hex::encode(key.oid),
            size,
            iv: B64.encode(iv),
            dek: B64.encode(ct),
        };
        Ok(serde_json::to_vec(&h).expect("header json"))
    }

    /// Parses + unwraps a header for the object `oid` whose stored size is
    /// `stored`.  Fails closed on any mismatch.
    pub fn unwrap(&self, hdr: &[u8], expect_oid: &Oid, stored: u64) -> Result<(Header, ObjectKey), EncError> {
        let h = parse_header(hdr)?;
        if h.oid != hex::encode(expect_oid) {
            return e("encryption header belongs to a different object");
        }
        if ct_len(h.size, h.chunk as usize) != stored {
            return e(format!("stored size {stored} does not match encrypted size for {} plaintext bytes (truncated or extended)", h.size));
        }
        let Some(kek) = self.keks.get(&h.kek_id) else {
            return e(format!("object is encrypted under unknown KEK {:?}", h.kek_id));
        };
        let iv = B64.decode(&h.iv).map_err(|_| EncError("bad header iv".into()))?;
        let wrapped = B64.decode(&h.dek).map_err(|_| EncError("bad header dek".into()))?;
        if iv.len() != 12 || wrapped.len() != 48 {
            return e("bad header field lengths");
        }
        let aad = wrap_aad(&h.kek_id, expect_oid, h.size);
        let dek = kek
            .decrypt(Nonce::from_slice(&iv), Payload { msg: &wrapped, aad: &aad })
            .map_err(|_| EncError("DEK unwrap failed (wrong KEK or tampered header)".into()))?;
        let dek: [u8; 32] = dek.try_into().map_err(|_| EncError("bad DEK length".into()))?;
        let cs = h.chunk as usize;
        Ok((h, ObjectKey::from_dek(dek, *expect_oid, cs)))
    }
}

/// Chunk size of objects written before cs was configurable.
pub const LEGACY_CHUNK: usize = 65536;
/// Stripe-size xattr OrangeFS keeps on directories.
pub const XATTR_DIST_PARAMS: &str = "user.pvfs2.dist_params";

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

/// Parsed user.ofs.enc.policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirPolicy {
    pub kek: String,
    /// explicit plaintext chunk size; None = derive from the stripe size
    pub cs: Option<usize>,
}

/// Builds a directory policy value for `kek_id`.
#[cfg(test)]
pub fn dir_policy(kek_id: &str, cs: Option<usize>) -> String {
    match cs {
        Some(c) => format!("OFSENCPOL1;v=1;alg=A256GCM;cs={c};kek={kek_id}"),
        None => format!("OFSENCPOL1;v=1;alg=A256GCM;kek={kek_id}"),
    }
}

/// Parses user.ofs.enc.policy.  Unknown versions, algorithms, fields or
/// out-of-range chunk sizes are rejected (callers fail closed).
pub fn parse_dir_policy(v: &[u8]) -> Result<DirPolicy, EncError> {
    let s = std::str::from_utf8(v).map_err(|_| EncError("encryption policy is not UTF-8".into()))?;
    let s = s.trim_end_matches(['\0', '\n', ' ']);
    let mut it = s.split(';');
    if it.next() != Some("OFSENCPOL1") {
        return e(format!("unsupported encryption policy {s:?}"));
    }
    let (mut ver, mut alg, mut cs, mut kek) = (None, None, None, None);
    for kv in it {
        let (k, val) = kv.split_once('=').ok_or_else(|| EncError(format!("bad encryption policy field {kv:?}")))?;
        let slot = match k {
            "v" => &mut ver,
            "alg" => &mut alg,
            "cs" => &mut cs,
            "kek" => &mut kek,
            _ => return e(format!("unknown encryption policy field {k:?}")),
        };
        if slot.replace(val).is_some() {
            return e(format!("duplicate encryption policy field {k:?}"));
        }
    }
    if ver != Some("1") || alg != Some("A256GCM") {
        return e(format!("unsupported encryption policy parameters in {s:?}"));
    }
    let cs = match cs {
        None | Some("auto") | Some("0") => None,
        Some(n) => match n.parse::<usize>() {
            Ok(c) if valid_cs(c) => Some(c),
            _ => return e(format!("encryption policy cs={n} outside {MIN_CS}..={MAX_CS}")),
        },
    };
    match kek {
        Some(k) if !k.is_empty() && k.len() <= 128 && k.bytes().all(|b| b.is_ascii_graphic() && b != b';') => {
            Ok(DirPolicy { kek: k.to_owned(), cs })
        }
        _ => e("encryption policy needs kek=<kek_id>"),
    }
}

pub fn parse_header(hdr: &[u8]) -> Result<Header, EncError> {
    let h: Header = serde_json::from_slice(hdr).map_err(|err| EncError(format!("bad encryption header: {err}")))?;
    if h.v != 1 || h.alg != ALG || !valid_cs(h.chunk as usize) {
        return e("unsupported encryption header version/algorithm/chunk size");
    }
    Ok(h)
}

/// Streaming sealer: plaintext in, ciphertext chunks out (in order).
pub struct Sealer {
    pub key: ObjectKey,
    buf: Vec<u8>,
    idx: u64,
    plain_len: u64,
}

impl Sealer {
    pub fn new(key: ObjectKey) -> Sealer {
        let cs = key.cs;
        Sealer { key, buf: Vec::with_capacity(cs), idx: 0, plain_len: 0 }
    }

    /// Appends plaintext; returns the ciphertext of every chunk completed.
    pub fn push(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        self.plain_len += data.len() as u64;
        while !data.is_empty() {
            let take = (self.key.cs - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.key.cs {
                out.extend_from_slice(&self.key.seal_chunk(self.idx, &self.buf));
                self.idx += 1;
                self.buf.clear();
            }
        }
    }

    pub fn plain_len(&self) -> u64 {
        self.plain_len
    }

    /// Flushes the final short chunk; returns the total plaintext size.
    pub fn finish(&mut self, out: &mut Vec<u8>) -> u64 {
        if !self.buf.is_empty() {
            out.extend_from_slice(&self.key.seal_chunk(self.idx, &self.buf));
            self.idx += 1;
            self.buf.clear();
        }
        self.plain_len
    }
}

/// Ciphertext byte range [ct_start, ct_end) and first chunk index covering
/// plaintext [start, end) of an object of `size` plaintext bytes.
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
            s.push(piece, &mut out);
        }
        let n = s.finish(&mut out);
        assert_eq!(n, data.len() as u64);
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
            let (ct, k) = seal_all(ObjectKey::generate(o, cs), &data);
            assert_eq!(ct.len() as u64, ct_len(size as u64, cs));
            if size >= 3 * cs {
                // every full on-disk chunk is exactly cs + 16 bytes
                assert_eq!(ct_len(3 * cs as u64, cs), 3 * (cs + TAG) as u64);
            }
            if size > 0 {
                assert_ne!(&ct[..size.min(32)], &data[..size.min(32)]);
            }
            let hdr = r.wrap(&k, size as u64);
            assert!(!String::from_utf8_lossy(&hdr).contains(&hex::encode(k.dek)));
            let (h, k2) = r.unwrap(&hdr, &o, ct.len() as u64).unwrap();
            assert_eq!((h.size, h.chunk as usize, k2.cs), (size as u64, cs, cs));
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
        roundtrip(DEFAULT_CHUNK);
    }

    #[test]
    fn roundtrip_other_chunk_sizes_including_legacy_65536() {
        for cs in [MIN_CS, 65536, 262_128, 1_048_560] {
            roundtrip(cs);
        }
    }

    #[test]
    fn stripe_to_chunk_rule() {
        let m = DEFAULT_MAX_ON_DISK_CHUNK;
        assert_eq!(stripe_to_plaintext_chunk(65536, m), 65520);
        assert_eq!(stripe_to_plaintext_chunk(262_144, m), 262_128);
        assert_eq!(stripe_to_plaintext_chunk(1_048_576, m), 1_048_560);
        assert_eq!(stripe_to_plaintext_chunk(4 << 20, m), 1_048_560);
        assert_eq!(stripe_to_plaintext_chunk(16 << 20, m), 1_048_560);
        assert_eq!(stripe_to_plaintext_chunk(64 << 20, m), 1_048_560);
        assert_eq!(stripe_to_plaintext_chunk(3 << 20, m), 1_048_560);
        assert_eq!(stripe_to_plaintext_chunk(1_572_864, m), 786_416, "1.5 MiB -> 2 x 768 KiB");
        assert_eq!(stripe_to_plaintext_chunk(5_000_000, m), 1_000_000 - 16, "5 x 1,000,000");
        assert_eq!(stripe_to_plaintext_chunk(1000, m), 65520, "tiny stripe falls back");
        // large prime stripe: no divisor >= 4 KiB in range -> fallback
        assert_eq!(stripe_to_plaintext_chunk(1_048_583, m), 65520);
        // configurable cap
        assert_eq!(stripe_to_plaintext_chunk(4 << 20, 4 << 20), (4 << 20) - 16);
        assert_eq!(stripe_to_plaintext_chunk(64 << 20, 16 << 20), (16 << 20) - 16);
        assert_eq!(stripe_to_plaintext_chunk(64 << 20, 1 << 30), (16 << 20) - 16, "cap clamped to 16 MiB ceiling");
        assert_eq!(stripe_to_plaintext_chunk(1 << 20, 65536), 65520, "random-I/O cap of 64 KiB");
        assert_eq!(stripe_to_plaintext_chunk(1 << 20, 1), 4080, "cap clamped to 4 KiB floor");
        for stripe in [65536u64, 262_144, 1 << 20, 3 << 20, 1_572_864, 64 << 20, 5_000_000] {
            let on_disk = (stripe_to_plaintext_chunk(stripe, m) + TAG) as u64;
            assert!(stripe.is_multiple_of(on_disk), "on-disk chunk divides the stripe {stripe}");
            assert!(on_disk <= m);
        }
    }

    #[test]
    fn strip_size_parsing() {
        assert_eq!(parse_strip_size(b"strip_size:262144"), Some(262_144));
        assert_eq!(parse_strip_size(b"strip_size:1048576\0"), Some(1 << 20));
        assert_eq!(parse_strip_size(b"foo:1,strip_size:65536"), Some(65536));
        assert_eq!(parse_strip_size(b"strip_size:abc"), None);
        assert_eq!(parse_strip_size(b"strip_size:0"), None);
        assert_eq!(parse_strip_size(b""), None);
    }

    #[test]
    fn tamper_and_binding_detected() {
        let r = ring();
        let o = oid(1, 42);
        let cs = DEFAULT_CHUNK;
        let ctc = cs + TAG;
        let data = vec![5u8; 2 * cs + 10];
        let (mut ct, k) = seal_all(ObjectKey::generate(o, cs), &data);
        let hdr = r.wrap(&k, data.len() as u64);
        let (_, k2) = r.unwrap(&hdr, &o, ct.len() as u64).unwrap();
        ct[ctc + 3] ^= 1;
        assert!(k2.open_chunk(1, &ct[ctc..2 * ctc]).is_err());
        assert!(k2.open_chunk(1, &ct[..ctc]).is_err());
        assert!(r.unwrap(&hdr, &oid(1, 43), ct.len() as u64).is_err());
        assert!(r.unwrap(&hdr, &o, ct.len() as u64 - ctc as u64).is_err());
        let mut h: Header = serde_json::from_slice(&hdr).unwrap();
        h.size -= 10;
        let edited = serde_json::to_vec(&h).unwrap();
        assert!(r.unwrap(&edited, &o, ct_len(h.size, cs)).is_err());
        // a header claiming another chunk size does not decrypt
        let mut h2: Header = serde_json::from_slice(&hdr).unwrap();
        h2.chunk = 65536;
        let resized = serde_json::to_vec(&h2).unwrap();
        if let Ok((_, k3)) = r.unwrap(&resized, &o, ct_len(data.len() as u64, 65536)) {
            assert!(k3.open_chunk(0, &ct[..(65536 + TAG).min(ct.len())]).is_err());
        }
        let mut h3: Header = serde_json::from_slice(&hdr).unwrap();
        h3.chunk = 100;
        assert!(r.unwrap(&serde_json::to_vec(&h3).unwrap(), &o, ct.len() as u64).is_err(), "invalid cs rejected");
        let other = KeyRing::new("kek-other", [8u8; 32], vec![]).unwrap();
        assert!(other.unwrap(&hdr, &o, ct.len() as u64).is_err());
        let old = KeyRing::new("kek-old", [9u8; 32], vec![]).unwrap();
        let hdr_old = old.wrap(&k, data.len() as u64);
        assert!(r.unwrap(&hdr_old, &o, ct_len(data.len() as u64, cs)).is_ok());
    }

    #[test]
    fn directory_policy_parsing() {
        let p = parse_dir_policy(dir_policy("kek-a", Some(65536)).as_bytes()).unwrap();
        assert_eq!((p.kek.as_str(), p.cs), ("kek-a", Some(65536)));
        assert_eq!(parse_dir_policy(dir_policy("kek-a", None).as_bytes()).unwrap().cs, None);
        assert_eq!(parse_dir_policy(b"OFSENCPOL1;v=1;alg=A256GCM;cs=auto;kek=k").unwrap().cs, None);
        assert_eq!(parse_dir_policy(b"OFSENCPOL1;v=1;alg=A256GCM;cs=0;kek=k").unwrap().cs, None);
        assert_eq!(parse_dir_policy(b"OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=kek-b\0").unwrap(), DirPolicy { kek: "kek-b".into(), cs: Some(262_128) });
        assert_eq!(parse_dir_policy(b"OFSENCPOL1;v=1;alg=A256GCM;cs=1048560;kek=k").unwrap().cs, Some(1_048_560));
        for bad in [
            &b"OFSENCPOL2;v=1;alg=A256GCM;cs=65536;kek=k"[..],
            b"OFSENCPOL1;v=2;alg=A256GCM;cs=65536;kek=k",
            b"OFSENCPOL1;v=1;alg=XTS;cs=65536;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=4079;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=16777217;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=lots;kek=k",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=a;kek=b",
            b"OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=k;x=1",
        ] {
            assert!(parse_dir_policy(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        let r = ring();
        let k = ObjectKey::generate(oid(1, 2), DEFAULT_CHUNK);
        assert!(r.wrap_with("kek-old", &k, 0).is_ok());
        assert!(r.wrap_with("kek-missing", &k, 0).is_err());
    }

    #[test]
    fn nonce_aad_are_deterministic_and_distinct() {
        let o = oid(3, 9);
        assert_eq!(chunk_nonce(&o, 0), chunk_nonce(&o, 0));
        assert_ne!(chunk_nonce(&o, 0), chunk_nonce(&o, 1));
        assert_ne!(chunk_nonce(&o, 0), chunk_nonce(&oid(3, 10), 0));
        assert_eq!(&chunk_aad(&o, 1)[..10], LABEL);
        assert_eq!(&oid(0x01020304, 5)[..4], &[4, 3, 2, 1]);
        assert_eq!(&oid(1, 5)[12..], &[0, 0, 0, 0]);
    }
}
