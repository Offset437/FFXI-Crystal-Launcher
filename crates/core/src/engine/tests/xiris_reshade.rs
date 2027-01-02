use super::*;
use crate::graphics::{ReShadeFiles, XIrisReShadeState, dgvoodoo_dir, xiris_dir};
use crate::util::synthetic_pe32_with_exports;
use std::fs;
use std::time::Instant;

fn wait_for_reshade(engine: &mut Engine) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.xiris_job.as_ref().is_some_and(|j| j.active) {
        assert!(Instant::now() < deadline);
        engine.poll_events();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn reshade_recheck_reads_each_wrapper_without_changing_a_players_files() {
    let data = TestDir::new("reshade-refresh");
    let dir = xiris_dir(&data);
    let dg = dgvoodoo_dir(&data);
    let shaders = dir.join("RESHade-shaders/Shaders/Custom");
    let presets = dir.join("reshade-presets");
    fs::create_dir_all(&shaders).unwrap();
    fs::create_dir_all(&presets).unwrap();
    fs::create_dir_all(&dg).unwrap();
    let ini = dir.join("ReShade.ini");
    let mine = presets.join("My preset.ini");
    let defaults = "[GENERAL]\nEffectSearchPaths=.\\reshade-shaders\\Shaders\\**\n";
    fs::write(&ini, defaults).unwrap();
    fs::write(dg.join("ReShade.ini"), "[GENERAL]\nPresetPath=.\\Cherry.ini").unwrap();
    fs::write(dg.join("Cherry.ini"), "Techniques=Other@Other.fx").unwrap();
    let mut engine = new_seeded_for_test(&data);
    let check = |e: &mut Engine| {
        e.dispatch(EngineAction::CheckReShadeFiles);
        e.snapshot().xiris_preset.files
    };
    assert_eq!(check(&mut engine), ReShadeFiles::NoPreset);
    let cfg = format!("{defaults}PresetPath=.\\reshade-presets\\My preset.ini\n");
    fs::write(&ini, &cfg).unwrap();
    assert_eq!(check(&mut engine), ReShadeFiles::MissingPreset);
    fs::write(&mine, "Techniques=,\n[Other.fx]\nTechniques=Ignore").unwrap();
    assert_eq!(check(&mut engine), ReShadeFiles::NoTechniques);
    let selected = "\u{feff}Techniques=Grade@base.fx,Tint@Color.fx\n[Color.fx]\nBlend=0.2\n";
    fs::write(&mine, selected).unwrap();
    assert_eq!(check(&mut engine), ReShadeFiles::NoShaders);
    fs::write(shaders.join("BASE.FX"), "first").unwrap();
    fs::write(shaders.join("Color.fx"), "").unwrap();
    assert_eq!(check(&mut engine), ReShadeFiles::MissingShader);
    fs::write(shaders.join("Color.fx"), "second").unwrap();
    assert_eq!(check(&mut engine), ReShadeFiles::SourcesFound);
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.xiris_preset.name.as_deref(), Some("My preset.ini"));
    assert_eq!(snapshot.dg_preset.name.as_deref(), Some("Cherry.ini"));
    assert_eq!(snapshot.dg_preset.files, ReShadeFiles::Unchecked);
    engine.config.settings.privacy_mode = true;
    assert_eq!(engine.snapshot().xiris_preset.name.as_deref(), Some("••••••"));
    assert_eq!(engine.snapshot().dg_preset.name.as_deref(), Some("••••••"));
    assert_eq!(fs::read_to_string(&ini).unwrap(), cfg);
    assert_eq!(fs::read_to_string(&mine).unwrap(), selected);
}

