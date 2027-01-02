use super::*;

    
    use crate::util::TestDir;

    const SAMPLE_STOCK_CONF: &str = "\
; Stock dgVoodoo.conf excerpt\r\n\
[General]\r\n\
OutputAPI                            = bestavailable\r\n\
CaptureMouse                         = true\r\n\
\r\n\
[GeneralExt]\r\n\
FullscreenAttributes                 = \r\n\
\r\n\
[DirectX]\r\n\
Resolution                           = unforced\r\n\
VRAM                                 = 256\r\n\
dgVoodooWatermark                    = true\r\n\
FastVideoMemoryAccess                = false\r\n";

    pub(super) fn fake_pe_bytes_tagged(tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 0x90];
        buf[0] = b'M';
        buf[1] = b'Z';
        let copy_len = tag.len().min(0x38);
        buf[2..2 + copy_len].copy_from_slice(&tag[..copy_len]);
        buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf
    }

    #[test]
    fn baseline_applies_v1_2_9_tuned_ffxi_defaults_preserving_formatting() {
        let tuned = baseline(SAMPLE_STOCK_CONF);
        let m = meaning(&tuned);
        assert_eq!(
            m.get(&("general".into(), "outputapi".into())).map(String::as_str),
            Some("d3d11_fl11_0")
        );
        assert_eq!(
            m.get(&("general".into(), "capturemouse".into())).map(String::as_str),
            Some("false")
        );
        assert_eq!(
            m.get(&("generalext".into(), "fullscreenattributes".into()))
                .map(String::as_str),
            Some("fake")
        );
        assert_eq!(
            m.get(&("directx".into(), "vram".into())).map(String::as_str),
            Some("1024")
        );
        assert_eq!(
            m.get(&("directx".into(), "dgvoodoowatermark".into()))
                .map(String::as_str),
            Some("false")
        );
        assert_eq!(
            m.get(&("directx".into(), "fastvideomemoryaccess".into()))
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(
            m.get(&("directx".into(), "resolution".into()))
                .map(String::as_str),
            Some("unforced")
        );
        assert!(tuned.starts_with("; Stock dgVoodoo.conf excerpt\r\n"));
        assert!(tuned.contains("FastVideoMemoryAccess                = true\r\n"));
        assert!(tuned.contains("VRAM                                 = 1024\r\n"));
    }

    #[test]
    fn renderer_upgrade_only_replaces_exact_stock_and_preserves_relative_paths() {
        let root = TestDir::new("dg-upgrade");
        let dir = root.join("graphics/dgVoodoo2-2.87.6");
        let staged = root.join("new");
        fs::create_dir_all(dir.join("reshade-shaders")).unwrap();
        fs::create_dir(&staged).unwrap();
        assert_eq!(dgvoodoo_dir(&root), dir);
        let player_files = [
            ("dgVoodoo.conf", "; handmade\n[DirectX]\nResolution = 2x\n"),
            ("dgVoodoo.default.conf", "; saved default\n"),
            ("D3DImm.dll", "custom"),
            ("ReShade.ini", "PresetPath=.\\Dawn.ini"),
            ("Dawn.ini", "edited"),
            ("reshade-shaders/player.fx", "player"),
            ("dxgi.dll.disabled", "disabled"),
        ];
        for (name, content) in player_files {
            fs::write(dir.join(name), content).unwrap();
        }
        for name in ["D3D8.dll", "dgVoodooCpl.exe", "pol.exe"] {
            fs::write(dir.join(name), format!("old {name}")).unwrap();
            fs::write(staged.join(name), format!("new {name}")).unwrap();
        }
        let upgrade = || merge_dgvoodoo_files(
            &dir, &staged, &sha256_hex(b"old D3D8.dll"), &sha256_hex(b"old dgVoodooCpl.exe"),
        );
        for name in ["D3D8.dll", "dgVoodooCpl.exe"] {
            fs::write(dir.join(name), "locally changed").unwrap();
            assert!(upgrade().is_err());
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"locally changed");
            fs::write(dir.join(name), format!("old {name}")).unwrap();
            assert_eq!(fs::read(dir.join("D3D8.dll")).unwrap(), b"old D3D8.dll");
            assert_eq!(fs::read(dir.join("dgVoodooCpl.exe")).unwrap(), b"old dgVoodooCpl.exe");
            assert_eq!(fs::read(dir.join("pol.exe")).unwrap(), b"old pol.exe");
        }
        upgrade().unwrap();
        upgrade().unwrap();
        assert_eq!(dgvoodoo_dir(&root), dir);
        for name in ["D3D8.dll", "dgVoodooCpl.exe", "pol.exe"] {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), format!("new {name}"));
        }
        for (name, content) in player_files {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), content);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wine_upgrade_stops_on_case_aliases_and_symlinks_before_updating_the_panel() {
        let root = TestDir::new("dg-wine-alias");
        let dir = dgvoodoo_dir(&root);
        assert_eq!(dir, root.join("graphics/dgVoodoo2-2.63"));
        let staged = root.join("new");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("D3D8.dll"), b"new").unwrap();
        fs::write(staged.join("dgVoodooCpl.exe"), b"new panel").unwrap();
        let install = || merge_dgvoodoo_files(&dir, &staged, &sha256_hex(b"old"), "");
        fs::write(dir.join("d3d8.dll"), b"old").unwrap();
        assert!(install().is_err());
        assert!(!dir.join("D3D8.dll").exists());
        fs::rename(dir.join("d3d8.dll"), root.join("outside")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), dir.join("D3D8.dll")).unwrap();
        assert!(install().is_err());
        assert_eq!(fs::read(root.join("outside")).unwrap(), b"old");
        assert!(dir.join("D3D8.dll").is_symlink());
        assert!(!dir.join("dgVoodooCpl.exe").exists());
    }

    #[test]
    fn wrapper_staging_tunes_conf_drops_d3dimm_preserves_custom_conf_and_handles_remove() {
        let root = TestDir::new("gfx");
        let data_dir = root.join("data");
        let unpacked = root.join("unpacked");
        let host_v1 = root.join("pol_v1.exe");
        let host_v2 = root.join("pol_v2.exe");

        fs::create_dir_all(unpacked.join("MS/x86")).unwrap();
        fs::write(unpacked.join("MS/x86/D3D8.dll"), b"fake-d3d8").unwrap();
        fs::write(unpacked.join("MS/x86/D3DImm.dll"), b"fake-d3dimm").unwrap();
        fs::write(unpacked.join("dgVoodoo.conf"), SAMPLE_STOCK_CONF).unwrap();
        fs::write(unpacked.join("dgVoodooCpl.exe"), b"fake-cpl").unwrap();
        fs::write(&host_v1, b"host-v1").unwrap();
        fs::write(&host_v2, b"host-v2-updated").unwrap();

        let dir = dgvoodoo_dir(&data_dir);
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        stage_dgvoodoo_files(&dir, &host_v1, &unpacked, &root.join("staged")).unwrap();
        assert!(dgvoodoo_installed(&dir));
        assert!(!dir.join("D3DImm.dll").exists());
        let staged_conf = fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap();
        assert!(staged_conf.contains("FastVideoMemoryAccess                = true"));
        assert!(staged_conf.contains("VRAM                                 = 1024"));

        fs::remove_file(dir.join("dgVoodoo.conf")).unwrap();
        assert!(!dgvoodoo_installed(&dir));
        fs::write(dir.join("dgVoodoo.conf"), b"[DirectX]\nResolution = 2x\n").unwrap();
        assert!(dgvoodoo_installed(&dir));

        fs::write(dir.join("D3DImm.dll"), b"stale-d3dimm").unwrap();
        let missing_host = root.join("missing-host.exe");
        let err = sync_wrapper_host(&dir, &missing_host).unwrap_err();
        assert!(err.to_string().contains(&missing_host.display().to_string()));
        assert!(err.to_string().contains("Crystal's host executable"));

        let synced = sync_wrapper_host(&dir, &host_v2).unwrap();
        assert_eq!(fs::read(&synced).unwrap(), b"host-v2-updated");
        assert_eq!(fs::read(dir.join("D3DImm.dll")).unwrap(), b"stale-d3dimm");
        assert_eq!(
            fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap(),
            "[DirectX]\nResolution = 2x\n"
        );
        assert!(!dir.join("dgVoodoo.conf.crystal-backup").exists());

        apply_dgvoodoo_config(&data_dir, None).unwrap();
        let reset = fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap();
        assert!(reset.contains("Resolution                           = unforced"));
        assert!(reset.contains("FastVideoMemoryAccess                = true"));
        assert!(reset.contains("VRAM                                 = 1024"));

        fs::write(dir.join("dgVoodoo.conf"), b"[DirectX]\nResolution = 4x\n").unwrap();
        fs::write(dir.join("dxgi.dll"), b"reshade-dxgi").unwrap();
        fs::write(dir.join("ReShade.ini"), b"[GENERAL]\n").unwrap();
        fs::create_dir_all(dir.join("reshade-shaders")).unwrap();
        fs::write(dir.join("reshade-shaders/test.fx"), b"// shader").unwrap();

        assert!(remove_dgvoodoo(&data_dir).is_err());
        assert_eq!(fs::read(dir.join("D3D8.dll")).unwrap(), b"fake-d3d8");
        assert_eq!(fs::read(dir.join("dgVoodooCpl.exe")).unwrap(), b"fake-cpl");
        remove_managed_dgvoodoo(
            &data_dir, &sha256_hex(b"fake-d3d8"), &sha256_hex(b"fake-cpl"),
            &sha256_hex(staged_conf.as_bytes()),
        ).unwrap();
        assert!(!dgvoodoo_installed(&dir));
        assert!(!dir.join("D3D8.dll").exists());
        assert!(!dir.join("dgVoodooCpl.exe").exists());
        assert!(!dir.join("pol.exe").exists());
        assert!(!dir.join("dgVoodoo.default.conf").exists());
        assert_eq!(
            fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap(),
            "[DirectX]\nResolution = 4x\n"
        );
        assert!(dir.join("dxgi.dll").is_file());
        assert!(dir.join("ReShade.ini").is_file());
        assert!(dir.join("reshade-shaders/test.fx").is_file());

        stage_dgvoodoo_files(&dir, &host_v2, &unpacked, &root.join("staged2")).unwrap();
        assert!(dgvoodoo_installed(&dir));
        assert_eq!(
            fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap(),
            "[DirectX]\nResolution = 4x\n"
        );
        assert!(dir.join("dxgi.dll").is_file());
    }

    #[test]
    fn reset_and_import_back_up_exact_bytes_without_replacing_existing_copies() {
        let data = TestDir::new("dg-conf-restore");
        let dir = dgvoodoo_dir(&data);
        fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("dgVoodoo.conf");
        let previous = b"; player\x96custom\r\n[DirectX]\r\nResolution = 2x\r\n";
        let imported = data.join("source.conf");
        fs::write(&conf, previous).unwrap();
        fs::write(&imported, b"my import").unwrap();
        fs::write(dir.join("dgVoodoo.default.conf"), b"baseline").unwrap();
        let backup = |suffix: &str| dir.join(format!("dgVoodoo.conf.crystal-backup{suffix}"));
        fs::write(backup(""), b"keep this").unwrap();
        apply_dgvoodoo_config(&data, Some(&imported)).unwrap();
        assert_eq!(fs::read(backup("-1")).unwrap(), previous);
        apply_dgvoodoo_config(&data, None).unwrap();
        assert_eq!(fs::read(&conf).unwrap(), b"baseline");
        assert_eq!(fs::read(backup("")).unwrap(), b"keep this");
        assert_eq!(fs::read(backup("-2")).unwrap(), b"my import");
        apply_dgvoodoo_config(&data, None).unwrap();
        assert!(!backup("-3").exists());
        let original = fs::metadata(&conf).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&conf, locked).unwrap();
        assert!(apply_dgvoodoo_config(&data, Some(&imported)).is_err());
        fs::set_permissions(&conf, original).unwrap();
        assert_eq!(fs::read(&conf).unwrap(), b"baseline");
        assert!(!backup("-3").exists());
    }

    #[test]
    fn upgrade_recognizes_exact_seeds_only_and_keeps_a_backup() {
        let root = TestDir::new("gfx-upg");
        let data_dir = root.join("data");
        let dir = dgvoodoo_dir(&data_dir);
        fs::create_dir_all(&dir).unwrap();
        let host = root.join("pol.exe");
        fs::write(&host, b"host-bin").unwrap();

        fs::write(dir.join("D3D8.dll"), b"fake-d3d8").unwrap();
        fs::write(dir.join("D3DImm.dll"), b"stale-d3dimm").unwrap();
        fs::write(dir.join("pol.exe"), b"host-bin").unwrap();
        fs::write(dir.join("dgVoodoo.conf"), SAMPLE_STOCK_CONF).unwrap();
        fs::write(dir.join("dgVoodoo.default.conf"), SAMPLE_STOCK_CONF).unwrap();

        sync_wrapper_host(&dir, &host).unwrap();
        assert_eq!(fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap(), SAMPLE_STOCK_CONF);
        let seed = sha256_hex(SAMPLE_STOCK_CONF.as_bytes());
        upgrade_stock_conf(&dir, &[&seed]).unwrap();

        assert_eq!(fs::read(dir.join("D3DImm.dll")).unwrap(), b"stale-d3dimm");
        assert!(dir.join("dgVoodoo.conf.crystal-backup").is_file());
        assert_eq!(
            fs::read_to_string(dir.join("dgVoodoo.conf.crystal-backup")).unwrap(),
            SAMPLE_STOCK_CONF
        );
        let upgraded = fs::read_to_string(dir.join("dgVoodoo.conf")).unwrap();
        assert!(upgraded.contains("FastVideoMemoryAccess                = true"));
        assert!(upgraded.contains("VRAM                                 = 1024"));
        let upgraded_default = fs::read_to_string(dir.join("dgVoodoo.default.conf")).unwrap();
        assert!(upgraded_default.contains("FastVideoMemoryAccess                = true"));

        upgrade_stock_conf(&dir, &[&seed]).unwrap();
        assert!(!dir.join("dgVoodoo.conf.crystal-backup-1").exists());
    }

    #[test]
    fn dg_reshade_toggles_one_proxy_using_its_actual_filename() {
        let root = TestDir::new("dg-reshade-case");
        let dir = dgvoodoo_dir(&root);
        assert!(set_reshade_enabled(&root, true).is_err());
        fs::create_dir_all(&dir).unwrap();
        assert!(set_reshade_enabled(&root, true).is_err());
        let active = dir.join("D3D11.Dll");
        let disabled = dir.join("D3D11.Dll.disabled");
        fs::write(&active, b"current").unwrap();
        assert_eq!(detect_reshade_dll_state(&root), Some(true));
        set_reshade_enabled(&root, false).unwrap();
        assert_eq!(fs::read(&disabled).unwrap(), b"current");
        assert_eq!(detect_reshade_dll_state(&root), Some(false));
        set_reshade_enabled(&root, true).unwrap();
        fs::write(dir.join("dxgi.dll"), b"custom").unwrap();
        assert!(set_reshade_enabled(&root, false).is_err());
        assert_eq!(fs::read(&active).unwrap(), b"current");
        assert_eq!(fs::read(dir.join("dxgi.dll")).unwrap(), b"custom");
    }

    #[test]
    fn dgvoodoo_reshade_never_overwrites_a_disabled_copy_or_edited_preset() {
        let root = TestDir::new("dg-reshade-existing");
        let dir = dgvoodoo_dir(&root);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("dxgi.dll"), b"current").unwrap();
        fs::write(dir.join("d3d11.dll"), b"manual").unwrap();
        fs::write(dir.join("d3d11.dll.disabled"), b"backup").unwrap();
        assert!(set_reshade_enabled(&root, false).is_err());
        assert_eq!(fs::read(dir.join("dxgi.dll")).unwrap(), b"current");
        assert_eq!(fs::read(dir.join("d3d11.dll")).unwrap(), b"manual");
        assert_eq!(fs::read(dir.join("d3d11.dll.disabled")).unwrap(), b"backup");
        fs::write(dir.join("CrystalPreset.ini"), "Techniques=Edits").unwrap();
        let other = root.join("Light.ini");
        fs::write(&other, "Techniques=Light").unwrap();
        let copy = apply_reshade_preset(&root, &other).unwrap();
        assert_eq!(fs::read_to_string(copy).unwrap(), "Techniques=Light");
        assert_eq!(fs::read_to_string(dir.join("CrystalPreset.ini")).unwrap(), "Techniques=Edits");
        let ini = fs::read_to_string(dir.join("ReShade.ini")).unwrap();
        assert!(ini.contains(r"PresetPath=.\reshade-presets\Light.ini"));
    }

    #[test]
    fn apply_reshade_preset_inserts_preset_path_inside_general_section() {
        let root = TestDir::new("reshade");
        let data_dir = root.join("data");
        let dir = dgvoodoo_dir(&data_dir);
        fs::create_dir_all(&dir).unwrap();
        let preset_src = root.join("my_preset.ini");
        fs::write(&preset_src, b"Techniques=SMAA\n").unwrap();

        fs::write(
            dir.join("ReShade.ini"),
            "[GENERAL]\nPerformanceMode=0\n\n[INPUT]\nKeyOverlay=36,0,0,0\n\n[OVERLAY]\nShowFPS=1\n",
        )
        .unwrap();
        let dst = apply_reshade_preset(&data_dir, &preset_src).unwrap();
        assert!(dst.is_file());
        let ini = fs::read_to_string(dir.join("ReShade.ini")).unwrap();
        let general_pos = ini.find("[GENERAL]").unwrap();
        let preset_pos = ini.find(r"PresetPath=.\CrystalPreset.ini").unwrap();
        let input_pos = ini.find("[INPUT]").unwrap();
        assert!(general_pos < preset_pos && preset_pos < input_pos);

        fs::write(
            dir.join("ReShade.ini"),
            "[INPUT]\nKeyOverlay=36,0,0,0\n[OVERLAY]\nShowFPS=1\n",
        )
        .unwrap();
        apply_reshade_preset(&data_dir, &preset_src).unwrap();
        let ini2 = fs::read_to_string(dir.join("ReShade.ini")).unwrap();
        assert!(ini2.starts_with("[GENERAL]\nPresetPath=.\\CrystalPreset.ini\n"));
        assert!(ini2.contains("[OVERLAY]\nShowFPS=1"));

        fs::write(
            dir.join("ReShade.ini"),
            "[GENERAL]\nPerformanceMode=1\n[OVERLAY]\nShowFPS=1\nPresetPath=C:\\wrong.ini\n",
        )
        .unwrap();
        apply_reshade_preset(&data_dir, &preset_src).unwrap();
        let ini3 = fs::read_to_string(dir.join("ReShade.ini")).unwrap();
        assert_eq!(ini3.matches("PresetPath=").count(), 1);
        assert!(ini3.find("PresetPath=").unwrap() < ini3.find("[OVERLAY]").unwrap());

        let sanitized = set_reshade_preset_path(
            "[GENERAL]\n",
            ".\\CrystalPreset.ini\r\n[EVIL]\nInjected=1\0",
        );
        assert!(!sanitized.contains("[EVIL]"));
        assert!(!sanitized.contains('\0'));
    }

    #[test]
    fn migrates_v1_dgvoodoo_and_reshade_enforcing_sha256_and_clean_default_baseline() {
        let root = TestDir::new("v1-mig");
        let v1_root = root.join("v1");
        let data_dir = root.join("v2-data");
        let host_exe = root.join("pol.exe");
        fs::create_dir_all(&v1_root).unwrap();
        fs::write(&host_exe, b"v2-host-exe").unwrap();

        let v1_dg = v1_root.join("Runtime/dgvoodoo/2.87.6");
        fs::create_dir_all(&v1_dg).unwrap();
        let d3d8_pe = fake_pe_bytes_tagged(b"dgvoodoo-d3d8");
        let cpl_pe = fake_pe_bytes_tagged(b"dgvoodoo-cpl");
        let d3d8_hash = sha256_hex(&d3d8_pe);
        let cpl_hash = sha256_hex(&cpl_pe);
        fs::write(v1_dg.join("D3D8.dll"), &d3d8_pe).unwrap();
        fs::write(v1_dg.join("dgVoodooCpl.exe"), &cpl_pe).unwrap();
        fs::write(v1_dg.join("dgVoodoo.conf"), SAMPLE_STOCK_CONF).unwrap();

        assert!(!migrate_v1_dgvoodoo_and_reshade(
            &v1_root, &data_dir, &host_exe, false
        ));
        assert!(!dgvoodoo_installed(&dgvoodoo_dir(&data_dir)));

        let v1_rs = v1_root.join("Runtime/reshade");
        fs::create_dir_all(v1_rs.join("reshade-shaders/Shaders")).unwrap();
        fs::write(v1_rs.join("dxgi.dll"), b"reshade-dll").unwrap();
        fs::write(v1_rs.join("ReShade.ini"), "[GENERAL]\nPerformanceMode=1\n").unwrap();
        fs::write(v1_rs.join("reshade-shaders/Shaders/bloom.fx"), b"// bloom").unwrap();

        assert!(migrate_v1_dgvoodoo_and_reshade_inner(
            &v1_root,
            &data_dir,
            &host_exe,
            false,
            &d3d8_hash,
            &cpl_hash,
            &[&sha256_hex(SAMPLE_STOCK_CONF.as_bytes())],
        ));
        let dst = dgvoodoo_dir(&data_dir);
        assert!(dgvoodoo_installed(&dst));
        assert!(dst.join("dgVoodooCpl.exe").is_file());
        assert!(dst.join("dgVoodoo.default.conf").is_file());
        let conf = fs::read_to_string(dst.join("dgVoodoo.conf")).unwrap();
        assert!(conf.contains("FastVideoMemoryAccess                = true"));
        assert!(conf.contains("VRAM                                 = 1024"));
        assert!(!dst.join("dxgi.dll").exists());
        assert!(dst.join("dxgi.dll.disabled").is_file());
        assert_eq!(detect_reshade_dll_state(&data_dir), Some(false));
        assert!(dst.join("ReShade.ini").is_file());
        assert!(dst.join("reshade-shaders/Shaders/bloom.fx").is_file());

        assert!(!migrate_v1_dgvoodoo_and_reshade_inner(
            &v1_root,
            &data_dir,
            &host_exe,
            false,
            &d3d8_hash,
            &cpl_hash,
            &[&sha256_hex(SAMPLE_STOCK_CONF.as_bytes())],
        ));

        let data_dir2 = root.join("v2-data-custom");
        let custom_conf =
            "[General]\nOutputAPI = d3d11_fl11_0\n[DirectX]\nResolution = 2x\nVRAM = 2048\n";
        fs::write(v1_dg.join("dgVoodoo.conf"), custom_conf).unwrap();
        fs::write(v1_dg.join("dgVoodooCpl.exe"), b"tampered-cpl").unwrap();
        assert!(migrate_v1_dgvoodoo_and_reshade_inner(
            &v1_root,
            &data_dir2,
            &host_exe,
            true,
            &d3d8_hash,
            &cpl_hash,
            &[&sha256_hex(SAMPLE_STOCK_CONF.as_bytes())],
        ));
        let dst2 = dgvoodoo_dir(&data_dir2);
        assert_eq!(
            fs::read_to_string(dst2.join("dgVoodoo.conf")).unwrap(),
            custom_conf
        );
        assert!(
            !dst2.join("dgVoodooCpl.exe").exists(),
            "mismatched CPL hash must not migrate"
        );
        assert!(dst2.join("dxgi.dll").is_file());
        assert_eq!(detect_reshade_dll_state(&data_dir2), Some(true));
        apply_dgvoodoo_config(&data_dir2, None).unwrap();
        let reset_conf = fs::read_to_string(dst2.join("dgVoodoo.conf")).unwrap();
        assert!(reset_conf.contains("Resolution                           = unforced"));
        assert!(reset_conf.contains("VRAM                                 = 1024"));
    }

    #[test]
    fn legacy_reshade_migration_leaves_manual_proxies_in_their_chosen_state() {
        let root = TestDir::new("legacy-reshade-proxy");
        let v1 = root.join("old");
        let src = v1.join("Runtime/reshade");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ReShade.ini"), b"prior settings").unwrap();
        fs::create_dir_all(src.join("reshade-shaders")).unwrap();
        fs::write(src.join("reshade-shaders/legacy.fx"), b"old").unwrap();
        for with_proxy in [false, true] {
            if with_proxy {
                fs::write(src.join("dxgi.dll"), b"prior proxy").unwrap();
            }
            for name in ["dxgi.dll", "d3d11.dll"] {
                for enabled in [true, false] {
                    let data = root.join(format!("{name}-{with_proxy}-{enabled}"));
                    let dir = dgvoodoo_dir(&data);
                    fs::create_dir_all(&dir).unwrap();
                    fs::write(dir.join("RESHADE.INI"), b"manual settings").unwrap();
                    fs::create_dir(dir.join("ReShade-Shaders")).unwrap();
                    fs::write(dir.join("ReShade-Shaders/custom.fx"), b"custom").unwrap();
                    let active = dir.join(name);
                    let disabled = dir.join(format!("{name}.disabled"));
                    let (before, after) = if enabled { (active, disabled) } else { (disabled, active) };
                    fs::write(&before, b"manual proxy").unwrap();
                    migrate_v1_dgvoodoo_and_reshade(&v1, &data, &root.join("host"), !enabled);
                    assert_eq!(fs::read(dir.join("RESHADE.INI")).unwrap(), b"manual settings");
                    assert_eq!(fs::read(dir.join("ReShade-Shaders/custom.fx")).unwrap(), b"custom");
                    assert!(!dir.join("reshade-shaders/legacy.fx").exists());
                    #[cfg(target_os = "linux")]
                    assert!(!dir.join("ReShade.ini").exists());
                    assert_eq!(detect_reshade_dll_state(&data), Some(enabled));
                    assert_eq!(fs::read(&before).unwrap(), b"manual proxy");
                    assert!(!after.exists());
                    if name == "d3d11.dll" {
                        assert!(!dir.join("dxgi.dll").exists());
                        assert!(!dir.join("dxgi.dll.disabled").exists());
                    }
                    set_reshade_enabled(&data, !enabled).unwrap();
                    assert!(!before.exists());
                    assert_eq!(fs::read(after).unwrap(), b"manual proxy");
                }
            }
        }
    }

    #[test]
    fn legacy_migration_keeps_local_files_after_removal_or_a_partial_install() {
        let root = TestDir::new("dg-migrate-again");
        let v1 = root.join("v1");
        let src = v1.join("Runtime/dgvoodoo/2.87.6");
        let data = root.join("data");
        let host = root.join("pol.exe");
        fs::create_dir_all(&src).unwrap();
        fs::write(&host, b"host").unwrap();
        fs::write(src.join("D3D8.dll"), b"renderer").unwrap();
        fs::write(src.join("dgVoodooCpl.exe"), b"panel").unwrap();
        fs::write(src.join("dgVoodoo.conf"), SAMPLE_STOCK_CONF).unwrap();
        let migrate = || migrate_v1_dgvoodoo_and_reshade_inner(
            &v1, &data, &host, false, &sha256_hex(b"renderer"), &sha256_hex(b"panel"), &[],
        );
        assert!(migrate());
        let dir = dgvoodoo_dir(&data);
        let config = dir.join("dgVoodoo.conf");
        let user = b"[DirectX]\nResolution = 2560x1440\n; player settings\n";
        fs::write(&config, user).unwrap();
        fs::write(dir.join("dgVoodoo.default.conf"), b"player default").unwrap();
        remove_managed_dgvoodoo(
            &data, &sha256_hex(b"renderer"), &sha256_hex(b"panel"), DG.tuned,
        ).unwrap();
        assert_eq!(fs::read(dir.join("dgVoodoo.default.conf")).unwrap(), b"player default");
        assert_eq!(fs::read(&config).unwrap(), user);
        assert!(migrate());
        assert_eq!(fs::read(&config).unwrap(), user);

        let copy = dir.join("pol.exe");
        fs::remove_file(&copy).unwrap();
        fs::write(dir.join("dgVoodooCpl.exe"), b"custom panel").unwrap();
        fs::write(dir.join("dgVoodoo.default.conf"), b"local default").unwrap();
        assert!(migrate());
        assert_eq!(fs::read(&copy).unwrap(), b"host");
        assert_eq!(fs::read(&config).unwrap(), user);
        assert_eq!(fs::read(dir.join("dgVoodooCpl.exe")).unwrap(), b"custom panel");
        assert_eq!(fs::read(dir.join("dgVoodoo.default.conf")).unwrap(), b"local default");

        fs::remove_file(&copy).unwrap();
        fs::write(dir.join("D3D8.dll"), b"custom renderer").unwrap();
        assert!(!migrate());
        assert!(!copy.exists());
        assert_eq!(fs::read(dir.join("D3D8.dll")).unwrap(), b"custom renderer");
    }

    #[test]
    fn graphics_files_reject_invalid_unicode_without_rewriting_settings() {
        let data = TestDir::new("malformed-settings");
        let dir = dgvoodoo_dir(&data);
        fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("ReShade.ini");
        let preset = data.join("MyPreset.ini");
        fs::write(&preset, b"Techniques=Luma").unwrap();
        for invalid in [
            &[0xff, 0xfe, 0, 0xd8][..],
            &[0xfe, 0xff, 0xd8, 0],
            &[0xff, 0xfe, 0x41],
            &[0xef, 0xbb, 0xbf, 0x80],
        ] {
            fs::write(&ini, invalid).unwrap();
            assert!(apply_reshade_preset(&data, &preset).is_err());
            assert_eq!(fs::read(&ini).unwrap(), invalid);
            assert!(!dir.join("CrystalPreset.ini").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn graphics_files_avoid_parallel_configs_and_redirected_writes() {
        let data = TestDir::new("mixed-dxvk");
        let folder = data.join("graphics");
        fs::create_dir(&folder).unwrap();
        let manual = folder.join("DXVK.CONF");
        fs::write(&manual, b"dxvk.hud = fps").unwrap();
        assert_eq!(ensure_managed_dxvk_conf(&data).unwrap(), manual);
        assert!(!folder.join("dxvk.conf").exists());
        fs::write(folder.join("dxvk.conf"), b"other").unwrap();
        assert!(ensure_managed_dxvk_conf(&data).is_err());
        assert_eq!(fs::read(&manual).unwrap(), b"dxvk.hud = fps");

        let linked = TestDir::new("linked-graphics");
        let outside = TestDir::new("other-graphics");
        std::os::unix::fs::symlink(outside.path(), linked.join("graphics")).unwrap();
        assert!(ensure_managed_dxvk_conf(&linked).is_err());
        assert!(!outside.join("dxvk.conf").exists());
    }

    #[test]
    fn managed_dxvk_conf_stages_defaults_without_batching_and_preserves_user_edits() {
        let root = TestDir::new("dxvk-conf");
        let path = ensure_managed_dxvk_conf(root.path()).expect("stage dxvk.conf");
        assert_eq!(path, dxvk_conf_path(root.path()));
        let initial = fs::read_to_string(&path).unwrap();
        assert!(initial.contains("d3d9.maxFrameLatency = 1"));
        assert!(initial.contains("dxvk.enableGraphicsPipelineLibrary = Auto"));
        let active_lines: Vec<&str> = initial
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert!(
            !active_lines
                .iter()
                .any(|l| l.to_ascii_lowercase().starts_with("d3d8.batching")),
            "d3d8.batching must not be forced yet"
        );

        let custom = format!("{initial}dxvk.hud = fps\n");
        fs::write(&path, &custom).unwrap();
        let path2 = ensure_managed_dxvk_conf(root.path()).expect("preserve user dxvk.conf");
        assert_eq!(path2, path);
        assert_eq!(fs::read_to_string(&path).unwrap(), custom);
    }

    #[test]
    fn apply_reshade_preset_preserves_non_utf8_and_utf16_ini_and_propagates_read_errors() {
        let root = TestDir::new("reshade-enc");
        let data_dir = root.join("data");
        let dir = dgvoodoo_dir(&data_dir);
        fs::create_dir_all(&dir).unwrap();
        let preset_src = root.join("preset.ini");
        // Include CP1252 0x80 ('€'), 0x96 ('–'), and 0xE9 ('é') in preset.ini too.
        let mut preset_cp1252 = b"; Preset Caf".to_vec();
        preset_cp1252.push(0xE9);
        preset_cp1252.push(b' ');
        preset_cp1252.push(0x80);
        preset_cp1252.push(0x96);
        preset_cp1252.extend_from_slice(b"1\nTechniques=CAS\n");
        fs::write(&preset_src, preset_cp1252).unwrap();

        // 1. CP1252 / Latin-1 bytes (0xE9 'é', 0x80 '€', 0x96 '–') in ReShade.ini and preset.ini
        // must be decoded accurately to their exact Unicode scalars with zero U+FFFD replacement.
        let mut cp1252 = b"[GENERAL]\nEffectSearchPaths=C:\\Users\\Ren".to_vec();
        cp1252.push(0xE9);
        cp1252.extend_from_slice(b"\\Caf");
        cp1252.push(0xE9);
        cp1252.push(b'\\');
        cp1252.push(0x80);
        cp1252.push(0x96);
        cp1252.extend_from_slice(b"Shaders\n[INPUT]\nKeyOverlay=36,0,0,0\n");
        fs::write(dir.join("ReShade.ini"), cp1252).unwrap();
        let staged_preset = apply_reshade_preset(&data_dir, &preset_src).unwrap();
        let out_cp = fs::read_to_string(dir.join("ReShade.ini")).unwrap();
        assert!(!out_cp.contains('\u{FFFD}'));
        assert!(out_cp.contains("EffectSearchPaths=C:\\Users\\René\\Café\\€–Shaders"));
        assert!(out_cp.contains("KeyOverlay=36,0,0,0"));
        assert!(out_cp.contains(r"PresetPath=.\CrystalPreset.ini"));
        let out_preset = fs::read_to_string(&staged_preset).unwrap();
        assert!(!out_preset.contains('\u{FFFD}'));
        assert!(out_preset.contains("; Preset Café €–1"));
        assert!(out_preset.contains("Techniques=CAS"));

        // 2. UTF-16LE with BOM ReShade.ini must be decoded and preserved cleanly.
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "[GENERAL]\r\nPerformanceMode=1\r\n[OVERLAY]\r\nShowFPS=1\r\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(dir.join("ReShade.ini"), utf16).unwrap();
        apply_reshade_preset(&data_dir, &preset_src).unwrap();
        let out_u16 = fs::read_to_string(dir.join("ReShade.ini")).unwrap();
        assert!(out_u16.contains("PerformanceMode=1"));
        assert!(out_u16.contains("ShowFPS=1"));
        assert!(out_u16.contains(r"PresetPath=.\CrystalPreset.ini"));

        // 3. Non-NotFound I/O error (ReShade.ini is a directory) must return Err rather than wiping.
        fs::remove_file(dir.join("ReShade.ini")).unwrap();
        fs::create_dir(dir.join("ReShade.ini")).unwrap();
        assert!(apply_reshade_preset(&data_dir, &preset_src).is_err());
    }

    #[test]
    fn dgvoodoo_fast_skip_requires_verified_d3d8_cpl_and_default_conf() {
        let root = TestDir::new("dg-fast-skip");
        let dir = dgvoodoo_dir(&root.join("data"));
        fs::create_dir_all(&dir).unwrap();

        let d3d8 = fake_pe_bytes_tagged(b"dg-d3d8");
        let cpl = fake_pe_bytes_tagged(b"dg-cpl");
        let d3d8_hash = sha256_hex(&d3d8);
        let cpl_hash = sha256_hex(&cpl);

        fs::write(dir.join("D3D8.dll"), &d3d8).unwrap();
        fs::write(dir.join("dgVoodooCpl.exe"), &cpl).unwrap();
        fs::write(dir.join("pol.exe"), b"host").unwrap();
        fs::write(dir.join("dgVoodoo.conf"), SAMPLE_STOCK_CONF).unwrap();
        fs::write(dir.join("dgVoodoo.default.conf"), SAMPLE_STOCK_CONF).unwrap();
        assert!(dgvoodoo_complete_and_verified_with_hashes(&dir, &d3d8_hash, &cpl_hash));

        // Missing dgVoodoo.default.conf must fail fast-skip so repair restores it.
        fs::remove_file(dir.join("dgVoodoo.default.conf")).unwrap();
        assert!(!dgvoodoo_complete_and_verified_with_hashes(&dir, &d3d8_hash, &cpl_hash));
        fs::write(dir.join("dgVoodoo.default.conf"), SAMPLE_STOCK_CONF).unwrap();

        // Corrupt dgVoodooCpl.exe must fail fast-skip.
        fs::write(dir.join("dgVoodooCpl.exe"), b"tampered").unwrap();
        assert!(!dgvoodoo_complete_and_verified_with_hashes(&dir, &d3d8_hash, &cpl_hash));
        fs::write(dir.join("dgVoodooCpl.exe"), &cpl).unwrap();

        // Corrupt D3D8.dll must fail fast-skip.
        fs::write(dir.join("D3D8.dll"), b"tampered").unwrap();
        assert!(!dgvoodoo_complete_and_verified_with_hashes(&dir, &d3d8_hash, &cpl_hash));
    }
