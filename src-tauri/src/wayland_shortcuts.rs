//! Atalhos globais nativos no Linux Wayland via XDG Desktop Portal
//! (`org.freedesktop.portal.GlobalShortcuts`).
//!
//! Funciona nativamente em compositores modernos (GNOME 48+, KDE Plasma 6+)
//! sem depender do foco em janelas X11/XWayland. Quando o portal não está
//! disponível nesta sessão (ex: GNOME 46 / compositores sem suporte), degrada
//! graciosamente mantendo o fallback via XWayland / evdev / CLI Flags.

/// Converte um acelerador estilo Tauri/Whisper (ex: `"Ctrl+Shift+Space"`,
/// `"F9"`, `"Alt+R"`) para a sintaxe `preferred_trigger` do portal XDG
/// (`"<Control><Shift>space"`, `"F9"`, `"<Alt>r"`).
///
/// Retorna `None` para combinações só de modificadores (ex: `"Ctrl+Super"`) ou
/// botões de mouse (`"Mouse4"`), que não são triggers XDG válidos.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn to_xdg_preferred_trigger(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    let upper_whole = trimmed.to_ascii_uppercase();
    if matches!(
        upper_whole.as_str(),
        "MOUSE4" | "MOUSE5" | "XBUTTON1" | "XBUTTON2" | "MOUSEBACK" | "MOUSEFORWARD" | "MIDDLECLICK" | "MOUSE3" | "MIDDLE"
    ) {
        return None;
    }

    let mut modifiers = String::new();
    let mut main_key: Option<String> = None;

    for raw in trimmed.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return None;
        }
        match token.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" | "COMMANDORCONTROL" | "CMDORCTRL" => modifiers.push_str("<Control>"),
            "SHIFT" => modifiers.push_str("<Shift>"),
            "ALT" | "OPTION" => modifiers.push_str("<Alt>"),
            "SUPER" | "WIN" | "WINDOWS" | "META" | "CMD" | "COMMAND" => modifiers.push_str("<Super>"),
            key_upper => {
                if main_key.is_some() {
                    return None;
                }
                let xkb_key = match key_upper {
                    "SPACE" => "space".to_string(),
                    "ENTER" | "RETURN" => "Return".to_string(),
                    "TAB" => "Tab".to_string(),
                    "ESC" | "ESCAPE" => "Escape".to_string(),
                    "BACKSPACE" => "BackSpace".to_string(),
                    "DELETE" | "DEL" => "Delete".to_string(),
                    "INSERT" | "INS" => "Insert".to_string(),
                    "HOME" => "Home".to_string(),
                    "END" => "End".to_string(),
                    "PAGEUP" => "Page_Up".to_string(),
                    "PAGEDOWN" => "Page_Down".to_string(),
                    "UP" | "ARROWUP" => "Up".to_string(),
                    "DOWN" | "ARROWDOWN" => "Down".to_string(),
                    "LEFT" | "ARROWLEFT" => "Left".to_string(),
                    "RIGHT" | "ARROWRIGHT" => "Right".to_string(),
                    _ if key_upper.starts_with('F')
                        && key_upper[1..].chars().all(|c| c.is_ascii_digit()) =>
                    {
                        key_upper.to_string()
                    }
                    _ if token.chars().count() == 1 => token.to_ascii_lowercase(),
                    _ => token.to_string(),
                };
                main_key = Some(xkb_key);
            }
        }
    }

    main_key.map(|k| format!("{modifiers}{k}"))
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use ashpd::desktop::{CreateSessionOptions, ResponseError};
    use futures_util::StreamExt;
    use tauri::{AppHandle, Emitter, Manager, Runtime};
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    use tokio::sync::Notify;

    use crate::config::AppConfig;
    use crate::diag_log;
    use crate::hotkey;
    use crate::platform::{self, DisplayServer, FeatureCapability, SharedPlatformStatus};

    const ID_PTT: &str = "whisper-ptt";
    const ID_HANDS_FREE: &str = "whisper-hands-free";
    const ID_REPASTE: &str = "whisper-repaste";
    const ID_TRANSLATE: &str = "whisper-translate";

    static PORTAL_ACTIVE: AtomicBool = AtomicBool::new(false);
    static PORTAL_UNAVAILABLE_OR_CANCELLED: AtomicBool = AtomicBool::new(false);
    static STOP_NOTIFY: LazyLock<Mutex<Option<Arc<Notify>>>> = LazyLock::new(|| Mutex::new(None));

    pub fn is_portal_active() -> bool {
        PORTAL_ACTIVE.load(Ordering::Relaxed)
    }

    pub fn start_background<R: Runtime>(app: &AppHandle<R>, cfg: &AppConfig) {
        if platform::current_display_server() != DisplayServer::Wayland {
            return;
        }
        if PORTAL_UNAVAILABLE_OR_CANCELLED.load(Ordering::Relaxed) {
            return;
        }
        spawn_worker(app.clone(), cfg.clone(), false);
    }

    pub fn configure_interactive<R: Runtime>(
        app: &AppHandle<R>,
        cfg: &AppConfig,
    ) -> Result<String, String> {
        if platform::current_display_server() != DisplayServer::Wayland {
            return Err("Portal GlobalShortcuts só se aplica a sessões Wayland.".to_string());
        }
        PORTAL_UNAVAILABLE_OR_CANCELLED.store(false, Ordering::Relaxed);

        let shortcuts = build_shortcuts(cfg);
        let result = tauri::async_runtime::block_on(async {
            let proxy = GlobalShortcuts::new().await?;
            let session = proxy.create_session(CreateSessionOptions::default()).await?;
            let listed = proxy
                .list_shortcuts(&session, Default::default())
                .await?
                .response()?;
            if listed.shortcuts().is_empty() {
                let bound = proxy
                    .bind_shortcuts(&session, &shortcuts, None, Default::default())
                    .await?
                    .response()?;
                let count = bound.shortcuts().len();
                let _ = session.close().await;
                Ok::<_, ashpd::Error>(format!(
                    "Atalhos globais configurados via portal Wayland ({count} atalho(s) vinculado(s))."
                ))
            } else {
                // Em compositores v2 (GNOME 48+ / KDE 6+), abre diálogo nativo de configuração;
                // se v1, informa que os atalhos já estão vinculados nas configurações do sistema.
                let msg = match proxy
                    .configure_shortcuts(&session, None, Default::default())
                    .await
                {
                    Ok(()) => "Diálogo de atalhos globais do sistema aberto.".to_string(),
                    Err(_) => format!(
                        "Portal GlobalShortcuts ativo com {} atalho(s). Ajuste nas configurações de atalhos do sistema.",
                        listed.shortcuts().len()
                    ),
                };
                let _ = session.close().await;
                Ok::<_, ashpd::Error>(msg)
            }
        });

        match result {
            Ok(msg) => {
                spawn_worker(app.clone(), cfg.clone(), false);
                Ok(msg)
            }
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
                PORTAL_UNAVAILABLE_OR_CANCELLED.store(true, Ordering::Relaxed);
                Err("Configuração de atalhos globais cancelada no portal Wayland.".to_string())
            }
            Err(e) => {
                PORTAL_UNAVAILABLE_OR_CANCELLED.store(true, Ordering::Relaxed);
                Err(format!(
                    "Portal GlobalShortcuts indisponível neste desktop ({e}). Use o CLI 'whisper_app --toggle-record' nos atalhos do GNOME ou o modo evdev."
                ))
            }
        }
    }

    fn spawn_worker<R: Runtime>(app: AppHandle<R>, cfg: AppConfig, interactive_bind: bool) {
        stop_worker();
        let notify = Arc::new(Notify::new());
        if let Ok(mut guard) = STOP_NOTIFY.lock() {
            *guard = Some(notify.clone());
        }

        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(run_portal_loop(app, cfg, interactive_bind, notify));
        });
    }

    pub fn stop_worker() {
        PORTAL_ACTIVE.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = STOP_NOTIFY.lock() {
            if let Some(n) = guard.take() {
                n.notify_waiters();
            }
        }
    }

    async fn run_portal_loop<R: Runtime>(
        app: AppHandle<R>,
        cfg: AppConfig,
        interactive_bind: bool,
        stop: Arc<Notify>,
    ) {
        let proxy = match GlobalShortcuts::new().await {
            Ok(p) => p,
            Err(e) => {
                diag_log::info(
                    "wayland-shortcuts",
                    &format!("Portal GlobalShortcuts não disponível nesta sessão: {e}"),
                );
                return;
            }
        };

        let session = match proxy.create_session(CreateSessionOptions::default()).await {
            Ok(s) => s,
            Err(e) => {
                diag_log::info(
                    "wayland-shortcuts",
                    &format!("Falha ao abrir sessão GlobalShortcuts: {e}"),
                );
                return;
            }
        };

        let already_bound = match proxy.list_shortcuts(&session, Default::default()).await {
            Ok(req) => match req.response() {
                Ok(resp) => !resp.shortcuts().is_empty(),
                Err(_) => false,
            },
            Err(_) => false,
        };

        if !already_bound {
            if !interactive_bind {
                // Sem interação explícita do usuário no boot, só ativamos o portal
                // silenciosamente se o compositor já possuir atalhos salvos ou
                // permitirmos o bind na primeira execução quando suportado.
                let desired = build_shortcuts(&cfg);
                if desired.is_empty() {
                    return;
                }
                match proxy
                    .bind_shortcuts(&session, &desired, None, Default::default())
                    .await
                    .and_then(|req| req.response())
                {
                    Ok(bound) if !bound.shortcuts().is_empty() => {}
                    Ok(_) => {
                        diag_log::info(
                            "wayland-shortcuts",
                            "Nenhum atalho vinculado via portal GlobalShortcuts.",
                        );
                        return;
                    }
                    Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
                        PORTAL_UNAVAILABLE_OR_CANCELLED.store(true, Ordering::Relaxed);
                        diag_log::info(
                            "wayland-shortcuts",
                            "Vinculação no portal GlobalShortcuts cancelada pelo usuário; mantendo XWayland/evdev.",
                        );
                        return;
                    }
                    Err(e) => {
                        PORTAL_UNAVAILABLE_OR_CANCELLED.store(true, Ordering::Relaxed);
                        diag_log::info(
                            "wayland-shortcuts",
                            &format!("Portal GlobalShortcuts recusou bind automático: {e}"),
                        );
                        return;
                    }
                }
            }
        }

        let Ok(activated) = proxy.receive_activated().await else {
            diag_log::warn("wayland-shortcuts", "Falha ao assinar sinal Activated do portal.");
            return;
        };
        let Ok(deactivated) = proxy.receive_deactivated().await else {
            diag_log::warn("wayland-shortcuts", "Falha ao assinar sinal Deactivated do portal.");
            return;
        };

        PORTAL_ACTIVE.store(true, Ordering::Relaxed);
        // Evita disparo duplicado com XWayland caso o mesmo atalho esteja registrado lá.
        let _ = app.global_shortcut().unregister_all();
        update_platform_capability(&app);
        diag_log::info(
            "wayland-shortcuts",
            "Atalhos globais nativos via XDG Portal GlobalShortcuts ativos no Wayland.",
        );

        futures_util::pin_mut!(activated);
        futures_util::pin_mut!(deactivated);

        loop {
            tokio::select! {
                _ = stop.notified() => {
                    break;
                }
                maybe_act = activated.next() => {
                    let Some(ev) = maybe_act else { break; };
                    match ev.shortcut_id() {
                        ID_PTT => hotkey::begin_recording(&app),
                        ID_HANDS_FREE => hotkey::do_hands_free_toggle(&app),
                        ID_REPASTE => hotkey::do_repaste(&app),
                        ID_TRANSLATE => hotkey::do_toggle_translation(&app),
                        _ => {}
                    }
                }
                maybe_deact = deactivated.next() => {
                    let Some(ev) = maybe_deact else { break; };
                    if ev.shortcut_id() == ID_PTT {
                        hotkey::end_recording(&app);
                    }
                }
            }
        }

        PORTAL_ACTIVE.store(false, Ordering::Relaxed);
        let _ = session.close().await;
    }

    fn build_shortcuts(cfg: &AppConfig) -> Vec<NewShortcut> {
        let mut list = Vec::new();
        let ptt_spec = if cfg.hotkey.trim().is_empty() {
            hotkey::DEFAULT_HOTKEY
        } else {
            cfg.hotkey.trim()
        };
        let mut ptt = NewShortcut::new(ID_PTT, "Ditado por voz (Push-to-talk)");
        if let Some(trigger) = super::to_xdg_preferred_trigger(ptt_spec) {
            ptt = ptt.preferred_trigger(trigger.as_str());
        }
        list.push(ptt);

        if !cfg.hands_free_hotkey.trim().is_empty() {
            let mut hf = NewShortcut::new(ID_HANDS_FREE, "Ditado contínuo (Hands-Free)");
            if let Some(trigger) = super::to_xdg_preferred_trigger(&cfg.hands_free_hotkey) {
                hf = hf.preferred_trigger(trigger.as_str());
            }
            list.push(hf);
        }

        if !cfg.repaste_hotkey.trim().is_empty() {
            let mut rp = NewShortcut::new(ID_REPASTE, "Recolar última transcrição");
            if let Some(trigger) = super::to_xdg_preferred_trigger(&cfg.repaste_hotkey) {
                rp = rp.preferred_trigger(trigger.as_str());
            }
            list.push(rp);
        }

        if !cfg.translate_toggle_hotkey.trim().is_empty() {
            let mut tt = NewShortcut::new(ID_TRANSLATE, "Alternar tradução automática");
            if let Some(trigger) = super::to_xdg_preferred_trigger(&cfg.translate_toggle_hotkey) {
                tt = tt.preferred_trigger(trigger.as_str());
            }
            list.push(tt);
        }

        list
    }

    fn update_platform_capability<R: Runtime>(app: &AppHandle<R>) {
        if let Some(state) = app.try_state::<SharedPlatformStatus>() {
            if let Ok(mut guard) = state.lock() {
                guard.global_hotkeys = FeatureCapability::available();
                guard.rebuild_warnings();
                let snapshot = guard.clone();
                drop(guard);
                let _ = app.emit("platform-status-updated", snapshot);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{configure_interactive, is_portal_active, start_background, stop_worker};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_standard_hotkeys_to_xdg_triggers() {
        assert_eq!(to_xdg_preferred_trigger("F9").as_deref(), Some("F9"));
        assert_eq!(
            to_xdg_preferred_trigger("Ctrl+Shift+Space").as_deref(),
            Some("<Control><Shift>space")
        );
        assert_eq!(
            to_xdg_preferred_trigger("Alt+R").as_deref(),
            Some("<Alt>r")
        );
        assert_eq!(to_xdg_preferred_trigger("Ctrl+Super"), None);
        assert_eq!(to_xdg_preferred_trigger("Mouse4"), None);
    }
}
