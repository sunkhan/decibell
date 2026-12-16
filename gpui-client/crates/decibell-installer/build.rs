//! Embeds the Decibell icon, version info, and Per-Monitor V2 DPI + `asInvoker` application
//! manifest into `decibell-setup.exe` on Windows as a raw `.res` file (no `rc.exe` or `mt.exe`).

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let version_file = manifest_dir.join("../../VERSION");
    println!("cargo::rerun-if-changed={}", version_file.display());
    let version = std::fs::read_to_string(&version_file)
        .unwrap_or_else(|_| "0.0.0".into())
        .trim()
        .to_string();
    println!("cargo::rustc-env=DECIBELL_INSTALLER_VERSION={version}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let icon_path = manifest_dir.join("../../../electron-client/resources/icon.ico");
    println!("cargo::rerun-if-changed={}", icon_path.display());
    let ico = std::fs::read(&icon_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", icon_path.display()));

    let mut numbers = [0u16; 4];
    for (slot, part) in numbers
        .iter_mut()
        .zip(version.split(['-', '+']).next().unwrap_or("").split('.'))
    {
        *slot = part.parse().unwrap_or(0);
    }

    let res = build_resource_file(&ico, &version, numbers, MANIFEST_XML.as_bytes())
        .unwrap_or_else(|e| panic!("failed to build installer .res: {e}"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("decibell-setup.res");
    std::fs::write(&out, res).unwrap_or_else(|e| panic!("failed to write {}: {e}", out.display()));
    println!("cargo::rustc-link-arg-bin=decibell-setup={}", out.display());
}

const MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Decibell.Setup" version="1.0.0.0" processorArchitecture="*"/>
  <description>Decibell Setup</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
</assembly>
"#;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
const LANGUAGE: u16 = 0x0409;
const ICON_FLAGS: u16 = 0x1010;
const FLAGS: u16 = 0x0030;

fn build_resource_file(
    ico: &[u8],
    version_text: &str,
    numbers: [u16; 4],
    manifest: &[u8],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    entry(&mut out, 0, 0, 0, 0, &[]);

    let images = icon_images(ico)?;
    let mut group = Vec::new();
    group.extend(0u16.to_le_bytes());
    group.extend(1u16.to_le_bytes());
    group.extend((images.len() as u16).to_le_bytes());
    for (i, image) in images.iter().enumerate() {
        let id = i as u16 + 1;
        entry(&mut out, RT_ICON, id, ICON_FLAGS, LANGUAGE, image.data);
        group.extend_from_slice(&image.directory[..12]);
        group.extend(id.to_le_bytes());
    }
    entry(&mut out, RT_GROUP_ICON, 1, ICON_FLAGS, LANGUAGE, &group);
    entry(
        &mut out,
        RT_VERSION,
        1,
        FLAGS,
        LANGUAGE,
        &version_info(version_text, numbers),
    );
    entry(&mut out, RT_MANIFEST, 1, FLAGS, LANGUAGE, manifest);
    Ok(out)
}

fn entry(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, language: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    out.extend(0xFFFFu16.to_le_bytes());
    out.extend(kind.to_le_bytes());
    out.extend(0xFFFFu16.to_le_bytes());
    out.extend(name.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend(language.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend_from_slice(data);
    pad(out);
}

fn pad(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

struct IconImage<'a> {
    directory: &'a [u8],
    data: &'a [u8],
}

fn icon_images(ico: &[u8]) -> Result<Vec<IconImage<'_>>, String> {
    let u16_at = |at: usize| ico.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |at: usize| ico.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if u16_at(0) != Some(0) || u16_at(2) != Some(1) {
        return Err("not an .ico file".into());
    }
    let count = u16_at(4).ok_or("truncated .ico")? as usize;
    (0..count)
        .map(|i| {
            let at = 6 + i * 16;
            let directory = ico.get(at..at + 16).ok_or("truncated .ico directory")?;
            let size = u32_at(at + 8).ok_or("truncated .ico")? as usize;
            let offset = u32_at(at + 12).ok_or("truncated .ico")? as usize;
            let data = ico.get(offset..offset + size).ok_or("an .ico image past the end")?;
            Ok(IconImage { directory, data })
        })
        .collect()
}

fn version_info(text: &str, numbers: [u16; 4]) -> Vec<u8> {
    let [a, b, c, d] = numbers.map(u32::from);
    let mut fixed = Vec::new();
    for value in [
        0xFEEF_04BD,
        0x0001_0000,
        (a << 16) | b,
        (c << 16) | d,
        (a << 16) | b,
        (c << 16) | d,
        0x3F,
        0,
        0x0004_0004,
        1,
        0,
        0,
        0,
    ] {
        fixed.extend(u32::to_le_bytes(value));
    }
    let strings = [
        ("CompanyName", "Decibell"),
        ("FileDescription", "Decibell Setup"),
        ("FileVersion", text),
        ("InternalName", "decibell-setup"),
        ("LegalCopyright", "Copyright \u{a9} 2026 Decibell"),
        ("OriginalFilename", "Decibell-Setup.exe"),
        ("ProductName", "Decibell"),
        ("ProductVersion", text),
    ];
    let table = node(
        "040904B0",
        Value::None,
        1,
        &strings
            .iter()
            .map(|(k, v)| node(k, Value::Text(v), 1, &[]))
            .collect::<Vec<_>>(),
    );
    let string_file_info = node("StringFileInfo", Value::None, 1, &[table]);
    let translation = node("Translation", Value::Binary(&[0x09, 0x04, 0xB0, 0x04]), 0, &[]);
    let var_file_info = node("VarFileInfo", Value::None, 1, &[translation]);
    node("VS_VERSION_INFO", Value::Binary(&fixed), 0, &[string_file_info, var_file_info])
}

enum Value<'a> {
    None,
    Binary(&'a [u8]),
    Text(&'a str),
}

fn node(key: &str, value: Value, kind: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0u8; 6];
    for unit in key.encode_utf16().chain([0]) {
        out.extend(unit.to_le_bytes());
    }
    pad(&mut out);
    let value_length = match value {
        Value::None => 0,
        Value::Binary(bytes) => {
            out.extend_from_slice(bytes);
            bytes.len()
        }
        Value::Text(text) => {
            let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
            for unit in &units {
                out.extend(unit.to_le_bytes());
            }
            units.len()
        }
    };
    for child in children {
        pad(&mut out);
        out.extend_from_slice(child);
    }
    let length = out.len() as u16;
    out[0..2].copy_from_slice(&length.to_le_bytes());
    out[2..4].copy_from_slice(&(value_length as u16).to_le_bytes());
    out[4..6].copy_from_slice(&kind.to_le_bytes());
    out
}
