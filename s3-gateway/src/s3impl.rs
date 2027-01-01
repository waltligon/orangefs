//! s3s front end: maps S3 operations onto a StorageBackend.
use crate::backend::{BError, ListItem, ListQuery, ObjectInfo, ObjectMeta, StorageBackend, WriteHandle};
use crate::enc::{self, KeyRing, Sealer};
use crate::sts::{Identity, SessionError, Sts};
use base64::engine::general_purpose::{STANDARD as B64STD, URL_SAFE_NO_PAD as B64};
use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use md5::{Digest, Md5};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use s3s::checksum::ChecksumHasher;
use s3s::dto::*;
use s3s::{s3_error, S3Error, S3ErrorCode, S3Request, S3Response, S3Result, S3};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub struct Gateway {
    pub backend: Arc<dyn StorageBackend>,
    pub sts: Arc<Sts>,
    pub chunk: usize,
    pub enc: Option<EncPolicy>,
}

/// Which new objects are encrypted, and the KEKs.
pub struct EncPolicy {
    pub ring: Arc<KeyRing>,
    pub buckets: HashSet<String>,
    pub allow_request_header: bool,
    /// explicit plaintext chunk size for bucket/request encryption
    /// (None = derive from the directory stripe size)
    pub chunk_size: Option<usize>,
    /// on-disk chunk cap used when deriving cs from a stripe size
    pub max_chunk_size: u64,
}

/// Plaintext chunk size for a new encrypted object: an explicit cs wins,
/// otherwise cs = stripe - 16 (stripe from user.pvfs2.dist_params, default
/// 65536), sub-divided to stay under the on-disk cap.
pub fn effective_cs(explicit: Option<usize>, stripe: Option<u64>, max_on_disk: u64) -> usize {
    explicit.unwrap_or_else(|| enc::stripe_to_plaintext_chunk(stripe.unwrap_or(enc::DEFAULT_STRIPE), max_on_disk))
}

/// Plaintext length of a request body when it is known before reading it:
/// the stream's exact remaining length (s3s reports the decoded length of
/// aws-chunked bodies), x-amz-decoded-content-length, else Content-Length
/// for bodies that are not aws-chunked.
fn declared_len(body: &StreamingBlob, headers: &http::HeaderMap, content_length: Option<i64>) -> Option<u64> {
    use s3s::stream::ByteStream;
    if let Some(n) = body.remaining_length().exact() {
        return Some(n as u64);
    }
    if let Some(n) = headers.get("x-amz-decoded-content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()) {
        return Some(n);
    }
    let chunked = headers
        .get(http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("aws-chunked")));
    let streaming = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("STREAMING-"));
    if chunked || streaming {
        return None;
    }
    content_length.and_then(|n| u64::try_from(n).ok())
}

fn sse_aes256() -> ServerSideEncryption {
    ServerSideEncryption::from_static(ServerSideEncryption::AES256)
}

fn berr(e: BError) -> S3Error {
    match e {
        BError::NoSuchBucket => s3_error!(NoSuchBucket),
        BError::NoSuchKey => s3_error!(NoSuchKey),
        BError::NoSuchUpload => s3_error!(NoSuchUpload),
        BError::BucketExists => s3_error!(BucketAlreadyOwnedByYou),
        BError::BucketNotEmpty => s3_error!(BucketNotEmpty),
        BError::AccessDenied(m) => s3_error!(AccessDenied, "{}", m),
        BError::SymlinkRejected(m) => s3_error!(AccessDenied, "symbolic links are never traversed: {}", m),
        BError::InvalidKey(m) => s3_error!(InvalidArgument, "{}", m),
        BError::InvalidPart(m) => s3_error!(InvalidPart, "{}", m),
        BError::InvalidPartOrder => s3_error!(InvalidPartOrder),
        BError::Conflict(m) => s3_error!(InvalidRequest, "{}", m),
        BError::Boundary(m) => s3_error!(InvalidRequest, "{}", m),
        BError::Io(e) => s3_error!(InternalError, "OrangeFS error: {}", e),
        BError::Internal(m) => s3_error!(InternalError, "{}", m),
    }
}

fn ts(secs: u64) -> Timestamp {
    Timestamp::from(UNIX_EPOCH + Duration::from_secs(secs))
}

fn etag_of(info: &ObjectInfo) -> ETag {
    match &info.etag {
        Some(e) => ETag::Strong(e.clone()),
        // object written through POSIX: no MD5 recorded, synthesize a validator
        None => ETag::Strong(format!("posix-{:x}-{:x}", info.mtime, info.size)),
    }
}

/// S3 "EncodingType=url": percent-encode everything but unreserved and '/'.
const URL_ENC: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~').remove(b'/');

macro_rules! for_each_checksum {
    ($m:ident) => {
        $m!(crc32, checksum_crc32, "x-amz-checksum-crc32");
        $m!(crc32c, checksum_crc32c, "x-amz-checksum-crc32c");
        $m!(sha1, checksum_sha1, "x-amz-checksum-sha1");
        $m!(sha256, checksum_sha256, "x-amz-checksum-sha256");
        $m!(crc64nvme, checksum_crc64nvme, "x-amz-checksum-crc64nvme");
    };
}

/// Expected checksums (from headers or trailers) and the hasher computing them.
struct Integrity {
    expected: Checksum,
    hasher: ChecksumHasher,
    md5: Md5,
}

impl Integrity {
    fn new(expected: Checksum, algorithm: Option<&ChecksumAlgorithm>, headers: &http::HeaderMap) -> S3Result<Self> {
        let mut hasher = ChecksumHasher::default();
        macro_rules! enable_if_expected {
            ($f:ident, $c:ident, $h:literal) => {
                if expected.$c.is_some() {
                    hasher.$f = Some(Default::default());
                }
            };
        }
        for_each_checksum!(enable_if_expected);
        let mut names: Vec<String> = Vec::new();
        if let Some(a) = algorithm {
            names.push(format!("x-amz-checksum-{}", a.as_str().to_ascii_lowercase()));
        }
        if let Some(t) = headers.get("x-amz-trailer").and_then(|v| v.to_str().ok()) {
            names.extend(t.split(',').map(|s| s.trim().to_ascii_lowercase()));
        }
        for n in names {
            let mut known = false;
            macro_rules! enable_by_name {
                ($f:ident, $c:ident, $h:literal) => {
                    if n == $h {
                        hasher.$f = Some(Default::default());
                        known = true;
                    }
                };
            }
            for_each_checksum!(enable_by_name);
            if !known && n.starts_with("x-amz-checksum-") {
                return Err(s3_error!(NotImplemented, "unsupported checksum {}", n));
            }
        }
        Ok(Integrity { expected, hasher, md5: Md5::new() })
    }

