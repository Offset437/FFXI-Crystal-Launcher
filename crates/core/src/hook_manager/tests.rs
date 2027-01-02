use super::ashita::sanitize_ashita_script_name;
use super::*;
use crate::discovery::is_valid_ashita_boot_ini;
use crate::util::TestDir;
use std::fs;

fn fake_pe_with_version(a: u16, b: u16, c: u16, d: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    buf[0..2].copy_from_slice(b"MZ");
    let off = 0x40;
    buf[off..off + 4].copy_from_slice(&[0xBD, 0x04, 0xEF, 0xFE]);
    buf[off + 4..off + 8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    let fms = ((a as u32) << 16) | (b as u32);
    let fls = ((c as u32) << 16) | (d as u32);
    buf[off + 8..off + 12].copy_from_slice(&fms.to_le_bytes());
    buf[off + 12..off + 16].copy_from_slice(&fls.to_le_bytes());
    buf
}

#[test]
fn only_pristine_unconfigured_session_helpers_are_hidden() {
    let root = TestDir::new("exit-inventory");
    let helper = |i| {
        let name = format!("CrystalExit{i:016x}");
        let dir = root.join("addons").join(&name);
        fs::create_dir_all(&dir).unwrap();
        let source = if i % 3 == 0 {
            crystal_ipc::WINDOWER_CONFIG_EXIT_SCRIPT
        } else {
            crystal_ipc::WINDOWER_EXIT_SCRIPT
        };
        fs::write(dir.join(format!("{name}.lua")), source).unwrap();
        (dir, name)
    };
    let visible = || scan_windower_inventory(&root).0.into_iter()
        .filter(|item| item.kind == HookItemKind::Addon)
        .map(|item| item.name).collect::<Vec<_>>();
    for i in 0..6 {
        let (dir, _) = helper(i);
        if i == 0 || i == 3 {
            fs::write(dir.join("config"), if i == 0 { b"?" } else { b"+" }).unwrap();
        }
        if i % 2 == 1 {
            fs::write(dir.join("shutdown"), b"?1800000000").unwrap();
        }
    }
    assert!(visible().is_empty());
    let (dir, edited) = helper(6);
    fs::write(dir.join(format!("{edited}.lua")), b"-- player edit").unwrap();
    let (dir, extended) = helper(8);
    fs::create_dir(dir.join("data")).unwrap();
    let (dir, changed_marker) = helper(12);
    fs::write(dir.join("config"), b"+edited").unwrap();
    let (dir, extra_marker) = helper(13);
    fs::write(dir.join("config"), b"?").unwrap();
    let (_, saved) = helper(9);
    fs::create_dir(root.join("scripts")).unwrap();
    fs::write(root.join("scripts/init.txt"), format!("lua load {saved}\r\n")).unwrap();
    let names = visible();
    assert_eq!(names.len(), 5, "{names:?}");
    for name in [edited, extended, changed_marker, extra_marker, saved] {
        assert!(names.contains(&name));
    }
}

#[test]
fn safe_hook_item_name_rejects_traversal_devices_and_metacharacters() {
    for good in ["LuaCore", "DistancePlus", "findAll", "my-addon_2", "xiris", "v1.2_plug"] {
        assert!(is_safe_hook_item_name(good), "expected valid name: {good}");
    }
    let too_long = "a".repeat(65);
    for bad in [
        "",
        ".",
        "..",
        "../evil",
        "foo/bar",
        "foo\\bar",
        "foo..bar",
        "-flag",
        ".hidden",
        "trailing.",
        "<addon>",
        "foo&bar",
        "foo;bar",
        "has space",
        "a\0b",
        "a\nb",
        "CON",
        "nul.txt",
        "COM1",
        "lpt9",
        too_long.as_str(),
    ] {
        assert!(!is_safe_hook_item_name(bad), "expected rejected name: {bad:?}");
    }
    assert_eq!(sanitize_ashita_script_name("default.txt ; comment").as_deref(), Some("default.txt"));
    assert_eq!(sanitize_ashita_script_name("../evil.txt"), None);
    assert_eq!(sanitize_ashita_script_name("sub/evil.txt"), None);
    assert_eq!(sanitize_ashita_script_name("default.ini"), None);
    for dev in ["CON.txt", "nul.txt", "COM1.txt", "LPT9.txt"] {
        assert_eq!(sanitize_ashita_script_name(dev), None, "expected rejected device script: {dev}");
    }
    for dev_ini in ["CON.ini", "nul.ini", "PRN.ini", "COM1.ini", "LPT1.ini"] {
        assert!(!is_valid_ashita_boot_ini(dev_ini), "expected rejected device ini: {dev_ini}");
    }
    assert!(is_valid_ashita_boot_ini("retail.ini"));
}

fn plugin_folder_with_unicode_note(folder: &str) -> TestDir {
    let dir = TestDir::new("plugin-unicode-note");
    let plugins = dir.join(folder);
    fs::create_dir_all(&plugins).unwrap();
    fs::write(plugins.join("説明書.md"), "local notes").unwrap();
    fs::write(plugins.join(".dll"), b"empty stem").unwrap();
    fs::write(plugins.join("My.Plugin.DlL"), b"placeholder").unwrap();
    dir
}

#[test]
fn windower_ignores_unicode_plugin_notes() {
    let dir = plugin_folder_with_unicode_note("plugins");
    let items = scan_windower_inventory(&dir).0;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "My.Plugin");
    assert_eq!(items[0].kind, HookItemKind::Plugin);
}

#[test]
fn ashita_ignores_unicode_plugin_notes() {
    for (folder, kind) in [("plugins", HookItemKind::Plugin), ("polplugins", HookItemKind::PolPlugin)] {
        let dir = plugin_folder_with_unicode_note(folder);
        let items = scan_ashita_inventory(&dir, None).3;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "My.Plugin");
        assert_eq!(items[0].kind, kind);
    }
}

#[test]
fn lua_addon_meta_parses_windower_ashita_comments_and_utf8_truncation() {
    let windower_lua = r#"
-- _addon.name = 'CommentedLine'
--[=[
_addon.author = 'CommentedBlock'
]=]
_addon.name = 'DistancePlus'
_addon.author = "Byrth"
_addon.version = '1.4.0.2'
_addon.description = [[
Shows exact target distance
and elevation offset.
]]
"#;
    let wm = parse_lua_addon_meta(windower_lua);
    assert_eq!(wm.name, "DistancePlus");
    assert_eq!(wm.author, "Byrth");
    assert_eq!(wm.version, "1.4.0.2");
    assert_eq!(wm.description, "Shows exact target distance and elevation offset.");
    assert_eq!(wm.url, None);

    let ashita_lua = r#"
addon.name    = 'xiris';
addon.author  = 'atom0s';
addon.version = 1.25;
addon.desc    = 'High-FPS camera & UI日本語テスト';
addon.link    = 'https://ashitaxi.com/tools/xiris';
"#;
    let am = parse_lua_addon_meta(ashita_lua);
    assert_eq!(am.name, "xiris");
    assert_eq!(am.author, "atom0s");
    assert_eq!(am.version, "1.25");
    assert_eq!(am.description, "High-FPS camera & UI日本語テスト");
    assert_eq!(am.url.as_deref(), Some("https://ashitaxi.com/tools/xiris"));

    let unsafe_link = parse_lua_addon_meta("addon.name = 'x'; addon.link = 'javascript:alert(1)'");
    assert_eq!(unsafe_link.url, None);

    // Multi-byte UTF-8 straddling the 16 KiB boundary must never panic.
    let mut huge = String::from("_addon.name = 'SafeUTF8'\n-- ");
    while huge.len() < 16 * 1024 - 2 {
        huge.push('a');
    }
    huge.push_str("🦀日本語_addon.author = 'IgnoredPast16KiB'");
    let hm = parse_lua_addon_meta(&huge);
    assert_eq!(hm.name, "SafeUTF8");
    assert_eq!(hm.author, "");
}

