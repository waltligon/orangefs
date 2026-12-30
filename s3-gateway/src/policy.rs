//! Attenuated session policies for delegated (agentic) access.
//!
//! A token may carry RFC 8693 `act` (the agent acting for `sub`) and scopes
//! in `ofs_scope` (JSON array) or `scope` (space-separated) of the form
//!   <verb>:<bucket>[/<key-or-prefix>[*]]
//! with verb one of read | write | delete | list.  A trailing '*' is a prefix
//! match; without it the key must match exactly; "<verb>:<bucket>" (or
//! "<verb>:<bucket>/*") covers the whole bucket.  Scopes only ever narrow
//! what the mapped OrangeFS identity may already do: the servers still
//! enforce POSIX permissions for the human's uid/gid.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Verb {
    Read,
    Write,
    Delete,
    List,
}

impl Verb {
    fn parse(s: &str) -> Option<Verb> {
        Some(match s {
            "read" => Verb::Read,
            "write" => Verb::Write,
            "delete" => Verb::Delete,
            "list" => Verb::List,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub verb: Verb,
    pub bucket: String,
    /// key (exact) or prefix (when `prefix` is true); "" + prefix = whole bucket
    pub key: String,
    pub prefix: bool,
}

impl Scope {
    pub fn parse(s: &str) -> Result<Option<Scope>, String> {
        let Some((v, res)) = s.split_once(':') else { return Ok(None) };
        let Some(verb) = Verb::parse(v) else { return Ok(None) }; // not an OrangeFS scope (e.g. "openid")
        let (bucket, rest) = match res.split_once('/') {
            Some((b, r)) => (b, r),
            None => (res, "*"),
        };
        if bucket.is_empty() || bucket == "*" || bucket.contains('*') {
            return Err(format!("scope {s:?}: a bucket name is required (no wildcards)"));
        }
        let (key, prefix) = match rest.strip_suffix('*') {
            Some(p) => (p, true),
            None => (rest, false),
        };
        if key.contains('*') {
            return Err(format!("scope {s:?}: '*' is only allowed at the end"));
        }
        if !prefix && key.is_empty() {
            return Err(format!("scope {s:?}: empty key"));
        }
        if key.split('/').any(|seg| seg == ".." || seg == ".") {
            return Err(format!("scope {s:?}: dot segments are not allowed"));
        }
        Ok(Some(Scope { verb, bucket: bucket.to_owned(), key: key.to_owned(), prefix }))
    }

    fn covers_key(&self, bucket: &str, key: &str) -> bool {
        self.bucket == bucket && if self.prefix { key.starts_with(&self.key) } else { key == self.key }
    }

    /// A listing with `list_prefix` is allowed when every key it can return
    /// falls inside this scope.
    fn covers_list(&self, bucket: &str, list_prefix: &str) -> bool {
        self.bucket == bucket && if self.prefix { list_prefix.starts_with(&self.key) } else { false }
    }
}

/// Claims bound into a session token (sealed by the gateway HMAC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionPolicy {
    /// human subject
    pub sub: String,
    /// actor chain, outermost (current) actor first
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub act: Vec<String>,
    /// None = unrestricted (the full rights of the mapped identity)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<Scope>>,
}

pub const MAX_SCOPES: usize = 64;
pub const MAX_ACT_DEPTH: usize = 4;

/// Pulls the RFC 8693 act chain out of a claims object.
pub fn act_chain(claims: &serde_json::Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = claims.get("act");
    while let Some(a) = cur {
        if a.is_null() {
            break;
        }
        let sub = a.get("sub").and_then(|s| s.as_str()).filter(|s| !s.trim().is_empty());
        let Some(sub) = sub else { return Err("act claim without a sub".into()) };
        out.push(sub.to_owned());
        if out.len() > MAX_ACT_DEPTH {
            return Err(format!("act chain deeper than {MAX_ACT_DEPTH}"));
        }
        cur = a.get("act");
    }
    Ok(out)
}

/// Scopes from `ofs_scope` (array or string) and `scope` (space-separated).
/// Returns None when the token carries no OrangeFS scopes at all.
pub fn scopes(claims: &serde_json::Value) -> Result<Option<Vec<Scope>>, String> {
    let mut raw: Vec<String> = Vec::new();
    let mut present = false;
    match claims.get("ofs_scope") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(a)) => {
            present = true;
            for v in a {
                raw.push(v.as_str().ok_or("ofs_scope entries must be strings")?.to_owned());
            }
        }
        Some(serde_json::Value::String(s)) => {
            present = true;
            raw.extend(s.split_whitespace().map(str::to_owned));
        }
        Some(_) => return Err("ofs_scope must be an array or a string".into()),
    }
    if let Some(s) = claims.get("scope") {
        let s = s.as_str().ok_or("scope must be a space-separated string")?;
        raw.extend(s.split_whitespace().map(str::to_owned));
    }
    let mut out = Vec::new();
    for r in &raw {
        if let Some(sc) = Scope::parse(r)? {
            out.push(sc);
        }
    }
    if out.len() > MAX_SCOPES {
        return Err(format!("more than {MAX_SCOPES} scopes"));
    }
    out.sort_by(|a, b| (a.verb, &a.bucket, &a.key, a.prefix).cmp(&(b.verb, &b.bucket, &b.key, b.prefix)));
    out.dedup();
    Ok(if out.is_empty() && !present { None } else { Some(out) })
}

/// What an S3 request needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// account-level (ListBuckets, CreateBucket, DeleteBucket): never delegated
    Account,
    /// bucket existence probe (HeadBucket): any scope on the bucket
    BucketProbe { bucket: String },
    Object { verb: Verb, bucket: String, key: String },
    List { bucket: String, prefix: String },
    /// an operation the policy layer does not know: denied when restricted
    Unknown,
}

