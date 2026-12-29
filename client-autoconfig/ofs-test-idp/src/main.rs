//! Local test OpenID provider. Not a TrustEdge deployment.
//! Supports authorization code + PKCE, refresh tokens, RFC 8693 token
//! exchange, JWKS, and a signed revoked-subjects feed.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use clap::Parser;
use ofs_profile::jwk::JwkSet;
use ofs_profile::jws::{self, SigningKey};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Parser)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1:9100")]
    listen: String,
    #[arg(long, default_value = "http://127.0.0.1:9100")]
    issuer: String,
    #[arg(long, default_value = "user-1")]
    subject: String,
    /// Write the public JWK used by the revocation sidecar.
    #[arg(long)]
    jwk_out: Option<std::path::PathBuf>,
}

#[derive(Clone)]
struct App {
    issuer: String,
    subject: String,
    key: Arc<SigningKey>,
    kid: String,
    codes: Arc<Mutex<HashMap<String, AuthCode>>>,
    refresh: Arc<Mutex<HashMap<String, String>>>,
    revoked: Arc<Mutex<Vec<String>>>,
}

#[derive(Clone)]
struct AuthCode {
    challenge: String,
    redirect: String,
    sub: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();
    let app = App {
        issuer: cli.issuer.clone(),
        subject: cli.subject,
        key: Arc::new(SigningKey::generate_es256()),
        kid: "idp-1".into(),
        codes: Arc::new(Mutex::new(HashMap::new())),
        refresh: Arc::new(Mutex::new(HashMap::new())),
        revoked: Arc::new(Mutex::new(Vec::new())),
    };
    if let Some(path) = &cli.jwk_out {
        let jwk = app.key.to_jwk(&app.kid);
        std::fs::write(path, serde_json::to_vec_pretty(&jwk)?)?;
    }
    let router = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/authorize", get(authorize))
        .route("/par", post(par))
        .route("/token", post(token))
        .route("/.well-known/revoked-subjects", get(revoked_subjects))
        .route("/revoke-subject", post(revoke_subject))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(&cli.listen).await?;
    eprintln!("ofs-test-idp listening on {} (local test IdP, not TrustEdge)", cli.listen);
    axum::serve(listener, router).await?;
    Ok(())
}

async fn discovery(State(app): State<App>) -> Json<Value> {
    Json(json!({
        "issuer": app.issuer,
        "authorization_endpoint": format!("{}/authorize", app.issuer),
        "token_endpoint": format!("{}/token", app.issuer),
        "jwks_uri": format!("{}/jwks", app.issuer),
        "response_types_supported": ["code"],
        "grant_types_supported": [
            "authorization_code",
            "refresh_token",
            "urn:ietf:params:oauth:grant-type:token-exchange"
        ],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "pushed_authorization_request_endpoint": format!("{}/par", app.issuer)
    }))
}

async fn jwks(State(app): State<App>) -> Json<JwkSet> {
    Json(JwkSet {
        keys: vec![app.key.to_jwk(&app.kid)],
    })
}

#[derive(Deserialize)]
struct AuthQuery {
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    client_id: Option<String>,
    request_uri: Option<String>,
}

#[derive(Deserialize)]
struct ParForm {
    redirect_uri: String,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    client_id: Option<String>,
}

async fn par(State(app): State<App>, Form(form): Form<ParForm>) -> impl IntoResponse {
    let uri = format!("urn:ietf:params:oauth:request_uri:{}", hex::encode(rand::random::<[u8; 8]>()));
    app.codes.lock().unwrap().insert(
        uri.clone(),
        AuthCode {
            challenge: form.code_challenge.unwrap_or_default(),
            redirect: form.redirect_uri,
            sub: form.state.unwrap_or_default(),
        },
    );
    let _ = (form.code_challenge_method, form.client_id);
    Json(json!({"request_uri": uri, "expires_in": 90}))
}

async fn authorize(State(app): State<App>, Query(q): Query<AuthQuery>) -> impl IntoResponse {
    let (redirect, challenge, state) = if let Some(request_uri) = q.request_uri.clone() {
        let stored = app.codes.lock().unwrap().remove(&request_uri);
        match stored {
            Some(p) => (p.redirect, p.challenge, Some(p.sub)),
            None => return (StatusCode::BAD_REQUEST, "unknown request_uri").into_response(),
        }
    } else {
        if q.code_challenge_method.as_deref() != Some("S256") || q.code_challenge.is_none() {
            return (StatusCode::BAD_REQUEST, "PKCE S256 required").into_response();
        }
        (
            q.redirect_uri.clone().unwrap_or_default(),
            q.code_challenge.clone().unwrap(),
            q.state.clone(),
        )
    };
    let code = hex::encode(rand::random::<[u8; 16]>());
    app.codes.lock().unwrap().insert(
        code.clone(),
        AuthCode {
            challenge,
            redirect: redirect.clone(),
            sub: app.subject.clone(),
        },
    );
    let mut loc = format!("{}?code={}", redirect, code);
    if let Some(state) = state {
        loc.push_str(&format!("&state={}", urlencoding::encode(&state)));
    }
    let _ = q.client_id;
    Redirect::temporary(&loc).into_response()
}

