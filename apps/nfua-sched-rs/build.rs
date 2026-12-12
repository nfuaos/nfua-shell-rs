use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let bpf_dir = manifest_dir.join("bpf");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let src = bpf_dir.join("nfua_sched.bpf.c");
    let defs = bpf_dir.join("nfua_bpf_defs.h");
    let vmlinux = bpf_dir.join("vmlinux.h");

    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", defs.display());
    println!("cargo:rerun-if-changed={}", vmlinux.display());

    let raw_obj = out_dir.join("nfua_sched.raw.bpf.o");
    let final_obj = out_dir.join("nfua_sched.bpf.o");

    let file_prefix_map = format!("-ffile-prefix-map={}=/src", manifest_dir.display());
    let debug_prefix_map = format!("-fdebug-prefix-map={}=/src", manifest_dir.display());

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".into());
    let bpf_arch_define = match target_arch.as_str() {
        "aarch64" => "-D__TARGET_ARCH_arm64",
        "riscv64" => "-D__TARGET_ARCH_riscv",
        _ => "-D__TARGET_ARCH_x86",
    };

    let status = Command::new("clang")
        .args([
            "-target",
            "bpf",
            bpf_arch_define,
            "-O2",
            "-g",
            "-Wall",
            "-Wextra",
            "-Werror",
            &file_prefix_map,
            &debug_prefix_map,
            "-I",
        ])
        .arg(&bpf_dir)
        .arg("-c")
        .arg(&src)
        .arg("-o")
        .arg(&raw_obj)
        .status()
        .expect("failed to execute clang for BPF compilation");
    assert!(status.success(), "clang BPF compilation failed");

    let strip_status = Command::new("bpftool")
        .args(["gen", "object"])
        .arg(&final_obj)
        .arg(&raw_obj)
        .status()
        .expect("failed to execute bpftool gen object");
    assert!(strip_status.success(), "bpftool gen object failed");

    println!("cargo:rustc-link-arg=-l:libbpf.so.1");
}
