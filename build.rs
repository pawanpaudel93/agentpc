// Compiles the libraries agentpc injects into QEMU: src/hvf_tso.c on macOS (see qemu::hvf_tso)
// and src/hugemem.c on Linux (see qemu::hugemem_path).
use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=src/hvf_tso.c");
    println!("cargo:rerun-if-changed=src/hugemem.c");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        // Only macOS hosts run QEMU on Apple's Hypervisor framework.
        Ok("macos") => compile(
            "src/hvf_tso.c",
            compiler()
                .args(["-dynamiclib", "-O2", "-arch", "arm64"])
                .args(["-mmacosx-version-min=12.0", "-framework", "Hypervisor"])
                .arg("-o")
                .arg(out.join("hvf-tso.dylib")),
        ),
        Ok("linux") => compile(
            "src/hugemem.c",
            compiler()
                .args(["-shared", "-nostdlib", "-ffreestanding", "-fPIC", "-O2"])
                .args(["-fno-stack-protector", "-fvisibility=hidden", "-o"])
                .arg(out.join("hugemem.so")),
        ),
        _ => {}
    }
}

/// The C compiler for the target: a cross build (cargo-zigbuild) names it in `CC_<target>`.
fn compiler() -> Command {
    let target = env::var("TARGET").unwrap().replace('-', "_");
    for name in [format!("CC_{target}"), "CC".into()] {
        // A different one must rebuild the library.
        println!("cargo:rerun-if-env-changed={name}");
        if let Ok(cc) = env::var(name) {
            // It may come with arguments, or be `ccache cc`.
            if PathBuf::from(&cc).is_file() {
                return Command::new(cc);
            }
            let mut words = cc.split_whitespace();
            let mut command = Command::new(words.next().unwrap_or("cc"));
            command.args(words);
            return command;
        }
    }
    Command::new("cc")
}

fn compile(source: &str, cc: &mut Command) {
    let status = cc
        .arg(source)
        .status()
        .unwrap_or_else(|e| panic!("run {cc:?}: {e}"));
    assert!(status.success(), "compiling {source} failed");
}