#[test]
fn windower_inventory_merges_catalog_init_txt_hidden_and_custom_items() {
    let dir = TestDir::new("hm-windower-scan");
    fs::create_dir_all(dir.join("updates")).unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::create_dir_all(dir.join("plugins/settings")).unwrap();
    fs::create_dir_all(dir.join("addons/libs")).unwrap();
    fs::create_dir_all(dir.join("addons/DistancePlus/data")).unwrap();
    fs::create_dir_all(dir.join("addons/MyLocalAddon")).unwrap();

    fs::write(
        dir.join("settings.xml"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <!-- <autoload><plugin>GhostComment</plugin></autoload> -->
  <autoload>
    <plugin>LuaCore</plugin>
    <addon>DistancePlus</addon>
  </autoload>
  <profile name="">
    <consolekey>Insert</consolekey>
    <uiscale>1</uiscale>
  </profile>
  <profile name="Multibox">
    <consolekey>F12</consolekey>
    <uiscale>1.25</uiscale>
    <alwaysenablegamepad>true</alwaysenablegamepad>
    <allowwinkey>true</allowwinkey>
  </profile>
</settings>"#,
    )
    .unwrap();

    fs::write(
        dir.join("scripts/init.txt"),
        "// load CommentedPlug\nload Config.DLL\nlua l findAll\nlua load MyLocalAddon\n",
    )
    .unwrap();

    fs::write(
        dir.join("updates/manifest.xml"),
        r#"<manifest><hook><version>4.7.9.8</version></hook><plugins>
  <plugin><name>LuaCore</name><version>4.3.0.0</version><required>true</required></plugin>
  <plugin><name>Config</name><version>1.2.0.0</version><description>Frame rate &amp; clipping</description></plugin>
  <plugin><name>SecretUninstalled</name><version>1.0.0.0</version><hidden>true</hidden></plugin>
  <plugin><name>SecretInstalled</name><version>1.1.0.0</version><hidden>true</hidden></plugin>
  <plugin><name>Timers</name><version>3.8.3.7</version></plugin>
  <plugin><name>Unknown</name><version>2.1.0.0</version></plugin>
</plugins></manifest>"#,
    )
    .unwrap();

    fs::write(
        dir.join("updates/addons.xml"),
        r#"<addons>
  <addon><name>Example</name><author>Windower</author><description>Template</description></addon>
  <addon>
    <name>DistancePlus</name>
    <author>Byrth</author>
    <description>Exact target distance</description>
    <support>author@example.com</support>
    <bugtracker>https://github.com/Windower/Lua</bugtracker>
  </addon>
  <addon><name>findAll</name><author>Zohno</author><description>Cross-character search</description></addon>
</addons>"#,
    )
    .unwrap();

    fs::write(dir.join("plugins/LuaCore.dll"), fake_pe_with_version(4, 3, 2, 1)).unwrap();
    fs::write(dir.join("plugins/SecretInstalled.dll"), fake_pe_with_version(1, 1, 0, 5)).unwrap();
    fs::write(dir.join("plugins/Timers.dll"), fake_pe_with_version(3, 8, 3, 6)).unwrap();
    fs::write(dir.join("plugins/Unknown.dll"), b"no local version").unwrap();
    fs::write(dir.join("plugins/CustomPlug.dll"), fake_pe_with_version(9, 8, 7, 6)).unwrap();
    fs::write(dir.join("plugins/settings/CustomPlug.xml"), "<settings/>").unwrap();
    fs::write(dir.join("addons/libs/packets.lua"), "-- helper lib").unwrap();
    fs::write(
        dir.join("addons/DistancePlus/DistancePlus.lua"),
        "_addon.version = '1.9.0'",
    )
    .unwrap();
    fs::write(dir.join("addons/DistancePlus/data/settings.xml"), "<settings/>").unwrap();
    fs::write(
        dir.join("addons/MyLocalAddon/MyLocalAddon.lua"),
        "_addon.name = 'MyLocalAddon'\n_addon.author = 'Taru'\n_addon.version = '0.5'\n_addon.desc = 'Custom helper'\n",
    )
    .unwrap();

    let (items, profiles, catalog_loaded) = scan_windower_inventory(&dir);
    assert!(catalog_loaded);
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].name, "");
    assert_eq!(profiles[1].name, "Multibox");
    assert_eq!(profiles[1].console_key, "F12");
    assert!((profiles[1].ui_scale - 1.25).abs() < 1e-4);
    assert!(profiles[1].always_enable_gamepad);
    assert!(profiles[1].allow_win_key);

    assert!(!items.iter().any(|i| i.name.eq_ignore_ascii_case("SecretUninstalled")));
    assert!(!items.iter().any(|i| i.name.eq_ignore_ascii_case("Example")));
    assert!(!items.iter().any(|i| i.name.eq_ignore_ascii_case("libs")));

    let luacore = items.iter().find(|i| i.id == "luacore").unwrap();
    assert_eq!(luacore.source, HookItemSource::Required);
    assert!(luacore.installed && luacore.enabled);
    assert_eq!(luacore.version, "4.3.2.1");
    assert_eq!(luacore.status, None);
    let timers = items.iter().find(|i| i.id == "timers").unwrap();
    assert_eq!(timers.version, "3.8.3.6");
    assert_eq!(timers.status, Some(HookItemStatus::UpdateAvailable));
    let unknown = items.iter().find(|i| i.id == "unknown").unwrap();
    assert!(unknown.version.is_empty());
    assert_eq!(unknown.status, None);
    assert!(!luacore.description.is_empty());

    let cfg = items.iter().find(|i| i.id == "config").unwrap();
    assert!(!cfg.installed && !cfg.enabled && cfg.via_init_txt);
    assert_eq!(cfg.description, "Frame rate & clipping");

    let custom_p = items.iter().find(|i| i.id == "customplug").unwrap();
    assert_eq!(custom_p.source, HookItemSource::Custom);
    assert_eq!(custom_p.version, "9.8.7.6");
    assert!(custom_p.has_data_dir);

    let dp = items.iter().find(|i| i.id == "distanceplus").unwrap();
    assert!(dp.installed && dp.enabled && dp.has_data_dir);
    assert_eq!(dp.version, "1.9.0");
    assert_eq!(dp.url.as_deref(), Some("https://github.com/Windower/Lua"));

    let local_a = items.iter().find(|i| i.id == "mylocaladdon").unwrap();
    assert_eq!(local_a.source, HookItemSource::Custom);
    assert!(local_a.via_init_txt && local_a.installed);
    assert_eq!(local_a.author, "Taru");
}

#[test]
fn windower_inventory_reports_protected_and_modified_without_guessing_from_partial_reads() {
    let dir = TestDir::new("windower-addon-status");
    let stock = dir.join("stock");
    let local = dir.join("addons/MixedCase");
    fs::create_dir_all(&stock).unwrap();
    fs::write(stock.join("MIXEDCASE.lua"), "-- stock").unwrap();
    crate::util::addons::protected_merge(&stock, &local, "windower:mixedcase", None, |_| true).unwrap();
    let status = || scan_windower_inventory(&dir).0[0].status;
    assert_eq!(status(), None);
    let script = local.join("MIXEDCASE.lua");
    fs::write(&script, vec![b'x'; LUA_META_MAX_BYTES + 1]).unwrap();
    assert_eq!(status(), None, "a partial metadata read cannot prove a modification");
    fs::write(dir.join(crate::tool_updates::WINDOWER_STAMP_FILE), r#"{"protected_addons":["mixedcase"]}"#).unwrap();
    assert_eq!(status(), Some(HookItemStatus::Protected));
    fs::write(&script, "-- local edit").unwrap();
    assert_eq!(status(), Some(HookItemStatus::Modified));
    #[cfg(unix)]
    {
        let renamed = local.join(".CRYSTAL-ADDON-FILES.JSON");
        fs::rename(local.join(".crystal-addon-files.json"), &renamed).unwrap();
        let before = fs::read(&renamed).unwrap();
        assert_eq!(status(), Some(HookItemStatus::Modified), "marker case must match the updater");
        assert_eq!(fs::read(renamed).unwrap(), before);
    }
    assert_eq!(fs::read_to_string(script).unwrap(), "-- local edit");
}

#[test]
fn windower_autoload_preserves_comments_creates_orig_backup_and_guards_luacore() {
    let dir = TestDir::new("hm-windower-autoload");
    let initial = concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n",
        "<!-- header comment preserved -->\r\n",
        "<settings>\r\n",
        "  <!-- <autoload><plugin>CommentedOut</plugin></autoload> -->\r\n",
        "  <launcher>\r\n    <branch>stable</branch>\r\n  </launcher>\r\n",
        "  <profile name=\"\">\r\n    <width>1920</width>\r\n    <consolekey>Insert</consolekey>\r\n  </profile>\r\n",
        "</settings>\r\n"
    );
    fs::write(dir.join("settings.xml"), initial).unwrap();

    toggle_windower_autoload(&dir, HookItemKind::Addon, "GearSwap", true).unwrap();
    assert_eq!(fs::read_to_string(dir.join("settings.xml.crystal-orig")).unwrap(), initial);

    let after_en = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(after_en.contains("<!-- header comment preserved -->"));
    assert!(after_en.contains("<!-- <autoload><plugin>CommentedOut</plugin></autoload> -->"));
    assert!(after_en.contains("<width>1920</width>"));
    assert!(after_en.contains("<plugin>LuaCore</plugin>"));
    assert!(after_en.contains("<addon>GearSwap</addon>"));

    // Disabling LuaCore while GearSwap is enabled must be refused.
    assert!(toggle_windower_autoload(&dir, HookItemKind::Plugin, "LuaCore", false).is_err());

    // Disabling GearSwap keeps the original backup untouched and allows disabling LuaCore afterward.
    toggle_windower_autoload(&dir, HookItemKind::Addon, "GearSwap", false).unwrap();
    assert_eq!(fs::read_to_string(dir.join("settings.xml.crystal-orig")).unwrap(), initial);
    toggle_windower_autoload(&dir, HookItemKind::Plugin, "LuaCore", false).unwrap();
    let (items, _, _) = scan_windower_inventory(&dir);
    assert!(items.is_empty());
}

