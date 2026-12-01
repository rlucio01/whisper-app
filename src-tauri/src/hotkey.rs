//! Registro e handler dos atalhos globais.
//!
//! Três modos, cada um com seu próprio atalho configurável:
//!   - **Push-to-talk** (`hotkey`) — segura pra gravar, solta pra parar.
//!     Sempre ativo; usa `DEFAULT_HOTKEY` se o campo estiver vazio.
//!   - **Hands-free** (`hands_free_hotkey`) — toque pra começar, toque de
//!     novo pra parar (não precisa segurar). Opcional — vazio = desativado.
//!   - **Recolar última transcrição** (`repaste_hotkey`) — toque pra colar
//!     de novo o último texto formatado, sem regravar. Opcional.
//!
//! Os dois modos compartilham um único flag (`SharedRecordingActive`): tanto
//! iniciar quanto parar, seja por qual atalho for, lê/escreve o mesmo estado.
//! Isso faz misturar os dois modos se comportar de forma previsível — por
//! exemplo, soltar o push-to-talk sempre encerra a gravação em curso, mesmo
//! que ela tenha começado via hands-free — em vez de cada modo ter seu
//! próprio estado interno que pode dessincronizar do outro.
//!
//! A string aceita o mesmo formato do accelerator do Tauri/Electron: `"F9"`,
//! `"CommandOrControl+Shift+K"`, `"Alt+Space"` etc. — parseado pelo próprio
//! plugin (`Shortcut::from_str`) e registrado via `RegisterHotKey` (Windows).
//! Combinações só de modificador (ex: `"Ctrl+Super"`, exibida como
//! "Ctrl+Windows" na UI) não passam por `RegisterHotKey` — essa API não
//! aceita combinações sem tecla final — e vão por um caminho separado, o
//! low-level keyboard hook em `modkey.rs`. `classify_hotkey()` decide qual
//! caminho cada atalho configurado usa.
//!
//! Fluxo:
//!   - `register()` roda uma vez no `setup()`, lendo o config atual.
//!   - `sync()` é chamado pelo comando `save_config` quando qualquer um dos
//!     dois atalhos muda — desregistra tudo e re-registra os dois a partir
//!     do config novo. Se algum dos dois for inválido, nada é alterado (os
//!     atalhos antigos continuam ativos e o config não é corrompido).

use std::str::FromStr;
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_global_shortcut::{
    GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState,
};

use crate::active_app::{self, SharedActiveApp};
use crate::audio::AudioService;
use crate::config::{AppConfig, SharedConfig};
use crate::diag_log;
use crate::insert;
use crate::llm::SharedLastTranscript;
use crate::modkey::{self, ModTarget};
use crate::platform::{self, DisplayServer, FeatureCapability, SharedPlatformStatus};
use crate::sound;
use crate::visual;

/// String usada quando o config não tem push-to-talk configurado.
#[cfg(target_os = "windows")]
pub const DEFAULT_HOTKEY: &str = "Ctrl+Super";
#[cfg(not(target_os = "windows"))]
pub const DEFAULT_HOTKEY: &str = "F9";

/// `true` enquanto uma gravação está em curso, iniciada por qualquer um dos
/// dois atalhos. Ver comentário do módulo para o porquê de ser compartilhado.
pub type SharedRecordingActive = Arc<Mutex<bool>>;

/// Relatório do registro de atalhos globais (sem nunca derrubar o boot).
#[derive(Debug, Clone)]
pub struct HotkeyRegisterReport {
    pub capability: FeatureCapability,
    pub registered_count: usize,
    pub failed: Vec<String>,
}

/// Indica se o ambiente atual tem backend capaz de tentar registro de
/// atalhos globais (Windows, macOS, X11 nativo ou Wayland com XWayland).
pub fn can_attempt_global_shortcuts() -> bool {
    match platform::current_display_server() {
        DisplayServer::Windows | DisplayServer::MacOS | DisplayServer::X11 => true,
        DisplayServer::Wayland => platform::has_x11_display(),
        DisplayServer::Headless => false,
    }
}

fn can_use_advanced_modkeys(cfg: &AppConfig) -> bool {
    cfg!(target_os = "windows") || (cfg!(target_os = "linux") && cfg.linux_evdev_enabled)
}

