// 把 assets/anything.ico 作为 exe 图标资源嵌入（仅 Windows 目标，调用 windres）。
// 由各 crate 的 build.rs 通过 include!("../../assets/embed_icon.rs") 复用。

use std::path::PathBuf;
use std::process::Command;

fn embed_windows_icon() {
    println!("cargo:rerun-if-changed=../../assets/anything.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = manifest.join("../../assets/anything.ico");
    let ico = ico.canonicalize().unwrap_or(ico);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let rc_path = out.join("anything_icon.rc");
    let obj_path = out.join("anything_icon.o");

    // RC 字符串里反斜杠需要转义
    let ico_str = ico.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(&rc_path, format!("1 ICON \"{ico_str}\"\n")).unwrap();

    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "windres".to_string());
    let status = Command::new(&windres)
        .arg("--input")
        .arg(&rc_path)
        .arg("--output")
        .arg(&obj_path)
        .arg("--output-format=coff")
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", obj_path.display());
        }
        Ok(s) => panic!("windres 嵌入图标失败（退出码 {s:?}）：{windres}"),
        Err(e) => println!("cargo:warning=未找到 windres（{e}），跳过 exe 图标嵌入"),
    }
}
