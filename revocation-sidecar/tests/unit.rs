use ofs_revocation_sidecar::fsconf::{self, UpdateOutcome};
use ofs_revocation_sidecar::jws::{self, SetOutcome, TokenKind, TrustedKey, CAEP_SESSION_REVOKED};
use ofs_revocation_sidecar::mapping::SubjectMap;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ofs-rev-unit-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn gen(dir: &Path, name: &str, kind: &str) -> (PathBuf, PathBuf) {
    let priv_p = dir.join(format!("{name}.pem"));
    let pub_p = dir.join(format!("{name}.pub.pem"));
    let st = match kind {
        "ed25519" => Command::new("openssl").args(["genpkey", "-algorithm", "ED25519", "-out"]).arg(&priv_p).status(),
        "p256" => Command::new("openssl")
            .args(["genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out"])
            .arg(&priv_p)
            .status(),
        "rsa" => Command::new("openssl").args(["genrsa", "-out"]).arg(&priv_p).arg("2048").status(),
        _ => panic!(),
    }
    .unwrap();
    assert!(st.success());
    let out = Command::new("openssl").args(["pkey", "-in"]).arg(&priv_p).args(["-pubout", "-out"]).arg(&pub_p).output().unwrap();
    assert!(out.status.success());
    (priv_p, pub_p)
}

fn sign(priv_p: &PathBuf, alg: Algorithm, typ: Option<&str>, claims: &Value) -> String {
    let pem = std::fs::read(priv_p).unwrap();
    let key = match alg {
        Algorithm::EdDSA => EncodingKey::from_ed_pem(&pem).unwrap(),
        Algorithm::ES256 => EncodingKey::from_ec_pem(&pem).unwrap(),
        Algorithm::RS256 => EncodingKey::from_rsa_pem(&pem).unwrap(),
        _ => panic!(),
    };
    let mut h = Header::new(alg);
    h.typ = typ.map(|t| t.to_string());
    encode(&h, claims, &key).unwrap()
}

fn now() -> u64 {
    jws_now()
}
fn jws_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

fn feed_claims(subs: &[&str], iat: u64, exp: u64) -> Value {
    let entries: Vec<Value> = subs
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"seq": i + 1, "subject": s, "revoked_at": "2026-12-27T00:00:00.000Z"}))
        .collect();
    json!({"iss": "https://edge.example/t/org-a", "iat": iat, "exp": exp, "jti": "j1", "cursor": subs.len(), "entries": entries})
}

#[test]
fn feed_verification_all_algorithms() {
    let d = tmpdir("algs");
    for (kind, alg) in [("ed25519", Algorithm::EdDSA), ("p256", Algorithm::ES256), ("rsa", Algorithm::RS256)] {
        let (priv_p, pub_p) = gen(&d, kind, kind);
        let key = TrustedKey::load(&pub_p).unwrap();
        let t = now();
        let tok = sign(&priv_p, alg, Some("trustedge-revoked-subjects+jwt"), &feed_claims(&["alice"], t, t + 300));
        let v = jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Feed, Some("https://edge.example/t/org-a"), t, 60)
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(jws::feed_subjects(&v.claims).unwrap(), vec!["alice".to_string()]);

        // tampered payload
        let mut parts: Vec<String> = tok.split('.').map(|s| s.to_string()).collect();
        let forged = feed_claims(&["bob"], t, t + 300);
        use base64::Engine;
        parts[1] = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        let tampered = parts.join(".");
        assert!(jws::verify_compact(&tampered, std::slice::from_ref(&key), TokenKind::Feed, None, t, 60).is_err(), "{kind} tampered accepted");

        // wrong key
        let (other_priv, _) = gen(&d, &format!("{kind}-other"), kind);
        let tok2 = sign(&other_priv, alg, None, &feed_claims(&["alice"], t, t + 300));
        assert!(jws::verify_compact(&tok2, std::slice::from_ref(&key), TokenKind::Feed, None, t, 60).is_err(), "{kind} wrong key accepted");

        // expired
        let tok3 = sign(&priv_p, alg, None, &feed_claims(&["alice"], t - 1000, t - 600));
        assert!(jws::verify_compact(&tok3, std::slice::from_ref(&key), TokenKind::Feed, None, t, 60).is_err(), "{kind} expired accepted");

        // wrong issuer
        assert!(jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Feed, Some("https://other.example"), t, 60).is_err());

        // unsigned alg=none
        let h = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&feed_claims(&["alice"], t, t + 300)).unwrap());
        assert!(jws::verify_compact(&format!("{h}.{p}."), std::slice::from_ref(&key), TokenKind::Feed, None, t, 60).is_err());
        assert!(jws::verify_compact(&format!("{h}.{p}"), std::slice::from_ref(&key), TokenKind::Feed, None, t, 60).is_err());

        // plain JSON is not a JWS
        assert!(jws::verify_compact(&feed_claims(&["alice"], t, t + 300).to_string(), &[key], TokenKind::Feed, None, t, 60).is_err());
    }
}

