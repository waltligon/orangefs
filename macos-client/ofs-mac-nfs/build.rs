// Build script: with --features orangefs, compiles the libpvfs2 C shim and
// links libpvfs2. Without the feature nothing native is built, so the
// LocalDirBackend daemon and tests build on any platform with a C compiler
// not even required.
//
//   OFS_PREFIX  OrangeFS install prefix (include/, lib/)      [default /opt/orangefs]
//   OFS_SRC     OrangeFS source tree (src/common/security/pint-crypto-agile.h)
//               [default: the repository root, i.e. this crate inside the tree]
//   OFS_NO_SECURITY=1  link a libpvfs2 built without key/cert security
use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=csrc/ofs_nfs_ffi.c");
    println!("cargo:rerun-if-env-changed=OFS_PREFIX");
    println!("cargo:rerun-if-env-changed=OFS_SRC");
    println!("cargo:rerun-if-env-changed=OFS_NO_SECURITY");
    if env::var("CARGO_FEATURE_ORANGEFS").is_err() {
        return;
    }
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let prefix = PathBuf::from(env::var("OFS_PREFIX").unwrap_or_else(|_| "/opt/orangefs".into()));
    let src = env::var("OFS_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest.join("../.."));
    let no_sec = env::var("OFS_NO_SECURITY").map(|v| v == "1").unwrap_or(false);

    let mut b = cc::Build::new();
    b.file("csrc/ofs_nfs_ffi.c")
        .include(prefix.join("include"))
        .include(src.join("src/common/security"))
        .include(&src)
        .flag_if_supported("-Wno-unused-parameter")
        .warnings(true);
    if no_sec {
        b.define("OFS_FFI_NO_SECURITY", None);
    }
    b.compile("ofs_nfs_ffi");

    let lib = prefix.join("lib");
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=dylib=pvfs2");
    println!("cargo:rustc-link-lib=dylib=crypto");
    // Prefer the install prefix at runtime; the macOS package also
    // embeds libpvfs2 next to the binary (@executable_path/../lib).
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../lib");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
        if let Ok(ssl) = env::var("OPENSSL_LIB_DIR") {
            println!("cargo:rustc-link-search=native={ssl}");
            println!("cargo:rustc-link-arg=-Wl,-rpath,{ssl}");
        }
    }
}