/// Resolve o atalho inicial no boot: quando modificadores-only não são aceitos
/// na plataforma/config atual, faz fallback seguro para `DEFAULT_HOTKEY`.
fn resolve_boot_hotkey_for_os(
    configured: &str,
    allow_modifiers_only: bool,
    fallback: &str,
) -> (String, bool) {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return (fallback.to_string(), true);
    }
    if !allow_modifiers_only && modkey::parse_modifiers_only(trimmed).is_some() {
        return (fallback.to_string(), true);
    }
    (trimmed.to_string(), false)
}

/// Registra os atalhos configurados no config atual de forma resiliente.
/// Chamado uma vez no `setup()` — falhas são logadas e reportadas via
/// `HotkeyRegisterReport` sem abortar o aplicativo.
pub fn register<R: Runtime>(app: &AppHandle<R>) -> HotkeyRegisterReport {
    // Instala o low-level keyboard hook (Windows) que cuida de combinações
    // só de modificador (ex: Ctrl+Windows). No Linux usa `evdev` se habilitado.
    modkey::start();
    let mut cfg = read_config_snapshot(app);
    #[cfg(target_os = "linux")]
    if cfg.linux_evdev_enabled {
        let evdev_st = modkey::set_linux_evdev_enabled(true);
        if let Some(detail) = evdev_st.detail {
            diag_log::warn("hotkey", &format!("Modo evdev no boot: {detail}"));
        }
    }

    let allow_mod_only = can_use_advanced_modkeys(&cfg);
    let (resolved_hotkey, used_fallback) =
        resolve_boot_hotkey_for_os(&cfg.hotkey, allow_mod_only, DEFAULT_HOTKEY);
    if used_fallback && !allow_mod_only && modkey::parse_modifiers_only(cfg.hotkey.trim()).is_some()
    {
        diag_log::warn(
            "hotkey",
            &format!(
                "Atalho principal '{}' exige Windows ou modo avançado Linux (evdev); aplicando fallback para '{}' nesta plataforma.",
                cfg.hotkey.trim(),
                resolved_hotkey
            ),
        );
        cfg.hotkey = resolved_hotkey;
        if let Some(shared) = app.try_state::<SharedConfig>() {
            if let Ok(mut guard) = shared.lock() {
                guard.hotkey = cfg.hotkey.clone();
            }
        }
        let _ = crate::config::save(app, &cfg);
    }

    let report = sync_best_effort(app, &cfg);
    update_platform_hotkey_status(app, &report.capability);
    #[cfg(target_os = "linux")]
    crate::wayland_shortcuts::start_background(app, &cfg);
    report
}

fn update_platform_hotkey_status<R: Runtime>(app: &AppHandle<R>, capability: &FeatureCapability) {
    if let Some(state) = app.try_state::<SharedPlatformStatus>() {
        if let Ok(mut guard) = state.lock() {
            guard.global_hotkeys = capability.clone();
            guard.rebuild_warnings();
            let snapshot = guard.clone();
            drop(guard);
            let _ = app.emit("platform-status-updated", snapshot);
        }
    }
}

/// Resultado de classificar uma string de atalho: ou é uma combinação normal
/// (tem tecla final, registrável via `RegisterHotKey`/plugin), ou é só de
/// modificadores (precisa do hook em `modkey.rs`).
#[derive(Debug, Clone, Copy)]
enum HotkeyKind {
    Standard(Shortcut),
    ModifiersOnly(modkey::ModSet),
}

/// Classifica uma string de accelerator. Aceita `"F9"`, `"Ctrl+Shift+K"` (via
/// `Shortcut::from_str`) e combinações só de modificador tipo `"Ctrl+Super"`
/// quando `allow_modifiers_only` estiver habilitado (Windows ou Linux evdev).
fn classify_hotkey_for_os(s: &str, allow_modifiers_only: bool) -> Result<HotkeyKind, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("combinação de tecla vazia".to_string());
    }
    if allow_modifiers_only {
        if let Some(mods) = modkey::parse_modifiers_only(trimmed) {
            return Ok(HotkeyKind::ModifiersOnly(mods));
        }
    } else if modkey::parse_modifiers_only(trimmed).is_some() {
        return Err(format!(
            "a combinação \"{}\" (apenas modificadores) exige Windows ou modo avançado Linux (evdev); escolha uma tecla como \"F9\" ou \"Ctrl+Shift+Space\"",
            trimmed
        ));
    }
    Shortcut::from_str(trimmed)
        .map(HotkeyKind::Standard)
        .map_err(|e| format!("combinação inválida \"{}\": {}", trimmed, e))
}

#[cfg(test)]
fn build_report_from_results(
    display_server: DisplayServer,
    registered_count: usize,
    failed: Vec<String>,
) -> HotkeyRegisterReport {
    build_report_from_details(display_server, registered_count, failed, false, false)
}