#[test]
fn feed_requires_exp_and_rejects_future_iat() {
    let d = tmpdir("exp");
    let (priv_p, pub_p) = gen(&d, "k", "ed25519");
    let key = TrustedKey::load(&pub_p).unwrap();
    let t = now();
    let mut c = feed_claims(&["alice"], t, t + 300);
    c.as_object_mut().unwrap().remove("exp");
    let tok = sign(&priv_p, Algorithm::EdDSA, None, &c);
    assert!(jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Feed, None, t, 60).is_err());
    let tok = sign(&priv_p, Algorithm::EdDSA, None, &feed_claims(&["alice"], t + 3600, t + 7200));
    assert!(jws::verify_compact(&tok, &[key], TokenKind::Feed, None, t, 60).is_err());
}

#[test]
fn algorithm_confusion_rejected() {
    let d = tmpdir("conf");
    let (_, pub_p) = gen(&d, "k", "ed25519");
    let key = TrustedKey::load(&pub_p).unwrap();
    let t = now();
    let pubpem = std::fs::read(&pub_p).unwrap();
    let mut h = Header::new(Algorithm::HS256);
    h.typ = None;
    let tok = encode(&h, &feed_claims(&["alice"], t, t + 300), &EncodingKey::from_secret(&pubpem)).unwrap();
    assert!(jws::verify_compact(&tok, &[key], TokenKind::Feed, None, t, 60).is_err());
}

#[test]
fn jwk_keys_load_and_verify() {
    let d = tmpdir("jwk");
    let (priv_p, _) = gen(&d, "k", "ed25519");
    // Build an OKP public JWK from the raw public key (last 32 bytes of SPKI DER).
    let (_, pub_p) = gen(&d, "k", "ed25519");
    let der = Command::new("openssl").args(["pkey", "-pubin", "-in"]).arg(&pub_p).args(["-outform", "DER"]).output().unwrap().stdout;
    let raw = &der[der.len() - 32..];
    use base64::Engine;
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let jwk_path = d.join("k.jwk");
    std::fs::write(&jwk_path, json!({"kty": "OKP", "crv": "Ed25519", "x": x, "kid": "edge-1"}).to_string()).unwrap();
    let key = TrustedKey::load(&jwk_path).unwrap();
    assert_eq!(key.kid.as_deref(), Some("edge-1"));
    let t = now();
    let tok = sign(&priv_p, Algorithm::EdDSA, None, &feed_claims(&["alice"], t, t + 300));
    assert!(jws::verify_compact(&tok, &[key], TokenKind::Feed, None, t, 60).is_ok());
    // private JWK refused
    let bad = d.join("priv.jwk");
    std::fs::write(&bad, json!({"kty": "OKP", "crv": "Ed25519", "x": x, "d": x}).to_string()).unwrap();
    assert!(TrustedKey::load(&bad).is_err());
    // private PEM refused
    assert!(TrustedKey::load(&priv_p).is_err());
}

