use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Passes the target triple to tests/header.rs: the `cc` crate needs it to find the
    // right C compiler, and outside a build script nothing else provides it.
    if let Ok(t) = env::var("TARGET") {
        println!("cargo:rustc-env=CORFS_C_TARGET={t}");
    }
    // Without this the dylib's install name is the absolute path it was built at, which
    // every program linked against it would then try to load. `@rpath` lets programs
    // and packages place the library where they like.
    if env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libcorfs_c.dylib");
    }
}