#[test]
fn windower_profile_save_delete_and_uninstall_preserves_addon_data() {
    let dir = TestDir::new("hm-windower-prof-uninst");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::create_dir_all(dir.join("addons/GearSwap/data")).unwrap();
    fs::create_dir_all(dir.join("addons/GearSwap/libs")).unwrap();
    fs::create_dir_all(dir.join("addons/StatelessAddon")).unwrap();

    fs::write(
        dir.join("settings.xml"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <autoload>
    <plugin>LuaCore</plugin>
    <plugin>Timers</plugin>
    <addon>GearSwap</addon>
  </autoload>
  <profile name="">
    <width>2560</width>
    <height>1440</height>
    <consolekey>Insert</consolekey>
  </profile>
</settings>"#,
    )
    .unwrap();
    fs::write(dir.join("plugins/LuaCore.dll"), b"MZ").unwrap();
    fs::write(dir.join("plugins/Timers.dll"), b"MZ").unwrap();
    fs::write(dir.join("addons/GearSwap/GearSwap.lua"), "_addon.name='GearSwap'").unwrap();
    fs::write(dir.join("addons/GearSwap/libs/helper.lua"), "return {}").unwrap();
    fs::write(dir.join("addons/GearSwap/data/WHM.lua"), "-- user gearswap").unwrap();
    fs::write(dir.join("addons/StatelessAddon/StatelessAddon.lua"), "_addon.name='StatelessAddon'").unwrap();

    save_windower_profile(
        &dir,
        &WindowerProfileSummary {
            name: String::new(),
            console_key: "Home".into(),
            ui_scale: 1.5,
            always_enable_gamepad: true,
            allow_win_key: false,
        },
    )
    .unwrap();
    save_windower_profile(
        &dir,
        &WindowerProfileSummary {
            name: "DualBox".into(),
            console_key: "F11".into(),
            ui_scale: 1.0,
            always_enable_gamepad: false,
            allow_win_key: true,
        },
    )
    .unwrap();
    let xml = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(xml.contains("<width>2560</width>"));
    assert!(xml.contains("<uiscale>1.5</uiscale>"));
    assert!(xml.contains("<profile name=\"DualBox\">"));
    assert!(delete_windower_profile(&dir, "").is_err());
    delete_windower_profile(&dir, "DualBox").unwrap();
    assert!(!fs::read_to_string(dir.join("settings.xml")).unwrap().contains("DualBox"));

    // Cannot uninstall LuaCore while GearSwap is still enabled.
    assert!(uninstall_windower_item(&dir, HookItemKind::Plugin, "LuaCore").is_err());

    // Uninstalling GearSwap removes code & subdirs but strictly preserves data/WHM.lua.
    uninstall_windower_item(&dir, HookItemKind::Addon, "GearSwap").unwrap();
    assert!(!dir.join("addons/GearSwap/GearSwap.lua").exists());
    assert!(!dir.join("addons/GearSwap/libs").exists());
    assert_eq!(fs::read_to_string(dir.join("addons/GearSwap/data/WHM.lua")).unwrap(), "-- user gearswap");

    // Uninstalling an addon without data/ removes its folder completely.
    uninstall_windower_item(&dir, HookItemKind::Addon, "StatelessAddon").unwrap();
    assert!(!dir.join("addons/StatelessAddon").exists());

    // Uninstalling Timers plugin removes Timers.dll.
    uninstall_windower_item(&dir, HookItemKind::Plugin, "Timers").unwrap();
    assert!(!dir.join("plugins/Timers.dll").exists());
    assert!(uninstall_windower_item(&dir, HookItemKind::Addon, "../GearSwap").is_err());
}

#[test]
fn ashita_inventory_polplugins_ini_and_script_editing_before_wait_preserve_crlf() {
    let dir = TestDir::new("hm-ashita");
    fs::create_dir_all(dir.join("config/boot")).unwrap();
    fs::create_dir_all(dir.join("config/addons/xiris")).unwrap();
    fs::create_dir_all(dir.join("polplugins")).unwrap();
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::create_dir_all(dir.join("addons/libs")).unwrap();
    fs::create_dir_all(dir.join("addons/xiris")).unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();

    let ini_initial = concat!(
        "; Retail Boot Config\r\n",
        "[ashita.boot]\r\n",
        "script = multibox.txt\r\n",
        "\r\n",
        "[ashita.polplugins]\r\n",
        "sandbox = 0\r\n",
        "\r\n",
        "[ashita.polplugins.args]\r\n",
        "sandbox = --isolated\r\n"
    );
    fs::write(dir.join("config/boot/retail.ini"), ini_initial).unwrap();
    let script_initial = concat!(
        "# Ashita startup\r\n",
        "/load minimap\r\n",
        "/bind F12 /fps\r\n",
        "/wait 3\r\n",
        "/exec after_login.txt\r\n"
    );
    fs::write(dir.join("scripts/multibox.txt"), script_initial).unwrap();
    fs::write(dir.join("polplugins/sandbox.dll"), fake_pe_with_version(1, 0, 2, 0)).unwrap();
    fs::write(dir.join("plugins/addons.dll"), fake_pe_with_version(4, 1, 0, 0)).unwrap();
    fs::write(dir.join("plugins/minimap.dll"), fake_pe_with_version(4, 0, 1, 2)).unwrap();
    fs::write(dir.join("addons/libs/common.lua"), "-- lib").unwrap();
    fs::write(
        dir.join("addons/xiris/xiris.lua"),
        "addon.name = 'xiris'; addon.author = 'atom0s'; addon.version = '1.2'; addon.desc = 'Camera';",
    )
    .unwrap();

    let (inis, active_ini, script_name, items, addons_en) = scan_ashita_inventory(&dir, None);
    assert_eq!(inis, vec!["retail.ini".to_string()]);
    assert_eq!(active_ini, "retail.ini");
    assert_eq!(script_name, "multibox.txt");
    assert!(!addons_en);
    assert!(!items.iter().any(|i| i.id == "libs"));
    assert!(items.iter().find(|i| i.id == "minimap").unwrap().enabled);
    assert!(items.iter().find(|i| i.id == "xiris").unwrap().has_data_dir);

    // Toggle POL plugin in INI: updates [ashita.polplugins] without touching [ashita.polplugins.args].
    toggle_ashita_item(&dir, "retail.ini", HookItemKind::PolPlugin, "sandbox", true).unwrap();
    assert_eq!(fs::read_to_string(dir.join("config/boot/retail.ini.crystal-orig")).unwrap(), ini_initial);
    let updated_ini = fs::read_to_string(dir.join("config/boot/retail.ini")).unwrap();
    assert!(updated_ini.contains("sandbox = 1\r\n"));
    assert!(updated_ini.contains("sandbox = --isolated\r\n"));

    // Enabling an addon auto-inserts `/load addons` AND `/addon load xiris` strictly before `/wait 3` (and `/bind`).
    toggle_ashita_item(&dir, "retail.ini", HookItemKind::Addon, "xiris", true).unwrap();
    assert_eq!(fs::read_to_string(dir.join("scripts/multibox.txt.crystal-orig")).unwrap(), script_initial);
    let updated_script = fs::read_to_string(dir.join("scripts/multibox.txt")).unwrap();
    let p_addons = updated_script.find("/load addons\r\n").expect("auto /load addons");
    let p_xiris = updated_script.find("/addon load xiris\r\n").expect("/addon load xiris");
    let p_bind = updated_script.find("/bind F12 /fps\r\n").expect("/bind preserved");
    let p_wait = updated_script.find("/wait 3\r\n").expect("/wait preserved");
    assert!(p_addons < p_xiris && p_xiris < p_bind && p_bind < p_wait);
    assert!(updated_script.contains("# Ashita startup\r\n"));
    assert!(updated_script.contains("/exec after_login.txt\r\n"));

    // Disabling xiris removes `/addon load xiris` cleanly; traversal ini/name are rejected.
    toggle_ashita_item(&dir, "retail.ini", HookItemKind::Addon, "xiris", false).unwrap();
    assert!(!fs::read_to_string(dir.join("scripts/multibox.txt")).unwrap().contains("xiris"));
    assert!(toggle_ashita_item(&dir, "../evil.ini", HookItemKind::Plugin, "minimap", true).is_err());
    assert!(toggle_ashita_item(&dir, "retail.ini", HookItemKind::Plugin, "../evil", true).is_err());
}

#[test]
fn edge_cases_self_closing_uppercase_autoload_missing_section_dup_keys_dll_ci_and_bom() {
    // 1. Windower self-closing `<autoload />` and uppercase `<AUTOLOAD>` tags.
    let wdir = TestDir::new("hm-windower-edges");
    fs::create_dir_all(wdir.join("plugins")).unwrap();
    fs::write(wdir.join("plugins/Config.dll"), fake_pe_with_version(1, 0, 0, 0)).unwrap();
    fs::write(
        wdir.join("settings.xml"),
        "<?xml version=\"1.0\"?>\n<settings>\n  <autoload />\n  <profile name=\"\" />\n</settings>\n",
    )
    .unwrap();
    toggle_windower_autoload(&wdir, HookItemKind::Plugin, "Config", true).unwrap();
    assert!(fs::read_to_string(wdir.join("settings.xml")).unwrap().contains("<plugin>Config</plugin>"));

    fs::write(
        wdir.join("settings.xml"),
        "<?xml version=\"1.0\"?>\n<SETTINGS>\n  <AUTOLOAD>\n    <PLUGIN>Config</PLUGIN>\n  </AUTOLOAD>\n</SETTINGS>\n",
    )
    .unwrap();
    let (w_items, _, _) = scan_windower_inventory(&wdir);
    assert!(w_items.iter().find(|i| i.id == "config").unwrap().enabled);
    toggle_windower_autoload(&wdir, HookItemKind::Plugin, "Config", false).unwrap();
    let (w_items2, _, _) = scan_windower_inventory(&wdir);
    assert!(!w_items2.iter().find(|i| i.id == "config").unwrap().enabled);

    // 2. Ashita missing [ashita.polplugins] creation, duplicate key disable, .DLL case-insensitive, & UTF-8 BOM.
    let adir = TestDir::new("hm-ashita-edges");
    fs::create_dir_all(adir.join("config/boot")).unwrap();
    fs::create_dir_all(adir.join("polplugins")).unwrap();
    fs::create_dir_all(adir.join("plugins")).unwrap();
    fs::create_dir_all(adir.join("scripts")).unwrap();
    fs::write(adir.join("polplugins/sandbox.dll"), fake_pe_with_version(1, 0, 0, 0)).unwrap();
    fs::write(adir.join("plugins/minimap.dll"), fake_pe_with_version(4, 0, 0, 0)).unwrap();

    // UTF-8 BOM + no [ashita.polplugins] section yet.
    fs::write(adir.join("config/boot/bom.ini"), "\u{FEFF}[ashita.boot]\r\nscript = bom.txt\r\n").unwrap();
    fs::write(adir.join("scripts/bom.txt"), "\u{FEFF}/load MiniMap.DLL\r\n/wait 3\r\n").unwrap();

    let (_, active, script, a_items, _) = scan_ashita_inventory(&adir, Some("bom.ini"));
    assert_eq!(active, "bom.ini");
    assert_eq!(script, "bom.txt");
    assert!(a_items.iter().find(|i| i.id == "minimap").unwrap().enabled);

    // Disabling minimap removes `/load MiniMap.DLL` (case-insensitive .DLL match + BOM).
    toggle_ashita_item(&adir, "bom.ini", HookItemKind::Plugin, "minimap", false).unwrap();
    let (_, _, _, a_items2, _) = scan_ashita_inventory(&adir, Some("bom.ini"));
    assert!(!a_items2.iter().find(|i| i.id == "minimap").unwrap().enabled);

    // Enabling sandbox creates [ashita.polplugins] when absent.
    toggle_ashita_item(&adir, "bom.ini", HookItemKind::PolPlugin, "sandbox", true).unwrap();
    let ini_after = fs::read_to_string(adir.join("config/boot/bom.ini")).unwrap();
    assert!(ini_after.contains("[ashita.polplugins]\r\nsandbox = 1\r\n"));

    // Duplicate key lines in [ashita.polplugins]: disabling must set ALL occurrences to 0.
    fs::write(
        adir.join("config/boot/bom.ini"),
        "\u{FEFF}[ashita.polplugins]\r\nsandbox = 1\r\nSANDBOX = 1\r\n",
    )
    .unwrap();
    toggle_ashita_item(&adir, "bom.ini", HookItemKind::PolPlugin, "sandbox", false).unwrap();
    let dup_after = fs::read_to_string(adir.join("config/boot/bom.ini")).unwrap();
    assert!(dup_after.contains("sandbox = 0\r\n"));
    assert!(dup_after.contains("SANDBOX = 0\r\n"));
    let (_, _, _, a_items3, _) = scan_ashita_inventory(&adir, Some("bom.ini"));
    assert!(!a_items3.iter().find(|i| i.id == "sandbox").unwrap().enabled);
}

#[test]
fn ashita_default_boot_ini_prefers_example_retail_over_privateserver() {
    let dir = TestDir::new("hm-ashita-retail-ini");
    fs::create_dir_all(dir.join("config/boot")).unwrap();
    fs::write(dir.join("config/boot/example-privateserver.ini"), "[ashita.boot]\nscript = priv.txt\n").unwrap();
    fs::write(dir.join("config/boot/example-retail.ini"), "[ashita.boot]\nscript = retail.txt\n").unwrap();
    fs::write(dir.join("config/boot/example.ini"), "[ashita.boot]\nscript = default.txt\n").unwrap();

    let (_, active, script, _, _) = scan_ashita_inventory(&dir, None);
    assert_eq!(active, "example-retail.ini");
    assert_eq!(script, "retail.txt");

    // Non-example user INI still takes priority over example-retail.ini.
    fs::write(dir.join("config/boot/custom.ini"), "[ashita.boot]\nscript = custom.txt\n").unwrap();
    let (_, active2, script2, _, _) = scan_ashita_inventory(&dir, None);
    assert_eq!(active2, "custom.ini");
    assert_eq!(script2, "custom.txt");
}

#[test]
fn windower_init_txt_recursive_exec_semicolon_reload_and_confinement() {
    let dir = TestDir::new("hm-windower-init-rec");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::create_dir_all(dir.join("addons/GearSwap")).unwrap();
    fs::create_dir_all(dir.join("addons/Send")).unwrap();
    fs::create_dir_all(dir.join("addons/TimersA")).unwrap();
    fs::create_dir_all(dir.join("addons/Escaped")).unwrap();
    fs::create_dir_all(dir.join("scripts/sub")).unwrap();

    fs::write(dir.join("plugins/LuaCore.dll"), b"MZ").unwrap();
    fs::write(dir.join("plugins/Config.dll"), b"MZ").unwrap();
    fs::write(dir.join("plugins/DelayMeNot.dll"), b"MZ").unwrap();
    fs::write(dir.join("addons/GearSwap/GearSwap.lua"), "_addon.name='GearSwap'").unwrap();
    fs::write(dir.join("addons/Send/Send.lua"), "_addon.name='Send'").unwrap();
    fs::write(dir.join("addons/TimersA/TimersA.lua"), "_addon.name='TimersA'").unwrap();
    fs::write(dir.join("addons/Escaped/Escaped.lua"), "_addon.name='Escaped'").unwrap();
    // Outside scripts/ — traversal exec MUST ignore this.
    fs::write(dir.join("escaped.txt"), "lua load Escaped\n").unwrap();

    fs::write(
        dir.join("settings.xml"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <autoload>
    <plugin>LuaCore</plugin>
    <plugin>DelayMeNot</plugin>
    <addon>Send</addon>
  </autoload>
  <profile name="">
    <initcommand>load Config.dll; lua reload GearSwap; exec init.txt</initcommand>
  </profile>
</settings>"#,
    )
    .unwrap();
    fs::write(
        dir.join("scripts/init.txt"),
        "// top comment\nexec sub/extra.txt\nexec ../escaped.txt\nexec loop_a.txt\n",
    )
    .unwrap();
    fs::write(
        dir.join("scripts/sub/extra.txt"),
        "lua r TimersA; load DelayMeNot\n",
    )
    .unwrap();
    // Mutual cycle must terminate cleanly without hanging.
    fs::write(dir.join("scripts/loop_a.txt"), "exec loop_b.txt\n").unwrap();
    fs::write(dir.join("scripts/loop_b.txt"), "exec loop_a.txt\n").unwrap();

    let (items, _, _) = scan_windower_inventory(&dir);
    let find = |id: &str| items.iter().find(|i| i.id == id).unwrap();

    assert_eq!(find("luacore").autoload_order, Some(1));
    assert_eq!(find("delaymenot").autoload_order, Some(2));
    assert_eq!(find("send").autoload_order, Some(1));

    assert!(find("config").via_init_txt);
    assert_eq!(find("config").init_txt_order, Some(1));
    assert!(find("delaymenot").via_init_txt);
    assert_eq!(find("delaymenot").init_txt_order, Some(2));

    assert!(find("gearswap").via_init_txt);
    assert_eq!(find("gearswap").init_txt_order, Some(1));
    assert!(find("timersa").via_init_txt);
    assert_eq!(find("timersa").init_txt_order, Some(2));

    // Traversal outside scripts/ was blocked.
    assert!(!find("escaped").via_init_txt);
    assert!(windower_init_loads_item(&dir, HookItemKind::Addon, "GearSwap"));
    assert!(windower_init_loads_item(&dir, HookItemKind::Plugin, "Config"));
    assert!(!windower_init_loads_item(&dir, HookItemKind::Addon, "Escaped"));
}

#[test]
fn windower_autoload_preserves_inline_comments_reorders_cleans_duplicates_and_syncs_display() {
    let dir = TestDir::new("hm-windower-order-clean");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::create_dir_all(dir.join("addons/GearSwap")).unwrap();
    fs::create_dir_all(dir.join("addons/Send")).unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();

    fs::write(dir.join("plugins/LuaCore.dll"), b"MZ").unwrap();
    fs::write(dir.join("plugins/Config.dll"), b"MZ").unwrap();
    fs::write(dir.join("plugins/Timers.dll"), b"MZ").unwrap();
    fs::write(dir.join("addons/GearSwap/GearSwap.lua"), "_addon.name='GearSwap'").unwrap();
    fs::write(dir.join("addons/Send/Send.lua"), "_addon.name='Send'").unwrap();

    fs::write(
        dir.join("settings.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n",
            "<settings>\r\n",
            "  <autoload>\r\n",
            "    <plugin>LuaCore</plugin>\r\n",
            "    <!-- keep this comment between plugins -->\r\n",
            "    <plugin>Config</plugin>\r\n",
            "    <plugin>Timers</plugin>\r\n",
            "    <!-- addon comment stays near addons -->\r\n",
            "    <addon>GearSwap</addon>\r\n",
            "    <addon>Send</addon>\r\n",
            "  </autoload>\r\n",
            "  <profile name=\"\">\r\n",
            "    <width>1280</width>\r\n",
            "    <height>720</height>\r\n",
            "    <windowmode>Windowed</windowmode>\r\n",
            "    <uiscale>1.25</uiscale>\r\n",
            "  </profile>\r\n",
            "</settings>\r\n"
        ),
    )
    .unwrap();
    // Reordering Timers up swaps it with Config and keeps inline comments in place.
    reorder_windower_autoload(&dir, HookItemKind::Plugin, "Timers", true).unwrap();
    let after_reorder = fs::read_to_string(dir.join("settings.xml")).unwrap();
    let p_luacore = after_reorder.find("<plugin>LuaCore</plugin>").unwrap();
    let p_comment = after_reorder.find("<!-- keep this comment between plugins -->").unwrap();
    let p_timers = after_reorder.find("<plugin>Timers</plugin>").unwrap();
    let p_config = after_reorder.find("<plugin>Config</plugin>").unwrap();
    let p_addon_comment = after_reorder.find("<!-- addon comment stays near addons -->").unwrap();
    assert!(p_luacore < p_comment && p_comment < p_timers && p_timers < p_config && p_config < p_addon_comment);

    // init.txt loads LuaCore, Config, and GearSwap (while Send stays ONLY in <autoload>).
    fs::write(
        dir.join("scripts/init.txt"),
        "load LuaCore\nload Config\nlua load GearSwap\n",
    )
    .unwrap();

    // Overlap count excludes LuaCore because non-init.txt addon `Send` still needs it.
    let (init_cnt, overlap_before) = windower_init_and_overlap_counts(&dir);
    assert_eq!(init_cnt, 3);
    assert_eq!(overlap_before, 2); // Config + GearSwap

    // Clean duplicates removes Config and GearSwap from <autoload>, keeps LuaCore + Timers + Send!
    let removed = clean_windower_init_duplicates(&dir).unwrap();
    assert_eq!(removed, 2);
    let after_clean = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(after_clean.contains("<plugin>LuaCore</plugin>"));
    assert!(after_clean.contains("<plugin>Timers</plugin>"));
    assert!(after_clean.contains("<addon>Send</addon>"));
    assert!(!after_clean.contains("<plugin>Config</plugin>"));
    assert!(!after_clean.contains("<addon>GearSwap</addon>"));
    assert_eq!(windower_init_and_overlap_counts(&dir).1, 0);

    // Profile display parsing & 1-click display sync.
    let displays_before = parse_windower_profile_displays(&dir);
    assert_eq!(displays_before[0].width, Some(1280));
    assert_eq!(displays_before[0].height, Some(720));
    assert_eq!(displays_before[0].window_mode.as_deref(), Some("Windowed"));
    assert!((displays_before[0].ui_scale - 1.25).abs() < 0.01);

    sync_windower_profile_display(&dir, "", 2560, 1440, 3).unwrap();
    let displays_after = parse_windower_profile_displays(&dir);
    assert_eq!(displays_after[0].width, Some(2560));
    assert_eq!(displays_after[0].height, Some(1440));
    assert_eq!(displays_after[0].window_mode.as_deref(), Some("Borderless"));
}

#[test]
fn ashita_script_preserves_wait_ordering_scans_exec_and_reorders_in_place() {
    let dir = TestDir::new("hm-ashita-order-exec");
    fs::create_dir_all(dir.join("config/boot")).unwrap();
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::create_dir_all(dir.join("addons/fps")).unwrap();
    fs::create_dir_all(dir.join("addons/luashitacast")).unwrap();
    fs::create_dir_all(dir.join("addons/subaddon")).unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();

    fs::write(dir.join("plugins/addons.dll"), fake_pe_with_version(4, 1, 0, 0)).unwrap();
    fs::write(dir.join("plugins/minimap.dll"), fake_pe_with_version(4, 0, 0, 0)).unwrap();
    fs::write(dir.join("addons/fps/fps.lua"), "addon.name='fps'").unwrap();
    fs::write(dir.join("addons/luashitacast/luashitacast.lua"), "addon.name='luashitacast'").unwrap();
    fs::write(dir.join("addons/subaddon/subaddon.lua"), "addon.name='subaddon'").unwrap();

    fs::write(
        dir.join("config/boot/retail.ini"),
        "[ashita.boot]\r\nscript = main.txt\r\n",
    )
    .unwrap();
    fs::write(
        dir.join("scripts/main.txt"),
        concat!(
            "# header\r\n",
            "/load minimap\r\n",
            "/wait 3\r\n",
            "/load addons\r\n",
            "/addon load fps\r\n",
            "/addon load luashitacast\r\n",
            "/bind F12 /fps\r\n",
            "/exec extra.txt\r\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("scripts/extra.txt"), "/addon load subaddon\r\n").unwrap();

    // Enabling an already-present addon placed AFTER /wait must NEVER delete or relocate it or /load addons!
    toggle_ashita_item(&dir, "retail.ini", HookItemKind::Addon, "fps", true).unwrap();
    let after_noop = fs::read_to_string(dir.join("scripts/main.txt")).unwrap();
    assert!(after_noop.find("/wait 3").unwrap() < after_noop.find("/load addons").unwrap());
    assert!(after_noop.find("/load addons").unwrap() < after_noop.find("/addon load fps").unwrap());

    // Sub-script /exec item shows via_init_txt with init_txt_order = 1.
    let (_, _, _, items, addons_en) = scan_ashita_inventory(&dir, Some("retail.ini"));
    assert!(addons_en);
    let sub = items.iter().find(|i| i.id == "subaddon").unwrap();
    assert!(sub.via_init_txt);
    assert_eq!(sub.init_txt_order, Some(1));
    assert_eq!(items.iter().find(|i| i.id == "fps").unwrap().autoload_order, Some(1));
    assert_eq!(items.iter().find(|i| i.id == "luashitacast").unwrap().autoload_order, Some(2));

    // Reordering luashitacast up swaps it in-place with fps without disturbing /wait, /bind, or /exec.
    reorder_ashita_item(&dir, "retail.ini", HookItemKind::Addon, "luashitacast", true).unwrap();
    let after_swap = fs::read_to_string(dir.join("scripts/main.txt")).unwrap();
    let p_wait = after_swap.find("/wait 3\r\n").unwrap();
    let p_lsc = after_swap.find("/addon load luashitacast\r\n").unwrap();
    let p_fps = after_swap.find("/addon load fps\r\n").unwrap();
    let p_bind = after_swap.find("/bind F12 /fps\r\n").unwrap();
    let p_exec = after_swap.find("/exec extra.txt\r\n").unwrap();
    assert!(p_wait < p_lsc && p_lsc < p_fps && p_fps < p_bind && p_bind < p_exec);
}

#[test]
fn windower_and_ashita_exec_tokenize_first_arg_with_quotes_extra_args_and_comments() {
    // 1. Windower `exec sub.txt arg1`, quoted path with extra arg, and `input /exec sub2.txt arg1`.
    let wdir = TestDir::new("hm-windower-exec-args");
    fs::create_dir_all(wdir.join("plugins")).unwrap();
    fs::create_dir_all(wdir.join("addons/ArgAddon")).unwrap();
    fs::create_dir_all(wdir.join("addons/QuotedAddon")).unwrap();
    fs::create_dir_all(wdir.join("addons/InputAddon")).unwrap();
    fs::create_dir_all(wdir.join("scripts/my sub")).unwrap();
    fs::write(wdir.join("addons/ArgAddon/ArgAddon.lua"), "_addon.name='ArgAddon'").unwrap();
    fs::write(
        wdir.join("addons/QuotedAddon/QuotedAddon.lua"),
        "_addon.name='QuotedAddon'",
    )
    .unwrap();
    fs::write(
        wdir.join("addons/InputAddon/InputAddon.lua"),
        "_addon.name='InputAddon'",
    )
    .unwrap();
    fs::write(
        wdir.join("scripts/init.txt"),
        concat!(
            "exec sub.txt arg1 arg2\n",
            "exec \"my sub/quoted.txt\" extra_arg\n",
            "input /exec via_input.txt arg1\n",
        ),
    )
    .unwrap();
    fs::write(wdir.join("scripts/sub.txt"), "lua load ArgAddon\n").unwrap();
    fs::write(wdir.join("scripts/my sub/quoted.txt"), "lua load QuotedAddon\n").unwrap();
    fs::write(wdir.join("scripts/via_input.txt"), "lua load InputAddon\n").unwrap();

    let (w_items, _, _) = scan_windower_inventory(&wdir);
    for (id, expected_order) in [
        ("argaddon", Some(1)),
        ("quotedaddon", Some(2)),
        ("inputaddon", Some(3)),
    ] {
        let item = w_items.iter().find(|i| i.id == id).unwrap();
        assert!(item.via_init_txt, "expected {id} tracked via init/exec");
        assert_eq!(item.init_txt_order, expected_order);
    }

    // 2. Ashita `/exec sub.txt # comment`, `; comment`, and quoted path with trailing comment.
    let adir = TestDir::new("hm-ashita-exec-comments");
    fs::create_dir_all(adir.join("config/boot")).unwrap();
    fs::create_dir_all(adir.join("addons/HashSub")).unwrap();
    fs::create_dir_all(adir.join("addons/SemiSub")).unwrap();
    fs::create_dir_all(adir.join("addons/QuotedSub")).unwrap();
    fs::create_dir_all(adir.join("scripts/sub dir")).unwrap();
    fs::write(adir.join("addons/HashSub/HashSub.lua"), "addon.name='HashSub'").unwrap();
    fs::write(adir.join("addons/SemiSub/SemiSub.lua"), "addon.name='SemiSub'").unwrap();
    fs::write(adir.join("addons/QuotedSub/QuotedSub.lua"), "addon.name='QuotedSub'").unwrap();
    fs::write(
        adir.join("config/boot/retail.ini"),
        "[ashita.boot]\nscript = main.txt\n",
    )
    .unwrap();
    fs::write(
        adir.join("scripts/main.txt"),
        concat!(
            "/exec sub.txt # trailing comment\n",
            "/exec semi.txt;inline semicolon comment\n",
            "/exec \"sub dir/quoted.txt\" # quoted target\n",
        ),
    )
    .unwrap();
    fs::write(adir.join("scripts/sub.txt"), "/addon load HashSub\n").unwrap();
    fs::write(adir.join("scripts/semi.txt"), "/addon load SemiSub\n").unwrap();
    fs::write(
        adir.join("scripts/sub dir/quoted.txt"),
        "/addon load QuotedSub\n",
    )
    .unwrap();

    let (_, _, _, a_items, _) = scan_ashita_inventory(&adir, Some("retail.ini"));
    for (id, expected_order) in [
        ("hashsub", Some(1)),
        ("semisub", Some(2)),
        ("quotedsub", Some(3)),
    ] {
        let item = a_items.iter().find(|i| i.id == id).unwrap();
        assert!(item.via_init_txt, "expected {id} tracked via /exec");
        assert_eq!(item.init_txt_order, expected_order);
    }
}

#[test]
fn windower_init_quote_aware_semicolon_and_comment_parsing_protects_autoload() {
    let dir = TestDir::new("hm-windower-quote-init");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::create_dir_all(dir.join("addons/GearSwap")).unwrap();
    fs::create_dir_all(dir.join("addons/FakeAddon")).unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(dir.join("plugins/Config.dll"), b"MZ").unwrap();
    fs::write(dir.join("addons/GearSwap/GearSwap.lua"), "_addon.name='GearSwap'").unwrap();
    fs::write(dir.join("addons/FakeAddon/FakeAddon.lua"), "_addon.name='FakeAddon'").unwrap();
    fs::write(
        dir.join("settings.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
            "<settings>\n",
            "  <autoload>\n",
            "    <plugin>LuaCore</plugin>\n",
            "    <addon>GearSwap</addon>\n",
            "  </autoload>\n",
            "  <profile name=\"\"></profile>\n",
            "</settings>\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("scripts/init.txt"),
        concat!(
            "bind ^r \"lua unload gearswap; lua load gearswap\" // reload bind\n",
            "alias gs \"echo https://windower.net; lua load FakeAddon\"\n",
            "echo https://windower.net; load Config // lua load FakeAddon\n",
            "// lua load GearSwap\n",
        ),
    )
    .unwrap();

    assert!(!windower_init_loads_item(&dir, HookItemKind::Addon, "GearSwap"));
    assert!(!windower_init_loads_item(&dir, HookItemKind::Addon, "FakeAddon"));
    assert!(windower_init_loads_item(&dir, HookItemKind::Plugin, "Config"));
    assert_eq!(clean_windower_init_duplicates(&dir).unwrap(), 0);
    let xml = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(xml.contains("<addon>GearSwap</addon>"));
}

#[test]
fn windower_profile_rename_in_place_preserves_all_non_summary_tags() {
    let dir = TestDir::new("hm-windower-rename-preserve");
    fs::write(
        dir.join("settings.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n",
            "<settings>\r\n",
            "  <profile name=\"\">\r\n",
            "    <consolekey>Insert</consolekey>\r\n",
            "  </profile>\r\n",
            "  <profile name=\"MainBox\">\r\n",
            "    <width>2560</width>\r\n",
            "    <height>1440</height>\r\n",
            "    <windowmode>Borderless</windowmode>\r\n",
            "    <uiwidth>1920</uiwidth>\r\n",
            "    <uiheight>1080</uiheight>\r\n",
            "    <supersampling>2</supersampling>\r\n",
            "    <initcommand>exec custom.txt</initcommand>\r\n",
            "    <consolekey>Insert</consolekey>\r\n",
            "    <uiscale>1</uiscale>\r\n",
            "  </profile>\r\n",
            "  <profile name=\"AltBox\">\r\n",
            "    <width>1280</width>\r\n",
            "  </profile>\r\n",
            "</settings>\r\n"
        ),
    )
    .unwrap();

    // Collision with an existing profile is rejected cleanly without mutating settings.xml.
    let collide = WindowerProfileSummary {
        name: "AltBox".into(),
        ..Default::default()
    };
    assert!(save_windower_profile_with_rename(&dir, &collide, Some("MainBox")).is_err());

    // Renaming MainBox -> MainRenamed updates only name + 4 summary tags, preserving all others.
    let renamed = WindowerProfileSummary {
        name: "MainRenamed".into(),
        console_key: "F11".into(),
        ui_scale: 1.5,
        always_enable_gamepad: true,
        allow_win_key: true,
    };
    save_windower_profile_with_rename(&dir, &renamed, Some("MainBox")).unwrap();
    let xml = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(xml.contains("<profile name=\"MainRenamed\">"));
    assert!(!xml.contains("<profile name=\"MainBox\">"));
    assert!(xml.contains("<width>2560</width>"));
    assert!(xml.contains("<height>1440</height>"));
    assert!(xml.contains("<windowmode>Borderless</windowmode>"));
    assert!(xml.contains("<uiwidth>1920</uiwidth>"));
    assert!(xml.contains("<uiheight>1080</uiheight>"));
    assert!(xml.contains("<supersampling>2</supersampling>"));
    assert!(xml.contains("<initcommand>exec custom.txt</initcommand>"));
    assert!(xml.contains("<consolekey>F11</consolekey>"));
    assert!(xml.contains("<uiscale>1.5</uiscale>"));
    assert!(xml.contains("<alwaysenablegamepad>true</alwaysenablegamepad>"));
    assert!(xml.contains("<allowwinkey>true</allowwinkey>"));

    // Case-only rename works in place without colliding with itself.
    let recased = WindowerProfileSummary {
        name: "mainrenamed".into(),
        ..renamed
    };
    save_windower_profile_with_rename(&dir, &recased, Some("MainRenamed")).unwrap();
    let xml2 = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(xml2.contains("<profile name=\"mainrenamed\">"));
    assert!(xml2.contains("<supersampling>2</supersampling>"));
}

#[test]
fn windower_default_initcommand_never_falls_back_to_named_profile() {
    let dir = TestDir::new("hm-windower-default-initcmd");
    fs::create_dir_all(dir.join("addons/GearSwap")).unwrap();
    fs::write(dir.join("addons/GearSwap/GearSwap.lua"), "_addon.name='GearSwap'").unwrap();
    fs::write(
        dir.join("settings.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
            "<settings>\n",
            "  <autoload>\n",
            "    <plugin>LuaCore</plugin>\n",
            "    <addon>GearSwap</addon>\n",
            "  </autoload>\n",
            "  <profile name=\"\">\n",
            "    <consolekey>Insert</consolekey>\n",
            "  </profile>\n",
            "  <profile name=\"SpecialBox\">\n",
            "    <initcommand>lua load GearSwap</initcommand>\n",
            "  </profile>\n",
            "</settings>\n"
        ),
    )
    .unwrap();

    assert!(!windower_init_loads_item(&dir, HookItemKind::Addon, "GearSwap"));
    assert_eq!(windower_init_and_overlap_counts(&dir), (0, 0));
    assert_eq!(clean_windower_init_duplicates(&dir).unwrap(), 0);
    let xml = fs::read_to_string(dir.join("settings.xml")).unwrap();
    assert!(xml.contains("<addon>GearSwap</addon>"));
}

#[test]
fn windower_and_ashita_reorder_skips_via_init_txt_overlap_and_guards_ashita_dependencies() {
    // 1. Windower: [Zeta, DupPlug, Alpha] where DupPlug is also in init.txt.
    // Moving Zeta down skips DupPlug and swaps directly with Alpha, avoiding any trap.
    let wdir = TestDir::new("hm-windower-skip-overlap");
    fs::create_dir_all(wdir.join("scripts")).unwrap();
    fs::write(
        wdir.join("settings.xml"),
        concat!(
            "<settings>\n",
            "  <autoload>\n",
            "    <plugin>Zeta</plugin>\n",
            "    <plugin>DupPlug</plugin>\n",
            "    <plugin>Alpha</plugin>\n",
            "  </autoload>\n",
            "  <profile name=\"\"></profile>\n",
            "</settings>\n"
        ),
    )
    .unwrap();
    fs::write(wdir.join("scripts/init.txt"), "load DupPlug\n").unwrap();

    reorder_windower_autoload(&wdir, HookItemKind::Plugin, "Zeta", false).unwrap();
    let after_down = fs::read_to_string(wdir.join("settings.xml")).unwrap();
    assert!(
        after_down.find("<plugin>Alpha</plugin>").unwrap()
            < after_down.find("<plugin>DupPlug</plugin>").unwrap()
            && after_down.find("<plugin>DupPlug</plugin>").unwrap()
                < after_down.find("<plugin>Zeta</plugin>").unwrap()
    );
    reorder_windower_autoload(&wdir, HookItemKind::Plugin, "Zeta", true).unwrap();
    let after_up = fs::read_to_string(wdir.join("settings.xml")).unwrap();
    assert!(
        after_up.find("<plugin>Zeta</plugin>").unwrap()
            < after_up.find("<plugin>DupPlug</plugin>").unwrap()
            && after_up.find("<plugin>DupPlug</plugin>").unwrap()
                < after_up.find("<plugin>Alpha</plugin>").unwrap()
    );

    // 2. Ashita: skips /exec overlap, deduplicates repeated /load lines, blocks /wait crossings,
    // and keeps `/load addons` pinned above `/addon load`.
    let adir = TestDir::new("hm-ashita-reorder-guards");
    fs::create_dir_all(adir.join("config/boot")).unwrap();
    fs::create_dir_all(adir.join("scripts")).unwrap();
    fs::write(adir.join("config/boot/retail.ini"), "[ashita.boot]\nscript = main.txt\n").unwrap();
    fs::write(adir.join("scripts/sub.txt"), "/load dupplug\n").unwrap();
    fs::write(
        adir.join("scripts/main.txt"),
        concat!(
            "/load addons\n",
            "/load zeta\n",
            "/load zeta\n",
            "/load dupplug\n",
            "/load alpha\n",
            "/addon load fps\n",
            "/load afteraddon\n",
            "/wait 3\n",
            "/load lateplug\n",
            "/exec sub.txt\n",
        ),
    )
    .unwrap();

    // Moving zeta down deduplicates the repeated `/load zeta` AND skips `dupplug` (from /exec)
    // so `alpha` immediately moves ahead of `zeta` in one click.
    reorder_ashita_item(&adir, "retail.ini", HookItemKind::Plugin, "zeta", false).unwrap();
    let s1 = fs::read_to_string(adir.join("scripts/main.txt")).unwrap();
    assert!(s1.find("/load alpha\n").unwrap() < s1.find("/load zeta\n").unwrap());

    // Moving `lateplug` up across `/wait 3` is rejected.
    assert!(reorder_ashita_item(&adir, "retail.ini", HookItemKind::Plugin, "lateplug", true).is_err());

    // Moving `/load addons` down below `/addon load fps` is rejected.
    fs::write(
        adir.join("scripts/main.txt"),
        concat!(
            "/load addons\n",
            "/addon load fps\n",
            "/load minimap\n",
        ),
    )
    .unwrap();
    assert!(reorder_ashita_item(&adir, "retail.ini", HookItemKind::Plugin, "addons", false).is_err());
    assert!(reorder_ashita_item(&adir, "retail.ini", HookItemKind::Plugin, "minimap", true).is_err());
}

#[test]
fn windower_settings_preserve_a_read_only_profile() {
    let root = TestDir::new("windower-settings-locked");
    let path = root.join("SeTTings.XML");
    let initial = "<settings><profile name=\"\"><width>1280</width></profile></settings>";
    fs::write(&path, initial).unwrap();
    let original = fs::metadata(&path).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    fs::set_permissions(&path, locked).unwrap();
    let attempt = toggle_windower_autoload(&root, HookItemKind::Addon, "ChatLink", true);
    let protected = fs::metadata(&path).unwrap().permissions().readonly();
    fs::set_permissions(&path, original).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    assert!(attempt.is_err() && protected);
    toggle_windower_autoload(&root, HookItemKind::Addon, "ChatLink", true).unwrap();
    let current = fs::read_to_string(&path).unwrap();
    assert!(current.contains("<addon>ChatLink</addon>"));
    assert!(current.contains("<width>1280</width>"));
}

#[test]
fn windower_settings_preserve_edits_removals_and_new_files_after_loading() {
    use super::windower_scripts::load_or_seed_settings_xml;

    let root = TestDir::new("windower-settings-conflict");
    let path = root.join("settings.xml");
    let open = || load_or_seed_settings_xml(&root).unwrap();
    let pending = open();
    fs::write(&path, "<settings>new</settings>").unwrap();
    assert!(pending.save("first install").is_err());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "<settings>new</settings>"
    );

    let pending = open();
    fs::write(&path, "<settings>edited</settings>").unwrap();
    assert!(pending.save("reorder").is_err());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "<settings>edited</settings>"
    );
    let pending = open();
    fs::remove_file(&path).unwrap();
    assert!(pending.save("sync").is_err());
    assert!(!path.exists());

    toggle_windower_autoload(&root, HookItemKind::Addon, "ChatLink", true).unwrap();
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("<addon>ChatLink</addon>")
    );
    assert_eq!(
        fs::read_to_string(root.join("settings.xml.crystal-orig")).unwrap(),
        "<settings>new</settings>"
    );
}

#[test]
fn ashita_edits_respect_read_only_scripts_and_boot_configs() {
    let root = TestDir::new("ashita-read-only");
    fs::create_dir_all(root.join("config/boot")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    let ini = root.join("config/boot/retail.ini");
    let script = root.join("scripts/main.txt");
    fs::write(
        &ini,
        "[ashita.boot]\nscript = main.txt\n[ashita.polplugins]\nsandbox = 0\n",
    )
    .unwrap();
    fs::write(&script, "/load addons\n/addon load foo\n/addon load bar\n").unwrap();
    for (path, kind, name) in [
        (&script, HookItemKind::Addon, "fps"),
        (&ini, HookItemKind::PolPlugin, "sandbox"),
    ] {
        let before = fs::read(path).unwrap();
        let original = fs::metadata(path).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(path, locked).unwrap();
        let enabled = toggle_ashita_item(&root, "retail.ini", kind, name, true);
        let reordered = kind != HookItemKind::Addon
            || reorder_ashita_item(&root, "retail.ini", kind, "bar", true).is_err();
        let protected = fs::metadata(path).unwrap().permissions().readonly();
        fs::set_permissions(path, original).unwrap();
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(enabled.is_err() && reordered && protected);
        toggle_ashita_item(&root, "retail.ini", kind, name, true).unwrap();
        assert_ne!(fs::read(path).unwrap(), before);
    }
}

#[test]
fn ashita_edits_preserve_legacy_bytes_and_boot_comments() {
    let root = TestDir::new("ashita-encoding");
    fs::create_dir_all(root.join("config/boot")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    let ini = root.join("config/boot/retail.ini");
    let script = root.join("scripts/main.txt");
    let profile = "\u{FEFF}[ashita.boot]\r\nscript = main.txt\r\n[ashita.polplugins]\r\nsandbox = 0  ; keep this\r\n";
    fs::write(&ini, profile).unwrap();
    let original = b"# \x82\xa0\x82\xa2\r\n/load addons\r\n/addon load foo\r\n";
    fs::write(&script, original).unwrap();
    toggle_ashita_item(&root, "retail.ini", HookItemKind::Addon, "bar", true).unwrap();
    assert!(fs::read(&script).unwrap().starts_with(original));
    reorder_ashita_item(&root, "retail.ini", HookItemKind::Addon, "bar", true).unwrap();
    assert_eq!(
        fs::read(&script).unwrap(),
        b"# \x82\xa0\x82\xa2\r\n/load addons\r\n/addon load bar\r\n/addon load foo\r\n"
    );
    toggle_ashita_item(
        &root,
        "retail.ini",
        HookItemKind::PolPlugin,
        "sandbox",
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&ini).unwrap(),
        profile.replace("= 0", "= 1")
    );
}

#[test]
fn ashita_edits_do_not_redirect_unreadable_profiles_to_default_script() {
    let root = TestDir::new("ashita-redirect");
    fs::create_dir_all(root.join("config/boot")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::write(root.join("config/boot/custom.ini"), b"\xff\xfe[\0a\0s\0h\0").unwrap();
    let default = root.join("scripts/default.txt");
    let before = "/load addons\n/addon load foo\n/addon load bar\n";
    fs::write(&default, before).unwrap();
    let kind = HookItemKind::Addon;
    let enabled = toggle_ashita_item(&root, "custom.ini", kind, "fps", true);
    let reordered = reorder_ashita_item(&root, "custom.ini", kind, "bar", true);
    assert_eq!(fs::read_to_string(&default).unwrap(), before);
    assert!(enabled.is_err() && reordered.is_err());
}

#[test]
fn ashita_edits_only_create_the_selected_script() {
    let root = TestDir::new("ashita-new-script");
    let enable = |ini: &str| toggle_ashita_item(&root, ini, HookItemKind::Addon, "fps", true);
    assert!(enable("gone.ini").is_err());
    assert!(!root.join("scripts").exists());
    enable("").unwrap();
    let default = root.join("scripts/default.txt");
    let initial = fs::read_to_string(&default).unwrap();
    assert_eq!(initial.matches("/addon load fps").count(), 1);
    fs::create_dir_all(root.join("config/boot")).unwrap();
    let ini = root.join("config/boot/custom.ini");
    fs::write(&ini, "[ashita.boot]\nscript = extra/main.txt\n").unwrap();
    assert!(enable("custom.ini").is_err());
    fs::write(&ini, "[ashita.boot]\nscript = Main.txt\n").unwrap();
    enable("custom.ini").unwrap();
    let main = root.join("scripts/Main.txt");
    assert_eq!(fs::read_to_string(&main).unwrap(), initial);
    assert_eq!(fs::read_to_string(&default).unwrap(), initial);
    #[cfg(target_os = "linux")]
    {
        let alias = root.join("scripts/MAIN.txt");
        fs::write(&alias, "another script").unwrap();
        assert!(
            toggle_ashita_item(&root, "custom.ini", HookItemKind::Addon, "fps", false).is_err()
        );
        assert_eq!(fs::read_to_string(&main).unwrap(), initial);
        assert_eq!(fs::read_to_string(&alias).unwrap(), "another script");
    }
}

#[test]
fn windower_autoload_edits_preserve_player_xml_and_other_entries() {
    let dir = TestDir::new("windower-autoload-player");
    let path = dir.join("settings.xml");
    let player_entries = [
        "<autoload group=\"custom\">",
        "<plugin note=\"save\">LuaCore</plugin>",
        "<addon>My Local Addon</addon>",
        "<addon>GearSwap<!-- local load note --></addon>",
        "<local mode=\"keep\"/>",
        "<!-- leave here -->",
        "<addon custom=\"yes\">Send</addon>",
    ];
    let original = format!(
        "<settings>\n{}\n<addon>Timers</addon>\n</autoload>\n</settings>",
        player_entries.join("\n")
    );
    fs::write(&path, &original).unwrap();
    let verify = || {
        let xml = fs::read_to_string(&path).unwrap();
        for entry in &player_entries {
            assert_eq!(xml.matches(entry).count(), 1, "lost or duplicated {entry}");
        }
        xml
    };
    toggle_windower_autoload(&dir, HookItemKind::Addon, "ChatLink", true).unwrap();
    assert!(verify().contains("<addon>ChatLink</addon>"));
    reorder_windower_autoload(&dir, HookItemKind::Addon, "Timers", true).unwrap();
    let xml = verify();
    assert!(xml.find(">Timers<").unwrap() < xml.find(">Send<").unwrap());
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("scripts/init.txt"),
        "lua load Timers\nload LuaCore\n",
    )
    .unwrap();
    assert_eq!(clean_windower_init_duplicates(&dir).unwrap(), 1);
    assert!(!verify().contains("<addon>Timers</addon>"));
    toggle_windower_autoload(&dir, HookItemKind::Addon, "ChatLink", false).unwrap();
    assert!(!verify().contains("<addon>ChatLink</addon>"));
    assert_eq!(
        fs::read_to_string(dir.join("settings.xml.crystal-orig")).unwrap(),
        original
    );
}

#[test]
fn windower_autoload_edits_keep_luacore_for_an_unmanaged_addon() {
    let dir = TestDir::new("windower-local-addon");
    let path = dir.join("settings.xml");
    let original = "<settings><autoload><plugin>LuaCore</plugin><addon>My Local Addon</addon></autoload></settings>";
    fs::write(&path, original).unwrap();
    assert!(toggle_windower_autoload(&dir, HookItemKind::Plugin, "LuaCore", false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn addon_uninstall_keeps_player_data_and_refuses_locked_autoload() {
    for ashita in [true, false] {
        let root = TestDir::new("hook-uninstall-data");
        let dir = root.join("Addons/Local");
        fs::create_dir_all(dir.join("DaTa")).unwrap();
        fs::write(dir.join("Local.lua"), "-- script").unwrap();
        fs::write(dir.join("DaTa/jobs.lua"), "-- character settings").unwrap();
        fs::write(dir.join("Settings.XML"), "<settings/>").unwrap();
        let startup = if ashita {
            fs::create_dir_all(root.join("config/boot")).unwrap();
            fs::create_dir_all(root.join("scripts")).unwrap();
            fs::write(
                root.join("config/boot/default.ini"),
                "[ashita.boot]\nscript = default.txt\n",
            )
            .unwrap();
            let path = root.join("scripts/default.txt");
            fs::write(&path, "/load addons\n/addon load Local\n").unwrap();
            path
        } else {
            let path = root.join("settings.xml");
            fs::write(
                &path,
                "<settings><autoload><addon>Local</addon></autoload></settings>",
            )
            .unwrap();
            path
        };
        let uninstall = || {
            if ashita {
                uninstall_ashita_item(&root, "default.ini", HookItemKind::Addon, "Local")
            } else {
                uninstall_windower_item(&root, HookItemKind::Addon, "Local")
            }
        };
        let original = fs::metadata(&startup).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&startup, locked).unwrap();
        let result = uninstall();
        fs::set_permissions(&startup, original).unwrap();
        assert!(result.is_err() && dir.join("Local.lua").is_file());
        assert!(fs::read_to_string(&startup).unwrap().contains("Local"));
        uninstall().unwrap();
        assert!(!dir.join("Local.lua").exists());
        assert!(!fs::read_to_string(&startup).unwrap().contains("Local"));
        assert_eq!(
            fs::read(dir.join("DaTa/jobs.lua")).unwrap(),
            b"-- character settings"
        );
        assert_eq!(fs::read(dir.join("Settings.XML")).unwrap(), b"<settings/>");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn addon_uninstall_does_not_choose_between_case_aliases() {
    for ashita in [true, false] {
        let root = TestDir::new("hook-uninstall-case");
        let scripts = ["addons/Local/Local.lua", "addons/local/local.lua"];
        for name in scripts {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, name).unwrap();
        }
        let result = if ashita {
            uninstall_ashita_item(&root, "default.ini", HookItemKind::Addon, "Local")
        } else {
            uninstall_windower_item(&root, HookItemKind::Addon, "Local")
        };
        assert!(result.is_err());
        for name in scripts {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), name);
        }
    }
}

#[test]
fn windower_direct_autoload_keeps_nested_items_comments_and_cdata_out_of_operations() {
    use super::windower_scripts::parse_autoload_ordered;

    let dir = TestDir::new("windower-nested-custom");
    let path = dir.join("settings.xml");
    let opaque = concat!(
        "<group><group><addon>Nested</addon></group><plugin>Other</plugin></group>",
        "<!-- <addon>Ghost</addon><plugin>Ghost</plugin> -->",
        "<![CDATA[<addon>Example</addon></autoload><plugin>Other</plugin>]]>",
    );
    let branch = "<launcher><branch>preview/local</branch></launcher>";
    let before = format!(
        r#"<settings>{branch}<autoload note="2 > 1"><plugin>LuaCore</plugin>
<addon note='b > a'>First</addon>{opaque}<addon>Second</addon>
<addon>Keep</addon><addon>Keep</addon></autoload></settings>"#
    );
    fs::write(&path, &before).unwrap();
    let actual = || fs::read_to_string(&path).unwrap();
    let names = || parse_autoload_ordered(&actual());
    assert_eq!(
        names(),
        (
            vec!["luacore".into()],
            vec!["first".into(), "second".into(), "keep".into()]
        )
    );
    reorder_windower_autoload(&dir, HookItemKind::Addon, "Second", true).unwrap();
    let current = actual();
    assert!(current.find(">Second<").unwrap() < current.find(opaque).unwrap());
    assert!(current.find(opaque).unwrap() < current.find(">First<").unwrap());
    toggle_windower_autoload(&dir, HookItemKind::Addon, "Third", true).unwrap();
    toggle_windower_autoload(&dir, HookItemKind::Addon, "Nested", false).unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("scripts/init.txt"),
        "lua load First; lua load Nested; lua load Example; load Other",
    )
    .unwrap();
    assert_eq!(windower_init_and_overlap_counts(&dir).1, 1);
    assert_eq!(clean_windower_init_duplicates(&dir).unwrap(), 1);
    let xml = actual();
    assert!(
        xml.contains(opaque) && xml.contains(branch) && xml.contains(r#"<autoload note="2 > 1">"#)
    );
    assert_eq!(xml.matches("<addon>Keep</addon>").count(), 2);
    assert_eq!(names().1, ["second", "keep", "third"]);
}

#[test]
fn windower_direct_autoload_skips_templates_when_seeding_or_expanding_a_block() {
    use super::windower_scripts::{extract_default_init_command, parse_autoload_ordered};

    let dir = TestDir::new("windower-template-autoload");
    let path = dir.join("settings.xml");
    let template = concat!(
        "<!-- <autoload><addon>Example</addon></autoload> -->",
        "<example><launcher/><autoload><addon>Ignored</addon></autoload></example>",
        "<![CDATA[<profile name=\"\"><initcommand>lua load Real</initcommand></profile>",
        "<autoload><addon>Example</addon></autoload>]]>",
    );
    for empty in ["", "<AUTOLOAD note='A > B' />"] {
        let launcher = "<launcher><branch>test</branch></launcher>";
        let text = format!("<settings>{template}{launcher}{empty}<profile name=\"\"/></settings>");
        fs::write(&path, &text).unwrap();
        assert_eq!(extract_default_init_command(&text), None);
        assert_eq!(parse_autoload_ordered(&text), (vec![], vec![]));
        toggle_windower_autoload(&dir, HookItemKind::Addon, "Real", true).unwrap();
        let xml = fs::read_to_string(&path).unwrap();
        assert!(xml.starts_with(&format!("<settings>{template}{launcher}")));
        assert_eq!(parse_autoload_ordered(&xml).1, ["real"]);
        if !empty.is_empty() {
            assert!(xml.contains("<AUTOLOAD note='A > B'>") && xml.contains("</AUTOLOAD>"));
        }
        assert_eq!(clean_windower_init_duplicates(&dir).unwrap(), 0);
    }
}

#[test]
fn windower_direct_autoload_refuses_ambiguous_or_incomplete_sections() {
    let dir = TestDir::new("windower-ambiguous-autoload");
    let path = dir.join("settings.xml");
    for sections in [
        "<autoload/><autoload><addon>Second</addon></autoload>",
        "<autoload><addon>Second</addon>",
        "<autoload><custom><addon>Second</addon></autoload>",
        "<autoload note='missing quote><addon>Second</addon></autoload>",
        "<autoload><!-- <addon>Second</addon></autoload>",
        "<autoload><![CDATA[<addon>Second</addon></autoload>",
    ] {
        let xml = format!("<settings>{sections}</settings>");
        fs::write(&path, &xml).unwrap();
        assert!(toggle_windower_autoload(&dir, HookItemKind::Addon, "Other", true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), xml);
    }
}

#[test]
fn windower_direct_autoload_skips_init_templates_and_honors_wrapped_defaults() {
    let dir = TestDir::new("windower-wrapped-default");
    let path = dir.join("settings.xml");
    let template = concat!(
        "<profiles><profile label='8 > 2' name='Alt'><initcommand>lua load Other</initcommand></profile>",
        "<profile name=''><initcommand>lua load First; <!-- ; lua load Keep; --> lua load Second</initcommand>",
        "<initcommand>lua load Other</initcommand></profile></profiles>",
    );
    let items = "<addon>First</addon><addon>Second</addon><addon>Keep</addon><addon>Other</addon>";
    fs::write(
        &path,
        format!("<settings><autoload>{items}</autoload>{template}</settings>"),
    )
    .unwrap();
    assert_eq!(windower_init_and_overlap_counts(&dir), (2, 2));
    assert_eq!(clean_windower_init_duplicates(&dir).unwrap(), 2);
    let xml = fs::read_to_string(&path).unwrap();
    assert!(
        xml.contains(template)
            && xml.contains("<addon>Keep</addon>")
            && xml.contains("<addon>Other</addon>")
    );
    assert!(!xml.contains("<addon>First") && !xml.contains("<addon>Second"));
}

#[test]
fn windower_profile_edits_never_touch_an_example_or_nested_addon() {
    let dir = TestDir::new("windower-profile-example");
    let path = dir.join("settings.xml");
    let custom = concat!(
        "<autoload><group><profile name='Alt'><addon>Nested</addon></profile></group></autoload>",
        "<![CDATA[<profile name='Alt'><addon>Template</addon></profile>]]>",
    );
    let profile = "<profiles><profile label='3 > 1' name='Alt' /></profiles>";
    fs::write(&path, format!("<settings>{custom}{profile}</settings>")).unwrap();
    let real = WindowerProfileSummary {
        name: "Renamed".into(),
        ..Default::default()
    };
    save_windower_profile_with_rename(&dir, &real, Some("Alt")).unwrap();
    let xml = fs::read_to_string(&path).unwrap();
    assert!(xml.contains(custom));
    assert!(xml.contains("<profile label='3 > 1' name='Renamed'>"));
    delete_windower_profile(&dir, "Renamed").unwrap();
    let xml = fs::read_to_string(&path).unwrap();
    assert!(xml.contains(custom) && !xml.contains("Renamed"));
    assert!(delete_windower_profile(&dir, "Alt").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), xml);
}

#[test]
fn windower_display_sync_preserves_user_templates_and_custom_elements() {
    let dir = TestDir::new("windower-field-example");
    let path = dir.join("settings.xml");
    let opaque = concat!(
        "<custom><width><addon>Nested</addon></width></custom>",
        "<![CDATA[<height>900</height>]]><!-- <width>0</width> -->",
    );
    let before = format!(
        "<settings><profile name=''>{opaque}<width note='2 > 1'>1920</width></profile></settings>"
    );
    fs::write(&path, before).unwrap();
    sync_windower_profile_display(&dir, "", 1280, 720, 1).unwrap();
    let xml = fs::read_to_string(&path).unwrap();
    assert!(xml.contains(opaque));
    assert!(
        xml.contains("<width note='2 > 1'>1280</width>") && xml.contains("<height>720</height>")
    );
}

#[test]
fn windower_profile_duplicate_or_structured_fields_are_never_flattened() {
    let dir = TestDir::new("windower-ambiguous-profiles");
    let path = dir.join("settings.xml");
    for content in [
        "<profile name='Alt'/><profile name='alt'/>",
        "<profile name='Alt'><width>800</width><width>1280</width></profile>",
        "<profile name='Alt'><width><!-- owner -->1280</width></profile>",
    ] {
        let xml = format!("<settings>{content}</settings>");
        fs::write(&path, &xml).unwrap();
        assert!(sync_windower_profile_display(&dir, "Alt", 1920, 1080, 2).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), xml);
    }
    let xml = "<settings>\r\n  <profiles>\r\n    <profile name='Alt'><WIDTH note='2 > 1'/></profile>\r\n  </profiles>\r\n</settings>";
    fs::write(&path, xml).unwrap();
    sync_windower_profile_display(&dir, "Alt", 1920, 1080, 2).unwrap();
    sync_windower_profile_display(&dir, "Other", 1280, 720, 1).unwrap();
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.contains("<WIDTH note='2 > 1'>1920</WIDTH>"));
    assert!(!updated.replace("\r\n", "").contains('\n'));
    let profiles = parse_windower_profile_displays(&dir);
    assert!(
        profiles
            .iter()
            .any(|p| p.name == "Alt" && p.width == Some(1920))
    );
    assert!(
        profiles
            .iter()
            .any(|p| p.name == "Other" && p.width == Some(1280))
    );
}
