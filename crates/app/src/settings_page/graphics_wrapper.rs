use super::{dropdown_list_box, dropdown_setting_row, toggle_dd, SettingsDropdown};
use crate::sanitize::display_reshade_preset;
use crate::theme::SkylineTheme;
use crate::widgets::{
    action_btn, bold_txt, card, hbetween, hstack, inline_confirm_bar, job_progress_box,
    menu_check_item, pill_badge, redact_user_path, spawn_path_picker,
    toggle_switch, txt, vstack,
};
use crate::{feedback::FeedbackTone, open_url_in_browser, CrystalApp};
use crystal_core::locale::fmt;
use crystal_core::{
    t, AppSnapshot, EngineAction, Installation, ReShadeFiles, ReShadeState, XIrisUpdateState,
    RESHADE_OFFICIAL_URL, XIRIS_OFFICIAL_URL,
};
use crystal_ipc::GraphicsWrapper;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

/// Renders the Graphics Wrapper & Shaders card (DXVK / dgVoodoo2 / ReShade / XIris),
/// explicitly badged with installation scope and account count.
pub(super) fn render_wrapper_card(
    snap: &AppSnapshot,
    inst: &Installation,
    open_dd: Option<SettingsDropdown>,
    confirm_remove_wrapper: Option<GraphicsWrapper>,
    theme: SkylineTheme,
    cx: &mut Context<CrystalApp>,
) -> Div {
    let inst_id = inst.id.clone();
    let shared_count = snap
        .accounts
        .iter()
        .filter(|a| a.install_id == inst.id)
        .count();
    let shared_badge = fmt::shared_installation(&inst.name, shared_count);

    #[cfg(target_os = "windows")]
    let (wrappers, wrapper_desc, default_wrapper_label) = (
        [
            (
                GraphicsWrapper::DgVoodoo2,
                t("dgVoodoo2 (DirectX 8 → D3D11 · Recommended)"),
            ),
            (
                GraphicsWrapper::XIris,
                t("XIris (DirectX 8 → D3D12 · Experimental)"),
            ),
            (GraphicsWrapper::Native, t("Native DirectX 8")),
        ],
        t("Translates DirectX 8 via dgVoodoo2 (D3D11), XIris (experimental D3D12 engine), or Native DirectX 8."),
        t("Native DirectX 8"),
    );
    #[cfg(not(target_os = "windows"))]
    let (wrappers, wrapper_desc, default_wrapper_label) = (
        [
            (GraphicsWrapper::DxvkD3d8, t("DXVK (DirectX 8 → Vulkan)")),
            (
                GraphicsWrapper::DgVoodoo2,
                t("dgVoodoo2 (DirectX 8 → D3D11)"),
            ),
            (
                GraphicsWrapper::XIris,
                t("XIris (DirectX 8 → D3D12 · Experimental)"),
            ),
            (GraphicsWrapper::Native, t("Native DirectX 8")),
        ],
        t("DXVK is the Linux default. Crystal installs dgVoodoo2 2.63 for Wine. XIris is experimental."),
        t("DXVK"),
    );

    let cur_label = wrappers
        .iter()
        .find(|(w, _)| *w == inst.wrapper)
        .map(|(_, l)| *l)
        .unwrap_or(default_wrapper_label);
    let open = open_dd == Some(SettingsDropdown::Wrapper);

    card(16.0, 12.0, theme)
        .child(
            hbetween(10.0)
                .flex_wrap()
                .child(bold_txt(14.5, theme.ink, t("Graphics wrapper & shaders")))
                .child(
                    pill_badge(shared_badge, theme.ice_hi, false)
                        .bg(theme.badge)
                        .border_1()
                        .border_color(theme.ice.opacity(0.4)),
                ),
        )
        .child(dropdown_setting_row(
            "set-wrap-dd",
            &fmt::graphics_wrapper_for(&inst.name),
            wrapper_desc,
            cur_label,
            open,
            theme,
            cx.listener(|this, _, _, cx| toggle_dd(this, SettingsDropdown::Wrapper, cx)),
        ))
        .when(open, |c| {
            c.child(dropdown_list_box(
                wrappers.into_iter().enumerate().map(|(i, (w, label))| {
                    let iid = inst_id.clone();
                    menu_check_item(
                        SharedString::from(format!("set-wrap-{i}")),
                        label,
                        inst.wrapper == w,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.settings_dropdown = None;
                            this.dispatch(
                                EngineAction::SetInstallWrapper {
                                    install_id: iid.clone(),
                                    wrapper: w,
                                },
                                cx,
                            );
                        }),
                    )
                }),
                theme,
            ))
        })
        .when(inst.wrapper == GraphicsWrapper::DgVoodoo2, |el| {
            el.child(render_dgvoodoo_controls(
                snap,
                confirm_remove_wrapper,
                theme,
                cx,
            ))
        })
        .when(inst.wrapper == GraphicsWrapper::XIris, |el| {
            el.child(render_xiris_controls(
                snap,
                confirm_remove_wrapper,
                theme,
                cx,
            ))
        })
}