fn build_report_from_details(
    display_server: DisplayServer,
    registered_count: usize,
    failed: Vec<String>,
    evdev_owns_primary: bool,
    portal_active: bool,
) -> HotkeyRegisterReport {
    let capability = match display_server {
        DisplayServer::Wayland => {
            if (portal_active || evdev_owns_primary) && failed.is_empty() && registered_count > 0 {
                FeatureCapability::available()
            } else if !has_xwayland_attempt(&display_server) && !evdev_owns_primary && !portal_active
            {
                FeatureCapability::unavailable(
                    "Sessão Wayland pura sem XWayland; atalhos globais não suportados pelo backend atual.",
                )
            } else if registered_count > 0 && failed.is_empty() {
                FeatureCapability::partial(
                    "Atalhos globais via XWayland funcionam quando janelas X11 estão em foco; para atalhos em qualquer janela no Wayland, use 'whisper_app --toggle-record', o portal GlobalShortcuts ou o modo evdev.",
                )
            } else if registered_count > 0 {
                FeatureCapability::partial(format!(
                    "Atalhos registrados parcialmente ({}).",
                    failed.join("; ")
                ))
            } else {
                FeatureCapability::unavailable(format!(
                    "Falha ao registrar atalhos globais via XWayland ({}).",
                    if failed.is_empty() {
                        "sem atalhos válidos".to_string()
                    } else {
                        failed.join("; ")
                    }
                ))
            }
        }
        DisplayServer::Headless => {
            FeatureCapability::unavailable("Sessão gráfica ausente; atalhos globais desativados.")
        }
        _ => {
            if failed.is_empty() {
                FeatureCapability::available()
            } else if registered_count > 0 {
                FeatureCapability::partial(format!(
                    "Alguns atalhos não puderam ser registrados: {}",
                    failed.join("; ")
                ))
            } else {
                FeatureCapability::unavailable(format!(
                    "Falha ao registrar atalhos globais: {}",
                    failed.join("; ")
                ))
            }
        }
    };

    HotkeyRegisterReport {
        capability,
        registered_count,
        failed,
    }
}

fn has_xwayland_attempt(ds: &DisplayServer) -> bool {
    *ds == DisplayServer::Wayland && platform::has_x11_display()
}