#[test]
fn reshade_check_refreshes_the_dll_even_with_a_valid_preset() {
    let data = TestDir::new("reshade-dll-refresh");
    let xi = xiris_dir(&data);
    let dg = dgvoodoo_dir(&data);
    fs::create_dir_all(&xi).unwrap();
    fs::create_dir_all(&dg).unwrap();
    for name in ["d3d8.dll", "xiris-helper.exe", "pol.exe", "dxgi.dll"] {
        fs::write(xi.join(name), b"original").unwrap();
    }
    let mut engine = new_seeded_for_test(&data);
    engine.config.settings.xiris_reshade_sha256 = Some(crate::util::sha256_hex(b"original"));
    engine.refresh_fs_probe_cache();
    assert_eq!(engine.snapshot().xiris_reshade, XIrisReShadeState::Enabled);
    fs::write(xi.join("dxgi.dll"), b"player edit").unwrap();
    engine.dispatch(EngineAction::CheckReShadeFiles);
    assert_eq!(engine.snapshot().xiris_reshade, XIrisReShadeState::External);
    fs::remove_file(xi.join("dxgi.dll")).unwrap();
    fs::write(dg.join("DXGI.DLL"), b"mine").unwrap();
    engine.dispatch(EngineAction::CheckReShadeFiles);
    assert_eq!(engine.snapshot().xiris_reshade, XIrisReShadeState::Missing);
    assert!(engine.snapshot().settings.reshade_enabled);
    fs::remove_file(dg.join("DXGI.DLL")).unwrap();
    engine.dispatch(EngineAction::CheckReShadeFiles);
    assert!(!engine.snapshot().settings.reshade_enabled);
}

#[test]
fn dg_reshade_missing_runtime_cannot_be_enabled() {
    let data = TestDir::new("reshade-dll-missing");
    let mut engine = new_seeded_for_test(&data);
    engine.dispatch(EngineAction::ToggleReShade);
    assert!(!engine.snapshot().settings.reshade_enabled);
    assert!(!dgvoodoo_dir(&data).exists());
    let preset = data.join("My preset.ini");
    fs::write(&preset, "Techniques=Light").unwrap();
    engine.dispatch(EngineAction::SetReShadePreset(preset));
    assert!(!engine.snapshot().settings.reshade_enabled);
    assert!(
        !engine
            .logs
            .snapshot()
            .iter()
            .any(|e| e.message.contains("Enabled ReShade"))
    );
}

#[test]
fn dg_reshade_changes_wait_for_the_game_and_wrapper_job() {
    let data = TestDir::new("reshade-in-use");
    let dir = dgvoodoo_dir(&data);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("dxgi.dll"), b"mine").unwrap();
    let preset = data.join("Other.ini");
    fs::write(&preset, "Techniques=Other").unwrap();
    let mut engine = new_seeded_for_test(&data);
    engine.dg_job = Some(graphics::DgVoodooProgress {
        active: true,
        step: String::new(),
        percent: 0,
        error: None,
    });
    let check_unchanged = |e: &mut Engine| {
        e.dispatch(EngineAction::ToggleReShade);
        assert_eq!(fs::read(dir.join("dxgi.dll")).unwrap(), b"mine");
        e.dispatch(EngineAction::SetReShadePreset(preset.clone()));
        assert!(!dir.join("ReShade.ini").exists());
    };
    check_unchanged(&mut engine);
    engine.dg_job = None;
    let session = engine.sessions.entry("main".into()).or_default();
    session.lamp = AccountLamp::Game;
    session.host_wrapper = GraphicsWrapper::DgVoodoo2;
    check_unchanged(&mut engine);
}

#[test]
fn reshade_choices_keep_dg_disabled_when_selecting_a_preset() {
    let data = TestDir::new("dg-disabled-preset");
    let dir = dgvoodoo_dir(&data);
    fs::create_dir_all(&dir).unwrap();
    let dll = dir.join("d3d11.DLL.disabled");
    fs::write(&dll, "existing runtime").unwrap();
    let preset = data.join("Daylight.ini");
    fs::write(&preset, "Techniques=New").unwrap();
    let mut engine = new_seeded_for_test(&data);
    engine.dispatch(EngineAction::SetReShadePreset(preset));
    let snap = engine.snapshot();
    assert_eq!(snap.dg_reshade, XIrisReShadeState::Disabled);
    assert!(!snap.settings.reshade_enabled);
    assert_eq!(fs::read(&dll).unwrap(), b"existing runtime");
    assert_eq!(
        fs::read(dir.join("CrystalPreset.ini")).unwrap(),
        b"Techniques=New"
    );
}