    fn update(&mut self, b: &[u8]) {
        self.md5.update(b);
        self.hasher.update(b);
    }

    /// Verifies against headers + trailers; returns (md5 hex, computed checksums).
    fn finish(mut self, trailers: Option<s3s::TrailingHeaders>, content_md5: Option<&str>) -> S3Result<(String, Checksum)> {
        let md5 = hex::encode(self.md5.finalize());
        if let Some(cm) = content_md5 {
            let want = B64STD.decode(cm).map_err(|_| s3_error!(InvalidDigest))?;
            if hex::encode(want) != md5 {
                return Err(s3_error!(BadDigest, "Content-MD5 mismatch"));
            }
        }
        if let Some(t) = trailers.and_then(|t| t.take()) {
            macro_rules! from_trailer {
                ($f:ident, $c:ident, $h:literal) => {
                    if let Some(v) = t.get($h) {
                        self.expected.$c = Some(v.to_str().map_err(|_| s3_error!(InvalidArgument))?.to_owned());
                    }
                };
            }
            for_each_checksum!(from_trailer);
        }
        let got = self.hasher.finalize();
        macro_rules! compare {
            ($f:ident, $c:ident, $h:literal) => {
                if let Some(want) = &self.expected.$c {
                    if got.$c.as_deref() != Some(want.as_str()) {
                        return Err(s3_error!(BadDigest, "{} mismatch", $h));
                    }
                }
            };
        }
        for_each_checksum!(compare);
        Ok((md5, got))
    }
}

impl Gateway {
    /// Re-checks that the copy source is still the object that was stated
    /// before the copy started reading it.  CopyObject and UploadPartCopy read
    /// the source by handle in several steps.  If the source is deleted and
    /// re-created meanwhile, the reads can see an empty or partial object (for
    /// example a staging file that has not been written yet), and the copy
    /// would otherwise store an empty or torn destination and report success.
    /// The source counts as unchanged only if the name still resolves to the
    /// same handle with the same size, mtime and ETag.  Returns Err with the
    /// refusal to send otherwise.
    async fn verify_copy_source(
        &self,
        id: &Identity,
        bucket: &str,
        key: &str,
        before: &ObjectInfo,
    ) -> S3Result<()> {
        match self.backend.stat_object(id, bucket, key).await {
            Ok(now)
                if now.handle == before.handle
                    && now.size == before.size
                    && now.mtime == before.mtime
                    && now.etag == before.etag
                    && now.enc == before.enc =>
            {
                Ok(())
            }
            Ok(_) => Err(s3_error!(InternalError, "copy source changed while it was being copied")),
            Err(BError::NoSuchKey) => Err(s3_error!(NoSuchKey, "copy source was deleted while it was being copied")),
            Err(e) => Err(berr(e)),
        }
    }

    /// A stated size of zero whose ETag is not the MD5 of empty content means
    /// the metadata was read while the object was being replaced.  Treat it as
    /// a changed source rather than as an empty object.
    fn copy_source_inconsistent(src: &ObjectInfo, plain_size: u64) -> bool {
        const EMPTY_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";
        plain_size == 0
            && src.enc.is_none()
            && matches!(&src.etag, Some(e) if e.len() == 32 && !e.eq_ignore_ascii_case(EMPTY_MD5))
    }

    fn identity<T>(&self, req: &S3Request<T>) -> S3Result<Identity> {
        let c = req.credentials.as_ref().ok_or_else(|| s3_error!(AccessDenied, "authentication required"))?;
        self.sts.verify_akid(&c.access_key).map_err(|e| match e {
            SessionError::Expired => s3_error!(ExpiredToken),
            _ => s3_error!(AccessDenied, "invalid session"),
        })
    }

    /// Streams a request body into a staging file in io_chunk_bytes pieces;
    /// at most one chunk per request is buffered in memory.
    async fn stream_into(&self, id: &Identity, wh: &WriteHandle, body: StreamingBlob, integ: &mut Integrity) -> S3Result<u64> {
        let chunk = self.chunk;
        let mut buf: Vec<u8> = Vec::with_capacity(chunk);
        let mut off = 0u64;
        let mut body = body;
        while let Some(next) = body.next().await {
            let b: Bytes = next.map_err(|e| S3Error::with_message(S3ErrorCode::IncompleteBody, e.to_string()))?;
            integ.update(&b);
            let mut s: &[u8] = &b;
            while !s.is_empty() {
                let take = (chunk - buf.len()).min(s.len());
                buf.extend_from_slice(&s[..take]);
                s = &s[take..];
                if buf.len() == chunk {
                    let n = buf.len() as u64;
                    buf = self.backend.write(id, wh, off, buf).await.map_err(berr)?;
                    buf.clear();
                    off += n;
                }
            }
        }
        if !buf.is_empty() {
            let n = buf.len() as u64;
            self.backend.write(id, wh, off, buf).await.map_err(berr)?;
            off += n;
        }
        Ok(off)
    }

    /// Same as stream_into, but seals plaintext chunks on the way.
    async fn stream_into_sealed(&self, id: &Identity, wh: &WriteHandle, body: StreamingBlob, integ: &mut Integrity, sealer: &mut Sealer) -> S3Result<u64> {
        let chunk = self.chunk;
        let mut out: Vec<u8> = Vec::with_capacity(chunk + sealer.key.ct_chunk());
        let mut off = 0u64;
        let mut body = body;
        while let Some(next) = body.next().await {
            let b: Bytes = next.map_err(|e| S3Error::with_message(S3ErrorCode::IncompleteBody, e.to_string()))?;
            integ.update(&b);
            sealer.push(&b, &mut out).map_err(|e| S3Error::with_message(S3ErrorCode::IncompleteBody, e.0))?;
            if out.len() >= chunk {
                let n = out.len() as u64;
                out = self.backend.write(id, wh, off, out).await.map_err(berr)?;
                out.clear();
                off += n;
            }
        }
        sealer.finish().map_err(|e| S3Error::with_message(S3ErrorCode::IncompleteBody, e.0))?;
        if !out.is_empty() {
            let n = out.len() as u64;
            self.backend.write(id, wh, off, out).await.map_err(berr)?;
            off += n;
        }
        Ok(off)
    }

