use super::*;
use crate::graphics::{ReShadePreset, xiris_fallback_release, xiris_install::stage_xiris_files};
use crate::util::{TestDir, build_test_zip, synthetic_pe32_with_exports};

fn test_dll() -> Vec<u8> {
    synthetic_pe32_with_exports(&[
        "CreateDXGIFactory2",
        "ReShadeVersion",
        "ReShadeCreateEffectRuntime",
    ])
}

fn wrappers(data: &Path) -> PathBuf {
    let dir = xiris_dir(data);
    fs::create_dir_all(dir.join("xiris")).unwrap();
    fs::write(dir.join("d3d8.dll"), b"renderer").unwrap();
    fs::write(dir.join("xiris/xiris-helper.exe"), b"helper").unwrap();
    dir
}

#[test]
fn setup_zip_strips_executable_and_signature_without_using_first_pk_marker() {
    let zip = build_test_zip(&[("ReShade32.dll", b"fixture", 0x0014, 0x20, None, None)]);
    let mut setup = synthetic_pe32_with_exports(&[]);
    setup.extend(b"PK\x03\x04");
    setup.extend(&zip);
    setup.extend(b"signature");
    assert_eq!(setup_zip(&setup), Some(zip.as_slice()));
    let offset = setup.len() - b"signature".len() - 6;
    setup[offset..offset + 4].fill(0xff);
    assert!(setup_zip(&setup).is_none());
    assert!(setup_zip(&zip).is_none());
}

