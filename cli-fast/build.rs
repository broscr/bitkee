// gpu/search.cu dosyasını nvcc ile sadece `--features cuda` verildiğinde derler.
// CUDA_PATH (varsayılan /usr/local/cuda), BITKEE_CUDA_ARCH (varsayılan native).
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=gpu/search.cu");
    println!("cargo:rerun-if-env-changed=CUDA_PATH");
    println!("cargo:rerun-if-env-changed=BITKEE_CUDA_ARCH");

    let cuda = env::var("CUDA_PATH").unwrap_or_else(|_| "/usr/local/cuda".into());
    let arch = env::var("BITKEE_CUDA_ARCH").unwrap_or_else(|_| "native".into());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj = out.join("search.o");

    let status = Command::new(format!("{cuda}/bin/nvcc"))
        .args(["-O3", &format!("-arch={arch}"), "-Xcompiler", "-fPIC", "-c", "gpu/search.cu", "-o"])
        .arg(&obj)
        .status()
        .expect("nvcc bulunamadı — CUDA Toolkit kur veya CUDA_PATH ayarla");
    assert!(status.success(), "nvcc başarısız oldu");

    let status = Command::new("ar")
        .arg("crs")
        .arg(out.join("libbitkee_gpu.a"))
        .arg(&obj)
        .status()
        .expect("ar bulunamadı");
    assert!(status.success(), "ar başarısız oldu");

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=bitkee_gpu");
    println!("cargo:rustc-link-search=native={cuda}/lib64");
    println!("cargo:rustc-link-lib=static=cudart_static");
    for lib in ["stdc++", "dl", "rt", "pthread"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
}