    /// KEK id and chunk size a new object at bucket/key must be encrypted
    /// under (None = plaintext).  A directory policy (user.ofs.enc.policy,
    /// nearest ancestor) wins; then per-bucket config; then the per-request
    /// x-amz-server-side-encryption header.  Fails closed when a policy
    /// names a KEK this gateway does not hold.
    async fn want_encryption(&self, id: &Identity, bucket: &str, key: &str, sse: Option<&ServerSideEncryption>) -> S3Result<Option<enc::EncChoice>> {
        let requested = match sse {
            None => false,
            Some(v) if v.as_str() == ServerSideEncryption::AES256 => true,
            Some(v) => return Err(s3_error!(InvalidArgument, "unsupported server-side encryption {:?} (use AES256)", v.as_str())),
        };
        let target = self.backend.enc_target(id, bucket, key).await.map_err(berr)?;
        let max = self.enc.as_ref().map(|p| p.max_chunk_size).unwrap_or(enc::DEFAULT_MAX_ON_DISK_CHUNK);
        if let Some(pol) = target.policy {
            return match &self.enc {
                Some(p) if p.ring.has_kek(&pol.kek) => Ok(Some(enc::EncChoice { cs: pol.cs, kek: pol.kek })),
                _ => Err(s3_error!(AccessDenied, "directory encryption policy names KEK {:?}, which this gateway does not hold", pol.kek)),
            };
        }
        match &self.enc {
            None if requested => Err(s3_error!(InvalidArgument, "server-side encryption is not configured on this gateway")),
            None => Ok(None),
            Some(p) => {
                if requested && !p.allow_request_header && !p.buckets.contains(bucket) {
                    return Err(s3_error!(InvalidArgument, "per-request encryption is disabled on this gateway"));
                }
                Ok((p.buckets.contains(bucket) || requested).then(|| enc::EncChoice {
                    kek: p.ring.active_id().to_owned(),
                    cs: effective_cs(p.chunk_size, target.stripe, max),
                }))
            }
        }
    }

    fn ring(&self) -> S3Result<&Arc<KeyRing>> {
        self.enc
            .as_ref()
            .map(|p| &p.ring)
            .ok_or_else(|| s3_error!(AccessDenied, "object is encrypted and this gateway has no key-encryption key"))
    }

    /// Plaintext size + data key of an encrypted object.
    /// Parses x-amz-copy-source-range for UploadPartCopy.  S3 requires the
    /// form `bytes=first-last` with both ends present.  Returns the
    /// inclusive bounds; the range is checked against the source size by
    /// the caller.
    fn parse_copy_range(s: &str) -> S3Result<(u64, u64)> {
        let bad = || s3_error!(InvalidArgument, "x-amz-copy-source-range must be of the form bytes=first-last");
        let rest = s.trim().strip_prefix("bytes=").ok_or_else(bad)?;
        let (a, b) = rest.split_once('-').ok_or_else(bad)?;
        let num = |t: &str| -> S3Result<u64> {
            if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit()) {
                return Err(bad());
            }
            t.parse::<u64>().map_err(|_| bad())
        };
        let (first, last) = (num(a)?, num(b)?);
        if first > last {
            return Err(s3_error!(InvalidArgument, "x-amz-copy-source-range: first byte is after last byte"));
        }
        Ok((first, last))
    }

    fn open_object(&self, info: &ObjectInfo) -> S3Result<Option<(u64, enc::ObjectKey)>> {
        let Some(hdr) = &info.enc else { return Ok(None) };
        let (h, k) = self
            .ring()?
            .unwrap(hdr, &enc::oid(self.backend.fs_id(), info.handle), info.size)
            .map_err(|e| s3_error!(AccessDenied, "encrypted object cannot be opened: {}", e))?;
        Ok(Some((h.ps, k)))
    }

    fn meta_from(content_type: Option<String>, md: Option<Metadata>) -> ObjectMeta {
        ObjectMeta {
            content_type,
            user: md.map(|m| m.into_iter().collect::<BTreeMap<_, _>>()).unwrap_or_default(),
        }
    }
}

#[async_trait::async_trait]
impl S3 for Gateway {
    async fn list_buckets(&self, req: S3Request<ListBucketsInput>) -> S3Result<S3Response<ListBucketsOutput>> {
        let id = self.identity(&req)?;
        let bs = self.backend.list_buckets(&id).await.map_err(berr)?;
        let buckets = bs
            .into_iter()
            .map(|b| Bucket { name: Some(b.name), creation_date: Some(ts(b.ctime)), ..Default::default() })
            .collect();
        Ok(S3Response::new(ListBucketsOutput { buckets: Some(buckets), ..Default::default() }))
    }

    async fn create_bucket(&self, req: S3Request<CreateBucketInput>) -> S3Result<S3Response<CreateBucketOutput>> {
        let id = self.identity(&req)?;
        self.backend.create_bucket(&id, &req.input.bucket).await.map_err(berr)?;
        Ok(S3Response::new(CreateBucketOutput { location: Some(format!("/{}", req.input.bucket)), ..Default::default() }))
    }

    async fn delete_bucket(&self, req: S3Request<DeleteBucketInput>) -> S3Result<S3Response<DeleteBucketOutput>> {
        let id = self.identity(&req)?;
        self.backend.delete_bucket(&id, &req.input.bucket).await.map_err(berr)?;
        Ok(S3Response::new(DeleteBucketOutput::default()))
    }

    async fn head_bucket(&self, req: S3Request<HeadBucketInput>) -> S3Result<S3Response<HeadBucketOutput>> {
        let id = self.identity(&req)?;
        self.backend.head_bucket(&id, &req.input.bucket).await.map_err(berr)?;
        Ok(S3Response::new(HeadBucketOutput::default()))
    }

