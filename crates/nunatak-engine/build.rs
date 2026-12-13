//! Builds the C++ shim against the system's libtorrent 2.x, found through
//! pkg-config. On Debian and Ubuntu, install `libtorrent-rasterbar-dev`.

fn main() {
    let lt = match pkg_config::Config::new()
        .atleast_version("2.0")
        .probe("libtorrent-rasterbar")
    {
        Ok(lib) => lib,
        Err(e) => {
            eprintln!(
                "libtorrent 2.x was not found through pkg-config.\n\
                 On Debian or Ubuntu: apt-get install libtorrent-rasterbar-dev pkg-config\n\n{e}"
            );
            std::process::exit(1);
        }
    };

    let mut build = cxx_build::bridge("src/ffi.rs");
    build.file("cpp/engine.cpp").std("c++17");
    for path in &lt.include_paths {
        build.include(path);
    }
    // libtorrent's ABI depends on these (TORRENT_USE_OPENSSL and others), so
    // the shim must be compiled with exactly the library's own defines.
    for (name, value) in &lt.defines {
        build.define(name, value.as_deref());
    }
    build.flag_if_supported("-Wno-deprecated-declarations");
    build.compile("nunatak_engine_shim");

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cpp/engine.h");
    println!("cargo:rerun-if-changed=cpp/engine.cpp");
}
