//! 3-Tier Eco / Zero-GPU / Ghost Box, Device-Lost Survival, Native 60 FPS,
//! 3D-Only Anisotropic Filtering, and Ultrawide Auto-Aspect runtime state (`GfxRuntimeState`).
//!
//! Pure policy state machines live in [`crate::d3d8_policy`], window management in
//! [`crate::window`], and 32-bit x86 D3D8 vtable/IAT hooks in [`crate::d3d8_hooks`].

#[cfg(any(test, all(windows, target_arch = "x86")))]
pub use crate::d3d8_policy::*;
#[cfg(not(any(test, all(windows, target_arch = "x86"))))]
use crate::d3d8_policy::{effective_skip_gpu_draw, encode_aniso_mode};
use crate::eco::EcoController;
#[cfg(any(test, all(windows, target_arch = "x86")))]
use crate::eco::FrameDecision;
use crystal_ipc::{AnisoMode, EcoRuntimeState, NativeFpsMode, Telemetry};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicIsize, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering,
};
use std::sync::{Arc, Mutex, OnceLock};

const ECO_STATES: [EcoRuntimeState; 10] = [
    EcoRuntimeState::Full,
    EcoRuntimeState::ForegroundCap,
    EcoRuntimeState::EcoFps,
    EcoRuntimeState::ZeroGpuBlack,
    EcoRuntimeState::ZeroGpuPeek,
    EcoRuntimeState::HoverPeek,
    EcoRuntimeState::Ghost,
    EcoRuntimeState::CutsceneBoost,
    EcoRuntimeState::ZoneSafeCap,
    EcoRuntimeState::Passthrough,
];

#[cfg(all(windows, target_arch = "x86"))]
fn encode_eco_state(s: EcoRuntimeState) -> u8 {
    ECO_STATES.iter().position(|&v| v == s).unwrap_or(0) as u8
}

fn decode_eco_state(raw: u8) -> EcoRuntimeState {
    ECO_STATES.get(raw as usize).copied().unwrap_or(EcoRuntimeState::Full)
}

/// Shared runtime state observed by both the D3D8 render thread and IPC command thread.
pub struct GfxRuntimeState {
    pub eco: Arc<EcoController>,
    pub game_hwnd: AtomicIsize,
    pub window_hidden: AtomicBool,
    pub frame_count: AtomicU64,
    pub draw_frame_count: AtomicU64,
    pub last_fps_x10: AtomicU64,
    pub last_draw_fps_x10: AtomicU64,
    pub cpu_percent_x10: AtomicU32,
    pub ram_mb: AtomicU32,
    last_eco_state: AtomicU8,
    audio_muted: AtomicBool,
    asset_pool_mib: AtomicU16,
    asset_pool_verified: AtomicBool,
    pending_ram_trim: AtomicBool,
    wm_focused: AtomicBool,
    xiris_renderer: AtomicBool,
    cleared_black_for_skip: AtomicBool,
    reveal_black_clears_left: AtomicU32,
    inner_real_hooked: AtomicBool,
    vtable_module_name: Mutex<String>,
    window_title: Mutex<Option<String>>,
    backbuffer_w: AtomicU32,
    backbuffer_h: AtomicU32,
    d3d_windowed: AtomicBool,
    has_desired_pos: AtomicBool,
    desired_x: AtomicI32,
    desired_y: AtomicI32,
    has_desired_size: AtomicBool,
    desired_w: AtomicU32,
    desired_h: AtomicU32,
    settled_initial_pos: AtomicBool,
    anisotropic_filtering: AtomicU8,
    ultrawide_aspect: AtomicBool,
    ghost_hidden_since_ms: AtomicU64,
    ghost_vram_evicted: AtomicBool,
    device_lost_virtualized: AtomicBool,
    pending_foreground: AtomicBool,
    divisor_externally_zeroed: AtomicBool,
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    xiris_skipped_presents: AtomicU32,
}

