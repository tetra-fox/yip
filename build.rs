fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(awrf_prof)");
    let debug = std::env::var("DEBUG").as_deref() == Ok("true");
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    if debug && release {
        println!("cargo:rustc-cfg=awrf_prof");
    }
}
