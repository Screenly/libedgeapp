fn main() {
    cxx_build::bridge("src/lib.rs")
        .std("c++17")
        // GCC false positive in cxx's generated rust::Vec constructor.
        .flag_if_supported("-Wno-maybe-uninitialized")
        .compile("libedgeapp-cxx-bridge");
    println!("cargo:rerun-if-changed=src/lib.rs");
}