#[cfg(unix)]
#[test]
fn reshade_choices_leave_ambiguous_sources_unverified() {
    use crate::graphics::ReShadePreset;
    let data = TestDir::new("reshade-conflict");
    let dir = xiris_dir(&data);
    let shaders = dir.join("reshade-shaders/Shaders");
    fs::create_dir_all(&shaders).unwrap();
    fs::write(
        dir.join("ReShade.ini"),
        "[GENERAL]\nPresetPath=Day.ini\nEffectSearchPaths=./reshade-shaders/Shaders",
    )
    .unwrap();
    fs::write(dir.join("Day.ini"), "Techniques=Warm@Warm.fx").unwrap();
    fs::write(shaders.join("Warm.fx"), "warm").unwrap();
    for other in [
        dir.join("RESHADE.ini"),
        dir.join("DAY.ini"),
        shaders.join("WARM.FX"),
    ] {
        assert_eq!(
            ReShadePreset::inspect(&dir).files,
            ReShadeFiles::SourcesFound
        );
        fs::write(&other, "other").unwrap();
        assert_eq!(
            ReShadePreset::inspect(&dir).files,
            ReShadeFiles::Unchecked,
            "{other:?}"
        );
        fs::remove_file(other).unwrap();
    }
}

#[test]
fn reshade_direct_search_does_not_count_nested_shaders() {
    use crate::graphics::ReShadePreset;
    let data = TestDir::new("reshade-direct");
    let dir = dgvoodoo_dir(&data);
    let shaders = dir.join("reshade-shaders/Shaders");
    let ini = dir.join("ReShade.ini");
    fs::create_dir_all(shaders.join("Nested")).unwrap();
    fs::write(dir.join("Dawn.ini"), "Techniques=Dawn@Dawn.fx").unwrap();
    let inspect = |path: &str| {
        fs::write(&ini, format!("[GENERAL]\nPresetPath=.\\Dawn.ini\nEffectSearchPaths={path}")).unwrap();
        ReShadePreset::inspect(&dir).files
    };
    let direct = r".\reshade-shaders\Shaders";
    fs::write(shaders.join("Nested/Dawn.fx"), "nested").unwrap();
    assert_eq!(inspect(direct), ReShadeFiles::NoShaders);
    assert_eq!(inspect(r".\reshade-shaders\Shaders\**"), ReShadeFiles::SourcesFound);
    fs::write(shaders.join("Other.fx"), "other").unwrap();
    assert_eq!(inspect(direct), ReShadeFiles::MissingShader);
    fs::write(shaders.join("Dawn.fx"), "direct").unwrap();
    assert_eq!(inspect(direct), ReShadeFiles::SourcesFound);
    assert_eq!(inspect("./ReShade-Shaders/SHADERS"), ReShadeFiles::SourcesFound);
    assert_eq!(inspect("./reshade-shaders/Shaders/Nested"), ReShadeFiles::Unchecked);
    assert_eq!(inspect("./reshade-shaders/Shaders,../custom"), ReShadeFiles::Unchecked);
}

