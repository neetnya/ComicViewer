use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_MANIFEST: u16 = 24;
const IDI_APP_ICON: u16 = 1;

fn main() {
    println!("cargo:rerun-if-changed=ComicViewer.ico");
    println!("cargo:rerun-if-changed=app.manifest");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let ico_path = manifest_dir.join("ComicViewer.ico");
    let app_manifest_path = manifest_dir.join("app.manifest");

    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", ico_path.display()));
    let manifest_bytes = fs::read(&app_manifest_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", app_manifest_path.display()));

    let res_bytes = build_win32_res(&ico_bytes, &manifest_bytes);
    let res_path = out_dir.join("ComicViewer.res");
    fs::write(&res_path, &res_bytes)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", res_path.display()));

    // MSVC link.exe 原生支持直接链接 .res 文件（内部自动调用 cvtres），零第三方构建依赖
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=ComicViewer={}", res_path.display());
    }
}

/// 生成标准 Win32 `.res` 二进制资源文件（内嵌全分辨率图标组与 PerMonitorV2 清单）。
fn build_win32_res(ico: &[u8], manifest: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "ComicViewer.ico header too short");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(
        reserved == 0 && ico_type == 1 && count > 0,
        "invalid ICO header"
    );
    assert!(
        ico.len() >= 6 + count * 16,
        "ComicViewer.ico directory truncated"
    );

    let mut out = Vec::with_capacity(ico.len() + manifest.len() + 1024);

    // 1. 标准 32 字节 .res 文件魔数空头
    push_res_entry(&mut out, 0, 0, 0, &[]);

    // 2. 逐条写入 RT_ICON，并组装 RT_GROUP_ICON 目录
    let mut grp_dir = Vec::with_capacity(6 + count * 14);
    grp_dir.extend_from_slice(&0u16.to_le_bytes());
    grp_dir.extend_from_slice(&1u16.to_le_bytes());
    grp_dir.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let dir_off = 6 + i * 16;
        let bytes_in_res = u32::from_le_bytes([
            ico[dir_off + 8],
            ico[dir_off + 9],
            ico[dir_off + 10],
            ico[dir_off + 11],
        ]) as usize;
        let image_offset = u32::from_le_bytes([
            ico[dir_off + 12],
            ico[dir_off + 13],
            ico[dir_off + 14],
            ico[dir_off + 15],
        ]) as usize;
        let end = image_offset
            .checked_add(bytes_in_res)
            .expect("ICO entry offset overflow");
        assert!(end <= ico.len(), "ICO entry {i} out of bounds");

        let icon_id = (i + 1) as u16;
        push_res_entry(&mut out, RT_ICON, icon_id, 0x1010, &ico[image_offset..end]);

        // GRPICONDIRENTRY = ICONDIRENTRY 前 12 字节 + u16 nID
        grp_dir.extend_from_slice(&ico[dir_off..dir_off + 12]);
        grp_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // 3. 写入 RT_GROUP_ICON (ID = 1 -> Explorer 索引 0，匹配 file_assoc.rs 的 "{exe},0")
    push_res_entry(&mut out, RT_GROUP_ICON, IDI_APP_ICON, 0x1030, &grp_dir);

    // 4. 写入 RT_MANIFEST (ID = 1 -> PerMonitorV2 高 DPI 与 asInvoker 清单)
    push_res_entry(&mut out, RT_MANIFEST, 1, 0x0030, manifest);

    out
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, mem_flags: u16, data: &[u8]) {
    let data_size = data.len() as u32;
    let header_size: u32 = 32;

    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    // TYPE (numeric ID: 0xFFFF + id)
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    // NAME (numeric ID: 0xFFFF + id)
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    // DataVersion, MemoryFlags, LanguageId (LANG_NEUTRAL), Version, Characteristics
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}
