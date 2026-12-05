use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ICON_REL_PATH: &str = "assets/Tunr-Icon.ico";

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const GROUP_ICON_ID: u16 = 1;
const LANG_EN_US: u16 = 0x0409;
const MEM_ICON: u16 = 0x1010; // MOVEABLE | DISCARDABLE
const MEM_GROUP_ICON: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON_REL_PATH}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"),
    );
    let icon_path = manifest_dir.join(ICON_REL_PATH);
    let ico_bytes = fs::read(&icon_path).unwrap_or_else(|err| {
        panic!("failed to read Windows icon {}: {err}", icon_path.display())
    });

    let res_bytes = compile_ico_to_res(&ico_bytes).unwrap_or_else(|err| {
        panic!("failed to compile {} into Windows .res: {err}", icon_path.display())
    });

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("tunr-icon.res");
    fs::write(&res_path, &res_bytes).unwrap_or_else(|err| {
        panic!("failed to write {}: {err}", res_path.display())
    });

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = out_dir.join("tunr-icon.o");
        match convert_res_with_windres(&res_path, &obj_path) {
            Ok(()) => {
                println!("cargo:rustc-link-arg-bin=tunr={}", obj_path.display());
            }
            Err(err) => {
                println!(
                    "cargo:warning=skipping Windows icon embedding for GNU target ({err})"
                );
            }
        }
    } else {
        // MSVC `link.exe` and `lld-link` directly accept compiled Win32 `.res` files.
        println!("cargo:rustc-link-arg-bin=tunr={}", res_path.display());
    }
}

/// Compile a Windows `.ico` file into a 32-bit Win32 `.res` binary containing
/// one `RT_ICON` resource per image and an `RT_GROUP_ICON` (ID 1) directory.
fn compile_ico_to_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if ico.len() < 6 {
        return Err("ICO file is smaller than 6-byte ICONDIR header".to_string());
    }
    let reserved = read_u16_le(ico, 0);
    let icon_type = read_u16_le(ico, 2);
    let count = read_u16_le(ico, 4);
    if reserved != 0 || icon_type != 1 {
        return Err(format!(
            "invalid ICO header (reserved={reserved}, type={icon_type})"
        ));
    }
    if count == 0 {
        return Err("ICO file contains no icon images".to_string());
    }

    let dir_end = 6usize
        .checked_add(usize::from(count) * 16)
        .ok_or_else(|| "ICO directory size overflow".to_string())?;
    if ico.len() < dir_end {
        return Err(format!(
            "ICO file truncated: expected at least {dir_end} bytes for directory, got {}",
            ico.len()
        ));
    }

    let mut res = Vec::with_capacity(ico.len() + 128);

    // 32-byte empty header required at the start of every 32-bit `.res` file.
    write_res_record(&mut res, 0, 0, 0, 0, &[]);

    // GRPICONDIR (6 bytes) + count * GRPICONDIRENTRY (14 bytes each).
    let mut group_data = Vec::with_capacity(6 + usize::from(count) * 14);
    group_data.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_data.extend_from_slice(&1u16.to_le_bytes()); // idType (1 = icon)
    group_data.extend_from_slice(&count.to_le_bytes()); // idCount

    for idx in 0..count {
        let entry_offset = 6 + usize::from(idx) * 16;
        let entry = &ico[entry_offset..entry_offset + 16];
        let bytes_in_res = read_u32_le(entry, 8) as usize;
        let image_offset = read_u32_le(entry, 12) as usize;
        let image_end = image_offset
            .checked_add(bytes_in_res)
            .ok_or_else(|| format!("ICO entry {idx} range overflow"))?;
        if image_end > ico.len() {
            return Err(format!(
                "ICO entry {idx} out of bounds ({image_offset}..{image_end} > {})",
                ico.len()
            ));
        }

        let icon_id = idx
            .checked_add(1)
            .ok_or_else(|| "too many icon entries for 16-bit resource ID".to_string())?;
        let image_bytes = &ico[image_offset..image_end];

        write_res_record(&mut res, RT_ICON, icon_id, MEM_ICON, LANG_EN_US, image_bytes);

        // GRPICONDIRENTRY shares the first 12 bytes of ICONDIRENTRY, followed by `nId: u16`.
        group_data.extend_from_slice(&entry[..12]);
        group_data.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_record(
        &mut res,
        RT_GROUP_ICON,
        GROUP_ICON_ID,
        MEM_GROUP_ICON,
        LANG_EN_US,
        &group_data,
    );

    Ok(res)
}

fn write_res_record(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    let data_size = u32::try_from(data.len()).expect("resource payload exceeds u32::MAX");
    const HEADER_SIZE: u32 = 32;

    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&HEADER_SIZE.to_le_bytes());
    // Type ordinal: 0xFFFF followed by 16-bit ID
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    // Name ordinal: 0xFFFF followed by 16-bit ID
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);

    // Every resource record must be 4-byte aligned.
    let pad = (4 - (data.len() % 4)) % 4;
    out.extend(std::iter::repeat_n(0u8, pad));
}

fn convert_res_with_windres(res_path: &Path, obj_path: &Path) -> Result<(), String> {
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let prefixed = match target_arch.as_str() {
        "x86_64" => Some("x86_64-w64-mingw32-windres"),
        "x86" => Some("i686-w64-mingw32-windres"),
        "aarch64" => Some("aarch64-w64-mingw32-windres"),
        _ => None,
    };

    let mut candidates = Vec::new();
    if let Some(tool) = prefixed {
        candidates.push(tool);
    }
    candidates.push("llvm-windres");
    candidates.push("windres");

    let mut last_err = String::from("no windres tool found");
    for tool in candidates {
        let status = Command::new(tool)
            .args(["-J", "res", "-O", "coff", "-i"])
            .arg(res_path)
            .arg("-o")
            .arg(obj_path)
            .status();
        match status {
            Ok(s) if s.success() => return Ok(()),
            Ok(s) => last_err = format!("{tool} exited with {s}"),
            Err(err) => last_err = format!("{tool}: {err}"),
        }
    }
    Err(last_err)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}
