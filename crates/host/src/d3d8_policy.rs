//! Pure D3D8 graphics policy state machines and classifiers:
//! 3D-only anisotropic filtering, ultrawide projection scaling, transient device-lost survival,
//! and native 60 FPS `FrameRateDivisor` tracking.

#[cfg(any(test, all(windows, target_arch = "x86")))]
use crystal_ipc::NativeFpsMode;
use crystal_ipc::AnisoMode;

#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const D3D_OK: i32 = 0;
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const S_PRESENT_MODE_CHANGED: i32 = 0x0876_0877;
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const S_PRESENT_OCCLUDED: i32 = 0x0876_0878;
#[cfg(test)]
pub const D3DERR_DRIVERINTERNALERROR: i32 = 0x8876_0827u32 as i32;
#[cfg(test)]
pub const D3DERR_DEVICELOST: i32 = 0x8876_0868u32 as i32;
#[cfg(test)]
pub const D3DERR_DEVICENOTRESET: i32 = 0x8876_0869u32 as i32;

/// Minimum continuous time hidden in Ghost mode before evicting managed VRAM via
/// `ResourceManagerDiscardBytes(0)` (avoids texture thrashing on quick Alt-Tab peeks).
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const GHOST_VRAM_EVICT_GRACE_MS: u64 = 2_000;

/// Real `TestCooperativeLevel()` poll interval while virtualizing transient device-lost / occlusion.
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const DEVICE_LOST_POLL_INTERVAL_MS: u64 = 500;

#[cfg(all(windows, target_arch = "x86"))]
pub const D3DTS_PROJECTION: u32 = 3;
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const D3DTSS_MINFILTER: u32 = 17;
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const D3DTSS_MAXANISOTROPY: u32 = 21;
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const D3DTEXF_LINEAR: u32 = 2;
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub const D3DTEXF_ANISOTROPIC: u32 = 3;

pub(crate) fn encode_aniso_mode(mode: AnisoMode) -> u8 {
    match mode {
        AnisoMode::Off => 0,
        AnisoMode::X8 => 1,
        AnisoMode::X16 => 2,
    }
}

#[cfg(any(test, all(windows, target_arch = "x86")))]
pub(crate) fn decode_aniso_mode(raw: u8) -> AnisoMode {
    match raw {
        1 => AnisoMode::X8,
        2 => AnisoMode::X16,
        _ => AnisoMode::Off,
    }
}

/// Return `true` when a D3D8 `SetVertexShader` handle is a fixed-function pre-transformed 2D UI
/// FVF (`(handle & 1) == 0 && (handle & 0x04) != 0`, i.e. `D3DFVF_XYZRHW`).
#[cfg(any(test, all(windows, target_arch = "x86")))]
#[inline]
pub const fn is_2d_ui_vertex_shader(handle: u32) -> bool {
    (handle & 1) == 0 && (handle & 0x04) != 0
}

/// Classify a `SetTextureStageState` update for 3D-only anisotropic filtering (2D fonts clamped to 1x).
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub fn classify_texture_stage_aniso(
    stage: u32,
    state_type: u32,
    value: u32,
    aniso_level: u32,
    in_2d_ui: bool,
    stage_linear_mask: &mut u8,
) -> (Option<u32>, u32) {
    if aniso_level == 0 || stage >= 8 {
        return (None, value);
    }
    let bit = 1u8 << stage;
    match state_type {
        D3DTSS_MINFILTER => {
            if value == D3DTEXF_LINEAR || value == D3DTEXF_ANISOTROPIC {
                *stage_linear_mask |= bit;
                if in_2d_ui {
                    (Some(1), D3DTEXF_LINEAR)
                } else {
                    (Some(aniso_level), D3DTEXF_ANISOTROPIC)
                }
            } else {
                *stage_linear_mask &= !bit;
                (None, value)
            }
        }
        D3DTSS_MAXANISOTROPY => (None, if in_2d_ui { 1 } else { aniso_level }),
        _ => (None, value),
    }
}