    async fn put_object(&self, req: S3Request<PutObjectInput>) -> S3Result<S3Response<PutObjectOutput>> {
        let id = self.identity(&req)?;
        let trailers = req.trailing_headers.clone();
        let headers = req.headers.clone();
        let input = req.input;
        if input.key.ends_with('/') {
            if input.content_length.unwrap_or(0) > 0 {
                return Err(s3_error!(UnexpectedContent, "directory marker with a body"));
            }
            self.backend.make_dir_marker(&id, &input.bucket, &input.key).await.map_err(berr)?;
            return Ok(S3Response::new(PutObjectOutput {
                e_tag: Some(ETag::Strong(hex::encode(Md5::digest(b"")))),
                ..Default::default()
            }));
        }
        let body = input.body.ok_or_else(|| s3_error!(IncompleteBody))?;
        let expected = Checksum {
            checksum_crc32: input.checksum_crc32.clone(),
            checksum_crc32c: input.checksum_crc32c.clone(),
            checksum_sha1: input.checksum_sha1.clone(),
            checksum_sha256: input.checksum_sha256.clone(),
            checksum_crc64nvme: input.checksum_crc64nvme.clone(),
            ..Default::default()
        };
        let mut integ = Integrity::new(expected, input.checksum_algorithm.as_ref(), &headers)?;
        let encrypt = self.want_encryption(&id, &input.bucket, &input.key, input.server_side_encryption.as_ref()).await?;
        let wh = self.backend.begin_write(&id, &input.bucket, &input.key).await.map_err(berr)?;
        // the plaintext size is bound into every chunk and the header, so an
        // encrypted PUT needs it up front (Content-Length, or the decoded
        // length of an aws-chunked body)
        let declared = declared_len(&body, &headers, input.content_length);
        if encrypt.is_some() && declared.is_none() {
            self.backend.abort_write(&id, wh).await;
            return Err(s3_error!(MissingContentLength, "encrypted objects need a Content-Length"));
        }
        let mut sealer = encrypt
            .as_ref()
            .map(|c| Sealer::new(enc::ObjectKey::generate(enc::oid(self.backend.fs_id(), wh.handle()), declared.unwrap_or(0), c.cs)));
        let r = async {
            match sealer.as_mut() {
                Some(s) => self.stream_into_sealed(&id, &wh, body, &mut integ, s).await?,
                None => self.stream_into(&id, &wh, body, &mut integ).await?,
            };
            integ.finish(trailers, input.content_md5.as_deref())
        }
        .await;
        let (md5, ck) = match r {
            Ok(v) => v,
            Err(e) => {
                self.backend.abort_write(&id, wh).await;
                return Err(e);
            }
        };
        let meta = Self::meta_from(input.content_type.map(|c| c.to_string()), input.metadata);
        let enc_hdr = match (&sealer, &self.enc, &encrypt) {
            (Some(s), Some(p), Some(c)) => Some(p.ring.wrap_with(&c.kek, &s.key).map_err(|e| s3_error!(InternalError, "{}", e))?),
            _ => None,
        };
        self.backend
            .commit_object(&id, wh, &input.bucket, &input.key, &md5, &meta, enc_hdr)
            .await
            .map_err(berr)?;
        Ok(S3Response::new(PutObjectOutput {
            e_tag: Some(ETag::Strong(md5)),
            server_side_encryption: encrypt.is_some().then(sse_aes256),
            checksum_crc32: ck.checksum_crc32,
            checksum_crc32c: ck.checksum_crc32c,
            checksum_sha1: ck.checksum_sha1,
            checksum_sha256: ck.checksum_sha256,
            checksum_crc64nvme: ck.checksum_crc64nvme,
            ..Default::default()
        }))
    }