fn render_dgvoodoo_controls(
    snap: &AppSnapshot,
    confirm_remove_wrapper: Option<GraphicsWrapper>,
    theme: SkylineTheme,
    cx: &mut Context<CrystalApp>,
) -> Div {
    let dg_job = snap.dg_job.as_ref();
    let dg_busy = dg_job.is_some_and(|j| j.active);
    vstack(10.0)
        .pt(px(10.0))
        .border_t_1()
        .border_color(theme.hairline)
        .child(
            hstack(8.0)
                .flex_wrap()
                .child(action_btn(
                    "set-dgvoodoo-install",
                    t(if dg_busy {
                        "Installing dgVoodoo2…"
                    } else if snap.dgvoodoo_installed {
                        "Re-sync dgVoodoo2"
                    } else {
                        "Install dgVoodoo2"
                    }),
                    !snap.dgvoodoo_installed && !dg_busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        if !dg_busy {
                            this.confirm_remove_wrapper = None;
                            this.dispatch(EngineAction::InstallDgVoodoo, cx);
                        }
                    }),
                ))
                .when(snap.dgvoodoo_installed && !dg_busy, |r| {
                    r.child(action_btn(
                        "set-dgvoodoo-cpl",
                        t("Open dgVoodooCpl.exe"),
                        false,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(EngineAction::OpenDgVoodooCpl, cx);
                        }),
                    ))
                })
                .when(!dg_busy, |r| {
                    r.child(action_btn(
                        "set-dgvoodoo-conf",
                        t("Import dgVoodoo.conf…"),
                        false,
                        theme,
                        cx.listener(|_, _, _, cx| {
                            spawn_path_picker(true, false, t("Select dgVoodoo.conf"), cx, |app, p, cx| {
                                app.dispatch(EngineAction::SetDgVoodooConfig(Some(p)), cx);
                            });
                        }),
                    ))
                })
                .when(snap.dgvoodoo_installed && !dg_busy, |r| {
                    let r = r.child(action_btn(
                        "set-dgvoodoo-reset",
                        t("Reset config"),
                        false,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(EngineAction::SetDgVoodooConfig(None), cx);
                        }),
                    ));
                    if confirm_remove_wrapper == Some(GraphicsWrapper::DgVoodoo2) {
                        r.child(inline_confirm_bar(
                            "set-dgvoodoo-remove",
                            "",
                            t("Confirm remove"),
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_remove_wrapper = None;
                                this.dispatch(EngineAction::RemoveDgVoodoo, cx);
                            }),
                            cx.listener(|this, _, _, cx| {
                                this.confirm_remove_wrapper = None;
                                cx.notify();
                            }),
                        ))
                    } else {
                        r.child(action_btn(
                            "set-dgvoodoo-remove",
                            t("Remove"),
                            false,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_remove_wrapper = Some(GraphicsWrapper::DgVoodoo2);
                                cx.notify();
                            }),
                        ))
                    }
                }),
        )
        .when_some(dg_job, |col, job| {
            let accent = if job.error.is_some() { theme.warn } else { theme.ice };
            col.child(job_progress_box(
                job.error.clone().unwrap_or_else(|| job.step.clone()),
                accent,
                job.active.then_some(job.percent),
                None,
                None,
                theme,
            ))
        })
        .when(snap.dgvoodoo_newer_config && !dg_busy, |col| {
            col.child(txt(11.5, theme.warn, t("dgVoodoo2 2.63 may ignore your newer config. Reset config saves a backup first.")))
        })
        .when(!dg_busy, |col| {
            col.child(render_reshade_controls(snap, GraphicsWrapper::DgVoodoo2, theme, cx))
        })
}