/// Registra os atalhos no boot em modo best-effort: cada atalho é tentado
/// isoladamente e falhas nunca abortam o startup do aplicativo.
fn sync_best_effort<R: Runtime>(app: &AppHandle<R>, cfg: &AppConfig) -> HotkeyRegisterReport {
    let ds = platform::current_display_server();
    let allow_mod_only = can_use_advanced_modkeys(cfg);
    let can_x_or_native = can_attempt_global_shortcuts();

    let ptt_string = if cfg.hotkey.trim().is_empty() {
        DEFAULT_HOTKEY.to_string()
    } else {
        cfg.hotkey.trim().to_string()
    };
    let hf_string = cfg.hands_free_hotkey.trim();
    let rp_string = cfg.repaste_hotkey.trim();
    let sec_string = cfg.secondary_hotkey.trim();
    let tt_string = cfg.translate_toggle_hotkey.trim();

    let mut failed: Vec<String> = Vec::new();
    let mut registered_count = 0usize;

    let ptt_kind = match classify_hotkey_for_os(&ptt_string, allow_mod_only) {
        Ok(k) => Some(k),
        Err(e) => {
            failed.push(format!("push-to-talk: {e}"));
            None
        }
    };
    let maybe_mouse = if allow_mod_only {
        modkey::parse_mouse_button(sec_string)
    } else {
        if modkey::parse_mouse_button(sec_string).is_some() {
            failed.push(format!(
                "push-to-talk secundário ({sec_string}): atalhos de botão do mouse exigem Windows ou modo avançado Linux (evdev)"
            ));
        }
        None
    };
    let sec_kind = if maybe_mouse.is_some()
        || sec_string.is_empty()
        || (!allow_mod_only && modkey::parse_mouse_button(sec_string).is_some())
    {
        None
    } else {
        match parse_optional_distinct(
            sec_string,
            "push-to-talk secundário",
            &[("push-to-talk principal", &ptt_string)],
            allow_mod_only,
        ) {
            Ok(k) => k,
            Err(e) => {
                failed.push(e);
                None
            }
        }
    };
    let hf_kind = match parse_optional_distinct(
        hf_string,
        "hands-free",
        &[("push-to-talk", &ptt_string)],
        allow_mod_only,
    ) {
        Ok(k) => k,
        Err(e) => {
            failed.push(e);
            None
        }
    };
    let rp_kind = match parse_optional_distinct(
        rp_string,
        "de recolar última transcrição",
        &[("push-to-talk", &ptt_string), ("hands-free", hf_string)],
        allow_mod_only,
    ) {
        Ok(k) => k,
        Err(e) => {
            failed.push(e);
            None
        }
    };
    let tt_kind = match parse_optional_distinct(
        tt_string,
        "alternar tradução",
        &[
            ("push-to-talk", &ptt_string),
            ("hands-free", hf_string),
            ("recolar", rp_string),
        ],
        allow_mod_only,
    ) {
        Ok(k) => k,
        Err(e) => {
            failed.push(e);
            None
        }
    };

    if can_x_or_native {
        let gs = app.global_shortcut();
        if let Err(e) = gs.unregister_all() {
            let msg = format!("falha ao limpar atalhos anteriores: {e}");
            diag_log::warn("hotkey", &msg);
            failed.push(msg);
        } else {
            if let Some(HotkeyKind::Standard(shortcut)) = ptt_kind {
                match gs.on_shortcut(shortcut, handler()) {
                    Ok(()) => registered_count += 1,
                    Err(e) => failed.push(format!("push-to-talk ({ptt_string}): {e}")),
                }
            }
            if let Some(HotkeyKind::Standard(shortcut)) = &sec_kind {
                match gs.on_shortcut(*shortcut, handler()) {
                    Ok(()) => registered_count += 1,
                    Err(e) => failed.push(format!("push-to-talk secundário ({sec_string}): {e}")),
                }
            }
            if let Some(HotkeyKind::Standard(shortcut)) = &hf_kind {
                match gs.on_shortcut(*shortcut, hands_free_handler()) {
                    Ok(()) => registered_count += 1,
                    Err(e) => failed.push(format!("hands-free ({hf_string}): {e}")),
                }
            }
            if let Some(HotkeyKind::Standard(shortcut)) = &rp_kind {
                match gs.on_shortcut(*shortcut, repaste_handler()) {
                    Ok(()) => registered_count += 1,
                    Err(e) => failed.push(format!("recolar ({rp_string}): {e}")),
                }
            }
            if let Some(HotkeyKind::Standard(shortcut)) = &tt_kind {
                match gs.on_shortcut(*shortcut, translation_toggle_handler()) {
                    Ok(()) => registered_count += 1,
                    Err(e) => failed.push(format!("alternar tradução ({tt_string}): {e}")),
                }
            }
        }
    } else if !modkey::is_linux_evdev_active() {
        let reason = if ds == DisplayServer::Wayland {
            "Wayland sem XWayland ($DISPLAY ausente); atalhos globais via X11 ignorados sem erros."
        } else {
            "Sessão sem servidor gráfico; atalhos globais ignorados."
        };
        diag_log::info("hotkey", reason);
    }

    if let Some(HotkeyKind::ModifiersOnly(_)) = ptt_kind {
        registered_count += 1;
    }
    if maybe_mouse.is_some() {
        registered_count += 1;
    }

    apply_modkey_targets(app, ptt_kind, sec_kind, hf_kind, rp_kind, maybe_mouse);

    let evdev_owns_primary = cfg!(target_os = "linux")
        && modkey::is_linux_evdev_active()
        && matches!(ptt_kind, Some(HotkeyKind::ModifiersOnly(_)));
    let portal_active = {
        #[cfg(target_os = "linux")]
        {
            crate::wayland_shortcuts::is_portal_active()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    };

    for err in &failed {
        diag_log::warn("hotkey", err);
    }
    diag_log::info(
        "hotkey",
        &format!(
            "Registro concluído ({} ativo(s), {} falha(s), sessão={}, evdev_ativo={})",
            registered_count,
            failed.len(),
            ds.as_str(),
            modkey::is_linux_evdev_active(),
        ),
    );

    build_report_from_details(ds, registered_count, failed, evdev_owns_primary, portal_active)
}

fn apply_modkey_targets<R: Runtime>(
    app: &AppHandle<R>,
    ptt_kind: Option<HotkeyKind>,
    sec_kind: Option<HotkeyKind>,
    hf_kind: Option<HotkeyKind>,
    rp_kind: Option<HotkeyKind>,
    maybe_mouse: Option<modkey::MouseTargetButton>,
) {
    let ptt_mods = match ptt_kind {
        Some(HotkeyKind::ModifiersOnly(mods)) => {
            let app_press = app.clone();
            let app_release = app.clone();
            Some(ModTarget {
                mods,
                on_press: Arc::new(move || begin_recording(&app_press)),
                on_release: Some(Arc::new(move || end_recording(&app_release))),
            })
        }
        _ => match sec_kind {
            Some(HotkeyKind::ModifiersOnly(mods)) => {
                let app_press = app.clone();
                let app_release = app.clone();
                Some(ModTarget {
                    mods,
                    on_press: Arc::new(move || begin_recording(&app_press)),
                    on_release: Some(Arc::new(move || end_recording(&app_release))),
                })
            }
            _ => None,
        },
    };
    let hf_mods = match hf_kind {
        Some(HotkeyKind::ModifiersOnly(mods)) => {
            let app_press = app.clone();
            Some(ModTarget {
                mods,
                on_press: Arc::new(move || do_hands_free_toggle(&app_press)),
                on_release: None,
            })
        }
        _ => None,
    };
    let rp_mods = match rp_kind {
        Some(HotkeyKind::ModifiersOnly(mods)) => {
            let app_press = app.clone();
            Some(ModTarget {
                mods,
                on_press: Arc::new(move || do_repaste(&app_press)),
                on_release: None,
            })
        }
        _ => None,
    };

    let mouse_target = if let Some(button) = maybe_mouse {
        let app_press = app.clone();
        let app_release = app.clone();
        Some(modkey::MouseTarget {
            button,
            on_press: Arc::new(move || begin_recording(&app_press)),
            on_release: Arc::new(move || end_recording(&app_release)),
        })
    } else {
        None
    };

    modkey::set_targets(ptt_mods, hf_mods, rp_mods, mouse_target);
}

/// Desregistra tudo e re-registra os atalhos configurados (push-to-talk +
/// hands-free e recolar, esses dois últimos só se não estiverem vazios) a
/// partir de `cfg`. Valida todos ANTES de desregistrar qualquer coisa — se
/// algum for inválido ou colidir com outro, os atalhos anteriores continuam
/// ativos e nada muda.
pub fn sync<R: Runtime>(app: &AppHandle<R>, cfg: &AppConfig) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let _ = modkey::set_linux_evdev_enabled(cfg.linux_evdev_enabled);

    let allow_mod_only = can_use_advanced_modkeys(cfg);
    let ptt_string = if cfg.hotkey.trim().is_empty() {
        DEFAULT_HOTKEY.to_string()
    } else {
        cfg.hotkey.trim().to_string()
    };
    let ptt_kind = classify_hotkey_for_os(&ptt_string, allow_mod_only)?;

    let hf_string = cfg.hands_free_hotkey.trim();
    let hf_kind = parse_optional_distinct(
        hf_string,
        "hands-free",
        &[("push-to-talk", &ptt_string)],
        allow_mod_only,
    )?;

    let rp_string = cfg.repaste_hotkey.trim();
    let rp_kind = parse_optional_distinct(
        rp_string,
        "de recolar última transcrição",
        &[("push-to-talk", &ptt_string), ("hands-free", hf_string)],
        allow_mod_only,
    )?;

    let sec_string = cfg.secondary_hotkey.trim();
    let maybe_mouse = modkey::parse_mouse_button(sec_string);
    if maybe_mouse.is_some() && !allow_mod_only {
        return Err(
            "atalhos por botão lateral/meio do mouse exigem Windows ou modo avançado Linux (evdev)"
                .to_string(),
        );
    }
    let sec_kind = if maybe_mouse.is_some() || sec_string.is_empty() {
        None
    } else {
        parse_optional_distinct(
            sec_string,
            "push-to-talk secundário",
            &[("push-to-talk principal", &ptt_string)],
            allow_mod_only,
        )?
    };

    let tt_string = cfg.translate_toggle_hotkey.trim();
    let tt_kind = parse_optional_distinct(
        tt_string,
        "alternar tradução",
        &[
            ("push-to-talk", &ptt_string),
            ("hands-free", hf_string),
            ("recolar", rp_string),
        ],
        allow_mod_only,
    )?;

    let ds = platform::current_display_server();
    let mut failed: Vec<String> = Vec::new();
    let mut registered_count = 0usize;

    if can_attempt_global_shortcuts() {
        let gs = app.global_shortcut();
        if let Err(e) = gs.unregister_all() {
            if ds == DisplayServer::Wayland {
                diag_log::warn(
                    "hotkey",
                    &format!("Falha ao desregistrar atalhos no Wayland/XWayland: {e}"),
                );
            } else {
                return Err(format!("falha ao desregistrar atalhos anteriores: {}", e));
            }
        } else {
            if let HotkeyKind::Standard(shortcut) = ptt_kind {
                try_register_one(
                    gs,
                    shortcut,
                    "push-to-talk",
                    handler(),
                    ds,
                    &mut failed,
                    &mut registered_count,
                )?;
            }

            if let Some(HotkeyKind::Standard(shortcut)) = &sec_kind {
                try_register_one(
                    gs,
                    *shortcut,
                    "push-to-talk secundário",
                    handler(),
                    ds,
                    &mut failed,
                    &mut registered_count,
                )?;
            }

            if let Some(HotkeyKind::Standard(shortcut)) = &hf_kind {
                try_register_one(
                    gs,
                    *shortcut,
                    "hands-free",
                    hands_free_handler(),
                    ds,
                    &mut failed,
                    &mut registered_count,
                )?;
            }

            if let Some(HotkeyKind::Standard(shortcut)) = &rp_kind {
                try_register_one(
                    gs,
                    *shortcut,
                    "de recolar",
                    repaste_handler(),
                    ds,
                    &mut failed,
                    &mut registered_count,
                )?;
            }

            if let Some(HotkeyKind::Standard(shortcut)) = &tt_kind {
                try_register_one(
                    gs,
                    *shortcut,
                    "de tradução",
                    translation_toggle_handler(),
                    ds,
                    &mut failed,
                    &mut registered_count,
                )?;
            }
        }
    } else if !modkey::is_linux_evdev_active() {
        diag_log::info(
            "hotkey",
            "Sessão sem backend X11 para atalhos globais; configuração salva para uso local na janela.",
        );
        update_platform_hotkey_status(
            app,
            &FeatureCapability::unavailable(
                "Sessão atual não suporta registro global; atalhos funcionam com a janela em foco.",
            ),
        );
        return Ok(());
    }

    if let HotkeyKind::ModifiersOnly(_) = ptt_kind {
        registered_count += 1;
    }
    if maybe_mouse.is_some() {
        registered_count += 1;
    }

    apply_modkey_targets(
        app,
        Some(ptt_kind),
        sec_kind,
        hf_kind,
        rp_kind,
        maybe_mouse,
    );

    let evdev_owns_primary = cfg!(target_os = "linux")
        && modkey::is_linux_evdev_active()
        && matches!(ptt_kind, HotkeyKind::ModifiersOnly(_));
    let portal_active = {
        #[cfg(target_os = "linux")]
        {
            crate::wayland_shortcuts::is_portal_active()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    };

    let report = build_report_from_details(ds, registered_count, failed, evdev_owns_primary, portal_active);
    update_platform_hotkey_status(app, &report.capability);
    #[cfg(target_os = "linux")]
    crate::wayland_shortcuts::start_background(app, cfg);

    Ok(())
}

fn try_register_one<R, F>(
    gs: &tauri_plugin_global_shortcut::GlobalShortcut<R>,
    shortcut: Shortcut,
    label: &str,
    handler_fn: F,
    ds: DisplayServer,
    failed: &mut Vec<String>,
    registered_count: &mut usize,
) -> Result<(), String>
where
    R: Runtime,
    F: Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static,
{
    match gs.on_shortcut(shortcut, handler_fn) {
        Ok(()) => {
            *registered_count += 1;
            Ok(())
        }
        Err(e) => {
            let msg = format!("falha ao registrar atalho {}: {}", label, e);
            if ds == DisplayServer::Wayland {
                diag_log::warn("hotkey", &msg);
                failed.push(msg);
                Ok(())
            } else {
                Err(msg)
            }
        }
    }
}

/// Valida uma combinação opcional (`value` vazio = desativado, retorna
/// `None`) contra uma lista de combinações já em uso — erro amigável se
/// colidir com alguma. Usado pra `hands_free_hotkey` e `repaste_hotkey`,
/// que compartilham essa mesma regra ("não pode repetir os outros atalhos").
fn parse_optional_distinct(
    value: &str,
    label: &str,
    taken: &[(&str, &str)],
    allow_modifiers_only: bool,
) -> Result<Option<HotkeyKind>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    for (other_label, other_value) in taken {
        if value.eq_ignore_ascii_case(other_value) {
            return Err(format!(
                "o atalho {} não pode ser igual ao {} (\"{}\")",
                label, other_label, other_value
            ));
        }
    }
    Ok(Some(classify_hotkey_for_os(value, allow_modifiers_only)?))
}

