pub mod b64;
pub mod ca;
pub mod error;
pub mod http;
pub mod jwk;
pub mod jws;
pub mod oidf;
pub mod policy;
pub mod schema;
pub mod seq;
pub mod verify;

pub use error::{ProfileError, Result};
pub use jws::SigningKey;
pub use policy::LocalPolicy;
pub use schema::{ClientProfile, CLIENT_VERSION};
pub use seq::SeqStore;
pub use verify::{verify_join, VerifiedProfile, VerifyRequest};

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