fn reshade_check_feedback(
    state: ReShadeState,
    files: ReShadeFiles,
) -> (FeedbackTone, &'static str) {
    match state {
        ReShadeState::Missing => return (FeedbackTone::Warn, t("ReShade DLL missing")),
        ReShadeState::External => {
            return (
                FeedbackTone::Warn,
                t("Check the ReShade DLL in the wrapper folder."),
            );
        }
        ReShadeState::Disabled => return (FeedbackTone::Info, t("ReShade is off")),
        ReShadeState::Enabled => {}
    }
    match files {
        ReShadeFiles::SourcesFound => (FeedbackTone::Info, t("ReShade shader files found")),
        ReShadeFiles::Unchecked => (FeedbackTone::Warn, t("Couldn’t verify ReShade files. Press Home in game to check.")),
        _ => (FeedbackTone::Warn, t("Check the ReShade preset and its shaders.")),
    }
}

fn render_reshade_controls(
    snap: &AppSnapshot,
    wrapper: GraphicsWrapper,
    theme: SkylineTheme,
    cx: &mut Context<CrystalApp>,
) -> Div {
    use ReShadeState::{Disabled, Enabled, External, Missing};

    let xiris = wrapper == GraphicsWrapper::XIris;
    let state = if xiris {
        snap.xiris_reshade
    } else {
        snap.dg_reshade
    };
    let managed = matches!(state, Enabled | Disabled);
    let enabled = state == Enabled;
    let preset = if xiris { &snap.xiris_preset } else { &snap.dg_preset };
    let hint = match preset.files {
        ReShadeFiles::NoPreset => t("Choose a preset and add its shaders. Crystal imports the ReShade runtime separately."),
        ReShadeFiles::MissingPreset => t("Preset file missing. Choose the preset again or restore its file."),
        ReShadeFiles::NoTechniques => t("No effects selected. Press Home in game and enable a technique."),
        ReShadeFiles::NoShaders => t("No shaders found. Put the preset’s .fx files in reshade-shaders/Shaders, then check files again."),
        ReShadeFiles::MissingShader => t("A shader used by this preset is missing. Add its .fx file to reshade-shaders/Shaders."),
        ReShadeFiles::SourcesFound => t("Shader files found. Press Home in game to confirm the effects are enabled."),
        ReShadeFiles::Unchecked => t("Press Home in game to check the active preset, shaders and effects."),
    };
    let warn = !matches!(preset.files, ReShadeFiles::SourcesFound | ReShadeFiles::Unchecked);
    let detail = match (xiris, state) {
        (false, Missing) => {
            t("Add 32-bit ReShade as dxgi.dll in the wrapper folder, then check files.").into()
        }
        (false, External) => t("Check the DXGI and D3D11 files in the dgVoodoo2 folder.").into(),
        (true, Missing) => t("Download the standard setup from ReShade.me, then import it here.").into(),
        (true, External) => t("Existing DXGI files kept. Import the matching ReShade DLL to manage it here.").into(),
        _ if preset.startup_override => format!(
            "{} · {}", t("Startup preset override"), display_reshade_preset(preset)
        ),
        _ if preset.name.is_some() => fmt::preset_label(&display_reshade_preset(preset)),
        _ => display_reshade_preset(preset),
    };
    vstack(8.0)
        .pt(px(10.0))
        .border_t_1()
        .border_color(theme.hairline)
        .child(
            hbetween(12.0)
                .child(
                    vstack(1.5)
                        .flex_1()
                        .min_w_0()
                        .child(bold_txt(13.0, theme.ink, t("ReShade")))
                        .child(txt(11.5, theme.sub, detail).when(managed, |text| {
                            text.overflow_hidden().whitespace_nowrap().text_ellipsis()
                        })),
                )
                .when(managed, |row| {
                    row.child(
                        div()
                            .id("set-reshade-toggle")
                            .p(px(3.0))
                            .rounded(px(14.0))
                            .hover(move |s| s.bg(theme.fill2))
                            .active(|s| s.opacity(0.82))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dispatch(if xiris {
                                    EngineAction::ToggleXIrisReShade
                                } else {
                                    EngineAction::ToggleReShade
                                }, cx);
                            }))
                            .child(toggle_switch(enabled, theme)),
                    )
                }),
        )
        .child(
            hstack(8.0)
                .flex_wrap()
                .when(xiris, |row| {
                    row.child(action_btn(
                        "set-xiris-reshade-import",
                        t(if managed { "Update ReShade…" } else { "Import ReShade…" }),
                        !managed,
                        theme,
                        cx.listener(|_, _, _, cx| {
                            spawn_path_picker(
                                true,
                                false,
                                t("Select ReShade setup or ReShade32.dll"),
                                cx,
                                |app, p, cx| app.dispatch(EngineAction::InstallXIrisReShade(p), cx),
                            );
                        }),
                    ))
                })
                .when(managed, |row| {
                    row.child(action_btn(
                        "set-reshade-preset",
                        t("Choose preset…"),
                        false,
                        theme,
                        cx.listener(move |_, _, _, cx| {
                            spawn_path_picker(
                                true,
                                false,
                                t("Select ReShade .ini preset"),
                                cx,
                                move |app, p, cx| {
                                    app.dispatch(if xiris {
                                        EngineAction::SetXIrisReShadePreset(p)
                                    } else {
                                        EngineAction::SetReShadePreset(p)
                                    }, cx);
                                },
                            );
                        }),
                    ))
                })
                .child(action_btn(
                    "set-reshade-check",
                    t("Check files"),
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.dispatch(EngineAction::CheckReShadeFiles, cx);
                        let fresh = this.engine.snapshot();
                        let (tone, message) = if xiris {
                            reshade_check_feedback(fresh.xiris_reshade, fresh.xiris_preset.files)
                        } else {
                            reshade_check_feedback(fresh.dg_reshade, fresh.dg_preset.files)
                        };
                        this.flash_feedback(tone, message, cx);
                    }),
                ))
                .when(!xiris, |row| {
                    row.child(action_btn(
                        "set-reshade-folder",
                        t("Open wrapper folder"),
                        false,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(EngineAction::OpenDgVoodooFolder, cx);
                        }),
                    ))
                })
                .child(action_btn(
                    "set-reshade-site",
                    t("ReShade.me ↗"),
                    false,
                    theme,
                    |_, _, cx| open_url_in_browser(RESHADE_OFFICIAL_URL, cx),
                )),
        )
        .when(managed && enabled, |col| {
            col.child(txt(11.5, if warn { theme.warn } else { theme.sub }, hint))
        })
}

