//! Per-host Windower helper for in-game shutdown and safe Config startup.
//! Each host owns one exclusive directory. Never edit a profile, script or existing addon.

use crate::d3d8::GfxRuntimeState;
use crate::windower_mmf::WindowerSettingsMmf;
use crystal_ipc::{
    GameShutdown, WINDOWER_CONFIG_EXIT_SCRIPT as CONFIG_SCRIPT, WINDOWER_EXIT_PREFIX,
    WINDOWER_EXIT_SCRIPT as SCRIPT,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REQUEST_SECS: u64 = 5;
const COUNTDOWN_LIMIT: Duration = Duration::from_secs(42);

fn ordinary_metadata(path: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return None;
        }
    }
    Some(meta)
}

fn ordinary_dir(dir: &Path) -> bool {
    ordinary_metadata(dir).is_some_and(|m| m.is_dir())
}

fn intact_dir(dir: &Path) -> bool {
    // Recheck this game's directory, addons and the Windower root before each write or removal.
    dir.ancestors().take(3).all(ordinary_dir)
}

fn unchanged(path: &Path, original: &[u8]) -> bool {
    ordinary_metadata(path).is_some_and(|m| m.is_file() && m.len() == original.len() as u64)
        && fs::read(path).is_ok_and(|b| b == original)
}

