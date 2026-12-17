use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rustc-check-cfg=cfg(target_os, values(\"naos\"))");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    if (target_os != "linux" && target_os != "naos")
        || env::var("CARGO_CFG_TARGET_ARCH").unwrap() != "x86_64"
    {
        return;
    }
    let bin = PathBuf::from("../../bin");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for file in ["bpf_program.cc", "bpf_program.h", "bpf_event.h"] {
        println!("cargo:rerun-if-changed={}", bin.join(file).display());
    }
    let obj = out.join("bpf_program.o");
    let compiler = env::var_os("CXX").unwrap_or_else(|| "c++".into());
    assert!(
        Command::new(compiler)
            .args([
                "-std=c++20",
                "-O2",
                "-fPIC",
                "-fno-exceptions",
                "-fno-rtti",
                "-fno-stack-protector",
                "-c",
            ])
            .arg(bin.join("bpf_program.cc"))
            .arg("-o")
            .arg(&obj)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new(env::var_os("AR").unwrap_or_else(|| "ar".into()))
            .arg("crs")
            .arg(out.join("libbpf_program.a"))
            .arg(obj)
            .status()
            .unwrap()
            .success()
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=bpf_program");
}