/// Pausa temporariamente todos os atalhos globais (plugin + hook de
/// modificadores + portal Wayland). Usado pela UI de settings enquanto está
/// capturando uma nova combinação.
pub fn pause<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    modkey::clear_targets();
    #[cfg(target_os = "linux")]
    crate::wayland_shortcuts::stop_worker();
    if !can_attempt_global_shortcuts() {
        return Ok(());
    }
    if let Err(e) = app.global_shortcut().unregister_all() {
        if platform::current_display_server() == DisplayServer::Wayland {
            diag_log::warn("hotkey", &format!("Ignorando falha ao pausar atalhos no Wayland: {e}"));
            return Ok(());
        }
        return Err(format!("falha ao pausar atalhos: {}", e));
    }
    Ok(())
}

/// Restaura os atalhos lendo do config atual (os valores que estavam ativos
/// antes da pausa). Chamado pela UI ao cancelar/finalizar a captura.
pub fn resume<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let cfg = read_config_snapshot(app);
    sync(app, &cfg)
}

/// Snapshot do config atual, ou default se o state não estiver disponível
/// (nunca deveria acontecer em produção, mas evita panic).
fn read_config_snapshot<R: Runtime>(app: &AppHandle<R>) -> AppConfig {
    app.try_state::<SharedConfig>()
        .and_then(|s| s.lock().ok().map(|g| g.clone()))
        .unwrap_or_default()
}