fn render_xiris_controls(
    snap: &AppSnapshot,
    confirm_remove_wrapper: Option<GraphicsWrapper>,
    theme: SkylineTheme,
    cx: &mut Context<CrystalApp>,
) -> Div {
    let xi_job = snap.xiris_job.as_ref();
    let xi_busy = xi_job.is_some_and(|j| j.active);
    let xi_checking = snap.xiris_update == XIrisUpdateState::Checking;
    let installed_ver = snap
        .xiris_version
        .as_deref()
        .unwrap_or_else(|| t("(version unknown)"));
    let (available_tag, release_notes_url) = match &snap.xiris_update {
        XIrisUpdateState::Available(rel) => (Some(rel.tag.clone()), Some(rel.html_url.clone())),
        _ => (None, None),
    };
    let manual_xiris_dir = snap.manual_xiris_dir.clone();
    let (status_line, status_color) = if !snap.xiris_installed {
        if let Some(ref manual_dir) = manual_xiris_dir {
            let safe_dir = redact_user_path(manual_dir, snap.settings.privacy_mode);
            (fmt::xiris_status_manual_detected(&safe_dir), theme.ice)
        } else {
            (
                t("Not installed · downloads the latest official release from KraturLabs/XIris.")
                    .to_string(),
                theme.sub,
            )
        }
    } else {
        match &snap.xiris_update {
            XIrisUpdateState::Available(rel) => {
                (fmt::xiris_status_available(installed_ver, &rel.tag), theme.ice)
            }
            XIrisUpdateState::UpToDate { version } => {
                (fmt::xiris_status_up_to_date(version), theme.sub)
            }
            XIrisUpdateState::Checking => (fmt::xiris_status_checking(installed_ver), theme.sub),
            XIrisUpdateState::Failed(_) => (fmt::xiris_status_failed(installed_ver), theme.warn),
            XIrisUpdateState::Idle => (fmt::xiris_status_idle(installed_ver), theme.sub),
        }
    };
    let primary_label = if xi_busy {
        t("Preparing graphics…").to_string()
    } else if let Some(ref tag) = available_tag {
        if snap.xiris_installed {
            fmt::update_to_tag(tag)
        } else {
            fmt::install_xiris_tag(tag)
        }
    } else if snap.xiris_installed {
        t("Re-sync XIris").to_string()
    } else {
        t("Install XIris (latest)").to_string()
    };
    let primary_accent =
        !xi_busy && ((!snap.xiris_installed && manual_xiris_dir.is_none()) || available_tag.is_some());
    let addon_status_text = {
        let mut parts = Vec::new();
        if snap.windower_detected {
            parts.push(t(if snap.xiris_addons.windower_installed {
                "Windower 4: installed (//xiris)"
            } else {
                "Windower 4: not installed"
            }));
        }
        if snap.ashita_detected {
            parts.push(t(if snap.xiris_addons.ashita_installed {
                "Ashita v4: installed (/xiris)"
            } else {
                "Ashita v4: not installed"
            }));
        }
        if parts.is_empty() {
            t("Optional in-game settings panel — configure Windower 4 or Ashita v4 to install.")
                .to_string()
        } else {
            fmt::xiris_addons_joined(&parts.join(" · "))
        }
    };
    let any_addon_installed =
        snap.xiris_addons.windower_installed || snap.xiris_addons.ashita_installed;
    let can_install_addons =
        snap.xiris_installed && !xi_busy && (snap.windower_detected || snap.ashita_detected);
    #[cfg(target_os = "windows")]
    let platform_note = t("Experimental Direct3D 12 renderer by KraturLabs (GPL-3.0). Foreground FPS cap syncs to xiris.ini; Eco, 0-GPU, and Ghost run natively.");
    #[cfg(not(target_os = "windows"))]
    let platform_note = t("Experimental Direct3D 12 renderer by KraturLabs (GPL-3.0) via VKD3D-Proton. Foreground FPS cap syncs to xiris.ini; Eco, 0-GPU, and Ghost run natively.");

    vstack(10.0)
        .pt(px(10.0))
        .border_t_1()
        .border_color(theme.hairline)
        .child(
            hbetween(12.0)
                .child(
                    vstack(1.5)
                        .flex_1()
                        .min_w_0()
                        .child(bold_txt(13.0, theme.ink, t("XIris by KraturLabs")))
                        .child(txt(11.5, status_color, status_line)),
                )
                .when_some(release_notes_url, |row, url| {
                    row.child(action_btn(
                        "set-xiris-notes",
                        t("Release notes ↗"),
                        false,
                        theme,
                        move |_, _, cx| open_url_in_browser(&url, cx),
                    ))
                }),
        )
        .child(
            hstack(8.0)
                .flex_wrap()
                .when(!snap.xiris_installed && !xi_busy && manual_xiris_dir.is_some(), |r| {
                    r.child(action_btn(
                        "set-xiris-import-detected",
                        t("Import detected XIris"),
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(EngineAction::ImportManualXIris(None), cx);
                        }),
                    ))
                })
                .child(action_btn(
                    "set-xiris-install",
                    &primary_label,
                    primary_accent,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        if !xi_busy {
                            this.dispatch(EngineAction::InstallXIris, cx);
                        }
                    }),
                ))
                .when(!snap.xiris_installed && !xi_busy, |r| {
                    r.child(action_btn(
                        "set-xiris-import-folder",
                        t("Import folder…"),
                        false,
                        theme,
                        cx.listener(|_, _, _, cx| {
                            spawn_path_picker(
                                false,
                                true,
                                t("Select existing XIris folder"),
                                cx,
                                |app, p, cx| {
                                    app.dispatch(EngineAction::ImportManualXIris(Some(p)), cx);
                                },
                            );
                        }),
                    ))
                })
                .when(snap.xiris_installed && !xi_busy, |r| {
                    let r = r
                        .child(action_btn(
                            "set-xiris-check",
                            t(if xi_checking { "Checking…" } else { "Check updates" }),
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                if !xi_checking {
                                    this.dispatch(EngineAction::CheckXIrisUpdate, cx);
                                }
                            }),
                        ))
                        .child(action_btn(
                            "set-xiris-folder",
                            t("Open folder"),
                            false,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.dispatch(EngineAction::OpenXIrisFolder, cx);
                            }),
                        ));
                    if confirm_remove_wrapper == Some(GraphicsWrapper::XIris) {
                        r.child(inline_confirm_bar(
                            "set-xiris-remove",
                            "",
                            t("Confirm remove"),
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_remove_wrapper = None;
                                this.dispatch(EngineAction::RemoveXIris, cx);
                            }),
                            cx.listener(|this, _, _, cx| {
                                this.confirm_remove_wrapper = None;
                                cx.notify();
                            }),
                        ))
                    } else {
                        r.child(action_btn(
                            "set-xiris-remove",
                            t("Remove"),
                            false,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_remove_wrapper = Some(GraphicsWrapper::XIris);
                                cx.notify();
                            }),
                        ))
                    }
                })
                .child(action_btn(
                    "set-xiris-site",
                    t("KraturLabs/XIris ↗"),
                    false,
                    theme,
                    |_, _, cx| open_url_in_browser(XIRIS_OFFICIAL_URL, cx),
                )),
        )
        .when_some(xi_job, |col, job| {
            let accent = if job.error.is_some() { theme.warn } else { theme.ice };
            col.child(job_progress_box(
                job.error.clone().unwrap_or_else(|| job.step.clone()),
                accent,
                job.active.then_some(job.percent),
                None,
                None,
                theme,
            ))
        })
        .child(
            vstack(8.0)
                .pt(px(10.0))
                .border_t_1()
                .border_color(theme.hairline)
                .child(
                    hbetween(12.0)
                        .child(
                            vstack(1.5)
                                .flex_1()
                                .min_w_0()
                                .child(bold_txt(
                                    13.0,
                                    theme.ink,
                                    t("In-game settings addon (/xiris · //xiris)"),
                                ))
                                .child(txt(11.5, theme.sub, addon_status_text)),
                        )
                        .when(can_install_addons, |row| {
                            row.child(action_btn(
                                "set-xiris-addons",
                                t(if any_addon_installed {
                                    "Refresh addon"
                                } else {
                                    "Install addon"
                                }),
                                !any_addon_installed,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.dispatch(EngineAction::InstallXIrisAddons, cx);
                                }),
                            ))
                        }),
                )
                .child(txt(11.0, theme.sub, platform_note)),
        )
        .when(snap.xiris_installed && !xi_busy, |col| {
            col.child(render_reshade_controls(snap, GraphicsWrapper::XIris, theme, cx))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn reshade_check_only_confirms_sources_it_found() {
        use ReShadeState::{Disabled, Enabled, External, Missing};
        let check = |state| reshade_check_feedback(state, ReShadeFiles::SourcesFound);
        assert_eq!(check(Missing).0, FeedbackTone::Warn);
        assert_eq!(check(External).0, FeedbackTone::Warn);
        assert_ne!(check(Disabled).1, check(Enabled).1);
        let feedback = |files| reshade_check_feedback(Enabled, files);
        assert_eq!(feedback(ReShadeFiles::SourcesFound).0, FeedbackTone::Info);
        assert_eq!(feedback(ReShadeFiles::Unchecked).0, FeedbackTone::Warn);
        assert_eq!(feedback(ReShadeFiles::MissingShader).0, FeedbackTone::Warn);
        assert_ne!(feedback(ReShadeFiles::Unchecked).1, feedback(ReShadeFiles::MissingShader).1);
    }
}