/// Adjust `m[0]` (`_11`) of a D3D8 perspective `D3DTS_PROJECTION` matrix for 16:10 / 21:9 / 32:9.
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub fn scale_ultrawide_projection(
    matrix: &[f32; 16],
    backbuffer_w: u32,
    backbuffer_h: u32,
) -> Option<[f32; 16]> {
    if backbuffer_w < 320 || backbuffer_h < 240 {
        return None;
    }
    let target_aspect = backbuffer_w as f32 / backbuffer_h as f32;
    if !target_aspect.is_finite() || !(0.5..=6.0).contains(&target_aspect) {
        return None;
    }
    if (target_aspect - 4.0 / 3.0).abs() <= 0.03 || (target_aspect - 16.0 / 9.0).abs() <= 0.03 {
        return None;
    }

    let (m0, m5, m11, m15) = (matrix[0], matrix[5], matrix[11], matrix[15]);
    if !m0.is_finite() || !m5.is_finite() || !m11.is_finite() || !m15.is_finite() {
        return None;
    }
    if m11.abs() < 0.5 || m15.abs() > 1e-4 || m0.abs() < 1e-4 || m5.abs() < 1e-4 {
        return None;
    }
    if !matrix[1].is_finite()
        || !matrix[4].is_finite()
        || matrix[1].abs() > 1e-3
        || matrix[4].abs() > 1e-3
    {
        return None;
    }

    let proj_aspect = (m5 / m0).abs();
    if !proj_aspect.is_finite()
        || !(1.15..=2.20).contains(&proj_aspect)
        || (proj_aspect - target_aspect).abs() <= 0.02
    {
        return None;
    }

    let scaled_m0 = m0 * (proj_aspect / target_aspect);
    if !scaled_m0.is_finite() || scaled_m0.abs() < 1e-5 {
        return None;
    }
    let mut out = *matrix;
    out[0] = scaled_m0;
    Some(out)
}

/// Outcome of polling real `IDirect3DDevice8::TestCooperativeLevel`.
///
/// `FFXiMain` triggers fatal shutdown on ANY non-zero return from `TestCooperativeLevel`, and
/// holds unreleased `D3DPOOL_DEFAULT` render targets/depth buffers plus raw un-AddRef'd swapchain
/// surface pointers, so Crystal must NEVER invoke `IDirect3DDevice8::Reset` directly or leak
/// non-zero `HRESULT`s back to `FFXiMain`.
#[cfg(any(test, all(windows, target_arch = "x86")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoopLevelAction {
    pub return_hr: i32,
    pub virtualized: bool,
}

/// Return `true` when a `TestCooperativeLevel` or `Present` `HRESULT` indicates an occluded or
/// lost/faulted D3D8 device (`S_PRESENT_OCCLUDED` or any negative `HRESULT`) that must enter
/// headless 20 FPS frame-skip virtualization until `orig_test_coop` returns `D3D_OK`.
#[cfg(any(test, all(windows, target_arch = "x86")))]
#[inline]
pub const fn should_virtualize_hr(real_hr: i32) -> bool {
    real_hr < 0 || real_hr == S_PRESENT_OCCLUDED
}

/// Pure `TestCooperativeLevel` classifier shared by [`DeviceLostGuard`] and mutex-poison fallback.
/// Always sets `return_hr = D3D_OK`.
#[cfg(any(test, all(windows, target_arch = "x86")))]
#[inline]
pub const fn classify_coop_level_hr(real_hr: i32, currently_virtualized: bool) -> CoopLevelAction {
    let virtualized = if real_hr == D3D_OK {
        false
    } else if should_virtualize_hr(real_hr) {
        true
    } else {
        currently_virtualized
    };
    CoopLevelAction {
        return_hr: D3D_OK,
        virtualized,
    }
}