#[test]
fn reshade_startup_override_and_default_do_not_overwrite_the_selected_preset() {
    use crate::graphics::ReShadePreset;
    let data = TestDir::new("reshade-startup");
    let dir = xiris_dir(&data);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("ReShadePreset.ini"), "Techniques=").unwrap();
    let default = ReShadePreset::inspect(&dir);
    assert_eq!(default.name.as_deref(), Some("ReShadePreset.ini"));
    assert_eq!(default.files, ReShadeFiles::NoTechniques);
    assert!(!default.startup_override);
    let ini = dir.join("ReShade.ini");
    let text = "[GENERAL]\nStartupPresetPath=.\\First.ini\nPresetPath=.\\Last.ini\n";
    fs::write(&ini, text).unwrap();
    fs::write(dir.join("First.ini"), "Techniques=").unwrap();
    let selected = ReShadePreset::inspect(&dir);
    assert_eq!(selected.name.as_deref(), Some("First.ini"));
    assert_eq!(selected.files, ReShadeFiles::NoTechniques);
    assert!(selected.startup_override);
    assert_eq!(fs::read_to_string(&ini).unwrap(), text);
    fs::write(
        &ini,
        "[GENERAL]\nStartupPresetPath=\"\"\nPresetPath=.\\First.ini\n",
    )
    .unwrap();
    let selected = ReShadePreset::inspect(&dir);
    assert!(!selected.startup_override);
    assert_eq!(selected.name.as_deref(), Some("First.ini"));
}

#[test]
fn reshade_leaves_external_layouts_unverified() {
    use crate::graphics::ReShadePreset;
    let data = TestDir::new("reshade-external");
    let dir = xiris_dir(&data);
    fs::create_dir_all(&dir).unwrap();
    let ini = dir.join("ReShade.ini");
    for path in [r"C:\Custom\private.ini", r"..\private.ini", r"\\other\share\private.ini"] {
        fs::write(&ini, format!("[GENERAL]\nPresetPath={path}")).unwrap();
        let check = ReShadePreset::inspect(&dir);
        assert_eq!(check.files, ReShadeFiles::Unchecked);
        assert_eq!(check.name.as_deref(), Some("private.ini"));
    }
    fs::write(&ini, "[GENERAL]\nPresetPath=local.ini\nEffectSearchPaths=MyEffects").unwrap();
    fs::write(dir.join("local.ini"), "Techniques=Custom@Custom.fx").unwrap();
    assert_eq!(ReShadePreset::inspect(&dir).files, ReShadeFiles::Unchecked);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(data.path(), dir.join("reshade-presets")).unwrap();
        fs::write(data.join("other.ini"), "Techniques=").unwrap();
        fs::write(&ini, "[GENERAL]\nPresetPath=.\\reshade-presets\\other.ini").unwrap();
        assert_eq!(ReShadePreset::inspect(&dir).files, ReShadeFiles::Unchecked);
    }
}