#[test]
fn only_x86_reshade_is_accepted_and_unknown_or_edited_dxgi_files_are_never_replaced() {
    let data = TestDir::new("reshade-ownership");
    let dir = wrappers(&data);
    let src = data.join("ReShade32.dll");
    fs::write(&src, synthetic_pe32_with_exports(&["CreateDXGIFactory2"])).unwrap();
    assert!(install_xiris_reshade(&data, &src, None).is_err());
    let mut x64 = test_dll();
    x64[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
    fs::write(&src, x64).unwrap();
    assert!(install_xiris_reshade(&data, &src, None).is_err());
    assert!(!dir.join("dxgi.dll").exists());
    fs::write(&src, test_dll()).unwrap();
    let target = dir.join("DXGI.DLL");
    fs::write(&target, b"another wrapper").unwrap();
    assert!(install_xiris_reshade(&data, &src, None).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"another wrapper");

    fs::write(&target, test_dll()).unwrap();
    let digest = install_xiris_reshade(&data, &src, None).unwrap();
    // Adopting an already matching DLL must still set up a usable shader folder.
    assert!(dir.join("reshade-shaders/Shaders").is_dir());
    assert!(dir.join("reshade-shaders/Textures").is_dir());
    assert!(dir.join("ReShade.ini").is_file());
    let owned = Some(digest.as_str());
    fs::write(&target, b"player edit").unwrap();
    assert!(toggle_xiris_reshade(&data, owned).is_err());
    assert!(install_xiris_reshade(&data, &src, owned).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"player edit");
    fs::write(&target, test_dll()).unwrap();
    fs::write(dir.join("dxgi.dll.disabled"), b"backup").unwrap();
    assert!(toggle_xiris_reshade(&data, owned).is_err());
    assert_eq!(fs::read(&target).unwrap(), test_dll());
    assert_eq!(fs::read(dir.join("dxgi.dll.disabled")).unwrap(), b"backup");
}

#[test]
fn graphics_files_keep_mixed_case_player_folders_and_locked_files() {
    let data = TestDir::new("reshade-mixed");
    let dir = wrappers(&data);
    let shaders = dir.join("ReShade-Shaders");
    let presets = dir.join("ReShade-Presets");
    fs::create_dir_all(shaders.join("SHADERS")).unwrap();
    fs::create_dir(&presets).unwrap();
    fs::write(shaders.join("SHADERS/Player.fx"), b"custom").unwrap();
    fs::write(presets.join("PLAYER.ini"), b"edited").unwrap();
    let src = data.join("ReShade32.dll");
    let preset = data.join("Player.ini");
    fs::write(&src, test_dll()).unwrap();
    fs::write(&preset, b"Techniques=New").unwrap();
    let hash = install_xiris_reshade(&data, &src, None).unwrap();
    let ini = dir.join("ReShade.ini");
    let original = fs::metadata(&ini).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    fs::set_permissions(&ini, locked).unwrap();
    let apply = || apply_xiris_reshade_preset(&data, &preset, Some(&hash));
    assert!(apply().is_err());
    fs::set_permissions(&ini, original).unwrap();
    assert_eq!(fs::read_dir(&presets).unwrap().count(), 1);
    assert!(shaders.join("Textures").is_dir());
    assert_eq!(
        fs::read(shaders.join("SHADERS/Player.fx")).unwrap(),
        b"custom"
    );
    apply().unwrap();
    assert_eq!(fs::read(presets.join("PLAYER.ini")).unwrap(), b"edited");
    assert_eq!(
        fs::read(presets.join("Player (2).ini")).unwrap(),
        b"Techniques=New"
    );
    #[cfg(unix)]
    assert!(!dir.join("reshade-presets").exists() && !dir.join("reshade-shaders").exists());
}

#[cfg(unix)]
#[test]
fn reshade_choices_leave_unrelated_dg_preset_links_alone_in_xiris() {
    let data = TestDir::new("xiris-unused-preset");
    let dir = wrappers(&data);
    let src = data.join("ReShade32.dll");
    fs::write(&src, test_dll()).unwrap();
    let digest = install_xiris_reshade(&data, &src, None).unwrap();
    let outside = data.join("mine.ini");
    fs::write(&outside, "original").unwrap();
    let link = dir.join("CrystalPreset.ini");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let preset = data.join("Day.ini");
    fs::write(&preset, "Techniques=New").unwrap();
    apply_xiris_reshade_preset(&data, &preset, Some(&digest)).unwrap();
    assert_eq!(
        ReShadePreset::inspect(&dir).name.as_deref(),
        Some("Day.ini")
    );
    assert!(link.is_symlink());
    assert_eq!(fs::read(outside).unwrap(), b"original");
}

#[test]
fn graphics_files_keep_the_active_read_only_proxy() {
    let data = TestDir::new("reshade-immutable");
    let dir = wrappers(&data);
    let src = data.join("ReShade32.dll");
    fs::write(&src, test_dll()).unwrap();
    let hash = install_xiris_reshade(&data, &src, None).unwrap();
    let dll = dir.join("dxgi.dll");
    let original = fs::metadata(&dll).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    fs::set_permissions(&dll, locked).unwrap();
    let result = toggle_xiris_reshade(&data, Some(&hash));
    if dll.exists() {
        fs::set_permissions(&dll, original).unwrap();
    }
    assert!(result.is_err());
    assert_eq!(fs::read(dll).unwrap(), test_dll());
}

#[test]
fn disabled_update_and_repeated_presets_keep_player_edits_and_settings() {
    let data = TestDir::new("reshade-presets");
    let dir = wrappers(&data);
    let src = data.join("ReShade32.dll");
    fs::write(&src, test_dll()).unwrap();
    let first = install_xiris_reshade(&data, &src, None).unwrap();
    toggle_xiris_reshade(&data, Some(&first)).unwrap();
    let settings = dir.join("ReShade.ini");
    fs::write(
        &settings,
        "\u{feff}[GENERAL]\r\nEffectSearchPaths=MyEffects\r\n[INPUT]\r\nKeyOverlay=36\r\n",
    )
    .unwrap();
    let mut next = test_dll();
    next.push(7);
    fs::write(&src, &next).unwrap();
    let digest = install_xiris_reshade(&data, &src, Some(&first)).unwrap();
    assert_eq!(fs::read(dir.join("dxgi.dll.disabled")).unwrap(), next);
    assert!(!dir.join("dxgi.dll").exists());
    let preset = data.join("Daylight.ini");
    fs::write(&preset, "Techniques=Daylight").unwrap();
    apply_xiris_reshade_preset(&data, &preset, Some(&digest)).unwrap();
    let copy = dir.join("reshade-presets/Daylight.ini");
    fs::write(&copy, "Techniques=MyEdit").unwrap();
    for _ in 0..2 {
        apply_xiris_reshade_preset(&data, &preset, Some(&digest)).unwrap();
    }
    assert_eq!(fs::read_to_string(&copy).unwrap(), "Techniques=MyEdit");
    assert_eq!(
        ReShadePreset::inspect(&dir).name.as_deref(),
        Some("Daylight (2).ini")
    );
    assert_eq!(fs::read_to_string(&preset).unwrap(), "Techniques=Daylight");
    let ini = fs::read_to_string(settings).unwrap();
    assert!(ini.starts_with('\u{feff}'));
    assert_eq!(ini.matches('\n').count(), ini.matches("\r\n").count());
    assert!(ini.contains("EffectSearchPaths=MyEffects") && ini.contains("KeyOverlay=36"));
    assert_eq!(
        xiris_reshade_state(&data, Some(&digest)),
        XIrisReShadeState::Disabled
    );
}

#[test]
fn read_only_proxy_and_settings_survive_a_manual_update() {
    let data = TestDir::new("reshade-readonly");
    let dir = wrappers(&data);
    let src = data.join("ReShade32.dll");
    fs::write(&src, test_dll()).unwrap();
    let first = install_xiris_reshade(&data, &src, None).unwrap();
    let preset = data.join("Daylight.ini");
    fs::write(&preset, "Techniques=Daylight").unwrap();
    let mut next = test_dll();
    next.push(7);
    fs::write(&src, &next).unwrap();
    let dll = dir.join("dxgi.dll");
    let settings = dir.join("ReShade.ini");
    for path in [&dll, &settings] {
        let before = fs::read(path).unwrap();
        let original = fs::metadata(path).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(path, locked).unwrap();
        if path == &dll {
            assert!(install_xiris_reshade(&data, &src, Some(&first)).is_err());
        } else {
            assert!(apply_xiris_reshade_preset(&data, &preset, Some(&first)).is_err());
        }
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(fs::metadata(path).unwrap().permissions().readonly());
        fs::set_permissions(path, original).unwrap();
    }
    let digest = install_xiris_reshade(&data, &src, Some(&first)).unwrap();
    apply_xiris_reshade_preset(&data, &preset, Some(&digest)).unwrap();
    assert_eq!(
        ReShadePreset::inspect(&dir).name.as_deref(),
        Some("Daylight.ini")
    );
    assert_eq!(fs::read(&dll).unwrap(), next);
}

#[test]
fn staged_graphics_updates_refuse_a_late_edit() {
    let data = TestDir::new("reshade-late-edit");
    for name in ["ReShade.ini", "dxgi.dll.disabled", "xiris.lua"] {
        let path = data.join(name);
        fs::write(&path, b"edited in picker").unwrap();
        let result =
            replace_graphics_file(&path, b"replacement", || Ok(fs::read(&path)? == b"old"));
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"edited in picker");
    }
}