    /// CopyObject: reads the source object's plaintext (decrypting it when it
    /// is encrypted) and writes it as a new object at the destination, which
    /// is encrypted or left plaintext according to the destination's own
    /// directory policy, bucket setting or request header, exactly like a
    /// PUT.  Nothing is renamed across directories, so a copy between
    /// different encryption boundaries stores the destination's policy.
    async fn copy_object(&self, req: S3Request<CopyObjectInput>) -> S3Result<S3Response<CopyObjectOutput>> {
        let id = self.identity(&req)?;
        let headers = req.headers.clone();
        let input = req.input;
        let (src_bucket, src_key) = match &input.copy_source {
            CopySource::Bucket { bucket, key, .. } => (bucket.to_string(), key.to_string()),
            _ => return Err(s3_error!(InvalidArgument, "unsupported copy source")),
        };
        if src_key.is_empty() {
            return Err(s3_error!(InvalidArgument, "copy source key is empty"));
        }
        if input.key.ends_with('/') {
            return Err(s3_error!(InvalidArgument, "cannot copy onto a directory marker"));
        }
        let src = self.backend.stat_object(&id, &src_bucket, &src_key).await.map_err(berr)?;
        let opened = self.open_object(&src)?;
        let plain_size = opened.as_ref().map(|o| o.0).unwrap_or(src.size);
        if Self::copy_source_inconsistent(&src, plain_size) {
            return Err(s3_error!(InternalError, "copy source changed while it was being copied"));
        }

        let replace = input
            .metadata_directive
            .as_ref()
            .map(|d| d.as_str() == MetadataDirective::REPLACE)
            .unwrap_or(false);
        let meta = if replace {
            Self::meta_from(input.content_type.clone().map(|c| c.to_string()), input.metadata.clone())
        } else {
            src.meta.clone()
        };

        let encrypt = self
            .want_encryption(&id, &input.bucket, &input.key, input.server_side_encryption.as_ref())
            .await?;
        let wh = self.backend.begin_write(&id, &input.bucket, &input.key).await.map_err(berr)?;
        let mut sealer = encrypt
            .as_ref()
            .map(|c| Sealer::new(enc::ObjectKey::generate(enc::oid(self.backend.fs_id(), wh.handle()), plain_size, c.cs)));
        let mut md5 = Md5::new();
        let r: S3Result<()> = async {
            let mut out: Vec<u8> = Vec::new();
            let mut woff = 0u64;
            let mut plain_done = 0u64;
            match &opened {
                Some((psize, key)) => {
                    let ctc = key.ct_chunk() as u64;
                    let ct_total = enc::ct_range(0, *psize, *psize, key.cs).1;
                    let step = (self.chunk as u64 / ctc).max(1) * ctc;
                    let mut pos = 0u64;
                    let mut idx = 0u64;
                    while pos < ct_total {
                        let n = step.min(ct_total - pos) as usize;
                        let b = self.backend.read(&id, &src, pos, n).await.map_err(berr)?;
                        if b.len() != n {
                            return Err(s3_error!(InternalError, "copy source shrank while reading"));
                        }
                        let mut plain = Vec::with_capacity(n);
                        for ct in b.chunks(ctc as usize) {
                            plain.extend(
                                key.open_chunk(idx, ct)
                                    .map_err(|e| s3_error!(AccessDenied, "copy source cannot be decrypted: {}", e.0))?,
                            );
                            idx += 1;
                        }
                        md5.update(&plain);
                        plain_done += plain.len() as u64;
                        match sealer.as_mut() {
                            Some(sl) => sl.push(&plain, &mut out).map_err(|e| s3_error!(InternalError, "{}", e.0))?,
                            None => out.extend_from_slice(&plain),
                        }
                        if out.len() >= self.chunk {
                            woff += out.len() as u64;
                            out = self.backend.write(&id, &wh, woff - out.len() as u64, out).await.map_err(berr)?;
                            out.clear();
                        }
                        pos += n as u64;
                    }
                }
                None => {
                    let mut pos = 0u64;
                    while pos < src.size {
                        let n = (self.chunk as u64).min(src.size - pos) as usize;
                        let b = self.backend.read(&id, &src, pos, n).await.map_err(berr)?;
                        if b.is_empty() {
                            return Err(s3_error!(InternalError, "copy source shrank while reading"));
                        }
                        md5.update(&b);
                        plain_done += b.len() as u64;
                        match sealer.as_mut() {
                            Some(s) => s.push(&b, &mut out).map_err(|e| s3_error!(InternalError, "{}", e.0))?,
                            None => out.extend_from_slice(&b),
                        }
                        if out.len() >= self.chunk {
                            let start = woff;
                            woff += out.len() as u64;
                            out = self.backend.write(&id, &wh, start, out).await.map_err(berr)?;
                            out.clear();
                        }
                        pos += b.len() as u64;
                    }
                }
            }
            if plain_done != plain_size {
                return Err(s3_error!(InternalError, "copy source size changed while reading"));
            }
            if let Some(s) = sealer.as_ref() {
                s.finish().map_err(|e| s3_error!(InternalError, "{}", e.0))?;
            }
            if !out.is_empty() {
                self.backend.write(&id, &wh, woff, out).await.map_err(berr)?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = r {
            self.backend.abort_write(&id, wh).await;
            return Err(e);
        }
        if let Err(e) = self.verify_copy_source(&id, &src_bucket, &src_key, &src).await {
            self.backend.abort_write(&id, wh).await;
            return Err(e);
        }
        let etag = hex::encode(md5.finalize());
        let enc_hdr = match (&sealer, &self.enc, &encrypt) {
            (Some(s), Some(p), Some(c)) => Some(p.ring.wrap_with(&c.kek, &s.key).map_err(|e| s3_error!(InternalError, "{}", e))?),
            _ => None,
        };
        self.backend
            .commit_object(&id, wh, &input.bucket, &input.key, &etag, &meta, enc_hdr)
            .await
            .map_err(berr)?;
        let _ = headers;
        Ok(S3Response::new(CopyObjectOutput {
            copy_object_result: Some(CopyObjectResult {
                e_tag: Some(ETag::Strong(etag)),
                ..Default::default()
            }),
            server_side_encryption: encrypt.is_some().then(sse_aes256),
            ..Default::default()
        }))
    }

    async fn get_object(&self, req: S3Request<GetObjectInput>) -> S3Result<S3Response<GetObjectOutput>> {
        let id = self.identity(&req)?;
        let input = req.input;
        let info = self.backend.stat_object(&id, &input.bucket, &input.key).await.map_err(berr)?;
        let opened = self.open_object(&info)?;
        let size = opened.as_ref().map(|o| o.0).unwrap_or(info.size);
        let (start, end, content_range) = match &input.range {
            None => (0, size, None),
            Some(r) => {
                let rr = r.check(size).map_err(|_| s3_error!(InvalidRange))?;
                let cr = format!("bytes {}-{}/{}", rr.start, rr.end - 1, size);
                (rr.start, rr.end, Some(cr))
            }
        };
        // Reader task: chunked PVFS_sys_io reads with one chunk of read-ahead;
        // the channel bound gives back-pressure from slow HTTP clients.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
        let (backend, chunk, info2, id2) = (self.backend.clone(), self.chunk, info.clone(), id.clone());
        let encrypted = opened.is_some();
        if let Some((psize, key)) = opened {
            // Only the chunks overlapping [start, end) are read and opened;
            // the chunk size comes from the object's own header.
            tokio::spawn(async move {
                let ctc = key.ct_chunk();
                let (mut pos, ct_end, mut idx) = enc::ct_range(start, end, psize, key.cs);
                let step = ((chunk / ctc).max(1) * ctc) as u64;
                let mut skip = (start - idx * key.cs as u64) as usize;
                let mut left = (end - start) as usize;
                while pos < ct_end && left > 0 {
                    let n = step.min(ct_end - pos) as usize;
                    let b = match backend.read(&id2, &info2, pos, n).await {
                        Ok(b) if b.len() == n => b,
                        Ok(_) => {
                            let _ = tx.send(Err(std::io::Error::other("encrypted object shrank while reading"))).await;
                            return;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(std::io::Error::other(format!("{e:?}")))).await;
                            return;
                        }
                    };
                    let mut plain = Vec::with_capacity(n);
                    for ct in b.chunks(ctc) {
                        match key.open_chunk(idx, ct) {
                            Ok(p) => plain.extend(p),
                            Err(e) => {
                                let _ = tx.send(Err(std::io::Error::other(e.0))).await;
                                return;
                            }
                        }
                        idx += 1;
                    }
                    let from = skip.min(plain.len());
                    let to = (from + left).min(plain.len());
                    skip = 0;
                    left -= to - from;
                    pos += n as u64;
                    if tx.send(Ok(Bytes::from(plain).slice(from..to))).await.is_err() {
                        return;
                    }
                }
            });
        } else {
        tokio::spawn(async move {
            let mut pos = start;
            while pos < end {
                let n = (chunk as u64).min(end - pos) as usize;
                match backend.read(&id2, &info2, pos, n).await {
                    Ok(b) if b.is_empty() => {
                        let _ = tx.send(Err(std::io::Error::other("object shrank while reading"))).await;
                        return;
                    }
                    Ok(b) => {
                        pos += b.len() as u64;
                        if tx.send(Ok(b)).await.is_err() {
                            return; // client went away
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(std::io::Error::other(format!("{e:?}")))).await;
                        return;
                    }
                }
            }
        });
        }
        let body = StreamingBlob::wrap(tokio_stream::wrappers::ReceiverStream::new(rx));
        Ok(S3Response::new(GetObjectOutput {
            body: Some(body),
            content_length: Some((end - start) as i64),
            content_range,
            server_side_encryption: encrypted.then(sse_aes256),
            accept_ranges: Some("bytes".into()),
            last_modified: Some(ts(info.mtime)),
            e_tag: Some(etag_of(&info)),
            content_type: info.meta.content_type.clone().map(|c| c.parse().unwrap_or_default()),
            metadata: (!info.meta.user.is_empty()).then(|| info.meta.user.clone().into_iter().collect()),
            ..Default::default()
        }))
    }

    async fn head_object(&self, req: S3Request<HeadObjectInput>) -> S3Result<S3Response<HeadObjectOutput>> {
        let id = self.identity(&req)?;
        let input = req.input;
        let info = self.backend.stat_object(&id, &input.bucket, &input.key).await.map_err(berr)?;
        let opened = self.open_object(&info)?;
        Ok(S3Response::new(HeadObjectOutput {
            content_length: Some(opened.as_ref().map(|o| o.0).unwrap_or(info.size) as i64),
            server_side_encryption: opened.is_some().then(sse_aes256),
            accept_ranges: Some("bytes".into()),
            last_modified: Some(ts(info.mtime)),
            e_tag: Some(etag_of(&info)),
            content_type: info.meta.content_type.clone().map(|c| c.parse().unwrap_or_default()),
            metadata: (!info.meta.user.is_empty()).then(|| info.meta.user.clone().into_iter().collect()),
            ..Default::default()
        }))
    }

    async fn delete_object(&self, req: S3Request<DeleteObjectInput>) -> S3Result<S3Response<DeleteObjectOutput>> {
        let id = self.identity(&req)?;
        self.backend.delete_object(&id, &req.input.bucket, &req.input.key).await.map_err(berr)?;
        Ok(S3Response::new(DeleteObjectOutput::default()))
    }

    async fn list_objects_v2(&self, req: S3Request<ListObjectsV2Input>) -> S3Result<S3Response<ListObjectsV2Output>> {
        let id = self.identity(&req)?;
        let input = req.input;
        let token = match input.continuation_token.as_deref() {
            Some(t) => Some(
                String::from_utf8(B64.decode(t).map_err(|_| s3_error!(InvalidArgument, "bad continuation token"))?)
                    .map_err(|_| s3_error!(InvalidArgument, "bad continuation token"))?,
            ),
            None => None,
        };
        let start_after = match (token, input.start_after.clone()) {
            (Some(t), Some(s)) => Some(if t >= s { t } else { s }),
            (t, s) => t.or(s),
        };
        let max_keys = input.max_keys.unwrap_or(1000).clamp(0, 1000) as usize;
        let q = ListQuery {
            prefix: input.prefix.clone().unwrap_or_default(),
            delimiter: input.delimiter.clone().filter(|d| !d.is_empty()),
            start_after,
            max_keys,
            enc_sizes: self.enc.is_some(),
        };
        let page = self.backend.list(&id, &input.bucket, &q).await.map_err(berr)?;
        let url = input.encoding_type.as_ref().is_some_and(|e| e.as_str() == "url");
        let enc = |s: &str| -> String {
            if url {
                utf8_percent_encode(s, URL_ENC).to_string()
            } else {
                s.to_owned()
            }
        };
        let mut contents = Vec::new();
        let mut prefixes = Vec::new();
        for it in &page.items {
            match it {
                ListItem::Object { key, size, mtime } => contents.push(Object {
                    key: Some(enc(key)),
                    size: Some(*size as i64),
                    last_modified: Some(ts(*mtime)),
                    storage_class: Some(ObjectStorageClass::from_static(ObjectStorageClass::STANDARD)),
                    ..Default::default()
                }),
                ListItem::Prefix(p) => prefixes.push(CommonPrefix { prefix: Some(enc(p)) }),
            }
        }
        let next = page.truncated.then(|| B64.encode(page.items.last().map(|i| i.key()).unwrap_or("")));
        Ok(S3Response::new(ListObjectsV2Output {
            name: Some(input.bucket),
            prefix: input.prefix.as_deref().map(enc),
            delimiter: input.delimiter.as_deref().map(enc),
            start_after: input.start_after.as_deref().map(enc),
            encoding_type: input.encoding_type,
            max_keys: Some(max_keys as i32),
            key_count: Some(page.items.len() as i32),
            is_truncated: Some(page.truncated),
            continuation_token: input.continuation_token,
            next_continuation_token: next,
            contents: (!contents.is_empty()).then_some(contents),
            common_prefixes: (!prefixes.is_empty()).then_some(prefixes),
            ..Default::default()
        }))
    }

    async fn create_multipart_upload(&self, req: S3Request<CreateMultipartUploadInput>) -> S3Result<S3Response<CreateMultipartUploadOutput>> {
        let id = self.identity(&req)?;
        let input = req.input;
        if let Some(ct) = &input.checksum_type {
            if ct.as_str() != ChecksumType::FULL_OBJECT {
                return Err(s3_error!(NotImplemented, "composite multipart checksums are not supported"));
            }
        }
        let meta = Self::meta_from(input.content_type.map(|c| c.to_string()), input.metadata);
        let encrypt = self.want_encryption(&id, &input.bucket, &input.key, input.server_side_encryption.as_ref()).await?;
        let sse = encrypt.is_some().then(sse_aes256);
        let up = self.backend.create_upload(&id, &input.bucket, &input.key, &meta, encrypt).await.map_err(berr)?;
        Ok(S3Response::new(CreateMultipartUploadOutput {
            server_side_encryption: sse,
            bucket: Some(input.bucket),
            key: Some(input.key),
            upload_id: Some(up),
            ..Default::default()
        }))
    }

    async fn upload_part(&self, req: S3Request<UploadPartInput>) -> S3Result<S3Response<UploadPartOutput>> {
        let id = self.identity(&req)?;
        let trailers = req.trailing_headers.clone();
        let headers = req.headers.clone();
        let input = req.input;
        let body = input.body.ok_or_else(|| s3_error!(IncompleteBody))?;
        let expected = Checksum {
            checksum_crc32: input.checksum_crc32.clone(),
            checksum_crc32c: input.checksum_crc32c.clone(),
            checksum_sha1: input.checksum_sha1.clone(),
            checksum_sha256: input.checksum_sha256.clone(),
            checksum_crc64nvme: input.checksum_crc64nvme.clone(),
            ..Default::default()
        };
        let mut integ = Integrity::new(expected, input.checksum_algorithm.as_ref(), &headers)?;
        let wh = self
            .backend
            .begin_part(&id, &input.bucket, &input.key, &input.upload_id, input.part_number)
            .await
            .map_err(berr)?;
        // Parts of an encrypted upload are sealed at rest under their own DEK.
        let part_kek = wh.encrypted_upload().cloned();
        let declared = declared_len(&body, &headers, input.content_length);
        let mut sealer = if let Some(c) = &part_kek {
            let ready = self.ring().map(|_| ()).and_then(|_| declared.ok_or_else(|| s3_error!(MissingContentLength, "encrypted uploads need a Content-Length")));
            if let Err(e) = ready {
                self.backend.abort_write(&id, wh).await;
                return Err(e);
            }
            Some(Sealer::new(enc::ObjectKey::generate(enc::oid(self.backend.fs_id(), wh.handle()), declared.unwrap_or(0), c.cs)))
        } else {
            None
        };
        let r = async {
            match sealer.as_mut() {
                Some(s) => self.stream_into_sealed(&id, &wh, body, &mut integ, s).await?,
                None => self.stream_into(&id, &wh, body, &mut integ).await?,
            };
            integ.finish(trailers, input.content_md5.as_deref())
        }
        .await;
        let (md5, ck) = match r {
            Ok(v) => v,
            Err(e) => {
                self.backend.abort_write(&id, wh).await;
                return Err(e);
            }
        };
        let enc_hdr = match (&sealer, &self.enc, &part_kek) {
            (Some(s), Some(p), Some(c)) => Some(p.ring.wrap_with(&c.kek, &s.key).map_err(|e| s3_error!(InternalError, "{}", e))?),
            _ => None,
        };
        self.backend.commit_part(&id, wh, &md5, enc_hdr).await.map_err(berr)?;
        Ok(S3Response::new(UploadPartOutput {
            e_tag: Some(ETag::Strong(md5)),
            checksum_crc32: ck.checksum_crc32,
            checksum_crc32c: ck.checksum_crc32c,
            checksum_sha1: ck.checksum_sha1,
            checksum_sha256: ck.checksum_sha256,
            checksum_crc64nvme: ck.checksum_crc64nvme,
            ..Default::default()
        }))
    }

    /// UploadPartCopy: copies a whole source object, or the byte range
    /// named by x-amz-copy-source-range, into one part of a multipart
    /// upload.  The source plaintext is read (and decrypted) exactly as
    /// CopyObject and GET read it, and the part is written exactly as
    /// UploadPart writes it: staged in the upload directory and sealed
    /// under its own DEK when the upload is encrypted.  The part ETag is
    /// the MD5 of the copied plaintext, as for a normal part.
    async fn upload_part_copy(&self, req: S3Request<UploadPartCopyInput>) -> S3Result<S3Response<UploadPartCopyOutput>> {
        let id = self.identity(&req)?;
        let input = req.input;
        let (src_bucket, src_key) = match &input.copy_source {
            CopySource::Bucket { bucket, key, .. } => (bucket.to_string(), key.to_string()),
            _ => return Err(s3_error!(InvalidArgument, "unsupported copy source")),
        };
        if src_key.is_empty() {
            return Err(s3_error!(InvalidArgument, "copy source key is empty"));
        }
        let range = input.copy_source_range.as_deref().map(Self::parse_copy_range).transpose()?;
        let src = self.backend.stat_object(&id, &src_bucket, &src_key).await.map_err(berr)?;
        let opened = self.open_object(&src)?;
        let plain_size = opened.as_ref().map(|o| o.0).unwrap_or(src.size);
        if Self::copy_source_inconsistent(&src, plain_size) {
            return Err(s3_error!(InternalError, "copy source changed while it was being copied"));
        }
        let (start, end) = match range {
            None => (0, plain_size),
            Some((first, last)) => {
                if first >= plain_size || last >= plain_size {
                    // If the source was replaced since it was stated, the
                    // range is not really invalid: report the change.
                    if let Err(e) = self.verify_copy_source(&id, &src_bucket, &src_key, &src).await {
                        return Err(e);
                    }
                    return Err(s3_error!(InvalidRange, "x-amz-copy-source-range is outside the source object"));
                }
                (first, last + 1)
            }
        };
        let want = end - start;

        let wh = self
            .backend
            .begin_part(&id, &input.bucket, &input.key, &input.upload_id, input.part_number)
            .await
            .map_err(berr)?;
        let part_kek = wh.encrypted_upload().cloned();
        let mut sealer = match &part_kek {
            Some(c) => {
                if self.ring().is_err() {
                    self.backend.abort_write(&id, wh).await;
                    return Err(s3_error!(AccessDenied, "encrypted upload and this gateway has no key-encryption key"));
                }
                Some(Sealer::new(enc::ObjectKey::generate(enc::oid(self.backend.fs_id(), wh.handle()), want, c.cs)))
            }
            None => None,
        };
        let mut md5 = Md5::new();
        let r: S3Result<()> = async {
            let mut out: Vec<u8> = Vec::new();
            let mut woff = 0u64;
            let mut done = 0u64;
            match &opened {
                Some((psize, key)) => {
                    if want > 0 {
                        let ctc = key.ct_chunk() as u64;
                        let (ct_start, ct_end, mut idx) = enc::ct_range(start, end, *psize, key.cs);
                        let mut skip = (start - idx * key.cs as u64) as usize;
                        let step = (self.chunk as u64 / ctc).max(1) * ctc;
                        let mut pos = ct_start;
                        while pos < ct_end && done < want {
                            let n = step.min(ct_end - pos) as usize;
                            let b = self.backend.read(&id, &src, pos, n).await.map_err(berr)?;
                            if b.len() != n {
                                return Err(s3_error!(InternalError, "copy source shrank while reading"));
                            }
                            let mut plain = Vec::with_capacity(n);
                            for ct in b.chunks(ctc as usize) {
                                plain.extend(
                                    key.open_chunk(idx, ct)
                                        .map_err(|e| s3_error!(AccessDenied, "copy source cannot be decrypted: {}", e.0))?,
                                );
                                idx += 1;
                            }
                            let from = skip.min(plain.len());
                            let to = (from as u64 + (want - done)).min(plain.len() as u64) as usize;
                            skip = 0;
                            let piece = &plain[from..to];
                            md5.update(piece);
                            done += piece.len() as u64;
                            match sealer.as_mut() {
                                Some(sl) => sl.push(piece, &mut out).map_err(|e| s3_error!(InternalError, "{}", e.0))?,
                                None => out.extend_from_slice(piece),
                            }
                            if out.len() >= self.chunk {
                                let at = woff;
                                woff += out.len() as u64;
                                out = self.backend.write(&id, &wh, at, out).await.map_err(berr)?;
                                out.clear();
                            }
                            pos += n as u64;
                        }
                    }
                }
                None => {
                    let mut pos = start;
                    while pos < end {
                        let n = (self.chunk as u64).min(end - pos) as usize;
                        let b = self.backend.read(&id, &src, pos, n).await.map_err(berr)?;
                        if b.is_empty() {
                            return Err(s3_error!(InternalError, "copy source shrank while reading"));
                        }
                        md5.update(&b);
                        done += b.len() as u64;
                        match sealer.as_mut() {
                            Some(s) => s.push(&b, &mut out).map_err(|e| s3_error!(InternalError, "{}", e.0))?,
                            None => out.extend_from_slice(&b),
                        }
                        if out.len() >= self.chunk {
                            let at = woff;
                            woff += out.len() as u64;
                            out = self.backend.write(&id, &wh, at, out).await.map_err(berr)?;
                            out.clear();
                        }
                        pos += b.len() as u64;
                    }
                }
            }
            if done != want {
                return Err(s3_error!(InternalError, "copy source size changed while reading"));
            }
            if let Some(s) = sealer.as_ref() {
                s.finish().map_err(|e| s3_error!(InternalError, "{}", e.0))?;
            }
            if !out.is_empty() {
                self.backend.write(&id, &wh, woff, out).await.map_err(berr)?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = r {
            self.backend.abort_write(&id, wh).await;
            return Err(e);
        }
        if let Err(e) = self.verify_copy_source(&id, &src_bucket, &src_key, &src).await {
            self.backend.abort_write(&id, wh).await;
            return Err(e);
        }
        let etag = hex::encode(md5.finalize());
        let enc_hdr = match (&sealer, &self.enc, &part_kek) {
            (Some(s), Some(p), Some(c)) => Some(p.ring.wrap_with(&c.kek, &s.key).map_err(|e| s3_error!(InternalError, "{}", e))?),
            _ => None,
        };
        self.backend.commit_part(&id, wh, &etag, enc_hdr).await.map_err(berr)?;
        Ok(S3Response::new(UploadPartCopyOutput {
            copy_part_result: Some(CopyPartResult {
                e_tag: Some(ETag::Strong(etag)),
                ..Default::default()
            }),
            server_side_encryption: part_kek.is_some().then(sse_aes256),
            ..Default::default()
        }))
    }

    async fn complete_multipart_upload(&self, req: S3Request<CompleteMultipartUploadInput>) -> S3Result<S3Response<CompleteMultipartUploadOutput>> {
        let id = self.identity(&req)?;
        let input = req.input;
        let parts: Vec<(i32, String)> = input
            .multipart_upload
            .and_then(|m| m.parts)
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let n = p.part_number.ok_or_else(|| s3_error!(InvalidPart, "missing PartNumber"))?;
                let e = match p.e_tag {
                    Some(ETag::Strong(s)) | Some(ETag::Weak(s)) => s,
                    None => return Err(s3_error!(InvalidPart, "missing ETag")),
                };
                Ok((n, e))
            })
            .collect::<S3Result<_>>()?;
        let etag = self
            .backend
            .complete_upload(&id, &input.bucket, &input.key, &input.upload_id, &parts, self.enc.as_ref().map(|p| p.ring.clone()))
            .await
            .map_err(berr)?;
        Ok(S3Response::new(CompleteMultipartUploadOutput {
            bucket: Some(input.bucket.clone()),
            key: Some(input.key.clone()),
            location: Some(format!("/{}/{}", input.bucket, input.key)),
            e_tag: Some(ETag::Strong(etag)),
            ..Default::default()
        }))
    }

    async fn abort_multipart_upload(&self, req: S3Request<AbortMultipartUploadInput>) -> S3Result<S3Response<AbortMultipartUploadOutput>> {
        let id = self.identity(&req)?;
        let input = req.input;
        self.backend
            .abort_upload(&id, &input.bucket, &input.key, &input.upload_id)
            .await
            .map_err(berr)?;
        Ok(S3Response::new(AbortMultipartUploadOutput::default()))
    }
}

#[cfg(test)]
mod cs_tests {
    use super::effective_cs;
    use crate::enc::DEFAULT_MAX_ON_DISK_CHUNK as M;