fn set_claims(sub: &str, iat: u64, exp: Option<u64>) -> Value {
    let mut c = json!({
        "iss": "https://edge.example/t/org-a",
        "iat": iat,
        "jti": "set-1",
        "aud": "orangefs",
        "events": {
            CAEP_SESSION_REVOKED: {
                "subject": {"format": "iss_sub", "iss": "https://edge.example/t/org-a", "sub": sub},
                "event_timestamp": iat
            }
        }
    });
    if let Some(e) = exp {
        c["exp"] = json!(e);
    }
    c
}

#[test]
fn set_verification_and_subject_extraction() {
    let d = tmpdir("set");
    let (priv_p, pub_p) = gen(&d, "k", "p256");
    let (wrong_priv, _) = gen(&d, "w", "p256");
    let key = TrustedKey::load(&pub_p).unwrap();
    let t = now();
    for exp in [None, Some(t + 120)] {
        let tok = sign(&priv_p, Algorithm::ES256, Some("secevent+jwt"), &set_claims("bob", t, exp));
        let v = jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Set, Some("https://edge.example/t/org-a"), t, 60).unwrap();
        assert_eq!(jws::set_outcome(&v.claims).unwrap(), SetOutcome::Revoke(vec!["bob".into()]));
    }
    // expired SET
    let tok = sign(&priv_p, Algorithm::ES256, None, &set_claims("bob", t - 900, Some(t - 600)));
    assert!(jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Set, None, t, 60).is_err());
    // wrong key
    let tok = sign(&wrong_priv, Algorithm::ES256, None, &set_claims("bob", t, None));
    assert!(jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Set, None, t, 60).is_err());
    // tampered
    let tok = sign(&priv_p, Algorithm::ES256, None, &set_claims("bob", t, None));
    let mut parts: Vec<String> = tok.split('.').map(|s| s.to_string()).collect();
    let sig = &mut parts[2];
    let mut ch: Vec<char> = sig.chars().collect();
    ch[0] = if ch[0] == 'A' { 'B' } else { 'A' };
    *sig = ch.into_iter().collect();
    assert!(jws::verify_compact(&parts.join("."), std::slice::from_ref(&key), TokenKind::Set, None, t, 60).is_err());
    // unknown issuer
    assert!(jws::verify_compact(&tok, std::slice::from_ref(&key), TokenKind::Set, Some("https://evil.example"), t, 60).is_err());
    // non-revocation event ignored
    let c = json!({"iss": "x", "iat": t, "events": {"https://schemas.openid.net/secevent/caep/event-type/session-established": {"subject": {"sub": "bob"}}}});
    assert!(matches!(jws::set_outcome(&c).unwrap(), SetOutcome::Ignore(_)));
    // opaque subject format
    let c = json!({"iss": "x", "iat": t, "events": {CAEP_SESSION_REVOKED: {"subject": {"format": "opaque", "id": "carol"}}}});
    assert_eq!(jws::set_outcome(&c).unwrap(), SetOutcome::Revoke(vec!["carol".into()]));
}

#[test]
fn subject_mapping_json_and_toml() {
    let a = "0123456789ABCDEF0123456789abcdef";
    let b = "ffffffffffffffffffffffffffffffff";
    let m = SubjectMap::parse(&json!({"alice": [a], "bob": b}).to_string(), true).unwrap();
    assert!(m.kids_for("alice").unwrap().contains(&a.to_lowercase()));
    assert!(m.kids_for("bob").unwrap().contains(b));
    assert!(m.kids_for("carol").is_none());
    let m = SubjectMap::parse(&json!({"subjects": {"alice": [a, b]}}).to_string(), true).unwrap();
    assert_eq!(m.kids_for("alice").unwrap().len(), 2);
    let m = SubjectMap::parse(&format!("[subjects]\n\"alice@org\" = [\"{a}\"]\n"), false).unwrap();
    assert!(m.kids_for("alice@org").is_some());
    // invalid kid rejected
    assert!(SubjectMap::parse(&json!({"alice": ["xyz"]}).to_string(), true).is_err());
    assert!(SubjectMap::parse(&json!({"alice": ["0123456789abcdef0123456789abcdeg"]}).to_string(), true).is_err());
}

