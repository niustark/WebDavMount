#[cfg(feature = "system")]
use registry::{Data, Hive, Security};
use std::env;
use std::fs::File;
use std::path::PathBuf;

#[cfg(not(feature = "system"))]
fn local() -> String {
    let project_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());

    println!(
        "cargo:rustc-link-search={}",
        project_dir.join("winfsp/lib").to_string_lossy()
    );

    "--include-directory=winfsp/inc".into()
}

#[cfg(feature = "system")]
fn system() -> String {
    let winfsp_install = Hive::LocalMachine
        .open("SOFTWARE\\WOW6432Node\\WinFsp", Security::Read)
        .ok()
        .and_then(|u| u.value("InstallDir").ok())
        .expect("WinFsp installation directory not found.");
    let directory = match winfsp_install {
        Data::String(string) => string.to_string_lossy(),
        _ => panic!("unexpected install directory"),
    };

    println!("cargo:rustc-link-search={}/lib", directory);

    format!("--include-directory={}/inc", directory)
}

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // host needs to be windows
    if cfg!(feature = "docsrs") {
        println!("cargo:warning=WinFSP does not build on any operating system but Windows. This feature is meant for docs.rs only. It will not link when compiled into a binary.");
        File::create(out_dir.join("bindings.rs")).unwrap();
        return;
    }

    if !cfg!(windows) {
        panic!("WinFSP is only supported on Windows.");
    }

    #[cfg(feature = "system")]
    let link_include = system();
    #[cfg(not(feature = "system"))]
    let link_include = local();

    if cfg!(target_env = "msvc") {
        println!("cargo:rustc-link-lib=dylib=delayimp");
    }

    if cfg!(target_os = "windows") && cfg!(target_arch = "x86_64") {
        println!("cargo:rustc-link-lib=dylib=winfsp-x64");
        if cfg!(target_env = "msvc") {
            println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");
        }
    } else if cfg!(target_os = "windows") && cfg!(target_pointer_width = "32") {
        println!("cargo:rustc-link-lib=dylib=winfsp-x86");
        if cfg!(target_env = "msvc") {
            println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x86.dll");
        }
    } else if cfg!(target_arch = "aarch64") {
        println!("cargo:rustc-link-lib=dylib=winfsp-a64");
        if cfg!(target_env = "msvc") {
            println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-a64.dll");
        }
    } else {
        panic!("unsupported triple {}", env::var("TARGET").unwrap())
    }

    let bindings_path_str = out_dir.join("bindings.rs");
    if !bindings_path_str.exists() {
        let pregenerated = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("bindings.rs");
        std::fs::copy(pregenerated, &bindings_path_str)
            .expect("Unable to copy pregenerated bindings");
    }
    let _ = link_include;
}
