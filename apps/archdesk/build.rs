//! Embeds the Windows resources into ArchDesk.exe (ROADMAP M0, ARCHITECTURE §10):
//! application manifest (Per-Monitor-V2 DPI, Common Controls v6, asInvoker,
//! Windows 10 compatibility), version resource with meaningful
//! CompanyName/ProductName (helps with AV heuristics), and the icon.
//! The .rc and manifest are generated so the version always matches Cargo.toml.

use std::fmt::Write as _;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=res/archdesk.ico");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Windows N/KN editions ship without Media Foundation: delay-load it so
        // the exe still starts there (tile codec only). See MfGuard::start.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:mfplat.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
        // Implicit and delay-loaded imports are resolved from System32 only
        // (LOAD_LIBRARY_SEARCH_SYSTEM32), security review M5.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let version = std::env::var("CARGO_PKG_VERSION").expect("version");
    let mut parts: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    parts.resize(4, 0);
    let (a, b, c, d) = (parts[0], parts[1], parts[2], parts[3]);

    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity type="win32" name="ArchDesk.ArchDesk" version="{a}.{b}.{c}.{d}" processorArchitecture="amd64"/>
  <description>ArchDesk remote desktop</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#
    );
    let manifest_path = out.join("ArchDesk.exe.manifest");
    std::fs::write(&manifest_path, manifest).expect("write manifest");

    let esc = |p: &PathBuf| p.display().to_string().replace('\\', "\\\\");
    let icon = manifest_dir.join("res").join("archdesk.ico");
    let mut rc = String::new();
    // Numeric constants instead of <winver.h>, so rc.exe needs no SDK include path.
    let _ = writeln!(rc, "1 ICON \"{}\"", esc(&icon));
    let _ = writeln!(rc, "1 24 \"{}\"", esc(&manifest_path));
    let _ = write!(
        rc,
        r#"1 VERSIONINFO
FILEVERSION {a},{b},{c},{d}
PRODUCTVERSION {a},{b},{c},{d}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "ArchDesk Project"
      VALUE "FileDescription", "ArchDesk remote desktop"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "ArchDesk"
      VALUE "LegalCopyright", "Copyright (C) ArchDesk Project"
      VALUE "OriginalFilename", "ArchDesk.exe"
      VALUE "ProductName", "ArchDesk"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let rc_path = out.join("archdesk.rc");
    std::fs::write(&rc_path, rc).expect("write rc");
    embed_resource::compile(&rc_path, embed_resource::NONE)
        .manifest_required()
        .expect("embedding Windows resources failed (rc.exe from the Windows SDK is required)");
}