/// Maps an s3s operation name + path to what the policy must allow.
pub fn need_for(op: &str, bucket: Option<&str>, key: Option<&str>, list_prefix: Option<&str>) -> Need {
    let obj = |verb| match (bucket, key) {
        (Some(b), Some(k)) => Need::Object { verb, bucket: b.to_owned(), key: k.to_owned() },
        _ => Need::Unknown,
    };
    match op {
        "ListBuckets" | "CreateBucket" | "DeleteBucket" => Need::Account,
        "HeadBucket" => bucket.map(|b| Need::BucketProbe { bucket: b.to_owned() }).unwrap_or(Need::Unknown),
        "GetObject" | "HeadObject" => obj(Verb::Read),
        "PutObject" | "CreateMultipartUpload" | "UploadPart" | "CompleteMultipartUpload" | "AbortMultipartUpload" => obj(Verb::Write),
        "DeleteObject" => obj(Verb::Delete),
        "ListObjectsV2" | "ListObjects" => match bucket {
            Some(b) => Need::List { bucket: b.to_owned(), prefix: list_prefix.unwrap_or("").to_owned() },
            None => Need::Unknown,
        },
        _ => Need::Unknown,
    }
}

impl SessionPolicy {
    pub fn is_restricted(&self) -> bool {
        self.scopes.is_some()
    }

    pub fn allows(&self, need: &Need) -> bool {
        let Some(scopes) = &self.scopes else { return true };
        match need {
            Need::Account | Need::Unknown => false,
            Need::BucketProbe { bucket } => scopes.iter().any(|s| &s.bucket == bucket),
            Need::Object { verb, bucket, key } => scopes.iter().any(|s| s.verb == *verb && s.covers_key(bucket, key)),
            Need::List { bucket, prefix } => scopes.iter().any(|s| s.verb == Verb::List && s.covers_list(bucket, prefix)),
        }
    }

    pub fn actor(&self) -> &str {
        self.act.first().map(String::as_str).unwrap_or("-")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pol(sc: &[&str]) -> SessionPolicy {
        let v = json!({ "ofs_scope": sc });
        SessionPolicy { sub: "h".into(), act: vec!["agent:x".into()], scopes: scopes(&v).unwrap() }
    }

    #[test]
    fn agent_sandbox() {
        let p = pol(&["read:b/inputs/*", "write:b/outputs/run-42/*", "list:b/outputs/*"]);
        let o = |v, k: &str| Need::Object { verb: v, bucket: "b".into(), key: k.into() };
        assert!(p.allows(&o(Verb::Read, "inputs/x.bin")));
        assert!(p.allows(&o(Verb::Write, "outputs/run-42/y")));
        assert!(!p.allows(&o(Verb::Write, "inputs/x.bin")));
        assert!(!p.allows(&o(Verb::Read, "other/z")));
        assert!(!p.allows(&o(Verb::Delete, "outputs/run-42/y")));
        assert!(!p.allows(&o(Verb::Write, "outputs/run-421/y")), "sibling prefix is outside");
        assert!(!p.allows(&o(Verb::Read, "inputs")), "prefix without its slash is outside");
        assert!(!p.allows(&Need::Object { verb: Verb::Read, bucket: "c".into(), key: "inputs/x".into() }));
        assert!(p.allows(&Need::List { bucket: "b".into(), prefix: "outputs/run-42/".into() }));
        assert!(!p.allows(&Need::List { bucket: "b".into(), prefix: "".into() }));
        assert!(!p.allows(&Need::List { bucket: "b".into(), prefix: "inputs/".into() }));
        assert!(!p.allows(&Need::Account));
        assert!(!p.allows(&Need::Unknown));
        assert!(p.allows(&Need::BucketProbe { bucket: "b".into() }));
        assert_eq!(need_for("PutObject", Some("b"), Some("k"), None), o(Verb::Write, "k"));
        assert_eq!(need_for("UploadPart", Some("b"), Some("k"), None), o(Verb::Write, "k"));
        assert_eq!(need_for("CopyObject", Some("b"), Some("k"), None), Need::Unknown);
    }

    #[test]
    fn parsing() {
        assert_eq!(Scope::parse("openid").unwrap(), None);
        assert_eq!(Scope::parse("profile:read").unwrap(), None);
        let s = Scope::parse("read:bucket").unwrap().unwrap();
        assert!(s.prefix && s.key.is_empty());
        let s = Scope::parse("delete:bucket/exact/key").unwrap().unwrap();
        assert!(!s.prefix && s.key == "exact/key");
        assert!(Scope::parse("read:*/x").is_err());
        assert!(Scope::parse("read:b/a*b").is_err());
        assert!(Scope::parse("read:b/../x*").is_err());
        let v = json!({"scope": "openid read:b/in/* list:b/in/*"});
        assert_eq!(scopes(&v).unwrap().unwrap().len(), 2);
        assert_eq!(scopes(&json!({"scope": "openid email"})).unwrap(), None);
        assert_eq!(scopes(&json!({"ofs_scope": []})).unwrap(), Some(vec![]), "explicit empty scope = no access");
        assert!(scopes(&json!({"ofs_scope": 5})).is_err());
        let chain = act_chain(&json!({"act": {"sub": "agent:a", "act": {"sub": "agent:b"}}})).unwrap();
        assert_eq!(chain, vec!["agent:a", "agent:b"]);
        assert!(act_chain(&json!({"act": {"client_id": "x"}})).is_err());
        assert!(act_chain(&json!({})).unwrap().is_empty());
    }
}