    #[test]
    fn chunk_size_resolution() {
        assert_eq!(effective_cs(None, None, M), 65520, "OrangeFS default stripe");
        assert_eq!(effective_cs(None, Some(262_144), M), 262_128);
        assert_eq!(effective_cs(Some(262_128), Some(65536), M), 262_128, "explicit cs wins");
        assert_eq!(effective_cs(Some(65536), None, M), 65536, "legacy cs still allowed");
        assert_eq!(effective_cs(None, Some(16 << 20), M), 1_048_560, "big stripe capped at 1 MiB on disk");
        assert_eq!(effective_cs(None, Some(16 << 20), 4 << 20), (4 << 20) - 16, "raised cap");
        assert_eq!(effective_cs(None, Some(1 << 20), 65536), 65520, "lowered cap");
    }
}

#[cfg(test)]
mod copy_range_tests {
    use super::Gateway;

    fn code(s: &str) -> Result<(u64, u64), String> {
        Gateway::parse_copy_range(s).map_err(|e| e.code().as_str().to_owned())
    }

    #[test]
    fn copy_source_range_parsing() {
        assert_eq!(code("bytes=0-0"), Ok((0, 0)));
        assert_eq!(code("bytes=5-10"), Ok((5, 10)));
        assert_eq!(code(" bytes=1-2 "), Ok((1, 2)));
        for bad in ["", "bytes=", "bytes=1-", "bytes=-5", "bytes=a-b", "0-5", "bytes=1-2,3-4", "bytes=1--2", "bytes=+1-2", "items=1-2", "bytes=1-2-"] {
            assert_eq!(code(bad), Err("InvalidArgument".into()), "{bad:?}");
        }
        assert_eq!(code("bytes=10-5"), Err("InvalidArgument".into()), "inverted");
        assert_eq!(code("bytes=99999999999999999999999-1"), Err("InvalidArgument".into()), "overflow");
    }
}