/// Handler do push-to-talk: segura grava, solta para.
fn handler<R: Runtime>(
) -> impl Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static {
    |app, _sc, event| match event.state() {
        ShortcutState::Pressed => begin_recording(app),
        ShortcutState::Released => end_recording(app),
    }
}

/// Handler do hands-free: alterna começar/parar a cada toque. Só reage ao
/// `Pressed` — o `Released` do toque é ignorado (não é modo "segurar").
fn hands_free_handler<R: Runtime>(
) -> impl Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static {
    |app, _sc, event| {
        if event.state() != ShortcutState::Pressed {
            return;
        }
        do_hands_free_toggle(app);
    }
}

/// Lógica do toque hands-free, compartilhada entre o handler do plugin
/// (combinação com tecla final) e o alvo do hook em `modkey.rs`
/// (combinação só de modificador).
pub(crate) fn do_hands_free_toggle<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<SharedRecordingActive>() else {
        return;
    };
    let is_active = state.lock().map(|g| *g).unwrap_or(false);
    if is_active {
        end_recording(app);
    } else {
        begin_recording(app);
    }
}

/// Handler do atalho "recolar última transcrição": pega o último texto
/// formatado com sucesso (guardado por `llm.rs`) e cola de novo no app
/// ativo, sem regravar. Só reage ao `Pressed` — é um toque, não um "segurar".
/// Se nada foi ditado ainda nessa sessão (ou desde o boot, que semeia com a
/// entrada mais recente do histórico), simplesmente não faz nada.
fn repaste_handler<R: Runtime>(
) -> impl Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static {
    |app, _sc, event| {
        if event.state() != ShortcutState::Pressed {
            return;
        }
        do_repaste(app);
    }
}

