use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FAYGO_DEFAULT_TOKEN");
    println!("cargo:rerun-if-env-changed=FAYGO_SING_BOX_EXE");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let src = env::var("FAYGO_SING_BOX_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/home/a/Downloads/faygo-win/sing-box.exe"));
    println!("cargo:rerun-if-changed={}", src.display());
    if !src.is_file() {
        panic!("missing Windows sing-box.exe at {}", src.display());
    }
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dst = out_dir.join("sing-box.exe.gz");
    let mut input = BufReader::new(File::open(&src).expect("open sing-box.exe"));
    let out_file = File::create(&dst).expect("create sing-box.exe.gz");
    let mut encoder = flate2::write::GzEncoder::new(out_file, flate2::Compression::default());
    io::copy(&mut input, &mut encoder).expect("compress sing-box.exe");
    let out_file = encoder.finish().expect("finish gzip");
    let _ = out_file.sync_all();
    let _ = fs::metadata(&dst).expect("stat sing-box.exe.gz");

    let manifest = out_dir.join("faygo.manifest");
    fs::write(
        &manifest,
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#,
    )
    .expect("write faygo.manifest");

    let rc = out_dir.join("faygo.rc");
    let manifest_esc = manifest.to_string_lossy().replace('\\', "/");
    fs::write(&rc, format!("1 24 \"{manifest_esc}\"\n")).expect("write faygo.rc");

    let res = out_dir.join("faygo.res");
    let status = Command::new("llvm-rc")
        .arg("/FO")
        .arg(&res)
        .arg(&rc)
        .status()
        .expect("run llvm-rc");
    if !status.success() {
        panic!("llvm-rc failed with {status}");
    }
    println!("cargo:rustc-link-arg-bin=faygo={}", res.display());
    println!("cargo:rustc-link-arg-bin=faygo=/MANIFEST:NO");
}
