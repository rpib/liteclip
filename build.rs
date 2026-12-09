//! Embeds the app manifest: Common Controls v6 (modern look) + per-monitor DPI awareness.
//!
//! MinGW's gcc always links its own `default-manifest.o`, and two manifests can't be merged.
//! So we compile ours with windres under that same file name and put its folder first in
//! gcc's search path (-B): gcc then links ours instead of the default one.

use std::path::PathBuf;
use std::process::Command;

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity type="win32" name="LiteClip" version="1.5.0.0"/>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </asmv3:windowsSettings>
  </asmv3:application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
  </trustInfo>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let mf = out.join("app.manifest");
    let rc = out.join("app.rc");
    std::fs::write(&mf, MANIFEST).unwrap();
    std::fs::write(&rc, format!("1 24 \"{}\"\n", mf.display().to_string().replace('\\', "/"))).unwrap();

    let gnu = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu");
    if gnu {
        let obj = out.join("default-manifest.o");
        let ok = Command::new("windres")
            .arg("--input").arg(&rc)
            .arg("--output").arg(&obj)
            .args(["--output-format=coff", "--target=pe-x86-64"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            println!("cargo:rustc-link-arg-bins=-B{}/", out.display().to_string().replace('\\', "/"));
            return;
        }
        println!("cargo:warning=windres not found - building without app manifest");
    } else {
        // MSVC: let the linker embed it
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", mf.display());
    }
}