/// Lógica do toque "recolar", compartilhada entre o handler do plugin e o
/// alvo do hook em `modkey.rs`.
pub(crate) fn do_repaste<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<SharedLastTranscript>() else {
        return;
    };
    let Some(text) = state.lock().ok().and_then(|g| g.clone()) else {
        return;
    };
    match insert::paste_text_with_app(Some(app), &text, None) {
        Ok(insert::PasteOutcome::Pasted) => {
            let _ = app.emit("text-inserted", ());
            sound::play(app, sound::Kind::End);
        }
        Ok(insert::PasteOutcome::CopiedOnly { reason }) => {
            let _ = app.emit("text-copied-only", reason);
            sound::play(app, sound::Kind::End);
        }
        Err(e) => {
            let _ = app.emit("insert-error", format!("{:#}", e));
        }
    }
}

/// Handler do atalho para alternar tradução automática (ex: F10).
fn translation_toggle_handler<R: Runtime>(
) -> impl Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static {
    |app, _sc, event| {
        if event.state() != ShortcutState::Pressed {
            return;
        }
        do_toggle_translation(app);
    }
}

/// Executa a alternância da tradução automática.
pub(crate) fn do_toggle_translation<R: Runtime>(app: &AppHandle<R>) {
    crate::toggle_translation(app);
}