const CONF: &str = "<Defaults>\n\tNetwork tcp\n</Defaults>\n\n<Security>\n\tTrustStore /etc/pvfs2-truststore\n\tServerKey /etc/pvfs2-serverkey.pem\n\tCryptoProfile modern\n</Security>\n\n<Aliases>\n</Aliases>\n";

#[test]
fn fsconf_insert_update_idempotent() {
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
    let mut kids = BTreeSet::new();
    kids.insert(b.clone());
    kids.insert(a.clone());
    let t1 = fsconf::rewrite(CONF, &kids).unwrap();
    assert!(t1.contains(&format!("\tRevokedKeyIDs {a},{b}\n")));
    // everything else preserved
    for l in CONF.lines() {
        assert!(t1.lines().any(|x| x == l), "lost line {l}");
    }
    assert_eq!(fsconf::read_revoked(&t1).unwrap(), kids);
    // idempotent rewrite
    assert_eq!(fsconf::rewrite(&t1, &kids).unwrap(), t1);
    // update existing
    let mut only_b = BTreeSet::new();
    only_b.insert(b.clone());
    let t2 = fsconf::rewrite(&t1, &only_b).unwrap();
    assert!(t2.contains(&format!("\tRevokedKeyIDs {b}\n")));
    assert_eq!(t2.matches("RevokedKeyIDs").count(), 1);

    // file-level: insert, unchanged, update
    let d = tmpdir("conf");
    let p = d.join("fs.conf");
    std::fs::write(&p, CONF).unwrap();
    assert_eq!(fsconf::update_file(&p, &kids).unwrap(), UpdateOutcome::Written);
    let before = std::fs::read(&p).unwrap();
    let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(fsconf::update_file(&p, &kids).unwrap(), UpdateOutcome::Unchanged);
    assert_eq!(std::fs::read(&p).unwrap(), before);
    assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), mtime);
    assert_eq!(fsconf::update_file(&p, &only_b).unwrap(), UpdateOutcome::Written);
    // no temp files left behind
    let leftovers: Vec<_> = std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains("tmp")).collect();
    assert!(leftovers.is_empty());
}

