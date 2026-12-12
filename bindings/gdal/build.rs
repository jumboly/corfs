//! The plugin calls GDAL but must not carry its own libgdal: it uses the one already
//! loaded by the host process (gdalinfo, QGIS, Python ...). So GDAL symbols are left
//! undefined at link time and resolved when GDAL loads the plugin.

fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        // macOS refuses undefined symbols unless told to look them up at load time.
        // This also applies to the unit-test executable, which references GDAL
        // functions but never calls them.
        Ok("macos") => {
            println!("cargo:rustc-link-arg=-undefined");
            println!("cargo:rustc-link-arg=dynamic_lookup");
        }
        // A Linux shared library may have undefined symbols by default; only the
        // unit-test executable has to be allowed them. Unverified: not built on Linux yet.
        Ok("linux") => {
            println!("cargo:rustc-link-arg-tests=-Wl,--unresolved-symbols=ignore-in-object-files");
        }
        // Windows would need an import library for gdal.dll: not supported yet.
        _ => {}
    }
}
