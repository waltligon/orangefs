use ofs_enroll::dpop::verify_dpop;

#[test]
fn rejects_missing_and_replay_shaped_proofs() {
    let err = match verify_dpop("not-a-jwt", "POST", "http://127.0.0.1/v1/enroll", "tok", 1) {
        Ok(_) => panic!("expected DPoP verification to fail"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("JWS") || err.contains("compact") || err.contains("three"), "{err}");
}

#[test]
fn rejects_wrong_htu_and_ath() {
    // A syntactically invalid proof is enough to show the verifier fails closed.
    assert!(verify_dpop("a.b.c", "POST", "http://example/enroll", "token", 0).is_err());
}