/// Início de uma gravação (comum a atalho global ou acionamento local da UI).
pub fn begin_recording<R: Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<SharedRecordingActive>() {
        if let Ok(mut active) = state.lock() {
            if *active {
                return;
            }
            *active = true;
        }
    }

    // Marca no hook nativo que PTT está ativo para que soltar as teclas finalize a gravação
    modkey::mark_ptt_active(true);

    // Captura o app em foco ANTES de qualquer coisa. Se o usuário trocar de
    // janela depois, ainda assim usamos o app que estava ativo no momento
    // em que ele decidiu ditar.
    let detected = active_app::detect();
    if let Some(state) = app.try_state::<SharedActiveApp>() {
        if let Ok(mut guard) = state.lock() {
            *guard = detected;
        }
    }

    let _ = app.emit("hotkey-pressed", ());
    visual::set(app, visual::State::Recording);
    sound::play(app, sound::Kind::Start);
    app.state::<AudioService>().start();
}

/// Alterna início ou término da gravação.
pub fn toggle_recording<R: Runtime>(app: &AppHandle<R>) {
    do_hands_free_toggle(app);
}

/// Fim de uma gravação.
pub fn end_recording<R: Runtime>(app: &AppHandle<R>) {
    modkey::mark_ptt_active(false);

    if let Some(state) = app.try_state::<SharedRecordingActive>() {
        if let Ok(mut active) = state.lock() {
            *active = false;
        }
    }

    let _ = app.emit("hotkey-released", ());
    app.state::<AudioService>().stop();
}

/// Cancela a gravação em curso sem transcrever nem colar nada — usado pelo
/// botão ✕ do overlay. O áudio capturado até agora é descartado
/// (`AudioService::cancel`, que também esconde o overlay).
pub(crate) fn cancel_recording<R: Runtime>(app: &AppHandle<R>) {
    modkey::mark_ptt_active(false);

    if let Some(state) = app.try_state::<SharedRecordingActive>() {
        if let Ok(mut active) = state.lock() {
            *active = false;
        }
    }

    app.state::<AudioService>().cancel();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::FeatureAvailability;

    #[test]
    fn classify_modifiers_only_allowed_only_on_windows() {
        assert!(matches!(
            classify_hotkey_for_os("Ctrl+Super", true),
            Ok(HotkeyKind::ModifiersOnly(_))
        ));
        let non_win = classify_hotkey_for_os("Ctrl+Super", false);
        assert!(non_win.is_err());
    }

    #[test]
    fn classify_standard_shortcuts_on_all_platforms() {
        assert!(matches!(
            classify_hotkey_for_os("F9", false),
            Ok(HotkeyKind::Standard(_))
        ));
        assert!(matches!(
            classify_hotkey_for_os("Ctrl+Shift+Space", false),
            Ok(HotkeyKind::Standard(_))
        ));
        assert!(classify_hotkey_for_os("", false).is_err());
    }

    #[test]
    fn report_on_wayland_without_xwayland_is_unavailable_non_fatal() {
        // Simula comportamento esperado quando não há XWayland nem registro.
        let report = build_report_from_results(DisplayServer::Headless, 0, vec![]);
        assert_eq!(report.capability.status, FeatureAvailability::Unavailable);
    }

    #[test]
    fn report_on_x11_partial_failure_marks_partial_and_preserves_working_hotkeys() {
        let report = build_report_from_results(
            DisplayServer::X11,
            1,
            vec!["alternar tradução (F10): already grabbed".to_string()],
        );
        assert_eq!(report.capability.status, FeatureAvailability::Partial);
        assert_eq!(report.registered_count, 1);
    }

    #[test]
    fn boot_hotkey_fallback_converts_ctrl_super_on_linux_and_keeps_on_windows() {
        let (lin_hk, lin_fb) = resolve_boot_hotkey_for_os("Ctrl+Super", false, "F9");
        assert_eq!(lin_hk, "F9");
        assert!(lin_fb);

        let (win_hk, win_fb) = resolve_boot_hotkey_for_os("Ctrl+Super", true, "F9");
        assert_eq!(win_hk, "Ctrl+Super");
        assert!(!win_fb);
    }

    #[test]
    fn report_on_wayland_becomes_available_with_portal_or_evdev() {
        let with_evdev = build_report_from_details(DisplayServer::Wayland, 1, vec![], true, false);
        assert_eq!(with_evdev.capability.status, FeatureAvailability::Available);

        let with_portal = build_report_from_details(DisplayServer::Wayland, 1, vec![], false, true);
        assert_eq!(with_portal.capability.status, FeatureAvailability::Available);
    }
}