fn remove_unchanged(path: &Path, original: &[u8]) {
    if unchanged(path, original) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_game() -> GfxRuntimeState {
        let game = GfxRuntimeState::new(std::sync::Arc::new(crate::eco::EcoController::new()));
        game.game_hwnd.store(1, Ordering::Release);
        game.frame_count.store(1, Ordering::Release);
        game
    }

    fn fixture() -> (PathBuf, Box<WindowerSettingsMmf>) {
        let mut nonce = [0; 8];
        crystal_ipc::fill_os_random(&mut nonce).unwrap();
        let root =
            std::env::temp_dir().join(format!("crystal-exit-{:016x}", u64::from_ne_bytes(nonce)));
        fs::create_dir(&root).unwrap();
        // WindowerSettingsMmf is entirely integer fields.
        let mut mmf = unsafe { Box::<WindowerSettingsMmf>::new_zeroed().assume_init() };
        for (slot, ch) in mmf
            .init_plugins
            .iter_mut()
            .zip("Timers;LuaCore".encode_utf16())
        {
            *slot = ch;
        }
        (root, mmf)
    }

    fn config_fixture(mmf: &mut WindowerSettingsMmf) {
        mmf.init_plugins.fill(0);
        for (slot, ch) in mmf.init_plugins.iter_mut().zip("Config;LuaCore".encode_utf16()) {
            *slot = ch;
        }
        for (slot, ch) in mmf.init_addons.iter_mut().zip("Sage".encode_utf16()) {
            *slot = ch;
        }
    }

    #[test]
    fn wine_leaves_unselected_or_custom_inventory_plugins_untouched() {
        let (root, mut mmf) = fixture();
        let plugins = root.join("Plugins");
        fs::create_dir(&plugins).unwrap();
        let file = plugins.join("lightluggage.dll");
        let contents = vec![0x5a; 523_264];
        fs::write(&file, &contents).unwrap();
        assert!(!wine_inventory_logout(&root, &mmf));
        for (slot, ch) in mmf.init_plugins.iter_mut().zip("LuaCore;LightLuggage;Timers".encode_utf16()) {
            *slot = ch;
        }
        let original = mmf.init_plugins;
        assert!(!wine_inventory_logout(&root, &mmf));
        assert_eq!(mmf.init_plugins, original);
        assert_eq!(fs::read(&file).unwrap(), contents);
        assert!(!root.join("addons").exists());
        fs::remove_file(file).unwrap();
        fs::remove_dir(plugins).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn config_deferral_is_one_request_per_game_and_independent_of_shutdown() {
        let (root, mut first) = fixture();
        config_fixture(&mut first);
        let mut second = unsafe { Box::<WindowerSettingsMmf>::new_zeroed().assume_init() };
        config_fixture(&mut second);
        let mut a = Addon::install(&root, &mut first, true).unwrap();
        let b = Addon::install(&root, &mut second, true).unwrap();
        assert_eq!(String::from_utf16_lossy(&first.init_plugins).trim_end_matches('\0'), "LuaCore");
        assert!(String::from_utf16_lossy(&first.init_addons).starts_with("Sage;CrystalExit"));
        assert_ne!(a.dir, b.dir);
        let first_dir = a.dir.clone();
        let second_dir = b.dir.clone();
        assert!(unchanged(&a.script, CONFIG_SCRIPT));
        let marker = a.dir.join("config");
        assert!(unchanged(&marker, b"?"));
        let exit = a.request(false).unwrap();
        assert!(exit.path.is_file());
        File::options().write(true).open(&marker).unwrap().write_all(b"+").unwrap();
        assert_eq!(a.config.as_mut().unwrap().status(), Some(b'+'));
        assert!(unchanged(&b.dir.join("config"), b"?"));
        drop(exit);
        assert!(unchanged(&marker, b"+"));
        drop(a);
        assert!(!first_dir.exists());
        assert!(second_dir.is_dir());
        drop(b);
        assert!(!second_dir.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_deferral_preserves_custom_settings_and_changed_helper_files() {
        let (root, mut mmf) = fixture();
        assert!(!stock_config_start(&root));
        config_fixture(&mut mmf);
        let original = mmf.init_plugins;
        let addons = mmf.init_addons;
        for change in 0..4 {
            mmf.init_addons = addons;
            mmf.init_command[0] = 0;
            match change {
                0 => mmf.init_addons[0] = b'T' as u16,
                1 => mmf.init_command[0] = b'X' as u16,
                2 => mmf.init_plugins[0] = b'A' as u16,
                _ => {}
            }
            let before = mmf.init_plugins;
            let a = Addon::install(&root, &mut mmf, change != 3).unwrap();
            assert_eq!(mmf.init_plugins, before);
            assert!(a.config.is_none());
            assert!(unchanged(&a.script, SCRIPT));
            mmf.init_plugins = original;
        }
        mmf.init_addons = addons;
        let a = Addon::install(&root, &mut mmf, true).unwrap();
        let path = a.dir.join("config");
        fs::write(&path, b"+edited").unwrap();
        let script = a.script.clone();
        fs::write(&script, b"-- edited").unwrap();
        assert!(a.request(false).is_none());
        drop(a);
        assert!(unchanged(&path, b"+edited"));
        assert!(unchanged(&script, b"-- edited"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inventory_logout_waits_for_distinct_lobby_frames_and_posts_once() {
        let game = rendered_game();
        let (root, mut mmf) = fixture();
        let mut session = Session {
            addon: Addon::install(&root, &mut mmf, false),
            logout_first: true,
            ..Default::default()
        };
        let path = session.addon.as_ref().unwrap().dir.join("shutdown");
        assert!(session.begin(&game));
        let now = session.started.unwrap();
        assert_eq!(fs::read(&path).unwrap()[0], b'!');
        let reply = |flag| File::options().write(true).open(&path).unwrap().write_all(&[flag]).unwrap();
        let asked = Some(GameShutdown::Requested);
        assert_eq!(session.poll(&game, now), None);
        reply(b'+');
        assert_eq!(session.poll(&game, now), asked);
        assert!(path.exists());
        reply(b'~');
        let lobby = now + Duration::from_secs(31);
        assert_eq!(session.poll_with(&game, lobby, |_| panic!()), asked);
        game.frame_count.fetch_add(2, Ordering::Release);
        let done = lobby + Duration::from_secs(5);
        assert_eq!(session.poll_with(&game, done, |_| panic!()), asked);
        reply(b'=');
        let mut posted = false;
        assert_eq!(session.poll_with(&game, done, |hwnd| {
            assert_eq!(hwnd, game.game_hwnd.load(Ordering::Acquire));
            posted = true;
            true
        }), asked);
        assert!(posted && !path.exists());
        assert_eq!(session.poll_with(&game, done, |_| panic!()), asked);
        assert!(game_returned(&game, Some(&mut session)));
        drop(session);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inventory_logout_never_closes_on_cancel_stall_edit_or_replaced_window() {
        for case in 0..8 {
            let game = rendered_game();
            let (root, mut mmf) = fixture();
            let mut session = Session {
                addon: Addon::install(&root, &mut mmf, false),
                logout_first: true,
                ..Default::default()
            };
            let path = session.addon.as_ref().unwrap().dir.join("shutdown");
            assert!(session.begin(&game));
            let start = session.started.unwrap();
            let reply = |flag| File::options().write(true).open(&path).unwrap().write_all(&[flag]).unwrap();
            reply(b'+');
            assert_eq!(session.poll(&game, start), Some(GameShutdown::Requested));
            let lobby = start + Duration::from_secs(30);
            if case != 1 {
                reply(b'~');
                assert_eq!(session.poll(&game, lobby), Some(GameShutdown::Requested));
            }
            if case != 2 {
                game.frame_count.fetch_add(1, Ordering::Release);
            }
            reply(b'=');
            let mut done = lobby + Duration::from_secs(5);
            match case {
                0 => reply(b'-'),
                1 | 2 => {}
                3 => done = lobby + Duration::from_secs(1),
                4 => game.game_hwnd.store(17, Ordering::Release),
                5 => done = start + COUNTDOWN_LIMIT,
                6 => fs::write(&path, b"=changed").unwrap(),
                7 => {
                    let mut stale = fs::read(&path).unwrap();
                    stale[1] = b'9';
                    fs::write(&path, stale).unwrap();
                }
                _ => unreachable!(),
            }
            let status = session.poll_with(&game, done, |_| panic!("unexpected close for case {case}"));
            if case == 5 {
                assert_eq!(status, Some(GameShutdown::Cancelled));
                assert!(!session.finish());
            } else {
                assert_eq!(status, Some(GameShutdown::Manual));
                assert_eq!(session.poll_with(&game, done, |_| panic!()), status);
            }
            drop(session);
            assert_eq!(path.exists(), case >= 6);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn shutdown_belongs_to_one_client_and_never_forces_on_timeout() {
        let game = rendered_game();
        let (root, mut first) = fixture();
        let mut second = unsafe { Box::<WindowerSettingsMmf>::new_zeroed().assume_init() };
        second.init_plugins = first.init_plugins;
        first.init_addons[0] = b'P' as u16;
        let mut session = Session {
            addon: Addon::install(&root, &mut first, false),
            ..Default::default()
        };
        let other = Addon::install(&root, &mut second, false).unwrap();
        let dir = session.addon.as_ref().unwrap().dir.clone();
        assert_ne!(dir, other.dir);
        assert!(String::from_utf16_lossy(&first.init_addons).starts_with("P;CrystalExit"));
        assert!(session.begin(&game));
        assert_eq!(session.poll(&game, Instant::now()), None);
        let path = dir.join("shutdown");
        assert!(path.is_file());
        assert!(!other.dir.join("shutdown").exists());
        let reply = |flag: u8| {
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .write_all(&[flag])
                .unwrap()
        };
        reply(b'+');
        assert_eq!(session.poll(&game, Instant::now()), Some(GameShutdown::Requested));
        assert!(!path.exists());
        assert_eq!(
            session.poll(&game, Instant::now() + COUNTDOWN_LIMIT),
            Some(GameShutdown::Cancelled)
        );
        assert!(!session.finish());
        assert!(session.begin(&game));
        reply(b'-');
        assert_eq!(session.poll(&game, Instant::now()), Some(GameShutdown::Manual));
        assert!(session.finish());
        assert!(!session.finish());
        drop(session);
        drop(other);
        assert!(!dir.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unanswered_or_changed_requests_fall_back_without_replay_or_data_loss() {
        let game = rendered_game();
        let (root, mut mmf) = fixture();
        let mut session = Session {
            addon: Addon::install(&root, &mut mmf, false),
            ..Default::default()
        };
        let path = session.addon.as_ref().unwrap().dir.join("shutdown");
        assert!(session.begin(&game));
        let start = session.started.unwrap();
        assert!(session.begin(&game));
        assert_eq!(session.started, Some(start));
        assert_eq!(
            session.poll(&game, start + Duration::from_secs(6)),
            Some(GameShutdown::Manual)
        );
        assert!(!path.exists());
        assert_eq!(
            session.poll(&game, start + COUNTDOWN_LIMIT),
            Some(GameShutdown::Cancelled)
        );
        fs::write(&path, b"local file").unwrap();
        assert!(session.begin(&game));
        assert_eq!(session.poll(&game, Instant::now()), Some(GameShutdown::Manual));
        drop(session);
        assert_eq!(fs::read(&path).unwrap(), b"local file");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_late_shutdown_cannot_follow_a_signed_in_host_into_its_next_game() {
        let (root, mut mmf) = fixture();
        let mut session = Session {
            addon: Addon::install(&root, &mut mmf, false),
            ..Default::default()
        };
        let marker = session.addon.as_ref().unwrap().dir.join("shutdown");
        let game = rendered_game();

        // IPC observed a rendered game just before the game thread finished.
        assert_ne!(game.game_hwnd.load(Ordering::Acquire), 0);
        assert!(!game_returned(&game, Some(&mut session)));
        assert!(!session.begin(&game));
        assert!(!marker.exists());
        assert!(session.poll(&game, Instant::now()).is_none());

        // A retained host needs a fresh request for each game.
        game.frame_count.store(0, Ordering::Release);
        game.game_hwnd.store(2, Ordering::Release);
        assert!(!session.begin(&game));
        game.frame_count.store(1, Ordering::Release);
        assert!(session.begin(&game));
        assert!(marker.exists());
        assert!(game_returned(&game, Some(&mut session)));
        assert!(!marker.exists());
        assert!(!session.begin(&game));
        assert_eq!(game.game_hwnd.load(Ordering::Acquire), 0);
        drop(session);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replaced_addon_paths_are_never_followed_during_shutdown_or_cleanup() {
        let (root, mut mmf) = fixture();
        let addon = Addon::install(&root, &mut mmf, false).unwrap();
        let script = addon.script.clone();
        let request = addon.request(false).unwrap();
        let marker = request.path.clone();
        fs::rename(root.join("addons"), root.join("other")).unwrap();
        std::os::unix::fs::symlink(root.join("other"), root.join("addons")).unwrap();
        drop(request);
        assert!(addon.request(false).is_none());
        drop(addon);
        assert!(marker.exists());
        assert!(script.exists());
        assert!(Addon::install(&root, &mut mmf, false).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exit_addon_requires_luacore_and_space_and_preserves_every_edit() {
        let (root, mut mmf) = fixture();
        let plugins = mmf.init_plugins;
        mmf.init_plugins.fill(0);
        assert!(Addon::install(&root, &mut mmf, false).is_none());
        mmf.init_plugins = plugins;
        mmf.init_addons.fill(65);
        mmf.init_addons[4095] = 0;
        assert!(Addon::install(&root, &mut mmf, false).is_none());
        assert!(!root.join("addons").exists());
        mmf.init_addons.fill(0);
        let addon = Addon::install(&root, &mut mmf, false).unwrap();
        let path = addon.script.clone();
        fs::write(&path, b"player edit").unwrap();
        assert!(addon.request(false).is_none());
        drop(addon);
        assert_eq!(fs::read(&path).unwrap(), b"player edit");
        fs::remove_dir_all(root).unwrap();
    }
}

struct Addon {
    dir: PathBuf,
    script: PathBuf,
    source: &'static [u8],
    config: Option<Request>,
}

fn stock_file(path: &Path, size: u64, digest: &str) -> bool {
    use crystal_ipc::wire::Sha256;
    if !ordinary_metadata(path).is_some_and(|m| m.is_file() && m.len() == size) {
        return false;
    }
    let Ok(data) = fs::read(path) else { return false };
    let mut hash = Sha256::new();
    hash.update(&data);
    hash.finalize_hex() == digest
}

// LightLuggage 5.0.0.12 can queue a second delayed inventory sort while
// WM_CLOSE is pending. Let FFXI log out and disconnect before teardown.
// Restrict the Wine change to this stock DLL selected in the active profile.
fn wine_inventory_logout(root: &Path, mmf: &WindowerSettingsMmf) -> bool {
    use crate::windower_init::find_file_case_insensitive;
    let plugins = String::from_utf16_lossy(&mmf.init_plugins);
    if !plugins.split('\0').next().unwrap_or_default().split(';')
        .any(|name| name.eq_ignore_ascii_case("LightLuggage"))
        || !ordinary_dir(root)
    {
        return false;
    }
    let Some(path) = find_file_case_insensitive(root, &["plugins", "LightLuggage.dll"]) else {
        return false;
    };
    path.parent().is_some_and(ordinary_dir)
        && stock_file(
            &path,
            523_264,
            "37303ba0539784fd471b94dd29215fb1a33e1634c3b92f958669c834cacaa324",
        )
}

// Config 2.0.1.16 can fault before the player is in the zone. Leave other
// versions, incomplete installs and player-managed startup scripts alone.
fn stock_config_start(root: &Path) -> bool {
    use crate::windower_init::DEFAULT_WINDOWER_INIT_TXT;
    ordinary_dir(root)
        && ["scripts", "plugins", "addons", "addons/Sage"].iter().all(|d| ordinary_dir(&root.join(d)))
        && unchanged(&root.join("scripts/init.txt"), DEFAULT_WINDOWER_INIT_TXT.as_bytes())
        && stock_file(
            &root.join("plugins/Config.dll"), 550_400,
            "93c5f047bb5f9a222aface0cf40fe2a5176c8a9126352d0de1ef82cc45064633",
        )
        && stock_file(
            &root.join("addons/Sage/Sage.lua"), 2_196,
            "0ad7a24ab06d0eb03cbd57fffb6ab9974ff8f1a9f99b7117f637e4724f8eea3b",
        )
        && stock_file(
            &root.join("plugins/LuaCore.dll"), 1_927_168,
            "9557186cb6e49414eea71b25a936d02d01cbda8832bcdc43333b9527122cb13b",
        )
}

impl Addon {
    fn install(root: &Path, mmf: &mut WindowerSettingsMmf, defer_config: bool) -> Option<Self> {
        let plugins = String::from_utf16_lossy(&mmf.init_plugins);
        if !plugins
            .trim_end_matches('\0')
            .split(';')
            .any(|p| p.eq_ignore_ascii_case("LuaCore"))
            || !ordinary_dir(root)
        {
            return None;
        }
        let mut nonce = [0; 8];
        crystal_ipc::fill_os_random(&mut nonce).ok()?;
        let name = format!("{WINDOWER_EXIT_PREFIX}{:016x}", u64::from_ne_bytes(nonce));
        let defer_config = defer_config
            && plugins.trim_end_matches('\0').eq_ignore_ascii_case("Config;LuaCore")
            && String::from_utf16_lossy(&mmf.init_addons).trim_end_matches('\0').eq_ignore_ascii_case("Sage")
            && mmf.init_command[0] == 0;
        let field = &mut mmf.init_addons;
        let offset = field.iter().position(|c| *c == 0)?;
        let start = offset + usize::from(offset > 0);
        if start + name.len() >= field.len() {
            return None;
        }
        let addons = root.join("addons");
        if !addons.exists() {
            let _ = fs::create_dir(&addons);
        }
        if !ordinary_dir(&addons) {
            return None;
        }
        let dir = addons.join(&name);
        fs::create_dir(&dir).ok()?;
        let script = dir.join(format!("{name}.lua"));
        // A missing marker leaves normal startup and the shutdown helper intact.
        let config = if defer_config {
            Request::create(&dir, "config", vec![b'?'])
        } else {
            None
        };
        let source = if config.is_some() { CONFIG_SCRIPT } else { SCRIPT };
        let mut file = File::create_new(&script).ok()?;
        let addon = Self { dir, script, source, config };
        file.write_all(source).ok()?;
        drop(file);
        if addon.config.is_some() {
            // Commit the in-memory change only once the helper and its one-use
            // request both exist. The player's settings.xml is never written.
            if !intact_dir(&addon.dir) || !unchanged(&addon.script, source) {
                return None;
            }
            mmf.init_plugins.copy_within("Config;".len().., 0);
            let tail = mmf.init_plugins.len() - "Config;".len();
            mmf.init_plugins[tail..].fill(0);
        }
        if start > offset {
            field[offset] = b';' as u16;
        }
        for (slot, ch) in field[start..].iter_mut().zip(name.encode_utf16()) {
            *slot = ch;
        }
        field[start + name.len()] = 0;
        Some(addon)
    }

    fn request(&self, logout_first: bool) -> Option<Request> {
        if !intact_dir(&self.dir) || !unchanged(&self.script, self.source) {
            return None;
        }
        let expires = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() + REQUEST_SECS;
        let command = if logout_first { '!' } else { '?' };
        Request::create(&self.dir, "shutdown", format!("{command}{expires}").into_bytes())
    }
}

impl Drop for Addon {
    fn drop(&mut self) {
        drop(self.config.take());
        if intact_dir(&self.dir) {
            remove_unchanged(&self.script, self.source);
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

struct Request {
    file: Option<File>,
    path: PathBuf,
    contents: Vec<u8>,
}

impl Request {
    fn create(dir: &Path, name: &str, contents: Vec<u8>) -> Option<Self> {
        if !intact_dir(dir) {
            return None;
        }
        let path = dir.join(name);
        let mut options = File::options();
        options.create_new(true).read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        let mut file = options.open(&path).ok()?;
        file.write_all(&contents).ok()?;
        Some(Request {
            file: Some(file),
            path,
            contents,
        })
    }

    fn status(&mut self) -> Option<u8> {
        use std::io::{Read, Seek};
        let f = self.file.as_mut()?;
        f.rewind().ok()?;
        // A status belongs to this one request. Never accept a changed expiry,
        // extra content or a partial write as permission to close the window.
        let len = self.contents.len();
        let mut buf = [0; 32];
        if len == 0 || len > buf.len() || f.metadata().ok()?.len() != len as u64 {
            return None;
        }
        f.read_exact(&mut buf[..len]).ok()?;
        (buf[1..len] == self.contents[1..]).then_some(buf[0])
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if let Some(flag) = self.status()
            && (flag == b'+'
                || (flag == b'-' && self.contents.len() > 1)
                || (self.contents[0] == b'!' && matches!(flag, b'~' | b'=')))
        {
            self.contents[0] = flag;
        }
        drop(self.file.take());
        if self.path.parent().is_some_and(intact_dir) {
            remove_unchanged(&self.path, &self.contents);
        }
    }
}

#[derive(Default)]
struct Session {
    request: Option<Request>,
    addon: Option<Addon>,
    started: Option<Instant>,
    status: Option<GameShutdown>,
    logout_first: bool,
    window: isize,
    disconnected: Option<(Instant, u64)>,
}

impl Session {
    fn begin(&mut self, game: &GfxRuntimeState) -> bool {
        let window = game.game_hwnd.load(Ordering::Acquire);
        if window == 0 || game.frame_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        if self.started.is_none() {
            self.window = window;
            self.request = self.addon.as_ref().and_then(|a| a.request(self.logout_first));
            self.started = Some(Instant::now());
            self.status = self.request.is_none().then_some(GameShutdown::Manual);
        }
        true
    }

    fn poll(&mut self, game: &GfxRuntimeState, now: Instant) -> Option<GameShutdown> {
        self.poll_with(game, now, |hwnd| close_game_window(game, hwnd))
    }

    fn poll_with(
        &mut self,
        game: &GfxRuntimeState,
        now: Instant,
        close: impl FnOnce(isize) -> bool,
    ) -> Option<GameShutdown> {
        let elapsed = now.saturating_duration_since(self.started?);
        if elapsed >= COUNTDOWN_LIMIT {
            self.finish();
            return Some(GameShutdown::Cancelled);
        }
        let Some(req) = self.request.as_mut() else { return self.status };
        let flag = req.status();
        if !self.logout_first {
            self.status = match flag {
                Some(b'+') => Some(GameShutdown::Requested),
                Some(b'?') if elapsed.as_secs() <= REQUEST_SECS => return None,
                _ => Some(GameShutdown::Manual),
            };
            self.request = None;
            return self.status;
        }

        // Do not block a render thread or begin process teardown. Let the game
        // finish logout, then wait for fresh lobby frames and the same helper's
        // confirmation that the player remained disconnected.
        if game.game_hwnd.load(Ordering::Acquire) == self.window {
            let frames = game.frame_count.load(Ordering::Acquire);
            match flag {
                Some(b'!') if self.status.is_none() && elapsed.as_secs() <= REQUEST_SECS => {
                    return None;
                }
                Some(b'+') if self.disconnected.is_none()
                    && (self.status.is_some() || elapsed.as_secs() <= REQUEST_SECS) =>
                {
                    self.status = Some(GameShutdown::Requested);
                    return self.status;
                }
                Some(b'~') if self.status == Some(GameShutdown::Requested) => {
                    self.disconnected.get_or_insert((now, frames));
                    return self.status;
                }
                Some(b'=') => {
                    if let Some((since, at)) = self.disconnected
                        && frames > at
                        && now.saturating_duration_since(since) >= Duration::from_secs(4)
                        && close(self.window)
                    {
                        self.request = None;
                        return self.status;
                    }
                }
                _ => {}
            }
        }
        // Missing, changed, refused or out-of-order reply. Retire the request.
        // A subsequent lobby transition must not trigger an unexpected close.
        self.request = None;
        self.disconnected = None;
        self.status = Some(GameShutdown::Manual);
        self.status
    }

    fn finish(&mut self) -> bool {
        self.request = None;
        self.status = None;
        self.window = 0;
        self.disconnected = None;
        self.started.take().is_some()
    }
}

// This runs once from the telemetry thread while Session still owns the game.
// Never post to a replacement window or a window owned by another process.
fn close_game_window(game: &GfxRuntimeState, hwnd: isize) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
        };
        let mut pid = 0;
        hwnd != 0 && game.game_hwnd.load(Ordering::Acquire) == hwnd
            && GetWindowThreadProcessId(hwnd as _, &mut pid) != 0
            && pid == std::process::id()
            && PostMessageW(hwnd as _, WM_CLOSE, 0, 0) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = (game, hwnd);
        false
    }
}

// Hold the same session lock as begin while retiring the window and its request.
// Keep Signed In can start another game in this host before it drops the addon.
fn game_returned(game: &GfxRuntimeState, session: Option<&mut Session>) -> bool {
    game.game_hwnd.store(0, Ordering::Release);
    session.is_some_and(Session::finish)
}

#[cfg(all(windows, target_arch = "x86"))]
pub(crate) mod native {
    use super::*;
    use std::sync::Mutex;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;

    static SESSION: Mutex<Option<Session>> = Mutex::new(None);

    pub fn prepare(dir: &Path, mmf: &mut WindowerSettingsMmf, check_config: bool) -> Option<bool> {
        let wine = crate::win32_util::win::is_running_under_wine();
        let mut slot = SESSION.lock().ok()?;
        if wine && !wine_inventory_logout(dir, mmf) {
            *slot = None;
            return None;
        }
        let addon = Addon::install(dir, mmf, !wine && check_config && stock_config_start(dir));
        let installed = addon.as_ref().map(|a| a.config.is_some());
        *slot = Some(Session {
            addon,
            logout_first: wine,
            ..Default::default()
        });
        installed
    }

    pub fn begin(game: &GfxRuntimeState) -> bool {
        if let Ok(mut slot) = SESSION.lock()
            && let Some(session) = slot.as_mut()
            // A player can also load LuaCore later from init.txt. Keep their order
            // intact and offer manual shutdown if there is no per-game helper.
            && (session.addon.is_some()
                || crate::win32_util::win::is_running_under_wine()
                || !unsafe { GetModuleHandleA(c"LuaCore.dll".as_ptr().cast()) }.is_null())
        {
            return session.begin(game);
        }
        false
    }

    pub fn poll(game: &GfxRuntimeState) -> (Option<GameShutdown>, bool) {
        let Ok(mut slot) = SESSION.lock() else { return (None, false) };
        let Some(session) = slot.as_mut() else { return (None, false) };
        let ready = session.disconnected.is_some() && session.request.is_some();
        let state = session.poll(game, Instant::now());
        let posted = ready && state == Some(GameShutdown::Requested) && session.request.is_none();
        (state, posted)
    }

    pub fn finish(game: &GfxRuntimeState) -> bool {
        let mut slot = SESSION.lock().unwrap_or_else(|err| err.into_inner());
        game_returned(game, slot.as_mut())
    }

    pub fn cleanup() {
        if let Ok(mut slot) = SESSION.lock() {
            *slot = None;
        }
    }

    pub fn try_cleanup() {
        // An explicit Force stop must not wait on a wedged worker.
        if let Ok(mut slot) = SESSION.try_lock() {
            *slot = None;
        }
    }
}
