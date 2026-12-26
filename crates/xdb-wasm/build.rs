//! Reserves the stack that nested triggers and foreign-key cascades need (see
//! `xdb-sqlite/src/write/nesting.rs`). The linker's default of 1 MiB overflows, and a stack
//! overflow leaves the WebAssembly instance unusable. Hosts only commit the pages in use.

const STACK_BYTES: u32 = 4 * 1024 * 1024;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f == "wasm") {
        println!("cargo:rustc-link-arg-cdylib=-zstack-size={STACK_BYTES}");
    }
}