/// Determine whether D3D8 draw calls / `Present` should be skipped for the current frame.
/// Under XIris (`xiris_renderer == true`), D3D8 device-lost virtualization is never used
/// (D3D12 handles occlusion natively), while Eco/0-GPU/Ghost draw skipping (`eco_skip`)
/// stays active on both outer and inner devices.
#[inline]
pub const fn effective_skip_gpu_draw(xiris_renderer: bool, dev_lost: bool, eco_skip: bool) -> bool {
    eco_skip || (!xiris_renderer && dev_lost)
}

/// Pure state machine governing D3D8 transient device-lost & occlusion survival
/// (`TestCooperativeLevel` + `Present`, zero direct `IDirect3DDevice8::Reset` calls).
#[cfg(any(test, all(windows, target_arch = "x86")))]
#[derive(Debug, Default)]
pub struct DeviceLostGuard {
    virtualized: bool,
    last_poll_ms: Option<u64>,
}

#[cfg(any(test, all(windows, target_arch = "x86")))]
impl DeviceLostGuard {
    pub const fn new() -> Self {
        Self {
            virtualized: false,
            last_poll_ms: None,
        }
    }

    #[cfg(test)]
    pub const fn is_virtualized(&self) -> bool {
        self.virtualized
    }

    pub fn reset(&mut self) {
        self.virtualized = false;
        self.last_poll_ms = None;
    }

    pub fn should_poll_real_coop(&self, now_ms: u64) -> bool {
        !self.virtualized
            || self
                .last_poll_ms
                .is_none_or(|last| now_ms.saturating_sub(last) >= DEVICE_LOST_POLL_INTERVAL_MS)
    }

    fn enter_virtualized(&mut self, now_ms: u64) {
        self.virtualized = true;
        self.last_poll_ms = Some(now_ms);
    }

    pub fn on_test_cooperative_level(&mut self, real_hr: i32, now_ms: u64) -> CoopLevelAction {
        let action = classify_coop_level_hr(real_hr, self.virtualized);
        if action.virtualized {
            self.enter_virtualized(now_ms);
        } else {
            self.reset();
        }
        action
    }

    pub fn on_present(&mut self, real_hr: i32, now_ms: u64) -> i32 {
        if should_virtualize_hr(real_hr) {
            self.enter_virtualized(now_ms);
            return D3D_OK;
        }
        if real_hr == S_PRESENT_MODE_CHANGED {
            return D3D_OK;
        }
        real_hr
    }
}

/// Modules whose own `d3d8.dll!Direct3DCreate8` IAT slot must NEVER be patched by Crystal:
/// OS kernel DLLs plus hook layers (`Ashita.dll`, `Hook.dll`) whose `DetourAttach` / proxy
/// setup must target `d3d8.dll!Direct3DCreate8` cleanly in order.
#[cfg(any(test, all(windows, target_arch = "x86")))]
pub fn should_skip_d3d8_iat_module(basename: &str) -> bool {
    basename.eq_ignore_ascii_case("kernel32.dll")
        || basename.eq_ignore_ascii_case("kernelbase.dll")
        || basename.eq_ignore_ascii_case("ntdll.dll")
        || basename.eq_ignore_ascii_case("ashita.dll")
        || basename.eq_ignore_ascii_case("hook.dll")
}

/// Tracks whether Crystal modified `FFXiMain`'s `FrameRateDivisor` so `NativeFpsMode::Off` leaves
/// addon settings alone. Restore stock `2` only while Crystal's live override is still in place.
#[cfg(any(test, all(windows, target_arch = "x86")))]
#[derive(Debug, Default)]
pub struct FrameRateDivisorTracker {
    restore_slot: Option<usize>,
    saw_target_divisor: bool,
    external_zero_warned: bool,
}

