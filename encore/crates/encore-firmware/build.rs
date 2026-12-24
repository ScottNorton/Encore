//! Build script — compiles vendored C libraries for ARM cross-compilation.

/// Makes the libraries for Spotify's player part of the program, if they have been packed.
/// `scripts/build/build_spotify_runtime.py` does that. Without them everything else still works,
/// and the dashboard says that this build can't play Spotify.
fn include_spotify_runtime() {
    println!("cargo:rustc-check-cfg=cfg(spotify_runtime)");
    let here = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let pack = here.join("../../../build/spotify-runtime/runtime.tar.gz");
    println!("cargo:rerun-if-changed={}", pack.display());
    if let Ok(pack) = pack.canonicalize() {
        println!("cargo:rustc-cfg=spotify_runtime");
        println!("cargo:rustc-env=ENCORE_SPOTIFY_RUNTIME={}", pack.display());
    }
}

fn main() {
    // When this firmware was built. web/certstore.rs treats it as the earliest the real
    // time can be, because a speaker's clock reads 1970 until NTP sets it.
    // SOURCE_DATE_EPOCH, when set, wins so reproducible builds stay possible.
    let build_unix = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
    println!("cargo:rustc-env=ENCORE_BUILD_UNIX={build_unix}");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    // Rerun when the code changes so the stamp tracks the build (the C compile below
    // adds its own rerun rules, which would otherwise be the only ones).
    println!("cargo:rerun-if-changed=src");
    // Spotify's logo is fetched into this folder. New files go unnoticed otherwise.
    println!("cargo:rerun-if-changed=../../web/branding");

    include_spotify_runtime();

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        // Compile vendored Google libsbc for SBC Bluetooth audio codec decoding.
        // The cc crate uses the cross-compiler from Cargo's target config
        // (e.g., arm-linux-gnueabihf-gcc for armv7 targets).
        // Only compiled for Linux — MSVC lacks C11 alignas/VLA support.
        cc::Build::new()
            .file("csrc/sbc/sbc.c")
            .file("csrc/sbc/bits.c")
            .include("csrc/sbc")
            .warnings(false)
            // Disable _FORTIFY_SOURCE: glibc cross-compiler enables it by default,
            // which emits __memset_chk calls that don't exist in musl.
            .flag("-U_FORTIFY_SOURCE")
            .compile("sbc");

        // Compile vendored libfreeaptx for aptX / aptX HD codec decoding.
        // LGPL-2.1 — statically linked into Encore binary.
        cc::Build::new()
            .file("csrc/aptx/freeaptx.c")
            .include("csrc/aptx")
            .warnings(false)
            .flag("-U_FORTIFY_SOURCE")
            .compile("freeaptx");
    }
}