#[test]
fn fsconf_fail_closed_on_bad_input() {
    let d = tmpdir("bad");
    let p = d.join("fs.conf");
    // no <Security> section
    std::fs::write(&p, "<Defaults>\n</Defaults>\n").unwrap();
    let mut kids = BTreeSet::new();
    kids.insert("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
    assert!(fsconf::update_file(&p, &kids).is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "<Defaults>\n</Defaults>\n");
    // malformed existing revocation list is not silently rewritten
    std::fs::write(&p, "<Security>\n\tRevokedKeyIDs not-a-kid\n</Security>\n").unwrap();
    assert!(fsconf::update_file(&p, &kids).is_err());
    // invalid kid refused
    std::fs::write(&p, CONF).unwrap();
    let mut bad = BTreeSet::new();
    bad.insert("zz".to_string());
    assert!(fsconf::update_file(&p, &bad).is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), CONF);
    // RevokedKeyIDs outside <Security> is untouched
    let outside = "RevokedKeyIDs cccccccccccccccccccccccccccccccc\n<Security>\n</Security>\n";
    let r = fsconf::rewrite(outside, &kids).unwrap();
    assert!(r.starts_with("RevokedKeyIDs cccccccccccccccccccccccccccccccc\n"));
    assert!(r.contains("RevokedKeyIDs aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
}

// ---------------------------------------------------------------------------
// revoked_key_ids_file mode

use ofs_revocation_sidecar::config::Config;
use ofs_revocation_sidecar::kidfile;
use ofs_revocation_sidecar::state::{Engine, Reconcile};

fn write_cfg(d: &Path, body: &str) -> PathBuf {
    std::fs::write(d.join("subjects.json"), r#"{"alice": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"], "bob": ["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]}"#).unwrap();
    let p = d.join("sidecar.toml");
    std::fs::write(
        &p,
        format!(
            "server_pid_file = \"server.pid\"\nsubject_kid_map = \"subjects.json\"\nallow_any_pid_process = true\nssf_listen = \"127.0.0.1:0\"\nssf_trusted_keys = [\"k.pem\"]\n{body}"
        ),
    )
    .unwrap();
    p
}

#[test]
fn config_requires_exactly_one_revocation_target() {
    let d = tmpdir("cfgtarget");
    // neither
    let p = write_cfg(&d, "");
    let e = Config::load(&p).unwrap_err();
    assert!(e.contains("exactly one"), "{e}");
    // both
    let p = write_cfg(&d, "orangefs_config = \"fs.conf\"\nrevoked_key_ids_file = \"revoked.list\"\n");
    let e = Config::load(&p).unwrap_err();
    assert!(e.contains("not both"), "{e}");
    // legacy only
    let p = write_cfg(&d, "orangefs_config = \"fs.conf\"\n");
    let c = Config::load(&p).unwrap();
    assert_eq!(c.orangefs_config.as_deref(), Some(d.join("fs.conf").as_path()));
    assert!(c.revoked_key_ids_file.is_none());
    // dedicated file only, relative path resolved against the config dir
    let p = write_cfg(&d, "revoked_key_ids_file = \"revoked.list\"\n");
    let c = Config::load(&p).unwrap();
    assert!(c.orangefs_config.is_none());
    assert_eq!(c.revoked_key_ids_file.as_deref(), Some(d.join("revoked.list").as_path()));
}

#[test]
fn kidfile_parse_comments_blank_lines_duplicates_and_separators() {
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let c = "cccccccccccccccccccccccccccccccc";
    let text = format!(
        "# managed by ofs-revocation-sidecar\n\n{a}\n   \n# a comment\n{b},{c}\n{}  # inline\n  {b}\n{a},{a}\n",
        a.to_uppercase()
    );
    let got = kidfile::parse(&text).unwrap();
    let want: BTreeSet<String> = [a, b, c].iter().map(|s| s.to_string()).collect();
    assert_eq!(got, want);
    // whitespace separated on one line
    let got = kidfile::parse(&format!("{c} {a}\n")).unwrap();
    assert_eq!(got.len(), 2);
    // invalid entry is an error, not silently dropped
    assert!(kidfile::parse(&format!("{a}\nnot-a-kid\n")).is_err());
    assert!(kidfile::parse("0123456789abcdef0123456789abcdeg\n").is_err());
    // missing file reads as empty
    let d = tmpdir("kidmissing");
    assert!(kidfile::read_file(&d.join("nope")).unwrap().is_empty());
}

#[test]
fn kidfile_atomic_write_format_and_idempotent_no_change() {
    let d = tmpdir("kidwrite");
    let p = d.join("revoked.list");
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
    let kids: BTreeSet<String> = [b.clone(), a.clone()].into_iter().collect();
    assert_eq!(kidfile::update_file(&p, &kids).unwrap(), UpdateOutcome::Written);
    let text = std::fs::read_to_string(&p).unwrap();
    assert_eq!(text, format!("# managed by ofs-revocation-sidecar\n{a}\n{b}\n"));
    // same set, different original formatting: no rewrite, mtime untouched
    std::fs::write(&p, format!("# manual\n\n{b}, {}\n", a.to_uppercase())).unwrap();
    let before = std::fs::read(&p).unwrap();
    let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(kidfile::update_file(&p, &kids).unwrap(), UpdateOutcome::Unchanged);
    assert_eq!(std::fs::read(&p).unwrap(), before);
    assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), mtime);
    // changed set rewrites canonically
    let only_b: BTreeSet<String> = [b.clone()].into_iter().collect();
    assert_eq!(kidfile::update_file(&p, &only_b).unwrap(), UpdateOutcome::Written);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), format!("# managed by ofs-revocation-sidecar\n{b}\n"));
    // empty set writes just the header
    assert_eq!(kidfile::update_file(&p, &BTreeSet::new()).unwrap(), UpdateOutcome::Written);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "# managed by ofs-revocation-sidecar\n");
    // missing file + empty set is not a change
    let q = d.join("absent.list");
    assert_eq!(kidfile::update_file(&q, &BTreeSet::new()).unwrap(), UpdateOutcome::Unchanged);
    assert!(!q.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn engine_kidfile_mode_preserves_existing_and_never_touches_fsconf() {
    let d = tmpdir("kidengine");
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
    let s = "55555555555555555555555555555555".to_string();
    let fsconf_path = d.join("fs.conf");
    std::fs::write(&fsconf_path, CONF).unwrap();
    let conf_before = std::fs::read(&fsconf_path).unwrap();
    let list = d.join("revoked.list");
    std::fs::write(&list, format!("# static manual entry\n{s}\n")).unwrap();

    // a process that records SIGHUP deliveries
    let hups = d.join("hups");
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(format!("trap 'echo hup >> {}' HUP; echo ready > {}; while :; do sleep 0.1; done", hups.display(), d.join("ready").display()))
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if d.join("ready").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::fs::write(d.join("server.pid"), format!("{}\n", child.id())).unwrap();

    let p = write_cfg(&d, "revoked_key_ids_file = \"revoked.list\"\npreserve_existing_revoked = true\n");
    let mut eng = Engine::new(Config::load(&p).unwrap()).unwrap();
    assert!(eng.baseline.contains(&s));
    assert_eq!(eng.reconcile().unwrap(), Reconcile::Unchanged);
    // baseline differs from file? file holds {s}, effective {s}: unchanged
    assert_eq!(kidfile::read_file(&list).unwrap(), [s.clone()].into_iter().collect::<BTreeSet<_>>());

    eng.feed_subjects.insert("feed".into(), ["alice".to_string()].into_iter().collect());
    assert!(matches!(eng.reconcile().unwrap(), Reconcile::Updated { kids: 2, signaled: true }));
    assert_eq!(
        std::fs::read_to_string(&list).unwrap(),
        format!("# managed by ofs-revocation-sidecar\n{s}\n{a}\n")
    );
    // idempotent
    assert_eq!(eng.reconcile().unwrap(), Reconcile::Unchanged);
    // administrator adds an entry while running; preserved on next change
    let m = "66666666666666666666666666666666".to_string();
    let mut cur = std::fs::read_to_string(&list).unwrap();
    cur.push_str(&format!("{m}\n"));
    std::fs::write(&list, cur).unwrap();
    assert!(eng.add_ssf_subjects(&["bob".to_string()]));
    assert!(matches!(eng.reconcile().unwrap(), Reconcile::Updated { kids: 4, signaled: true }));
    let got = kidfile::read_file(&list).unwrap();
    let want: BTreeSet<String> = [s.clone(), a.clone(), b.clone(), m.clone()].into_iter().collect();
    assert_eq!(got, want);
    assert_eq!(std::fs::read(&fsconf_path).unwrap(), conf_before);

    // preserve_existing_revoked = false: existing entries are not carried over
    let list2 = d.join("revoked2.list");
    std::fs::write(&list2, format!("{s}\n")).unwrap();
    let p2 = write_cfg(&d, "revoked_key_ids_file = \"revoked2.list\"\npreserve_existing_revoked = false\n");
    let mut eng2 = Engine::new(Config::load(&p2).unwrap()).unwrap();
    assert!(eng2.baseline.is_empty());
    eng2.feed_subjects.insert("feed".into(), ["alice".to_string()].into_iter().collect());
    assert!(matches!(eng2.reconcile().unwrap(), Reconcile::Updated { .. }));
    assert_eq!(std::fs::read_to_string(&list2).unwrap(), format!("# managed by ofs-revocation-sidecar\n{a}\n"));
    assert_eq!(std::fs::read(&fsconf_path).unwrap(), conf_before);

    let _ = child.kill();
    let _ = child.wait();
    // Count successful kill(pid, SIGHUP) calls (a non-interactive shell may
    // inherit SIGHUP ignored, so the target process itself is not a reliable recorder).
    assert_eq!(eng.signals_sent, 2);
    assert_eq!(eng2.signals_sent, 1);
    let _ = hups;
}