#[cfg(any(test, all(windows, target_arch = "x86")))]
impl FrameRateDivisorTracker {
    pub const fn new() -> Self {
        Self {
            restore_slot: None,
            saw_target_divisor: false,
            external_zero_warned: false,
        }
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    #[cfg(all(windows, target_arch = "x86"))]
    pub const fn has_pending_restore(&self) -> bool {
        self.restore_slot.is_some()
    }

    pub fn forget_target(&mut self) {
        self.restore_slot = None;
        self.saw_target_divisor = false;
    }

    /// Remember only a successful 60 FPS override on this exact game object.
    /// An addon can change the divisor between observation and the conditional write.
    /// Return true for the first observed switch to uncapped after reaching our target.
    pub fn sync_slot(
        &mut self,
        mode: NativeFpsMode,
        in_cutscene: bool,
        slot: usize,
        current: u32,
        try_write: impl FnOnce(u32) -> bool,
    ) -> bool {
        if current > 4 {
            self.forget_target();
            return false;
        }
        if self.restore_slot.is_some_and(|old| old != slot) {
            self.forget_target();
        }
        let target = match mode {
            NativeFpsMode::Off => {
                if current == 1 && self.restore_slot == Some(slot) {
                    try_write(2);
                }
                self.forget_target();
                return false;
            }
            NativeFpsMode::Fps30 => 2,
            NativeFpsMode::Fps60SafeCutscenes if in_cutscene => 2,
            NativeFpsMode::Fps60SafeCutscenes | NativeFpsMode::Fps60All => 1,
        };
        let warn = current == 0 && self.saw_target_divisor && !self.external_zero_warned;
        self.external_zero_warned |= warn;
        if current != 1 {
            self.restore_slot = None;
        }
        if current == target {
            self.saw_target_divisor = true;
        } else if try_write(target) {
            self.restore_slot = (target == 1).then_some(slot);
            self.saw_target_divisor = true;
        } else {
            self.forget_target();
        }
        warn
    }

    #[cfg(test)]
    fn sync_divisor(
        &mut self,
        mode: NativeFpsMode,
        in_cutscene: bool,
        current: Option<u32>,
    ) -> (Option<u32>, bool) {
        let Some(current) = current else {
            self.forget_target();
            return (None, false);
        };
        let mut written = None;
        let warn = self.sync_slot(mode, in_cutscene, 1, current, |new| {
            written = Some(new);
            true
        });
        (written, warn)
    }

    #[cfg(test)]
    pub fn desired_write(
        &mut self,
        mode: NativeFpsMode,
        in_cutscene: bool,
        current_divisor: Option<u32>,
    ) -> Option<u32> {
        self.sync_divisor(mode, in_cutscene, current_divisor).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_shader_fvf_2d_detection_distinguishes_xyzrhw_3d_and_programmable_shaders() {
        assert!(is_2d_ui_vertex_shader(0x0004));
        assert!(is_2d_ui_vertex_shader(0x0044));
        assert!(is_2d_ui_vertex_shader(0x0144));
        assert!(is_2d_ui_vertex_shader(0x0244));

        assert!(!is_2d_ui_vertex_shader(0x0000));
        assert!(!is_2d_ui_vertex_shader(0x0002));
        assert!(!is_2d_ui_vertex_shader(0x0112));
        assert!(!is_2d_ui_vertex_shader(0x0142));

        assert!(!is_2d_ui_vertex_shader(0x0001));
        assert!(!is_2d_ui_vertex_shader(0x0005));
        assert!(!is_2d_ui_vertex_shader(0x0145));
    }

    #[test]
    fn aniso_classifier_upgrades_3d_linear_and_clamps_2d_fonts_to_1x() {
        let mut mask = 0u8;

        assert_eq!(
            classify_texture_stage_aniso(0, D3DTSS_MINFILTER, D3DTEXF_LINEAR, 16, false, &mut mask),
            (Some(16), D3DTEXF_ANISOTROPIC)
        );
        assert_eq!(mask, 0b0000_0001);

        assert_eq!(
            classify_texture_stage_aniso(0, D3DTSS_MINFILTER, D3DTEXF_LINEAR, 16, true, &mut mask),
            (Some(1), D3DTEXF_LINEAR)
        );
        assert_eq!(
            classify_texture_stage_aniso(0, D3DTSS_MAXANISOTROPY, 16, 16, true, &mut mask),
            (None, 1)
        );

        assert_eq!(
            classify_texture_stage_aniso(0, D3DTSS_MINFILTER, 1, 16, false, &mut mask),
            (None, 1)
        );
        assert_eq!(mask, 0);

        assert_eq!(
            classify_texture_stage_aniso(0, D3DTSS_MINFILTER, D3DTEXF_LINEAR, 0, false, &mut mask),
            (None, D3DTEXF_LINEAR)
        );
    }

    fn perspective_proj(fov_y_scale: f32, aspect: f32) -> [f32; 16] {
        [
            fov_y_scale / aspect, 0.0, 0.0, 0.0,
            0.0, fov_y_scale, 0.0, 0.0,
            0.0, 0.0, -1.001, -1.0,
            0.0, 0.0, -0.2, 0.0,
        ]
    }

    #[test]
    fn ultrawide_projection_scales_16_10_21_9_and_32_9_while_guarding_edge_cases() {
        let p_16_9 = perspective_proj(2.0, 16.0 / 9.0);
        let p_4_3 = perspective_proj(2.0, 4.0 / 3.0);
        assert!(scale_ultrawide_projection(&p_16_9, 1920, 1080).is_none());
        assert!(scale_ultrawide_projection(&p_4_3, 1280, 960).is_none());

        let out_16_10 = scale_ultrawide_projection(&p_16_9, 1280, 800).unwrap();
        assert!(((out_16_10[5] / out_16_10[0]) - 1.6).abs() < 1e-4);

        let out_21_9_a = scale_ultrawide_projection(&p_4_3, 3440, 1440).unwrap();
        let out_21_9_b = scale_ultrawide_projection(&p_16_9, 3440, 1440).unwrap();
        let target_21_9 = 3440.0f32 / 1440.0;
        assert!(((out_21_9_a[5] / out_21_9_a[0]) - target_21_9).abs() < 1e-4);
        assert!((out_21_9_a[0] - out_21_9_b[0]).abs() < 1e-4);

        let out_32_9 = scale_ultrawide_projection(&p_16_9, 5120, 1440).unwrap();
        assert!(((out_32_9[5] / out_32_9[0]) - (5120.0 / 1440.0)).abs() < 1e-4);

        assert!(scale_ultrawide_projection(&out_21_9_a, 3440, 1440).is_none());

        let mut neg = p_16_9;
        neg[0] = -neg[0];
        let out_neg = scale_ultrawide_projection(&neg, 3440, 1440).unwrap();
        assert!(out_neg[0] < 0.0);
        assert!(((out_neg[5] / out_neg[0]).abs() - target_21_9).abs() < 1e-4);

        let shadow_1_1 = perspective_proj(2.0, 1.0);
        assert!(scale_ultrawide_projection(&shadow_1_1, 3440, 1440).is_none());
        let ortho = [
            0.002, 0.0, 0.0, 0.0,
            0.0, 0.002, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        assert!(scale_ultrawide_projection(&ortho, 3440, 1440).is_none());
        assert!(scale_ultrawide_projection(&p_16_9, 0, 1440).is_none());
        assert!(scale_ultrawide_projection(&p_16_9, 3440, 0).is_none());
        let mut bad = p_16_9;
        bad[0] = f32::NAN;
        assert!(scale_ultrawide_projection(&bad, 3440, 1440).is_none());
    }

    #[test]
    fn device_lost_guard_recovers_across_lost_and_not_reset_with_500ms_poll_cadence() {
        assert_eq!(DEVICE_LOST_POLL_INTERVAL_MS, 500);
        let mut guard = DeviceLostGuard::new();
        assert!(!guard.is_virtualized());
        assert!(guard.should_poll_real_coop(1_000));

        assert_eq!(
            guard.on_test_cooperative_level(D3D_OK, 1_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: false,
            }
        );
        assert!(!guard.is_virtualized());

        // `D3DERR_DEVICELOST` enters virtualization and masks return to `D3D_OK`.
        assert_eq!(
            guard.on_test_cooperative_level(D3DERR_DEVICELOST, 2_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: true,
            }
        );
        assert!(guard.is_virtualized());
        assert!(!guard.should_poll_real_coop(2_000));
        assert!(!guard.should_poll_real_coop(2_499));
        assert!(guard.should_poll_real_coop(2_000 + DEVICE_LOST_POLL_INTERVAL_MS));

        assert_eq!(guard.on_present(D3DERR_DEVICELOST, 2_150), D3D_OK);
        assert!(guard.is_virtualized());

        // `D3DERR_DEVICENOTRESET` stays virtualized and returns `D3D_OK` without calling `Reset`.
        assert_eq!(
            guard.on_test_cooperative_level(D3DERR_DEVICENOTRESET, 2_650),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: true,
            }
        );
        assert!(guard.is_virtualized());
        assert!(!guard.should_poll_real_coop(3_149));
        assert!(guard.should_poll_real_coop(2_650 + DEVICE_LOST_POLL_INTERVAL_MS));

        // Automatic recovery once `orig_test_coop` returns `D3D_OK`.
        assert_eq!(
            guard.on_test_cooperative_level(D3D_OK, 3_150),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: false,
            }
        );
        assert!(!guard.is_virtualized());
        assert!(guard.should_poll_real_coop(3_151));
    }

    #[test]
    fn device_lost_guard_handles_mode_changed_occluded_and_driver_internal_error() {
        let mut guard = DeviceLostGuard::new();

        // `S_PRESENT_MODE_CHANGED` returns `D3D_OK` WITHOUT virtualizing.
        assert_eq!(
            guard.on_test_cooperative_level(S_PRESENT_MODE_CHANGED, 1_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: false,
            }
        );
        assert!(!guard.is_virtualized());
        assert_eq!(guard.on_present(S_PRESENT_MODE_CHANGED, 1_016), D3D_OK);
        assert!(!guard.is_virtualized());

        // `S_PRESENT_OCCLUDED` enters virtualization (both TestCooperativeLevel and Present)
        // and stays virtualized across intermediate `S_PRESENT_MODE_CHANGED` until `D3D_OK`.
        assert_eq!(
            guard.on_test_cooperative_level(S_PRESENT_OCCLUDED, 2_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: true,
            }
        );
        assert!(guard.is_virtualized());
        assert_eq!(
            guard.on_test_cooperative_level(S_PRESENT_MODE_CHANGED, 2_500),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: true,
            }
        );
        assert!(guard.is_virtualized());
        assert_eq!(
            guard.on_test_cooperative_level(D3D_OK, 3_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: false,
            }
        );
        assert!(!guard.is_virtualized());

        // `on_present(S_PRESENT_OCCLUDED)` also enters virtualization until `D3D_OK`.
        assert_eq!(guard.on_present(S_PRESENT_OCCLUDED, 3_500), D3D_OK);
        assert!(guard.is_virtualized());
        assert_eq!(
            guard.on_test_cooperative_level(D3D_OK, 4_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: false,
            }
        );

        // `D3DERR_DRIVERINTERNALERROR` (and any negative HRESULT) virtualizes and masks to `D3D_OK`.
        assert_eq!(
            guard.on_test_cooperative_level(D3DERR_DRIVERINTERNALERROR, 5_000),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: true,
            }
        );
        assert!(guard.is_virtualized());
        assert_eq!(
            guard.on_test_cooperative_level(D3D_OK, 5_500),
            CoopLevelAction {
                return_hr: D3D_OK,
                virtualized: false,
            }
        );
        assert_eq!(guard.on_present(D3DERR_DRIVERINTERNALERROR, 6_000), D3D_OK);
        assert!(guard.is_virtualized());
    }

    #[test]
    fn on_test_cooperative_level_and_fallback_classifier_never_return_nonzero_hresult() {
        let sample_hrs = [
            D3D_OK,
            1, // S_FALSE
            S_PRESENT_MODE_CHANGED,
            S_PRESENT_OCCLUDED,
            0x0876_0999,
            i32::MAX,
            -1,
            D3DERR_DEVICELOST,
            D3DERR_DEVICENOTRESET,
            D3DERR_DRIVERINTERNALERROR,
            0x8000_4005u32 as i32, // E_FAIL
            0x8876_086Cu32 as i32, // D3DERR_INVALIDCALL
            i32::MIN,
        ];

        for &hr in &sample_hrs {
            for initial_virt in [false, true] {
                let fallback = classify_coop_level_hr(hr, initial_virt);
                assert_eq!(
                    fallback.return_hr, D3D_OK,
                    "fallback leaked non-zero HRESULT {hr:#x} (initial_virt={initial_virt})"
                );

                let mut guard = DeviceLostGuard::new();
                if initial_virt {
                    let _ = guard.on_test_cooperative_level(D3DERR_DEVICELOST, 100);
                    assert!(guard.is_virtualized());
                }
                let action = guard.on_test_cooperative_level(hr, 600);
                assert_eq!(
                    action.return_hr, D3D_OK,
                    "guard leaked non-zero HRESULT {hr:#x} (initial_virt={initial_virt})"
                );
                assert_eq!(action, fallback);
            }
        }
    }

    #[test]
    fn switching_off_preserves_a_newer_addon_divisor() {
        use NativeFpsMode::{Fps30, Fps60SafeCutscenes, Off};
        for recent in [0, 1, 3, 4] {
            let mut tracker = FrameRateDivisorTracker::new();
            assert_eq!(tracker.desired_write(Fps30, false, Some(1)), Some(2));
            assert_eq!(tracker.desired_write(Off, false, Some(recent)), None);
            assert_eq!(tracker.desired_write(Off, false, Some(2)), None);
        }
        let mut tracker = FrameRateDivisorTracker::new();
        assert_eq!(tracker.desired_write(Fps60SafeCutscenes, false, Some(2)), Some(1));
        assert_eq!(tracker.desired_write(Off, true, Some(0)), None);
        assert_eq!(tracker.desired_write(Off, false, Some(1)), None);
    }

    #[test]
    fn divisor_off_preserves_a_replacement_object_and_a_competing_update() {
        use NativeFpsMode::{Fps60All, Off};
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        let mut tracker = FrameRateDivisorTracker::new();
        let cell = AtomicU32::new(2);
        let update = |old, new| cell.compare_exchange(old, new, Relaxed, Relaxed).is_ok();
        tracker.sync_slot(Fps60All, false, 1, 2, |new| update(2, new));
        assert_eq!(cell.load(Relaxed), 1);
        tracker.sync_slot(Off, false, 2, 1, |_| panic!("new game object"));
        // Config uncaps after Crystal took its sample. Off must never restore a lost write.
        cell.store(0, Relaxed);
        tracker.sync_slot(Fps60All, false, 2, 2, |new| update(2, new));
        assert_eq!(cell.load(Relaxed), 0);
        tracker.sync_slot(Off, false, 2, 1, |_| panic!("lost write"));
        tracker.sync_slot(Fps60All, false, 2, 0, |new| update(0, new));
        assert_eq!(cell.load(Relaxed), 1);
        assert!(tracker.sync_slot(Fps60All, false, 2, 0, |_| false));
        assert!(!tracker.sync_slot(Fps60All, false, 2, 0, |_| false));
    }

    #[test]
    fn divisor_restore_requires_a_continuous_valid_target() {
        use NativeFpsMode::{Fps60All, Off};
        for lost in [None, Some(99)] {
            let mut tracker = FrameRateDivisorTracker::new();
            assert_eq!(tracker.desired_write(Fps60All, false, Some(2)), Some(1));
            assert_eq!(tracker.desired_write(Fps60All, false, lost), None);
            assert_eq!(tracker.desired_write(Off, false, Some(1)), None);
        }
    }

    #[test]
    fn frame_rate_divisor_tracker_leaves_off_untouched_and_restores_stock_on_toggle_back() {
        let mut tracker = FrameRateDivisorTracker::new();

        assert_eq!(tracker.desired_write(NativeFpsMode::Off, false, Some(2)), None);
        assert_eq!(tracker.desired_write(NativeFpsMode::Off, false, Some(1)), None);
        assert_eq!(tracker.desired_write(NativeFpsMode::Off, false, Some(0)), None);

        assert_eq!(
            tracker.desired_write(NativeFpsMode::Fps60SafeCutscenes, false, Some(99)),
            None
        );
        assert_eq!(
            tracker.desired_write(NativeFpsMode::Fps60SafeCutscenes, false, Some(2)),
            Some(1)
        );
        assert_eq!(
            tracker.desired_write(NativeFpsMode::Fps60SafeCutscenes, false, Some(1)),
            None
        );
        assert_eq!(
            tracker.desired_write(NativeFpsMode::Fps60SafeCutscenes, true, Some(1)),
            Some(2)
        );
        assert_eq!(
            tracker.desired_write(NativeFpsMode::Fps60SafeCutscenes, false, Some(2)),
            Some(1)
        );

        assert_eq!(tracker.desired_write(NativeFpsMode::Off, false, Some(1)), Some(2));
        assert_eq!(tracker.desired_write(NativeFpsMode::Off, false, Some(1)), None);

        assert_eq!(tracker.desired_write(NativeFpsMode::Fps60All, true, Some(2)), Some(1));
        assert_eq!(tracker.desired_write(NativeFpsMode::Off, true, Some(1)), Some(2));
    }

    #[test]
    fn frame_rate_divisor_tracker_supports_fps30_and_flags_external_zero_overwrite_once() {
        let mut tracker = FrameRateDivisorTracker::new();

        // Fps30 enforces divisor = 2 (no write when already 2, writes 2 when 0 or 1).
        assert_eq!(tracker.sync_divisor(NativeFpsMode::Fps30, false, Some(2)), (None, false));
        // External addon slams divisor to 0 -> re-writes 2 and fires one-time warning!
        assert_eq!(tracker.sync_divisor(NativeFpsMode::Fps30, false, Some(0)), (Some(2), true));
        // Repeated overwrite still re-writes 2 without spamming duplicate warnings.
        assert_eq!(tracker.sync_divisor(NativeFpsMode::Fps30, false, Some(0)), (Some(2), false));
        assert_eq!(tracker.sync_divisor(NativeFpsMode::Fps30, true, Some(1)), (Some(2), false));
    }

    #[test]
    fn d3d8_iat_skip_list_protects_ashita_and_windower_hook_dlls() {
        assert!(should_skip_d3d8_iat_module("Ashita.dll"));
        assert!(should_skip_d3d8_iat_module("ashita.dll"));
        assert!(should_skip_d3d8_iat_module("Hook.dll"));
        assert!(should_skip_d3d8_iat_module("kernel32.dll"));
        assert!(!should_skip_d3d8_iat_module("FFXiMain.dll"));
        assert!(!should_skip_d3d8_iat_module("FFXi.dll"));
    }
}