#[test]
fn xiris_updates_accept_release_data_and_preserve_reshade_cache_and_edited_addon_templates() {
    let data = TestDir::new("reshade-update");
    let dir = xiris_dir(&data);
    let unpacked = data.join("unpacked");
    let host = data.join("pol.exe");
    let addon = "windower/xiris/xiris.lua";
    let cache = "xiris/cache/shader-cache.bin";
    for sub in ["xiris/cache", "windower/xiris"] {
        fs::create_dir_all(unpacked.join(sub)).unwrap();
    }
    for name in ["d3d8.dll", "xiris/xiris-helper.exe", "dxgi.dll"] {
        fs::write(unpacked.join(name), synthetic_pe32_with_exports(&[])).unwrap();
    }
    fs::write(&host, b"host").unwrap();
    for name in [
        cache,
        addon,
        "xiris/material-labels.bin",
        "xiris/material-labels-NextHD.bin",
    ] {
        fs::write(unpacked.join(name), b"release").unwrap();
    }
    let release = xiris_fallback_release();
    stage_xiris_files(&dir, &host, &unpacked, &release).unwrap();
    assert!(!dir.join("dxgi.dll").exists());
    assert!(dir.join("xiris/material-labels.bin").is_file());
    assert!(dir.join("xiris/material-labels-NextHD.bin").is_file());
    assert!(dir.join(cache).is_file());
    // A pinned stock template stays put across a refresh and can update when unlocked.
    let template = dir.join(addon);
    let original = fs::metadata(&template).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    fs::set_permissions(&template, locked).unwrap();
    fs::write(unpacked.join(addon), b"new release").unwrap();
    stage_xiris_files(&dir, &host, &unpacked, &release).unwrap();
    assert_eq!(fs::read(&template).unwrap(), b"release");
    assert!(fs::metadata(&template).unwrap().permissions().readonly());
    assert!(!crate::graphics::xiris::xiris_addon_template_valid(
        &dir, addon
    ));
    let tool = data.join("Windower");
    let player = tool.join("addons/xiris/xiris.lua");
    fs::create_dir_all(player.parent().unwrap()).unwrap();
    fs::write(&player, b"new release").unwrap();
    let (updated, warnings) =
        crate::graphics::xiris_install::refresh_existing_xiris_addons(&dir, Some(&tool), None);
    assert!(updated.is_empty());
    assert_eq!(warnings.len(), 1);
    assert_eq!(fs::read(&player).unwrap(), b"new release");
    fs::set_permissions(&template, original).unwrap();
    stage_xiris_files(&dir, &host, &unpacked, &release).unwrap();
    assert_eq!(fs::read(&template).unwrap(), b"new release");
    assert!(crate::graphics::xiris::xiris_addon_template_valid(
        &dir, addon
    ));
    for name in [
        addon,
        cache,
        "dxgi.dll",
        "dxgi.dll.old-deadbeef",
        "ReShade.ini",
    ] {
        fs::write(dir.join(name), b"custom").unwrap();
    }
    let manifest = dir.join("xiris-manifest.json");
    let mut edited: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    edited["files"].as_array_mut().unwrap().extend([
        serde_json::json!("dxgi.dll"),
        serde_json::json!("ReShade.ini"),
    ]);
    fs::write(&manifest, serde_json::to_vec(&edited).unwrap()).unwrap();
    let profiles = [
        "lamp-places.txt",
        "vr-settings.ini",
        "xiris/settings/local.ini",
    ];
    for root in [&dir, &unpacked] {
        fs::create_dir_all(root.join("xiris/settings")).unwrap();
    }
    for name in profiles {
        fs::write(dir.join(name), b"player settings").unwrap();
        fs::write(unpacked.join(name), b"manual install").unwrap();
    }
    crate::graphics::import_xiris_from_dir(&unpacked, &data, &host, None, None).unwrap();
    assert!(!crate::graphics::xiris::xiris_addon_template_valid(
        &dir, addon
    ));
    crate::graphics::remove_xiris(&data).unwrap();
    for name in profiles {
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"player settings");
        assert_eq!(fs::read(unpacked.join(name)).unwrap(), b"manual install");
    }
    for name in [
        addon,
        cache,
        "dxgi.dll",
        "dxgi.dll.old-deadbeef",
        "ReShade.ini",
    ] {
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"custom");
    }
}

#[cfg(unix)]
#[test]
fn linked_dll_or_preset_directory_never_redirects_writes() {
    use std::os::unix::fs::symlink;
    let data = TestDir::new("reshade-links");
    let dir = wrappers(&data);
    let src = data.join("ReShade32.dll");
    fs::write(&src, test_dll()).unwrap();
    symlink(&src, dir.join("dxgi.dll")).unwrap();
    assert!(install_xiris_reshade(&data, &src, None).is_err());
    fs::remove_file(dir.join("dxgi.dll")).unwrap();
    let digest = install_xiris_reshade(&data, &src, None).unwrap();
    let preset = data.join("Daylight.ini");
    fs::write(&preset, "Techniques=Daylight").unwrap();
    let outside = data.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, dir.join("reshade-presets")).unwrap();
    assert!(apply_xiris_reshade_preset(&data, &preset, Some(&digest)).is_err());
    assert!(fs::read_dir(&outside).unwrap().next().is_none());
}