#[test]
fn xiris_and_dgvoodoo_reshade_are_independent_across_restarts_and_wrapper_switches() {
    let data = TestDir::new("engine-xiris-reshade");
    let dir = xiris_dir(&data);
    let dg = dgvoodoo_dir(&data);
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&dg).unwrap();
    for name in ["d3d8.dll", "xiris-helper.exe", "pol.exe", "d3d12.dll"] {
        fs::write(dir.join(name), b"original").unwrap();
    }
    fs::write(dg.join("dxgi.dll.disabled"), b"dg-reshade").unwrap();
    fs::write(dg.join("CrystalPreset.ini"), b"My dg preset").unwrap();
    let src = data.join("ReShade32.dll");
    let bytes = synthetic_pe32_with_exports(&[
        "ReShadeVersion",
        "CreateDXGIFactory2",
        "ReShadeCreateEffectRuntime",
    ]);
    fs::write(&src, &bytes).unwrap();
    let mut engine = new_seeded_for_test(&data);
    engine.config.settings.warm_standby = false;
    let switch = |wrapper| EngineAction::SetInstallWrapper {
        install_id: "retail-us".into(),
        wrapper,
    };
    engine.dispatch(switch(GraphicsWrapper::XIris));
    engine.dispatch(EngineAction::InstallXIrisReShade(src));
    wait_for_reshade(&mut engine);
    assert_eq!(engine.snapshot().xiris_reshade, XIrisReShadeState::Enabled);
    let preset = data.join("Light.ini");
    fs::write(&preset, "Techniques=Light").unwrap();
    engine.dispatch(EngineAction::SetXIrisReShadePreset(preset));
    wait_for_reshade(&mut engine);
    assert_eq!(
        engine.snapshot().xiris_preset.name.as_deref(),
        Some("Light.ini")
    );
    let settings = fs::read(dir.join("ReShade.ini")).unwrap();
    engine.dispatch(EngineAction::SetXIrisReShadePreset(
        data.join("invalid.txt"),
    ));
    wait_for_reshade(&mut engine);
    assert!(engine.xiris_job.as_ref().is_some_and(|j| j.error.is_some()));
    assert_eq!(fs::read(dir.join("ReShade.ini")).unwrap(), settings);
    assert_eq!(engine.snapshot().xiris_reshade, XIrisReShadeState::Enabled);
    let session = engine.sessions.entry("main".into()).or_default();
    session.lamp = AccountLamp::Game;
    session.host_wrapper = GraphicsWrapper::XIris;
    engine.dispatch(EngineAction::ToggleXIrisReShade);
    assert!(
        engine
            .xiris_job
            .as_ref()
            .is_some_and(|j| !j.active && j.error.is_some())
    );
    assert_eq!(fs::read(dir.join("dxgi.dll")).unwrap(), bytes);
    // A pre-signed session that has never entered the game must not be signed out.
    let session = engine.sessions.get_mut("main").unwrap();
    session.lamp = AccountLamp::SignedIn;
    session.signed_in = true;
    session.attached_hook = None;
    engine.dispatch(EngineAction::ToggleXIrisReShade);
    // A second click or removal during the worker must not race the first request.
    engine.dispatch(EngineAction::ToggleXIrisReShade);
    engine.dispatch(EngineAction::RemoveXIris);
    wait_for_reshade(&mut engine);
    assert!(engine.sessions["main"].signed_in);
    engine.dispatch(switch(GraphicsWrapper::DgVoodoo2));
    engine.dispatch(EngineAction::ToggleReShade);
    assert_eq!(fs::read(dg.join("dxgi.dll")).unwrap(), b"dg-reshade");
    assert_eq!(
        fs::read(dg.join("CrystalPreset.ini")).unwrap(),
        b"My dg preset"
    );
    assert_eq!(fs::read(dir.join("dxgi.dll.disabled")).unwrap(), bytes);
    for name in ["d3d8.dll", "xiris-helper.exe", "pol.exe", "d3d12.dll"] {
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"original");
    }
    drop(engine);
    let mut reopened = Engine::new(data.to_path_buf(), PathBuf::from("nonexistent-pol.exe"));
    assert!(reopened.snapshot().settings.reshade_enabled);
    assert_eq!(
        reopened.snapshot().xiris_reshade,
        XIrisReShadeState::Disabled
    );
    reopened.dispatch(switch(GraphicsWrapper::XIris));
    reopened.dispatch(EngineAction::ToggleXIrisReShade);
    wait_for_reshade(&mut reopened);
    assert_eq!(fs::read(dir.join("dxgi.dll")).unwrap(), bytes);
    assert!(reopened.snapshot().settings.reshade_enabled);
    fs::write(dir.join("dxgi.dll"), b"manual edit").unwrap();
    reopened.dispatch(EngineAction::ToggleXIrisReShade);
    wait_for_reshade(&mut reopened);
    assert!(
        reopened
            .xiris_job
            .as_ref()
            .is_some_and(|j| j.error.is_some())
    );
    assert_eq!(
        reopened.snapshot().xiris_reshade,
        XIrisReShadeState::External
    );
    assert_eq!(fs::read(dir.join("dxgi.dll")).unwrap(), b"manual edit");
}
