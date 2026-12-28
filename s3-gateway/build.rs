// Build script: compiles the libpvfs2 C shim and links libpvfs2.
//
//   OFS_PREFIX  OrangeFS install prefix (include/, lib/)      [default /opt/orangefs]
//   OFS_SRC     OrangeFS source tree (for src/common/security/pint-crypto-agile.h)
//               [default: the parent directory, i.e. this crate inside the orangefs tree]
//   OFS_NO_SECURITY=1  build against a libpvfs2 without key/cert security (unsigned credentials)
use std::env;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let prefix = PathBuf::from(env::var("OFS_PREFIX").unwrap_or_else(|_| "/opt/orangefs".into()));
    let src = env::var("OFS_SRC").map(PathBuf::from).unwrap_or_else(|_| manifest.join(".."));
    let no_sec = env::var("OFS_NO_SECURITY").map(|v| v == "1").unwrap_or(false);

    let mut b = cc::Build::new();
    b.file("csrc/ofs_ffi.c")
        .include(prefix.join("include"))
        .include(src.join("src/common/security"))
        .flag_if_supported("-Wno-unused-parameter")
        .warnings(true);
    if no_sec {
        b.define("OFS_FFI_NO_SECURITY", None);
    }
    b.compile("ofs_ffi");

    let lib = prefix.join("lib");
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=dylib=pvfs2");
    println!("cargo:rustc-link-lib=dylib=crypto");
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
    println!("cargo:rerun-if-changed=csrc/ofs_ffi.c");
    println!("cargo:rerun-if-env-changed=OFS_PREFIX");
    println!("cargo:rerun-if-env-changed=OFS_SRC");
    println!("cargo:rerun-if-env-changed=OFS_NO_SECURITY");
}
