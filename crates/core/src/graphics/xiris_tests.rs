use super::xiris::*;
use super::xiris_install::*;
use super::*;

    
    use super::tests::fake_pe_bytes_tagged;
    use crate::util::TestDir;

    fn fake_pe_bytes() -> Vec<u8> {
        fake_pe_bytes_tagged(b"")
    }

    #[test]
    fn parses_xiris_github_release_json_and_compares_versions() {
        let sample = r#"{
            "tag_name": "v1.0.4",
            "html_url": "https://github.com/KraturLabs/XIris/releases/tag/v1.0.4",
            "assets": [
                {
                    "name": "XIris-VR-1.0.4.zip",
                    "size": 9999,
                    "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "browser_download_url": "https://github.com/KraturLabs/XIris/releases/download/v1.0.4/XIris-VR-1.0.4.zip"
                },
                {
                    "name": "XIris-1.0.4.zip",
                    "size": 114000000,
                    "digest": "sha256:8604b69dc18c6d80f06a4ce7744954b211b9a3f709d7ca07278d9cd491798fc9",
                    "browser_download_url": "https://github.com/KraturLabs/XIris/releases/download/v1.0.4/XIris-1.0.4.zip"
                }
            ]
        }"#;
        let info = parse_xiris_release_json(sample).unwrap();
        assert_eq!(info.tag, "v1.0.4");
        assert_eq!(info.asset_name, "XIris-1.0.4.zip");
        assert_eq!(info.size, 114_000_000);
        assert_eq!(
            info.sha256.as_deref(),
            Some("8604b69dc18c6d80f06a4ce7744954b211b9a3f709d7ca07278d9cd491798fc9")
        );

        let evil = sample.replace(
            "https://github.com/KraturLabs/XIris/",
            "https://evil.example/XIris/",
        );
        assert!(parse_xiris_release_json(&evil).is_err());

        let mut dotdot = info.clone();
        dotdot.download_url =
            "https://github.com/KraturLabs/XIris/releases/download/../../Attacker/Repo/XIris-1.0.4.zip"
                .into();
        assert!(validate_xiris_release(&dotdot).is_err());

        let mut bad_asset = info.clone();
        bad_asset.asset_name = "../XIris-1.0.4.zip".into();
        assert!(validate_xiris_release(&bad_asset).is_err());

        let mut missing_sha = info;
        missing_sha.sha256 = None;
        assert!(validate_xiris_release(&missing_sha).is_err());

        assert!(is_xiris_release_newer("v1.0.3", "v1.0.4"));
        assert!(is_xiris_release_newer("v1.0.9", "v1.0.10"));
        assert!(is_xiris_release_newer("v1.0.4-rc1", "v1.0.4"));
        assert!(!is_xiris_release_newer("v1.0.3", "v1.0.3"));
        assert!(!is_xiris_release_newer("v1.0.4", "v1.0.3"));
    }

    /// Stand in for the recorded hashes of a verified release in synthetic addon fixtures.
    pub(crate) fn record_stock_templates(dir: &Path) {
        let mut hashes = std::collections::BTreeMap::new();
        for sub in ["addons/xiris", "windower/xiris"] {
            for entry in fs::read_dir(dir.join(sub)).unwrap() {
                let file = entry.unwrap().path();
                let key = normalize_manifest_rel(file.strip_prefix(dir).unwrap());
                hashes.insert(key, crate::util::sha256_file_hex(&file).unwrap());
            }
        }
        let manifest = XIrisManifest {
            version: "test".into(),
            asset_name: "test.zip".into(),
            sha256: Some("a".repeat(64)),
            files: hashes.keys().cloned().collect(),
            addon_sha256: hashes,
            linux_sha256: Default::default(),
        };
        fs::write(dir.join("xiris-manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
    }

    #[test]
    fn imported_player_templates_are_never_claimed_by_a_later_release() {
        let root = TestDir::new("xiris-manual-templates");
        let host = root.join("host.exe");
        fs::write(&host, fake_pe_bytes()).unwrap();
        let source = root.join("source");
        let wrapper = xiris_dir(&root);
        let windower = root.join("Windower");
        let ashita = root.join("Ashita");
        let paths = [("windower/xiris/xiris.lua", &windower), ("addons/xiris/xiris.lua", &ashita)];
        let other = root.join("official");
        for dir in [&source, &other] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("d3d8.dll"), fake_pe_bytes()).unwrap();
            fs::write(dir.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
        }
        for (rel, tool) in paths {
            for file in [source.join(rel), tool.join("addons/xiris/xiris.lua")] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, b"-- edited before import").unwrap();
            }
            fs::create_dir_all(other.join(rel).parent().unwrap()).unwrap();
            fs::write(other.join(rel), b"-- upstream update").unwrap();
            assert!(!xiris_addon_template_valid(&source, rel));
        }
        let imported = import_xiris_from_dir(&source, &root, &host, Some(&windower), Some(&ashita)).unwrap();
        assert_eq!(imported.addon_warnings.len(), 2);
        for (rel, tool) in paths {
            assert!(!xiris_addon_template_valid(&wrapper, rel));
            assert!(!tool.join("addons/xiris/.crystal-addon-files.json").exists());
        }
        let fresh = root.join("fresh");
        fs::create_dir(&fresh).unwrap();
        assert!(install_xiris_addons(&root, Some(&fresh), None).is_err());
        assert!(!fresh.join("addons").exists());
        stage_xiris_files(&wrapper, &host, &other, &xiris_fallback_release()).unwrap();
        let (changed, warnings) = refresh_existing_xiris_addons(&wrapper, Some(&windower), Some(&ashita));
        assert!(changed.is_empty());
        assert_eq!(warnings.len(), 2);
        remove_xiris(&root).unwrap();
        for (rel, tool) in paths {
            for file in [source.join(rel), wrapper.join(rel), tool.join("addons/xiris/xiris.lua")] {
                assert_eq!(fs::read(file).unwrap(), b"-- edited before import");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mixed_case_manual_drop_syncs_both_linux_shims_and_can_be_removed() {
        let root = TestDir::new("xiris-direct-case");
        let dir = xiris_dir(&root);
        fs::create_dir_all(dir.join("XIris")).unwrap();
        fs::write(dir.join("D3D8.DLL"), fake_pe_bytes()).unwrap();
        fs::write(dir.join("XIris/XIris-Helper.exe"), fake_pe_bytes()).unwrap();
        let host = root.join("host.exe");
        fs::write(&host, fake_pe_bytes()).unwrap();
        assert!(xiris_installed(&dir));
        sync_xiris_host(&dir, &host).unwrap();
        if !XIRIS_LINUX_D3D12_SHIM32.is_empty() && !XIRIS_LINUX_D3D12_SHIM64.is_empty() {
            assert_eq!(fs::read(dir.join("d3d12.dll")).unwrap(), XIRIS_LINUX_D3D12_SHIM32);
            assert_eq!(fs::read(dir.join("XIris/d3d12.dll")).unwrap(), XIRIS_LINUX_D3D12_SHIM64);
        }
        let update = root.join("released");
        fs::create_dir_all(update.join("xiris")).unwrap();
        let new_dll = fake_pe_bytes_tagged(b"updated");
        fs::write(update.join("d3d8.dll"), &new_dll).unwrap();
        fs::write(update.join("xiris/xiris-helper.exe"), fake_pe_bytes()).unwrap();
        stage_xiris_files(&dir, &host, &update, &xiris_fallback_release()).unwrap();
        assert!(!dir.join("d3d8.dll").exists());
        assert!(!dir.join("xiris").exists());
        assert_eq!(fs::read(dir.join("D3D8.DLL")).unwrap(), new_dll);
        remove_xiris(&root).unwrap();
        assert!(!xiris_installed(&dir));
        assert!(!dir.join("D3D8.DLL").exists());
        assert!(!dir.join("XIris/XIris-Helper.exe").exists());
        assert!(!dir.join("XIris/d3d12.dll").exists());
    }

    #[test]
    fn xiris_addons_keep_local_edits_on_refresh_and_manual_install() {
        let root = TestDir::new("xiris-protected-addons");
        let dir = xiris_dir(&root);
        let windower = root.join("Windower");
        let ashita = root.join("Ashita");
        let local = windower.join("Addons/XIris");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&ashita).unwrap();
        for path in ["windower/xiris", "addons/xiris"] {
            fs::create_dir_all(dir.join(path)).unwrap();
            fs::write(dir.join(path).join("xiris.lua"), "stock v1").unwrap();
            fs::write(dir.join(path).join("helper.lua"), "helper v1").unwrap();
        }
        fs::write(dir.join("d3d8.dll"), fake_pe_bytes()).unwrap();
        fs::write(dir.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
        record_stock_templates(&dir);
        assert!(refresh_existing_xiris_addons(&dir, Some(&windower), Some(&ashita)).0.is_empty());
        assert!(!local.join("xiris.lua").exists());
        #[cfg(target_os = "linux")]
        {
            fs::create_dir(windower.join("Addons/xiris")).unwrap();
            let conflict = install_xiris_addons(&root, Some(&windower), None).unwrap_err();
            assert_eq!(conflict.kind(), io::ErrorKind::AlreadyExists);
            assert!(!windower.join("Addons/xiris/xiris.lua").exists());
            fs::remove_dir(windower.join("Addons/xiris")).unwrap();
        }
        install_xiris_addons(&root, Some(&windower), Some(&ashita)).unwrap();
        fs::write(local.join("helper.lua"), "edited by player").unwrap();
        for path in ["windower/xiris", "addons/xiris"] {
            fs::write(dir.join(path).join("xiris.lua"), "stock v2").unwrap();
            fs::write(dir.join(path).join("helper.lua"), "helper v2").unwrap();
            fs::write(dir.join(path).join("new.lua"), "new helper").unwrap();
        }
        record_stock_templates(&dir);
        let (refreshed, warnings) = refresh_existing_xiris_addons(&dir, Some(&windower), Some(&ashita));
        assert_eq!(refreshed, ["Ashita v4"]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Windower 4") && warnings[0].contains("helper.lua"));
        assert_eq!(
            install_xiris_addons(&root, Some(&windower), None).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(xiris_addon_status(Some(&windower), None).windower_installed);
        assert_eq!(fs::read(local.join("xiris.lua")).unwrap(), b"stock v1");
        assert_eq!(fs::read(local.join("helper.lua")).unwrap(), b"edited by player");
        assert!(!local.join("new.lua").exists());
        assert_eq!(fs::read(ashita.join("addons/xiris/xiris.lua")).unwrap(), b"stock v2");
        assert!(refresh_existing_xiris_addons(&dir, None, Some(&ashita)).0.is_empty());
        #[cfg(not(windows))]
        assert!(!windower.join("addons").exists());
    }

    #[cfg(not(windows))]
    #[test]
    fn xiris_respects_a_custom_d3d12_pair_on_launch_update_and_removal() {
        for custom in ["D3D12.DLL", "xiris/D3D12.DLL"] {
            let root = TestDir::new("xiris-custom-runtime");
            let dir = xiris_dir(&root);
            let host = root.join("pol.exe");
            let src = root.join("fresh");
            fs::write(&host, b"new host").unwrap();
            fs::create_dir_all(src.join("xiris")).unwrap();
            fs::write(src.join("d3d8.dll"), fake_pe_bytes()).unwrap();
            fs::write(src.join("xiris/xiris-helper.exe"), fake_pe_bytes()).unwrap();
            fs::create_dir_all(dir.join("xiris")).unwrap();
            fs::write(dir.join(custom), b"player runtime").unwrap();
            let verify = || {
                assert_eq!(fs::read(dir.join(custom)).unwrap(), b"player runtime");
                assert!(!dir.join("d3d12.dll").exists());
                assert!(!dir.join("xiris/d3d12.dll").exists());
            };
            stage_xiris_files(&dir, &host, &src, &xiris_fallback_release()).unwrap();
            verify();
            let synced = sync_xiris_host(&dir, &host).unwrap();
            assert_eq!(fs::read(synced).unwrap(), b"new host");
            verify();
            remove_xiris(&root).unwrap();
            verify();
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn legacy_upgrade_prunes_only_unchanged_copies_and_keeps_colliding_logs() {
        let root = TestDir::new("xiris-legacy-data");
        let dir = xiris_dir(&root);
        let host = root.join("pol.exe");
        fs::write(&host, b"host").unwrap();
        let legacy = root.join("old");
        let fresh = root.join("fresh");
        for src in [&legacy, &fresh] {
            fs::create_dir_all(src).unwrap();
            fs::write(src.join("d3d8.dll"), fake_pe_bytes()).unwrap();
        }
        fs::write(legacy.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(legacy.join("dxil.dll"), fake_pe_bytes()).unwrap();
        fs::create_dir(fresh.join("xiris")).unwrap();
        fs::write(fresh.join("xiris/xiris-helper.exe"), fake_pe_bytes()).unwrap();
        let update = |src| stage_xiris_files(&dir, &host, src, &xiris_fallback_release()).unwrap();
        update(&legacy);
        let helper = dir.join("linux-helper");
        fs::create_dir_all(&helper).unwrap();
        let exe = helper.join("xiris-helper.exe");
        if exe.exists() {
            let permissions = fs::metadata(&exe).unwrap().permissions();
            let mut locked = permissions.clone();
            locked.set_readonly(true);
            fs::set_permissions(&exe, locked).unwrap();
            let new_helper = fake_pe_bytes_tagged(b"next helper");
            fs::write(legacy.join("xiris-helper.exe"), &new_helper).unwrap();
            update(&legacy);
            assert_eq!(fs::read(&exe).unwrap(), fake_pe_bytes());
            assert!(fs::metadata(&exe).unwrap().permissions().readonly());
            fs::set_permissions(&exe, permissions).unwrap();
            update(&legacy);
            assert_eq!(fs::read(&exe).unwrap(), new_helper);
        }
        if helper.join("dxil.dll").exists() {
            fs::remove_file(helper.join("dxil.dll")).unwrap();
        }
        let player = [
            ("linux-helper/dxil.dll", "edited copy"),
            ("linux-helper/custom.dll", "manual install"),
            ("linux-helper/MyPreset.ini", "preset"),
            ("linux-helper/game.log", "old"),
            ("game.log", "current"),
        ];
        for (rel, text) in player {
            fs::write(dir.join(rel), text).unwrap();
        }
        let verify = || {
            for (rel, text) in player {
                assert_eq!(fs::read_to_string(dir.join(rel)).unwrap(), text);
            }
        };
        update(&legacy);
        verify();
        update(&fresh);
        verify();
        assert!(!helper.join("xiris-helper.exe").exists());
        sync_xiris_host(&dir, &host).unwrap();
        verify();
        remove_xiris(&root).unwrap();
        verify();
    }

    #[test]
    fn xiris_staging_updates_prunes_stale_dlls_blocks_sidecars_refreshes_addons_and_preserves_logs() {
        let root = TestDir::new("xiris");
        let data_dir = root.join("data");
        let host_v1 = root.join("pol_v1.exe");
        let host_v2 = root.join("pol_v2.exe");
        fs::write(&host_v1, b"host-v1").unwrap();
        fs::write(&host_v2, b"host-v2").unwrap();

        let unpacked_v1 = root.join("unpacked_v1");
        fs::create_dir_all(unpacked_v1.join("addons/xiris")).unwrap();
        fs::create_dir_all(unpacked_v1.join("windower/xiris")).unwrap();
        fs::create_dir_all(unpacked_v1.join("licenses")).unwrap();
        let fsr_v1 = fake_pe_bytes_tagged(b"fsr-v1");
        let fsr_v2 = fake_pe_bytes_tagged(b"fsr-v2");
        let dlssg_v1 = fake_pe_bytes_tagged(b"dlssg-v1");
        fs::write(unpacked_v1.join("d3d8.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v1.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v1.join("amd_fidelityfx_loader_dx12.dll"), &fsr_v1).unwrap();
        fs::write(unpacked_v1.join("nvngx_dlssg.dll"), &dlssg_v1).unwrap();
        fs::write(unpacked_v1.join("version.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v1.join("evil.bat"), b"@echo pwn").unwrap();
        fs::write(unpacked_v1.join("addons/xiris/xiris.lua"), b"-- ashita v1").unwrap();
        fs::write(unpacked_v1.join("windower/xiris/xiris.lua"), b"-- windower v1").unwrap();
        fs::write(unpacked_v1.join("licenses/LICENSING.md"), b"GPL-3.0").unwrap();

        let dir = xiris_dir(&data_dir);
        let mut rel_v1 = xiris_fallback_release();
        rel_v1.tag = "v1.0.3".into();
        rel_v1.asset_name = "XIris-1.0.3.zip".into();
        stage_xiris_files(&dir, &host_v1, &unpacked_v1, &rel_v1).unwrap();
        assert!(xiris_installed(&dir));
        assert_eq!(xiris_installed_version(&data_dir).as_deref(), Some("v1.0.3"));
        assert!(dir.join("nvngx_dlssg.dll").is_file());
        assert!(
            !dir.join("version.dll").exists(),
            "unallowlisted sidecar DLL must be blocked"
        );
        assert!(
            !dir.join("evil.bat").exists(),
            "unallowlisted script must be blocked"
        );
        #[cfg(not(target_os = "windows"))]
        if !XIRIS_LINUX_D3D12_SHIM32.is_empty() && !XIRIS_LINUX_D3D12_SHIM64.is_empty() {
            assert!(dir.join("d3d12.dll").is_file());
            assert!(dir.join("linux-helper/d3d12.dll").is_file());
            assert!(dir.join("linux-helper/xiris-helper.exe").is_file());
            assert!(dir.join("linux-helper/amd_fidelityfx_loader_dx12.dll").is_file());
            assert!(dir.join("linux-helper/nvngx_dlssg.dll").is_file());
            assert!(!dir.join("linux-helper/version.dll").exists());
        }

        let windower_dir = root.join("Windower4");
        let ashita_dir = root.join("Ashita4");
        fs::create_dir_all(windower_dir.join("addons/xiris/data")).unwrap();
        fs::write(windower_dir.join("addons/xiris/data/settings.txt"), b"preset=2\n").unwrap();
        fs::create_dir_all(ashita_dir.join("config/addons/xiris")).unwrap();
        fs::write(ashita_dir.join("config/addons/xiris/settings.txt"), b"preset=3\n").unwrap();

        let installed =
            install_xiris_addons(&data_dir, Some(&windower_dir), Some(&ashita_dir)).unwrap();
        assert_eq!(
            installed,
            vec![
                "Windower 4 (//xiris)".to_string(),
                "Ashita v4 (/xiris)".to_string(),
            ]
        );
        let status = xiris_addon_status(Some(&windower_dir), Some(&ashita_dir));
        assert!(status.windower_installed && status.ashita_installed);

        fs::write(dir.join("xiris.log"), b"runtime log").unwrap();
        fs::write(dir.join("shader-cache.bin"), b"cached shaders").unwrap();
        fs::create_dir_all(dir.join("linux-helper")).unwrap();
        fs::write(dir.join("linux-helper/xiris-helper.log"), b"helper dxr log").unwrap();

        let unpacked_v2 = root.join("unpacked_v2/XIris-1.0.4");
        fs::create_dir_all(unpacked_v2.join("addons/xiris")).unwrap();
        fs::create_dir_all(unpacked_v2.join("windower/xiris")).unwrap();
        fs::write(unpacked_v2.join("d3d8.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v2.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v2.join("amd_fidelityfx_loader_dx12.dll"), &fsr_v2).unwrap();
        fs::write(unpacked_v2.join("addons/xiris/xiris.lua"), b"-- ashita v2").unwrap();
        fs::write(unpacked_v2.join("windower/xiris/xiris.lua"), b"-- windower v2").unwrap();

        let mut rel_v2 = rel_v1;
        rel_v2.tag = "v1.0.4".into();
        rel_v2.asset_name = "XIris-1.0.4.zip".into();
        stage_xiris_files(&dir, &host_v2, &root.join("unpacked_v2"), &rel_v2).unwrap();
        let (refreshed, warnings) = refresh_existing_xiris_addons(&dir, Some(&windower_dir), Some(&ashita_dir));
        assert_eq!(refreshed, vec!["Windower 4", "Ashita v4"]);
        assert!(warnings.is_empty());

        assert_eq!(xiris_installed_version(&data_dir).as_deref(), Some("v1.0.4"));
        assert!(
            !dir.join("nvngx_dlssg.dll").exists(),
            "obsolete release DLL must be pruned"
        );
        #[cfg(not(target_os = "windows"))]
        if !XIRIS_LINUX_D3D12_SHIM32.is_empty() && !XIRIS_LINUX_D3D12_SHIM64.is_empty() {
            assert!(
                !dir.join("linux-helper/nvngx_dlssg.dll").exists(),
                "obsolete companion DLL must be pruned from linux-helper"
            );
            assert_eq!(
                fs::read(dir.join("linux-helper/amd_fidelityfx_loader_dx12.dll")).unwrap(),
                fsr_v2
            );
        }
        assert!(dir.join("xiris.log").is_file(), "runtime logs must survive update");
        assert!(
            dir.join("shader-cache.bin").is_file(),
            "shader cache must survive update"
        );
        assert_eq!(
            fs::read_to_string(windower_dir.join("addons/xiris/xiris.lua")).unwrap(),
            "-- windower v2"
        );
        assert_eq!(
            fs::read_to_string(windower_dir.join("addons/xiris/data/settings.txt")).unwrap(),
            "preset=2\n"
        );
        assert_eq!(
            fs::read_to_string(ashita_dir.join("addons/xiris/xiris.lua")).unwrap(),
            "-- ashita v2"
        );
        assert_eq!(
            fs::read_to_string(ashita_dir.join("config/addons/xiris/settings.txt")).unwrap(),
            "preset=3\n"
        );

        fs::write(dir.join("pol.exe.old-deadbeef"), b"retired").unwrap();
        let synced = sync_xiris_host(&dir, &host_v1).unwrap();
        assert_eq!(fs::read(synced).unwrap(), b"host-v1");
        assert!(!dir.join("pol.exe.old-deadbeef").exists());

        let unpacked_v13 = root.join("unpacked_v13");
        fs::create_dir_all(unpacked_v13.join("xiris/lang")).unwrap();
        fs::create_dir_all(unpacked_v13.join("addons/xiris")).unwrap();
        fs::create_dir_all(unpacked_v13.join("windower/xiris")).unwrap();
        fs::write(unpacked_v13.join("d3d8.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v13.join("material-labels.bin"), b"mat-base").unwrap();
        fs::write(unpacked_v13.join("material-labels-NextHD.bin"), b"mat-nexthd").unwrap();
        fs::write(unpacked_v13.join("shader-cache.bin"), b"precompiled-v13").unwrap();
        fs::write(unpacked_v13.join("xiris/xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v13.join("xiris/amd_fidelityfx_denoiser_dx12.dll"), &fsr_v2).unwrap();
        fs::write(unpacked_v13.join("xiris/nvngx_dlss.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v13.join("xiris/lang/ja.txt"), b"ja-strings").unwrap();
        fs::write(unpacked_v13.join("xiris/version.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v13.join("xiris/d3d12.dll"), fake_pe_bytes()).unwrap();
        fs::write(unpacked_v13.join("addons/xiris/xiris.lua"), b"-- ashita v13").unwrap();
        fs::write(unpacked_v13.join("windower/xiris/xiris.lua"), b"-- windower v13").unwrap();

        let rel_v13 = xiris_fallback_release();
        stage_xiris_files(&dir, &host_v2, &unpacked_v13, &rel_v13).unwrap();
        assert!(xiris_installed(&dir));
        assert_eq!(xiris_installed_version(&data_dir).as_deref(), Some(rel_v13.tag.as_str()));
        assert!(dir.join("xiris/xiris-helper.exe").is_file());
        assert!(dir.join("xiris/amd_fidelityfx_denoiser_dx12.dll").is_file());
        assert!(dir.join("xiris/nvngx_dlss.dll").is_file());
        assert!(dir.join("xiris/lang/ja.txt").is_file());
        assert!(dir.join("material-labels.bin").is_file());
        assert!(dir.join("material-labels-NextHD.bin").is_file());
        assert!(
            !dir.join("xiris-helper.exe").exists(),
            "legacy flat helper must be pruned on v1.0.13 upgrade"
        );
        assert!(
            !dir.join("xiris/version.dll").exists(),
            "unallowlisted DLL inside xiris/ must be blocked"
        );
        #[cfg(not(target_os = "windows"))]
        if !XIRIS_LINUX_D3D12_SHIM32.is_empty() && !XIRIS_LINUX_D3D12_SHIM64.is_empty() {
            assert!(dir.join("d3d12.dll").is_file());
            assert_eq!(
                fs::read(dir.join("xiris/d3d12.dll")).unwrap(),
                XIRIS_LINUX_D3D12_SHIM64
            );
            assert!(
                !dir.join("linux-helper").exists(),
                "legacy linux-helper dir must be cleaned up on v1.0.9+ layout"
            );
            assert_eq!(
                fs::read(dir.join("xiris-helper.log")).unwrap(),
                b"helper dxr log",
                "linux-helper logs must be rescued into xiris dir on layout migration"
            );
        }

        fs::write(dir.join("xiris/xiris-helper-2.log"), b"nested helper log").unwrap();
        remove_xiris(&data_dir).unwrap();
        assert!(!xiris_installed(&dir));
        assert!(!dir.join("d3d8.dll").exists());
        assert!(!dir.join("d3d12.dll").exists());
        assert!(!dir.join("xiris-helper.exe").exists());
        assert!(!dir.join("xiris").exists());
        assert!(!dir.join("linux-helper").exists());
        assert!(!dir.join("material-labels.bin").exists());
        assert!(!dir.join("pol.exe").exists());
        assert!(dir.join("xiris.log").is_file());
        assert_eq!(
            fs::read(dir.join("xiris-helper-2.log")).unwrap(),
            b"nested helper log"
        );
        assert!(dir.join("shader-cache.bin").is_file());
    }

    #[test]
    fn remove_xiris_preserves_user_settings_and_stage_validates_all_pe_before_overwriting() {
        let root = TestDir::new("xiris-settings-and-pe");
        let data_dir = root.join("data");
        let host_exe = root.join("pol.exe");
        fs::write(&host_exe, b"host-bin").unwrap();

        let unpacked_good = root.join("unpacked_good");
        fs::create_dir_all(unpacked_good.join("xiris/lang")).unwrap();
        let good_d3d8 = fake_pe_bytes_tagged(b"good-d3d8");
        fs::write(unpacked_good.join("d3d8.dll"), &good_d3d8).unwrap();
        fs::write(unpacked_good.join("xiris/xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(
            unpacked_good.join("xiris/amd_fidelityfx_denoiser_dx12.dll"),
            fake_pe_bytes(),
        )
        .unwrap();
        fs::write(unpacked_good.join("xiris/lang/en.txt"), b"en").unwrap();

        let dir = xiris_dir(&data_dir);
        let rel = xiris_fallback_release();
        stage_xiris_files(&dir, &host_exe, &unpacked_good, &rel).unwrap();

        // Attempt an update where a later DLL has a corrupt PE header — live `d3d8.dll` must remain untouched.
        let unpacked_bad = root.join("unpacked_bad");
        fs::create_dir_all(unpacked_bad.join("xiris")).unwrap();
        fs::write(
            unpacked_bad.join("d3d8.dll"),
            fake_pe_bytes_tagged(b"new-d3d8-should-not-write"),
        )
        .unwrap();
        fs::write(unpacked_bad.join("xiris/xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(
            unpacked_bad.join("xiris/amd_fidelityfx_denoiser_dx12.dll"),
            b"not-a-valid-pe",
        )
        .unwrap();
        assert!(stage_xiris_files(&dir, &host_exe, &unpacked_bad, &rel).is_err());
        assert_eq!(
            fs::read(dir.join("d3d8.dll")).unwrap(),
            good_d3d8,
            "failed PE validation on later DLL must not partially overwrite live d3d8.dll"
        );

        // User per-character settings inside `xiris/settings/` must survive `remove_xiris`.
        fs::create_dir_all(dir.join("xiris/settings")).unwrap();
        fs::write(dir.join("xiris/settings/global.ini"), b"[RT]\nEnabled=1\n").unwrap();
        fs::write(dir.join("xiris/settings/Hero.ini"), b"[ToneMap]\nExposure=1.2\n").unwrap();

        remove_xiris(&data_dir).unwrap();
        assert!(!xiris_installed(&dir));
        assert!(!dir.join("d3d8.dll").exists());
        assert!(!dir.join("xiris/xiris-helper.exe").exists());
        assert!(!dir.join("xiris/lang").exists(), "empty managed subdir should be pruned");
        assert_eq!(
            fs::read(dir.join("xiris/settings/global.ini")).unwrap(),
            b"[RT]\nEnabled=1\n"
        );
        assert_eq!(
            fs::read(dir.join("xiris/settings/Hero.ini")).unwrap(),
            b"[ToneMap]\nExposure=1.2\n"
        );
    }

    #[test]
    fn detects_and_imports_manual_xiris_from_pol_dir_preserving_settings_and_shader_cache() {
        let root = TestDir::new("xiris-manual-import");
        let data_dir = root.join("data");
        let pol_dir = root.join("PlayOnlineViewer");
        let host_exe = root.join("host_pol.exe");
        fs::write(&host_exe, b"crystal-host-bin").unwrap();

        // Populate a realistic manual XIris install inside PlayOnlineViewer alongside POL binaries.
        fs::create_dir_all(pol_dir.join("xiris/settings")).unwrap();
        fs::create_dir_all(pol_dir.join("xiris/lang")).unwrap();
        fs::create_dir_all(pol_dir.join("data/unrelated")).unwrap();
        fs::write(pol_dir.join("pol.exe"), fake_pe_bytes_tagged(b"se-pol")).unwrap();
        fs::write(pol_dir.join("polcore.dll"), fake_pe_bytes_tagged(b"se-polcore")).unwrap();
        fs::write(pol_dir.join("d3d8.dll"), fake_pe_bytes_tagged(b"manual-d3d8")).unwrap();
        fs::write(pol_dir.join("xiris/xiris-helper.exe"), fake_pe_bytes_tagged(b"manual-helper")).unwrap();
        fs::write(pol_dir.join("xiris/nvngx_dlss.dll"), fake_pe_bytes_tagged(b"manual-dlss")).unwrap();
        fs::write(pol_dir.join("xiris/lang/ja.txt"), b"ja").unwrap();
        fs::write(pol_dir.join("xiris/settings/global.ini"), b"[RT]\nBounce=2\n").unwrap();
        fs::write(pol_dir.join("shader-cache.bin"), b"compiled-shaders").unwrap();
        fs::write(pol_dir.join("lamp-places.txt"), b"bastok 1 2 3\n").unwrap();
        fs::write(pol_dir.join("crystal-pol.json"), b"{}").unwrap();
        fs::write(pol_dir.join("data/unrelated/big.dat"), b"ignored").unwrap();

        // Detection finds PlayOnlineViewer (and resolves nested `xiris/` too).
        assert_eq!(
            detect_manual_xiris_dir(&data_dir, &[root.join("empty"), pol_dir.clone()]),
            Some(pol_dir.clone())
        );
        assert_eq!(resolve_manual_xiris_root(&pol_dir.join("xiris")), Some(pol_dir.clone()));

        // Direct manual drop into managed `xiris_dir` WITHOUT `pol.exe` is also recognized.
        let managed = xiris_dir(&data_dir);
        assert!(!xiris_installed(&managed));
        let outcome = import_xiris_from_dir(&pol_dir.join("xiris"), &data_dir, &host_exe, None, None).unwrap();
        assert_eq!(outcome.dir, managed);
        assert_eq!(outcome.version, "manual");
        assert!(xiris_installed(&managed));
        assert_eq!(fs::read(managed.join("d3d8.dll")).unwrap(), fake_pe_bytes_tagged(b"manual-d3d8"));
        assert_eq!(fs::read(managed.join("pol.exe")).unwrap(), b"crystal-host-bin");
        assert_eq!(fs::read(managed.join("shader-cache.bin")).unwrap(), b"compiled-shaders");
        assert_eq!(fs::read(managed.join("lamp-places.txt")).unwrap(), b"bastok 1 2 3\n");
        assert_eq!(fs::read(managed.join("xiris/settings/global.ini")).unwrap(), b"[RT]\nBounce=2\n");
        assert!(!managed.join("polcore.dll").exists(), "POL DLLs must never be copied into managed XIris");
        assert!(!managed.join("crystal-pol.json").exists());
        assert!(pol_dir.join("d3d8.dll").is_file(), "source manual folder must remain untouched");

        // Removing `pol.exe` alone still leaves manual XIris recognized and `sync_xiris_host` restores it.
        fs::remove_file(managed.join("pol.exe")).unwrap();
        assert!(xiris_installed(&managed));
        let resynced = sync_xiris_host(&managed, &host_exe).unwrap();
        assert_eq!(fs::read(resynced).unwrap(), b"crystal-host-bin");

        // Mixed-case directories (e.g. `Xiris/`, `Licenses/`) must still import cleanly on Linux.
        let mixed_src = root.join("MixedCaseXIris");
        let mixed_data = root.join("mixed_data");
        fs::create_dir_all(mixed_src.join("Xiris/Lang")).unwrap();
        fs::create_dir_all(mixed_src.join("Licenses")).unwrap();
        fs::write(mixed_src.join("D3D8.dll"), fake_pe_bytes_tagged(b"mixed-d3d8")).unwrap();
        fs::write(mixed_src.join("Xiris/xiris-helper.exe"), fake_pe_bytes_tagged(b"mixed-helper")).unwrap();
        fs::write(mixed_src.join("Xiris/Lang/ja.txt"), b"ja-mixed").unwrap();
        fs::write(mixed_src.join("Licenses/XIris.txt"), b"GPL-3.0").unwrap();
        let mixed_out = import_xiris_from_dir(&mixed_src, &mixed_data, &host_exe, None, None).unwrap();
        assert!(xiris_installed(&mixed_out.dir));
        assert!(mixed_out.dir.join("Licenses/XIris.txt").is_file() || mixed_out.dir.join("licenses/XIris.txt").is_file());

        // Intermediate symlinked `xiris/` directory must be rejected (never followed).
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = root.join("outside_xiris");
            fs::create_dir_all(outside.join("settings")).unwrap();
            fs::write(outside.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
            fs::write(outside.join("settings/secret.ini"), b"secret").unwrap();
            let evil_src = root.join("evil_symlink_src");
            fs::create_dir_all(&evil_src).unwrap();
            fs::write(evil_src.join("d3d8.dll"), fake_pe_bytes()).unwrap();
            symlink(&outside, evil_src.join("xiris")).unwrap();
            assert!(!xiris_installed(&evil_src), "symlinked xiris/ dir must not pass detection");
            assert!(
                import_xiris_from_dir(&evil_src, &root.join("evil_data"), &host_exe, None, None)
                    .is_err(),
                "import must reject symlinked intermediate xiris/ directory"
            );
        }
    }

    #[test]
    fn sync_xiris_fps_limits_creates_missing_ini_and_respects_read_only_settings() {
        let dir = TestDir::new("xiris-fps-protected");
        let ini = dir.join("xiris.ini");
        assert!(sync_xiris_fps_limits(&dir, Some(60)).unwrap());
        assert!(fs::read_to_string(&ini).unwrap().contains("fps_limit = 60"));

        let edited = b"[native]\r\nfps_limit = 60 ; user note\r\nfps_background = 30\r\n";
        fs::write(&ini, edited).unwrap();
        let writable = fs::metadata(&ini).unwrap().permissions();
        let mut locked = writable.clone();
        locked.set_readonly(true);
        fs::set_permissions(&ini, locked).unwrap();
        assert!(!sync_xiris_fps_limits(&dir, Some(60)).unwrap());
        assert!(sync_xiris_fps_limits(&dir, Some(90)).is_err());
        assert!(fs::metadata(&ini).unwrap().permissions().readonly());
        assert_eq!(fs::read(&ini).unwrap(), edited);

        fs::set_permissions(&ini, writable).unwrap();
        assert!(sync_xiris_fps_limits(&dir, Some(90)).unwrap());
        let expected = b"[native]\r\nfps_limit = 90 ; user note\r\nfps_background = 30\r\n";
        assert_eq!(fs::read(&ini).unwrap(), expected);
    }

    #[test]
    fn sync_xiris_fps_limits_creates_updates_preserves_comments_and_never_clobbers_when_off() {
        let dir = TestDir::new("xiris-fps-ini");
        let ini = dir.join("xiris.ini");

        // When foreground cap is None (Off), never create or touch xiris.ini.
        assert!(!sync_xiris_fps_limits(dir.path(), None).unwrap());
        assert!(!ini.exists());

        // Seed existing user xiris.ini with unrelated sections and comments.
        let initial = "# User XIris settings\n[rendering]\nrt_bounces = 2\n";
        fs::write(&ini, initial).unwrap();

        // Still untouched when Crystal cap is None.
        assert!(!sync_xiris_fps_limits(dir.path(), None).unwrap());
        assert_eq!(fs::read_to_string(&ini).unwrap(), initial);

        // Setting fg_cap creates [native] section with only fps_limit.
        assert!(sync_xiris_fps_limits(dir.path(), Some(120)).unwrap());
        let after_fg = fs::read_to_string(&ini).unwrap();
        assert!(after_fg.contains("# User XIris settings\n"));
        assert!(after_fg.contains("rt_bounces = 2\n"));
        assert!(after_fg.contains("[native]\nfps_limit = 120\n"));
        assert!(!after_fg.contains("fps_background"));

        // Re-running with identical value is a no-op (returns Ok(false)).
        assert!(!sync_xiris_fps_limits(dir.path(), Some(120)).unwrap());

        // Updating in place preserves inline comments, user fps_background, and trailing sections.
        let with_comments = "; Header\r\n[native]\r\n; keep comment\r\nfps_limit = 60 ; user note\r\nfps_background = 30\r\nother_key = true\r\n\r\n[post]\r\nbloom = 1\r\n";
        fs::write(&ini, with_comments).unwrap();
        assert!(sync_xiris_fps_limits(dir.path(), Some(144)).unwrap());
        let updated = fs::read_to_string(&ini).unwrap();
        assert!(updated.contains("; keep comment\r\n"));
        assert!(updated.contains("fps_limit = 144 ; user note\r\n"));
        assert!(updated.contains("fps_background = 30\r\n"));
        assert!(updated.contains("other_key = true\r\n"));
        assert!(updated.contains("[post]\r\nbloom = 1\r\n"));
    }

    #[test]
    fn xiris_read_only_binary_keeps_its_link_and_blocks_an_upgrade_before_writes() {
        let root = TestDir::new("xiris-locked-binary");
        let dir = xiris_dir(&root);
        let source = root.join("release");
        let host = root.join("pol.exe");
        fs::create_dir_all(&source).unwrap();
        fs::write(&host, b"Crystal host").unwrap();
        for file in ["d3d8.dll", "xiris-helper.exe", "dxil.dll"] {
            fs::write(source.join(file), fake_pe_bytes()).unwrap();
        }
        let install = || stage_xiris_files(&dir, &host, &source, &xiris_fallback_release());
        install().unwrap();
        let dll = dir.join("dxil.dll");
        let peer = dir.join("linux-helper/dxil.dll");
        fs::create_dir_all(peer.parent().unwrap()).unwrap();
        if peer.exists() {
            fs::remove_file(&peer).unwrap();
        }
        fs::hard_link(&dll, &peer).unwrap();
        let original = fs::metadata(&dll).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&peer, locked).unwrap();
        install().unwrap();
        let verify = || {
            for path in [&dll, &peer] {
                assert_eq!(fs::read(path).unwrap(), fake_pe_bytes());
                assert!(fs::metadata(path).unwrap().permissions().readonly());
            }
        };
        verify();
        fs::write(source.join("d3d8.dll"), fake_pe_bytes_tagged(b"new renderer")).unwrap();
        fs::write(source.join("dxil.dll"), fake_pe_bytes_tagged(b"new library")).unwrap();
        assert!(install().is_err());
        assert_eq!(fs::read(dir.join("d3d8.dll")).unwrap(), fake_pe_bytes());
        verify();
        remove_xiris(&root).unwrap();
        verify();
        fs::set_permissions(&dll, original).unwrap();
        assert!(!fs::metadata(&peer).unwrap().permissions().readonly());
        install().unwrap();
        assert_eq!(fs::read(&dll).unwrap(), fake_pe_bytes_tagged(b"new library"));
    }

    #[cfg(windows)]
    #[test]
    fn xiris_busy_renderer_stays_intact_until_an_explicit_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let root = TestDir::new("xiris-busy");
        let dir = xiris_dir(&root);
        let source = root.join("release");
        let host = root.join("pol.exe");
        fs::create_dir_all(&source).unwrap();
        fs::write(&host, b"Crystal host").unwrap();
        fs::write(source.join("xiris-helper.exe"), fake_pe_bytes()).unwrap();
        fs::write(source.join("d3d8.dll"), fake_pe_bytes()).unwrap();
        let install = || stage_xiris_files(&dir, &host, &source, &xiris_fallback_release());
        install().unwrap();
        let renderer = dir.join("d3d8.dll");
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&renderer)
            .unwrap();
        let next = fake_pe_bytes_tagged(b"replacement");
        fs::write(source.join("d3d8.dll"), &next).unwrap();
        assert!(install().is_err());
        assert_eq!(fs::read(&renderer).unwrap(), fake_pe_bytes());
        drop(held);
        install().unwrap();
        assert_eq!(fs::read(&renderer).unwrap(), next);
    }

    #[test]
    fn xiris_read_only_binary_survives_fallback_removal_without_a_manifest() {
        let root = TestDir::new("xiris-locked-remove");
        let dir = xiris_dir(&root);
        fs::create_dir_all(dir.join("xiris")).unwrap();
        let path = dir.join("xiris/DxIl.DLL");
        fs::write(&path, b"player library").unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&path, locked).unwrap();
        remove_xiris(&root).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"player library");
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        fs::set_permissions(path, original).unwrap();
    }