#[derive(Deserialize)]
struct TokenForm {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    subject_token: Option<String>,
    subject_token_type: Option<String>,
    audience: Option<String>,
    requested_token_type: Option<String>,
}

async fn token(State(app): State<App>, Form(form): Form<TokenForm>) -> impl IntoResponse {
    match issue(&app, form) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant","error_description": e})),
        )
            .into_response(),
    }
}

fn issue(app: &App, form: TokenForm) -> Result<Value, String> {
    let now = ofs_profile::now_unix();
    match form.grant_type.as_str() {
        "authorization_code" => {
            let code = form.code.ok_or("missing code")?;
            let rec = app
                .codes
                .lock()
                .unwrap()
                .remove(&code)
                .ok_or("unknown code")?;
            if form.redirect_uri.as_deref() != Some(rec.redirect.as_str()) {
                return Err("redirect_uri mismatch".into());
            }
            let verifier = form.code_verifier.ok_or("missing code_verifier")?;
            let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
            if challenge != rec.challenge {
                return Err("PKCE verification failed".into());
            }
            tokens(app, &rec.sub, &app.issuer, now, true)
        }
        "refresh_token" => {
            let rt = form.refresh_token.ok_or("missing refresh_token")?;
            let sub = app
                .refresh
                .lock()
                .unwrap()
                .get(&rt)
                .cloned()
                .ok_or("unknown refresh_token")?;
            tokens(app, &sub, &app.issuer, now, false)
        }
        "urn:ietf:params:oauth:grant-type:token-exchange" => {
            let subject_token = form.subject_token.ok_or("missing subject_token")?;
            let audience = form.audience.ok_or("missing audience")?;
            let jwks = JwkSet {
                keys: vec![app.key.to_jwk(&app.kid)],
            };
            let verified = jws::verify_with_jwks(&subject_token, &jwks, None)
                .map_err(|e| e.to_string())?;
            let sub = verified
                .payload
                .get("sub")
                .and_then(|v| v.as_str())
                .ok_or("subject token missing sub")?
                .to_string();
            let iss = verified
                .payload
                .get("iss")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if iss != app.issuer {
                return Err("subject token issuer mismatch".into());
            }
            let _ = form.subject_token_type;
            let _ = form.requested_token_type;
            let access = sign_access(app, &sub, &audience, now, 300)?;
            Ok(json!({
                "access_token": access,
                "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
                "token_type": "Bearer",
                "expires_in": 300
            }))
        }
        other => Err(format!("unsupported grant_type {other}")),
    }
}

fn tokens(app: &App, sub: &str, aud: &str, now: i64, with_refresh: bool) -> Result<Value, String> {
    let access = sign_access(app, sub, aud, now, 600)?;
    let id = sign_access(app, sub, aud, now, 600)?;
    let mut body = json!({
        "access_token": access,
        "id_token": id,
        "token_type": "Bearer",
        "expires_in": 600
    });
    if with_refresh {
        let rt = hex::encode(rand::random::<[u8; 16]>());
        app.refresh.lock().unwrap().insert(rt.clone(), sub.to_string());
        body.as_object_mut()
            .unwrap()
            .insert("refresh_token".into(), json!(rt));
    }
    Ok(body)
}

fn sign_access(app: &App, sub: &str, aud: &str, now: i64, ttl: i64) -> Result<String, String> {
    let payload = json!({
        "iss": app.issuer,
        "sub": sub,
        "aud": aud,
        "iat": now,
        "exp": now + ttl
    });
    jws::sign(&app.key, &app.kid, "JWT", &payload).map_err(|e| e.to_string())
}

async fn revoked_subjects(State(app): State<App>) -> impl IntoResponse {
    let now = ofs_profile::now_unix();
    let entries: Vec<Value> = app
        .revoked
        .lock()
        .unwrap()
        .iter()
        .map(|s| json!({"subject": s}))
        .collect();
    let payload = json!({
        "iss": app.issuer,
        "iat": now,
        "exp": now + 300,
        "jti": hex::encode(rand::random::<[u8; 8]>()),
        "cursor": "1",
        "entries": entries
    });
    match jws::sign(
        &app.key,
        &app.kid,
        "trustedge-revoked-subjects+jwt",
        &payload,
    ) {
        Ok(jwt) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/jwt")],
            jwt,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct RevokeForm {
    subject: String,
}

async fn revoke_subject(
    State(app): State<App>,
    headers: HeaderMap,
    Form(form): Form<RevokeForm>,
) -> impl IntoResponse {
    let _ = headers;
    app.revoked.lock().unwrap().push(form.subject);
    StatusCode::NO_CONTENT
}

fn b64url(data: &[u8]) -> String {
    ofs_profile::b64::encode(data)
}

mod hex {
    pub fn encode(data: impl AsRef<[u8]>) -> String {
        data.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

mod urlencoding {
    pub fn encode(s: &str) -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
    }
}