impl GfxRuntimeState {
    pub fn new(eco: Arc<EcoController>) -> Self {
        Self {
            eco,
            game_hwnd: AtomicIsize::new(0),
            window_hidden: AtomicBool::new(false),
            frame_count: AtomicU64::new(0),
            draw_frame_count: AtomicU64::new(0),
            last_fps_x10: AtomicU64::new(0),
            last_draw_fps_x10: AtomicU64::new(0),
            cpu_percent_x10: AtomicU32::new(0),
            ram_mb: AtomicU32::new(0),
            last_eco_state: AtomicU8::new(0),
            audio_muted: AtomicBool::new(false),
            asset_pool_mib: AtomicU16::new(0),
            asset_pool_verified: AtomicBool::new(false),
            pending_ram_trim: AtomicBool::new(false),
            wm_focused: AtomicBool::new(true),
            xiris_renderer: AtomicBool::new(false),
            cleared_black_for_skip: AtomicBool::new(false),
            reveal_black_clears_left: AtomicU32::new(0),
            inner_real_hooked: AtomicBool::new(false),
            vtable_module_name: Mutex::new(String::new()),
            window_title: Mutex::new(None),
            backbuffer_w: AtomicU32::new(0),
            backbuffer_h: AtomicU32::new(0),
            d3d_windowed: AtomicBool::new(false),
            has_desired_pos: AtomicBool::new(false),
            desired_x: AtomicI32::new(0),
            desired_y: AtomicI32::new(0),
            has_desired_size: AtomicBool::new(false),
            desired_w: AtomicU32::new(0),
            desired_h: AtomicU32::new(0),
            settled_initial_pos: AtomicBool::new(false),
            anisotropic_filtering: AtomicU8::new(0),
            ultrawide_aspect: AtomicBool::new(false),
            ghost_hidden_since_ms: AtomicU64::new(0),
            ghost_vram_evicted: AtomicBool::new(false),
            device_lost_virtualized: AtomicBool::new(false),
            pending_foreground: AtomicBool::new(false),
            divisor_externally_zeroed: AtomicBool::new(false),
            #[cfg(any(test, all(windows, target_arch = "x86")))]
            xiris_skipped_presents: AtomicU32::new(0),
        }
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub fn set_eco_state(&self, state: EcoRuntimeState) { self.last_eco_state.store(encode_eco_state(state), Ordering::Release); }
    pub fn set_audio_muted(&self, muted: bool) { self.audio_muted.store(muted, Ordering::Release); }
    pub fn set_asset_pool_status(&self, measured_mib: u16, verified: bool) {
        self.asset_pool_mib.store(measured_mib, Ordering::Release);
        self.asset_pool_verified.store(verified, Ordering::Release);
    }
    pub fn set_process_metrics(&self, cpu_percent: f32, ram_mb: u32) {
        self.cpu_percent_x10.store((cpu_percent.clamp(0.0, 100.0) * 10.0).round() as u32, Ordering::Relaxed);
        self.ram_mb.store(ram_mb, Ordering::Relaxed);
    }
    pub fn set_smoothed_fps(&self, game_fps: f32, draw_fps: f32) {
        self.last_fps_x10.store((game_fps.clamp(0.0, 600.0) * 10.0).round() as u64, Ordering::Relaxed);
        self.last_draw_fps_x10.store((draw_fps.clamp(0.0, 600.0) * 10.0).round() as u64, Ordering::Relaxed);
    }
    pub(crate) fn mark_pending_ram_trim(&self) { self.pending_ram_trim.store(true, Ordering::Release); }
    pub fn take_pending_ram_trim(&self) -> bool { self.pending_ram_trim.swap(false, Ordering::AcqRel) }
    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn note_divisor_externally_zeroed(&self) {
        self.divisor_externally_zeroed.store(true, Ordering::Release);
    }
    pub fn take_divisor_externally_zeroed(&self) -> bool {
        self.divisor_externally_zeroed.swap(false, Ordering::AcqRel)
    }
    pub(crate) fn set_pending_foreground(&self, pending: bool) { self.pending_foreground.store(pending, Ordering::Release); }
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub(crate) fn has_pending_foreground(&self) -> bool { self.pending_foreground.load(Ordering::Acquire) }
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub(crate) fn take_pending_foreground(&self) -> bool { self.pending_foreground.swap(false, Ordering::AcqRel) }
    pub fn note_wm_focus(&self, focused: bool) { self.wm_focused.store(focused, Ordering::Release); }
    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn wm_focused(&self) -> bool { self.wm_focused.load(Ordering::Acquire) }

    /// Enable XIris D3D12 compatibility mode: skips Crystal's conflicting renderer hooks
    /// (AF, ultrawide projection, native FPS divisor, device-lost virtualization, VRAM discard)
    /// while keeping background power modes (`Eco`, `0-GPU`, `Ghost`) fully active.
    pub fn set_xiris_renderer(&self, enabled: bool) {
        self.xiris_renderer.store(enabled, Ordering::Release);
        self.eco.set_xiris_renderer(enabled);
    }
    pub fn is_xiris_renderer(&self) -> bool {
        self.xiris_renderer.load(Ordering::Acquire)
    }
    pub fn set_native_fps(&self, mode: NativeFpsMode) { self.eco.set_native_fps(mode); }
    #[inline]
    pub fn native_fps(&self) -> NativeFpsMode { self.eco.native_fps() }
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    #[inline]
    pub fn in_cutscene(&self) -> bool { self.eco.in_cutscene() }
    pub fn set_anisotropic_filtering(&self, mode: AnisoMode) { self.anisotropic_filtering.store(encode_aniso_mode(mode), Ordering::Release); }
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    #[inline]
    pub fn anisotropic_filtering(&self) -> AnisoMode { decode_aniso_mode(self.anisotropic_filtering.load(Ordering::Acquire)) }
    pub fn set_ultrawide_aspect(&self, enabled: bool) { self.ultrawide_aspect.store(enabled, Ordering::Release); }
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    #[inline]
    pub fn ultrawide_aspect(&self) -> bool { self.ultrawide_aspect.load(Ordering::Acquire) }
    #[inline]
    pub fn is_device_lost_virtualized(&self) -> bool { self.device_lost_virtualized.load(Ordering::Acquire) }
    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn set_device_lost_virtualized(&self, virt: bool) { self.device_lost_virtualized.store(virt, Ordering::Release); }
    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn is_inner_real_hooked(&self) -> bool { self.inner_real_hooked.load(Ordering::Acquire) }
    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn set_hook_metadata(&self, inner_hooked: bool, mod_name: String) {
        self.inner_real_hooked.store(inner_hooked, Ordering::Release);
        if let Ok(mut g) = self.vtable_module_name.lock() {
            *g = mod_name;
        }
    }
    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn set_d3d_present_info(&self, w: u32, h: u32, windowed: bool) {
        self.d3d_windowed.store(windowed, Ordering::Relaxed);
        self.backbuffer_h.store(h, Ordering::Relaxed);
        self.backbuffer_w.store(w, Ordering::Release);
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn backbuffer_dims(&self) -> (u32, u32) {
        (
            self.backbuffer_w.load(Ordering::Relaxed),
            self.backbuffer_h.load(Ordering::Relaxed),
        )
    }

    /// True when `hook_present` should poll lightweight `FFXiMain` cutscene/zone probes.
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    #[inline]
    pub fn should_poll_game_context(&self, frames: u64) -> bool {
        frames == 1 || frames.is_multiple_of(2)
    }

    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub fn try_claim_ghost_vram_eviction_at(
        &self,
        now_ms: u64,
        decision: FrameDecision,
    ) -> bool {
        if !self.window_hidden.load(Ordering::Acquire)
            || !self.eco.should_hide_window()
            || !decision.skip_gpu_draw
            || decision.state != EcoRuntimeState::Ghost
        {
            return false;
        }
        let hidden_since = self.ghost_hidden_since_ms.load(Ordering::Acquire);
        if hidden_since == 0 || now_ms.saturating_sub(hidden_since) < GHOST_VRAM_EVICT_GRACE_MS {
            return false;
        }
        !self.ghost_vram_evicted.swap(true, Ordering::AcqRel)
    }

    pub(crate) fn note_ghost_hidden_at(&self, now_ms: u64) {
        self.ghost_vram_evicted.store(false, Ordering::Release);
        self.ghost_hidden_since_ms
            .store(now_ms.max(1), Ordering::Release);
    }

    pub(crate) fn clear_ghost_hidden_tracking(&self) {
        self.ghost_hidden_since_ms.store(0, Ordering::Release);
        self.ghost_vram_evicted.store(false, Ordering::Release);
    }

    pub fn d3d_hook_summary(&self) -> String {
        let outer_mod = self
            .vtable_module_name
            .lock()
            .ok()
            .map(|g| g.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into());
        let xiris = self.is_xiris_renderer();
        let inner_hooked = self.inner_real_hooked.load(Ordering::Acquire);
        let mode_tag = match (xiris, inner_hooked) {
            (true, true) => "inner_d3d8=hooked, XIris",
            (true, false) => "direct, XIris",
            (false, true) => "inner_d3d8=hooked",
            (false, false) => "direct",
        };
        let fg_cap = self
            .eco
            .foreground_fps_cap()
            .map_or_else(|| "none".into(), |c| c.to_string());
        format!(
            "outer_mod={outer_mod} ({mode_tag}), inner_hooked={inner_hooked}, xiris={xiris}, eco={}, fg_cap={fg_cap}, native_fps={}",
            self.eco.mode_summary(),
            self.native_fps().short_label(),
        )
    }

    pub fn set_desired_window_pos(&self, pos: Option<(i32, i32)>) {
        match pos {
            Some((x, y)) => {
                self.desired_x.store(x, Ordering::Relaxed);
                self.desired_y.store(y, Ordering::Relaxed);
                self.has_desired_pos.store(true, Ordering::Release);
            }
            None => self.has_desired_pos.store(false, Ordering::Release),
        }
    }

    pub fn set_desired_window_size(&self, size: Option<(u32, u32)>) {
        match size {
            Some((w, h)) if w >= 320 && h >= 240 => {
                self.desired_w.store(w, Ordering::Relaxed);
                self.desired_h.store(h, Ordering::Relaxed);
                self.has_desired_size.store(true, Ordering::Release);
            }
            _ => self.has_desired_size.store(false, Ordering::Release),
        }
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub fn desired_window_pos(&self) -> Option<(i32, i32)> {
        self.has_desired_pos
            .load(Ordering::Acquire)
            .then(|| (self.desired_x.load(Ordering::Relaxed), self.desired_y.load(Ordering::Relaxed)))
    }

    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub fn desired_window_size(&self) -> Option<(u32, u32)> {
        self.has_desired_size
            .load(Ordering::Acquire)
            .then(|| (self.desired_w.load(Ordering::Relaxed), self.desired_h.load(Ordering::Relaxed)))
    }

    pub(crate) fn mark_initial_pos_settled(&self) {
        self.settled_initial_pos.store(true, Ordering::Release);
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn reset_initial_pos_settled(&self) {
        self.settled_initial_pos.store(false, Ordering::Release);
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn claim_initial_pos_settlement(&self) -> bool {
        !self.settled_initial_pos.swap(true, Ordering::AcqRel)
    }

    pub fn d3d_present_info(&self) -> Option<(u32, u32, bool)> {
        let w = self.backbuffer_w.load(Ordering::Acquire);
        let h = self.backbuffer_h.load(Ordering::Acquire);
        (w > 0 && h > 0).then(|| (w, h, self.d3d_windowed.load(Ordering::Relaxed)))
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub fn reset_for_next_game(&self) {
        self.game_hwnd.store(0, Ordering::Release);
        self.window_hidden.store(false, Ordering::Release);
        self.frame_count.store(0, Ordering::Release);
        self.draw_frame_count.store(0, Ordering::Release);
        self.last_fps_x10.store(0, Ordering::Release);
        self.last_draw_fps_x10.store(0, Ordering::Release);
        self.cpu_percent_x10.store(0, Ordering::Release);
        self.ram_mb.store(0, Ordering::Release);
        self.last_eco_state.store(0, Ordering::Release);
        self.asset_pool_mib.store(0, Ordering::Release);
        self.asset_pool_verified.store(false, Ordering::Release);
        self.pending_ram_trim.store(false, Ordering::Release);
        self.wm_focused.store(true, Ordering::Release);
        self.cleared_black_for_skip.store(false, Ordering::Release);
        self.reveal_black_clears_left.store(0, Ordering::Release);
        self.inner_real_hooked.store(false, Ordering::Release);
        if let Ok(mut g) = self.vtable_module_name.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.window_title.lock() {
            *g = None;
        }
        self.backbuffer_w.store(0, Ordering::Release);
        self.backbuffer_h.store(0, Ordering::Release);
        self.d3d_windowed.store(false, Ordering::Release);
        self.settled_initial_pos.store(false, Ordering::Release);
        self.clear_ghost_hidden_tracking();
        self.device_lost_virtualized.store(false, Ordering::Release);
        self.pending_foreground.store(false, Ordering::Release);
        self.divisor_externally_zeroed.store(false, Ordering::Release);
        self.xiris_skipped_presents.store(0, Ordering::Release);
        self.eco.clear_summon_grace();
        self.eco.set_focused(true);
        self.eco.set_external_focus(None);
        self.eco.set_hovered(false);
        self.eco.set_game_context(false, false);
        self.eco.set_auto_login_active(false);
        crate::d3d8_hooks::reset_hook_state();
    }

    #[inline]
    pub(crate) fn arm_reveal_black_clears(&self) {
        self.cleared_black_for_skip.store(false, Ordering::Release);
        self.reveal_black_clears_left.store(3, Ordering::Release);
    }

    #[cfg(any(test, all(windows, target_arch = "x86")))]
    #[inline]
    pub(crate) fn reset_black_clear_budget(&self) {
        self.cleared_black_for_skip.store(false, Ordering::Release);
        self.reveal_black_clears_left.store(0, Ordering::Release);
    }

    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub(crate) fn consume_black_clear_budget(&self) -> bool {
        if self.window_hidden.load(Ordering::Acquire) {
            return false;
        }
        let mut left = self.reveal_black_clears_left.load(Ordering::Acquire);
        while left > 0 {
            match self.reveal_black_clears_left.compare_exchange_weak(
                left,
                left - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.cleared_black_for_skip.store(true, Ordering::Release);
                    return true;
                }
                Err(actual) => left = actual,
            }
        }
        !self.cleared_black_for_skip.swap(true, Ordering::AcqRel)
    }

    #[cfg(any(test, all(windows, target_arch = "x86")))]
    #[inline]
    pub(crate) fn reset_xiris_skip_flush_counter(&self) {
        self.xiris_skipped_presents.store(0, Ordering::Relaxed);
    }

    /// Track consecutive skipped `Present` calls on XIris and recycle its 32 MiB dynamic
    /// `D3DLOCK_DISCARD` buffer ring before it fills up:
    /// - In `ZeroGpuBlack` or hidden `Ghost` (`allow_black || hidden`), returns `true` every 24
    ///   skipped frames so `d3d8_present` emits a 0-draw `Clear(black) + Present` maintenance flush.
    /// - In visible `ZeroGpuPeek` (`!allow_black && !hidden`), never emits an undefined 0-draw
    ///   `Present`; instead forces a real Peek render frame at 30 skipped frames so the window
    ///   never flashes black or shows stale flip-chain buffers.
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub(crate) fn record_xiris_skipped_present(&self, allow_black: bool) -> bool {
        if !self.is_xiris_renderer() {
            return false;
        }
        let hidden = self.window_hidden.load(Ordering::Acquire);
        let can_black_flush = allow_black || hidden;
        let threshold = if can_black_flush { 24 } else { 30 };
        let count = self.xiris_skipped_presents.fetch_add(1, Ordering::Relaxed) + 1;
        if count >= threshold {
            self.xiris_skipped_presents.store(0, Ordering::Relaxed);
            if can_black_flush {
                true
            } else {
                self.eco.force_next_peek_draw();
                false
            }
        } else {
            false
        }
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub(crate) fn cache_window_title(&self, title: Option<String>) {
        if let Ok(mut g) = self.window_title.lock() {
            *g = title;
        }
    }

    /// Last observations for ordinary crash reports only. Never query a game
    /// pointer, window or mutex while reporting a fault.
    #[cfg(any(test, all(windows, target_arch = "x86")))]
    pub(crate) fn append_crash_metrics(&self, summary: &mut String) {
        use std::fmt::Write as _;

        let frames = self.frame_count.load(Ordering::Acquire);
        if frames == 0 {
            return;
        }
        let tick = if self.is_xiris_renderer() {
            "XIris bypass"
        } else {
            self.native_fps().short_label()
        };
        let _ = write!(
            summary,
            " | last observations: frames={frames}, tick={tick}, cutscene_detected={}, zone_load_detected={}",
            self.in_cutscene(),
            self.eco.in_zone_load(),
        );
        let fps = self.last_fps_x10.load(Ordering::Relaxed);
        if fps > 0 {
            let _ = write!(summary, ", sampled_fps={}.{}", fps / 10, fps % 10);
        }
        let pool = self.asset_pool_mib.load(Ordering::Acquire);
        if pool > 0 {
            let verified = self.asset_pool_verified.load(Ordering::Acquire);
            let _ = write!(summary, ", pool={pool} MiB, verified={verified}");
        }
    }

    pub fn snapshot_telemetry(&self) -> Telemetry {
        #[cfg(windows)]
        let window_rect = unsafe {
            crate::window::query_window_rect(self.game_hwnd.load(Ordering::Relaxed))
        };
        #[cfg(not(windows))]
        let window_rect = None;

        let cached_title = self.window_title.lock().ok().and_then(|g| g.clone());
        #[cfg(windows)]
        let window_title = cached_title.or_else(|| {
            let s = unsafe {
                crate::window::query_window_title_timeout(self.game_hwnd.load(Ordering::Relaxed))
            }?;
            if let Ok(mut g) = self.window_title.lock() {
                *g = Some(s.clone());
            }
            Some(s)
        });
        #[cfg(not(windows))]
        let window_title = cached_title;

        let eco_state = decode_eco_state(self.last_eco_state.load(Ordering::Acquire));

        Telemetry {
            fps: (self.last_fps_x10.load(Ordering::Relaxed) as f32) / 10.0,
            gpu_draw_skipped: effective_skip_gpu_draw(
                self.is_xiris_renderer(),
                self.is_device_lost_virtualized(),
                self.eco.should_skip_gpu_draw(),
            ),
            window_hidden: self.window_hidden.load(Ordering::Acquire),
            focused: self.eco.is_focused(),
            frame_count: self.frame_count.load(Ordering::Relaxed),
            window_rect,
            window_title,
            draw_fps: (self.last_draw_fps_x10.load(Ordering::Relaxed) as f32) / 10.0,
            cpu_percent: (self.cpu_percent_x10.load(Ordering::Relaxed) as f32) / 10.0,
            ram_mb: self.ram_mb.load(Ordering::Relaxed),
            eco_state,
            cpu_skip_active: false,
            audio_muted: self.audio_muted.load(Ordering::Acquire),
            asset_pool_mib: self.asset_pool_mib.load(Ordering::Acquire),
            asset_pool_verified: self.asset_pool_verified.load(Ordering::Acquire),
            game_shutdown: None,
        }
    }
}

static GFX_STATE: OnceLock<Arc<GfxRuntimeState>> = OnceLock::new();

pub fn init_gfx_state(eco: Arc<EcoController>) -> Arc<GfxRuntimeState> {
    GFX_STATE
        .get_or_init(|| Arc::new(GfxRuntimeState::new(eco)))
        .clone()
}

#[cfg(all(windows, target_arch = "x86"))]
pub fn gfx_state() -> Option<&'static Arc<GfxRuntimeState>> {
    GFX_STATE.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crystal_ipc::EcoMode;

    #[test]
    fn crash_metrics_use_only_known_observations_from_the_current_game() {
        let state = GfxRuntimeState::new(Arc::new(EcoController::new()));
        let mut text = String::from("failure");
        state.append_crash_metrics(&mut text);
        assert_eq!(text, "failure");

        state.frame_count.store(570, Ordering::Release);
        state.set_native_fps(NativeFpsMode::Off);
        state.eco.set_game_context(true, false);
        state.append_crash_metrics(&mut text);
        assert!(text.contains("tick=Off, cutscene_detected=true, zone_load_detected=false"));
        assert!(!text.contains("sampled_fps=") && !text.contains("pool="));

        state.set_smoothed_fps(199.4, 28.0);
        state.set_asset_pool_status(384, true);
        state.set_native_fps(NativeFpsMode::Fps60SafeCutscenes);
        state.eco.set_game_context(false, true);
        *state.window_title.lock().unwrap() = Some("private player name".into());
        text.clear();
        state.append_crash_metrics(&mut text);
        assert_eq!(
            text,
            " | last observations: frames=570, tick=60 Safe, cutscene_detected=false, zone_load_detected=true, sampled_fps=199.4, pool=384 MiB, verified=true"
        );

        state.set_xiris_renderer(true);
        state.set_asset_pool_status(192, false);
        text.clear();
        state.append_crash_metrics(&mut text);
        assert!(text.contains("tick=XIris bypass"));
        assert!(text.ends_with("pool=192 MiB, verified=false"));
        state.frame_count.store(0, Ordering::Release);
        text.clear();
        state.append_crash_metrics(&mut text);
        assert!(text.is_empty());
    }

    #[test]
    fn xiris_renderer_keeps_draw_skipping_and_ghost_window_hiding_active() {
        let eco = Arc::new(EcoController::new());
        eco.set_mode(EcoMode::default_ghost());
        eco.set_focused(false);
        let state = GfxRuntimeState::new(eco);

        state.set_xiris_renderer(true);
        assert!(state.snapshot_telemetry().gpu_draw_skipped);
        state.sync_window_visibility();
        #[cfg(not(windows))]
        assert!(state.window_hidden.load(Ordering::Acquire));
        assert!(state.d3d_hook_summary().contains("xiris=true"));
    }

    #[test]
    fn black_clear_budget_emits_single_clear_on_focus_loss_and_three_on_ghost_reveal() {
        let eco = Arc::new(EcoController::new());
        eco.set_mode(EcoMode::ZeroGpu { target_fps: 12 });
        eco.set_focused(false);
        let state = GfxRuntimeState::new(eco.clone());

        assert!(state.consume_black_clear_budget());
        assert!(!state.consume_black_clear_budget());
        assert!(!state.consume_black_clear_budget());

        state.reset_black_clear_budget();
        assert!(state.consume_black_clear_budget());
        assert!(!state.consume_black_clear_budget());

        eco.set_mode(EcoMode::Ghost { target_fps: 10 });
        state.sync_window_visibility();
        #[cfg(not(windows))]
        {
            assert!(state.window_hidden.load(Ordering::Acquire));
            assert!(!state.consume_black_clear_budget());

            eco.set_mode(EcoMode::ZeroGpu { target_fps: 12 });
            state.sync_window_visibility();
            assert!(!state.window_hidden.load(Ordering::Acquire));
            assert!(state.consume_black_clear_budget());
            assert!(state.consume_black_clear_budget());
            assert!(state.consume_black_clear_budget());
            assert!(!state.consume_black_clear_budget());
        }
    }

    #[test]
    fn ghost_vram_eviction_honors_grace_period_and_non_peek() {
        let eco = Arc::new(EcoController::new());
        eco.set_mode(EcoMode::Ghost { target_fps: 10 });
        eco.set_focused(false);
        let state = GfxRuntimeState::new(eco.clone());
        state.window_hidden.store(true, Ordering::Release);
        state.note_ghost_hidden_at(1_000);

        let ghost_decision = eco.decide_next_frame_at(2_000);
        assert_eq!(ghost_decision.state, EcoRuntimeState::Ghost);

        assert!(!state.try_claim_ghost_vram_eviction_at(2_500, ghost_decision));

        assert!(state.try_claim_ghost_vram_eviction_at(3_000, ghost_decision));
        assert!(!state.try_claim_ghost_vram_eviction_at(4_000, ghost_decision));

        state.summon_window();
        state.eco.clear_summon_grace();
        state.eco.set_focused(false);
        state.window_hidden.store(true, Ordering::Release);
        state.note_ghost_hidden_at(5_000);

        state.set_xiris_renderer(true);
        assert!(
            state.try_claim_ghost_vram_eviction_at(8_000, ghost_decision),
            "Ghost RAM trim grace period still triggers on XIris (D3D8 VRAM discard skipped separately)"
        );
    }

    #[test]
    fn gfx_runtime_state_defaults_and_live_setters_match_opt_in_contract() {
        let eco = Arc::new(EcoController::new());
        let state = GfxRuntimeState::new(eco);
        assert_eq!(state.native_fps(), NativeFpsMode::Off);
        assert_eq!(state.anisotropic_filtering(), AnisoMode::Off);
        assert!(!state.ultrawide_aspect());
        assert!(!state.in_cutscene());
        assert!(!state.is_device_lost_virtualized());

        state.set_native_fps(NativeFpsMode::Fps60SafeCutscenes);
        state.set_anisotropic_filtering(AnisoMode::X16);
        state.set_ultrawide_aspect(true);
        state.eco.set_game_context(true, false);

        assert_eq!(state.native_fps(), NativeFpsMode::Fps60SafeCutscenes);
        assert_eq!(state.anisotropic_filtering(), AnisoMode::X16);
        assert!(state.ultrawide_aspect());
        assert!(state.in_cutscene());
    }

    #[test]
    fn game_context_polls_on_every_second_frame_for_cutscene_and_zone_probes() {
        let eco = Arc::new(EcoController::new());
        let state = GfxRuntimeState::new(eco);

        assert!(state.should_poll_game_context(1));
        assert!(state.should_poll_game_context(2));
        assert!(!state.should_poll_game_context(3));

        state.set_xiris_renderer(true);
        assert!(state.should_poll_game_context(1));
        assert!(state.should_poll_game_context(2));
        assert!(!state.should_poll_game_context(3));
    }

    #[test]
    fn xiris_skips_device_lost_virtualization_while_honoring_eco_draw_skip_and_summon_foreground() {
        assert!(!effective_skip_gpu_draw(true, true, false));
        assert!(effective_skip_gpu_draw(true, true, true));
        assert!(effective_skip_gpu_draw(true, false, true));
        assert!(effective_skip_gpu_draw(false, true, false));
        assert!(effective_skip_gpu_draw(false, false, true));
        assert!(!effective_skip_gpu_draw(false, false, false));

        let eco = Arc::new(EcoController::new());
        let state = GfxRuntimeState::new(eco);
        state.device_lost_virtualized.store(true, Ordering::Release);
        assert!(state.snapshot_telemetry().gpu_draw_skipped);
        state.set_xiris_renderer(true);
        assert!(
            !state.snapshot_telemetry().gpu_draw_skipped,
            "XIris must never report GPU draw skipping solely from D3D8 device-lost"
        );

        assert!(!state.has_pending_foreground());
        state.summon_window();
        #[cfg(not(windows))]
        {
            assert!(state.has_pending_foreground());
            assert!(state.take_pending_foreground());
            assert!(!state.has_pending_foreground());
        }
        #[cfg(windows)]
        {
            state.set_pending_foreground(true);
            assert!(state.has_pending_foreground());
            assert!(state.take_pending_foreground());
            assert!(!state.has_pending_foreground());
        }
    }

    #[test]
    fn xiris_skip_flush_counter_recycles_ring_at_threshold_and_resets_on_real_present() {
        let eco = Arc::new(EcoController::new());
        eco.set_mode(EcoMode::ZeroGpu { target_fps: 12 });
        eco.set_focused(false);
        eco.set_policy(crystal_ipc::EcoPolicy {
            zero_gpu_peek_x10: 2, // 0.2 fps (5 s interval)
            ..crystal_ipc::EcoPolicy::default()
        });
        let state = GfxRuntimeState::new(eco.clone());

        // Non-XIris never triggers XIris ring maintenance flushes.
        for _ in 0..40 {
            assert!(!state.record_xiris_skipped_present(true));
        }

        // XIris ZeroGpuBlack flushes with black clear every 24 skipped frames.
        state.set_xiris_renderer(true);
        for _ in 0..23 {
            assert!(!state.record_xiris_skipped_present(true));
        }
        assert!(state.record_xiris_skipped_present(true));
        // Real Present resets the counter cleanly.
        for _ in 0..10 {
            assert!(!state.record_xiris_skipped_present(true));
        }
        state.reset_xiris_skip_flush_counter();
        for _ in 0..23 {
            assert!(!state.record_xiris_skipped_present(true));
        }
        assert!(state.record_xiris_skipped_present(true));

        // XIris ZeroGpuPeek (visible, !allow_black) never emits a 0-draw Present; instead it
        // forces a real Peek render frame at 30 skipped frames.
        let init = eco.decide_next_frame_at(1_000);
        assert!(init.skip_gpu_draw);
        for _ in 0..29 {
            assert!(!state.record_xiris_skipped_present(false));
        }
        assert!(!state.record_xiris_skipped_present(false));
        let forced = eco.decide_next_frame_at(1_100);
        assert!(
            !forced.skip_gpu_draw,
            "30 skipped Peek frames on XIris must schedule a real Peek draw"
        );

        // XIris Ghost (hidden, !allow_black) flushes with black clear every 24 skipped frames.
        state.window_hidden.store(true, Ordering::Release);
        for _ in 0..23 {
            assert!(!state.record_xiris_skipped_present(false));
        }
        assert!(state.record_xiris_skipped_present(false));
    }
}
