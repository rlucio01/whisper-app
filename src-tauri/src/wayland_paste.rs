//! Colagem automática nativa no Linux Wayland.
//!
//! Estratégia em camadas (com degradação graciosa):
//!   1. `org.freedesktop.portal.RemoteDesktop` (XDG Desktop Portal via `ashpd`):
//!      solicita controle apenas de teclado (`DeviceType::KEYBOARD`) com
//!      `PersistMode::ExplicitlyRevoked` e salva o `restore_token` no
//!      `config.json`, evitando novos prompts nos próximos ditados/reinícios.
//!   2. Fallback via `ydotool` caso o portal não esteja disponível ou tenha sido
//!      recusado (comum em compositores wlroots como Sway/Hyprland).
//!   3. Fallback final seguro: mantém o texto na área de transferência
//!      (`PasteOutcome::CopiedOnly`) sem nunca encerrar o aplicativo.

#[cfg(target_os = "linux")]
mod imp {
    use std::process::{Command, Stdio};
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
    use ashpd::desktop::{CreateSessionOptions, PersistMode, ResponseError, Session};
    use serde::Serialize;
    use tauri::{AppHandle, Emitter, Manager, Runtime};

    use crate::config::{self, SharedConfig};
    use crate::diag_log;
    use crate::platform::{self, FeatureCapability, SharedPlatformStatus};

    // Códigos evdev de teclado físico conforme <linux/input-event-codes.h>.
    const EVDEV_KEY_LEFTCTRL: i32 = 29;
    const EVDEV_KEY_V: i32 = 47;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum PortalPasteState {
        Untested,
        Authorized,
        Denied(String),
        Unavailable(String),
    }

    struct ActiveSession {
        proxy: RemoteDesktop,
        session: Session<RemoteDesktop>,
    }

    struct ControllerState {
        status: PortalPasteState,
        active: Option<ActiveSession>,
    }

    static STATE: LazyLock<Mutex<ControllerState>> = LazyLock::new(|| {
        Mutex::new(ControllerState {
            status: PortalPasteState::Untested,
            active: None,
        })
    });

    #[derive(Debug, Clone, Serialize)]
    pub struct WaylandPasteAuthResult {
        pub authorized: bool,
        pub method: String,
        pub message: String,
    }

    #[derive(Debug)]
    pub enum PasteFailure {
        Cancelled(String),
        Unavailable(String),
    }

    impl PasteFailure {
        pub fn user_reason(&self) -> String {
            match self {
                Self::Cancelled(msg) | Self::Unavailable(msg) => msg.clone(),
            }
        }
    }

    #[allow(dead_code)]
    pub fn is_authorized() -> bool {
        STATE
            .lock()
            .map(|g| matches!(g.status, PortalPasteState::Authorized))
            .unwrap_or(false)
    }

    pub fn try_paste_ctrl_v<R: Runtime>(app: Option<&AppHandle<R>>) -> Result<(), PasteFailure> {
        let current_status = STATE
            .lock()
            .map(|g| g.status.clone())
            .unwrap_or(PortalPasteState::Untested);

        // Se o usuário já recusou nesta execução ou o portal não existe no ambiente,
        // tentamos apenas ydotool (sem reabrir popup de permissão em cada ditado).
        if matches!(
            current_status,
            PortalPasteState::Denied(_) | PortalPasteState::Unavailable(_)
        ) {
            if try_ydotool_ctrl_v().is_ok() {
                return Ok(());
            }
            let reason = match current_status {
                PortalPasteState::Denied(m) | PortalPasteState::Unavailable(m) => m,
                _ => String::new(),
            };
            return Err(PasteFailure::Unavailable(reason));
        }

        // 1. Reaproveita sessão ativa, se existir.
        if send_ctrl_v_on_existing_session().is_ok() {
            return Ok(());
        }

        // 2. Cria/restaura sessão do portal RemoteDesktop (com restore_token salvo).
        let stored_token = app.and_then(read_saved_restore_token);
        match open_and_send_ctrl_v(app, stored_token.as_deref()) {
            Ok(()) => Ok(()),
            Err(PasteFailure::Cancelled(reason)) => {
                if try_ydotool_ctrl_v().is_ok() {
                    return Ok(());
                }
                Err(PasteFailure::Cancelled(reason))
            }
            Err(PasteFailure::Unavailable(reason)) => {
                if try_ydotool_ctrl_v().is_ok() {
                    if let Some(handle) = app {
                        mark_platform_auto_paste(handle, true, None);
                    }
                    return Ok(());
                }
                Err(PasteFailure::Unavailable(reason))
            }
        }
    }

    pub fn authorize_interactive<R: Runtime>(
        app: &AppHandle<R>,
    ) -> Result<WaylandPasteAuthResult, String> {
        if let Ok(mut guard) = STATE.lock() {
            guard.status = PortalPasteState::Untested;
            guard.active = None;
        }

        let stored_token = read_saved_restore_token(app);
        match establish_portal_session(app, stored_token.as_deref()) {
            Ok(()) => Ok(WaylandPasteAuthResult {
                authorized: true,
                method: "xdg-desktop-portal".to_string(),
                message: "Colagem automática autorizada no Wayland e salva para os próximos usos."
                    .to_string(),
            }),
            Err(PasteFailure::Cancelled(msg)) => {
                if try_ydotool_available() {
                    return Ok(WaylandPasteAuthResult {
                        authorized: true,
                        method: "ydotool".to_string(),
                        message: "Portal cancelado, mas o ydotool está disponível como alternativa."
                            .to_string(),
                    });
                }
                Ok(WaylandPasteAuthResult {
                    authorized: false,
                    method: "clipboard".to_string(),
                    message: msg,
                })
            }
            Err(PasteFailure::Unavailable(msg)) => {
                if try_ydotool_available() {
                    return Ok(WaylandPasteAuthResult {
                        authorized: true,
                        method: "ydotool".to_string(),
                        message: "Portal indisponível neste desktop; usando ydotool como alternativa."
                            .to_string(),
                    });
                }
                Ok(WaylandPasteAuthResult {
                    authorized: false,
                    method: "clipboard".to_string(),
                    message: msg,
                })
            }
        }
    }

    fn send_ctrl_v_on_existing_session() -> Result<(), ()> {
        let existing = STATE.lock().ok().and_then(|mut g| g.active.take());
        let Some(active) = existing else {
            return Err(());
        };

        let res = tauri::async_runtime::block_on(send_ctrl_v(&active.proxy, &active.session));
        match res {
            Ok(()) => {
                if let Ok(mut guard) = STATE.lock() {
                    guard.status = PortalPasteState::Authorized;
                    guard.active = Some(active);
                }
                Ok(())
            }
            Err(e) => {
                diag_log::warn(
                    "wayland-paste",
                    &format!("Sessão RemoteDesktop expirou; tentando reabrir: {e}"),
                );
                Err(())
            }
        }
    }

    fn open_and_send_ctrl_v<R: Runtime>(
        app: Option<&AppHandle<R>>,
        stored_token: Option<&str>,
    ) -> Result<(), PasteFailure> {
        establish_portal_session_opt(app, stored_token)?;
        send_ctrl_v_on_existing_session().map_err(|()| {
            PasteFailure::Unavailable(
                "Sessão do portal Wayland abriu mas falhou ao enviar Ctrl+V.".to_string(),
            )
        })
    }

    fn establish_portal_session<R: Runtime>(
        app: &AppHandle<R>,
        stored_token: Option<&str>,
    ) -> Result<(), PasteFailure> {
        establish_portal_session_opt(Some(app), stored_token)
    }

    fn establish_portal_session_opt<R: Runtime>(
        app: Option<&AppHandle<R>>,
        stored_token: Option<&str>,
    ) -> Result<(), PasteFailure> {
        let outcome = tauri::async_runtime::block_on(async {
            let proxy = RemoteDesktop::new().await?;
            let session = proxy.create_session(CreateSessionOptions::default()).await?;

            let mut select_opts = SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD)
                .set_persist_mode(PersistMode::ExplicitlyRevoked);
            if let Some(tok) = stored_token.filter(|s| !s.trim().is_empty()) {
                select_opts = select_opts.set_restore_token(tok);
            }

            proxy.select_devices(&session, select_opts).await?.response()?;
            let selected = proxy.start(&session, None, Default::default()).await?.response()?;
            if !selected.devices().contains(DeviceType::KEYBOARD) {
                return Err(ashpd::Error::Response(ResponseError::Cancelled));
            }
            Ok::<_, ashpd::Error>((proxy, session, selected.restore_token().map(str::to_string)))
        });

        match outcome {
            Ok((proxy, session, new_token)) => {
                if let (Some(handle), Some(tok)) = (app, new_token.as_deref()) {
                    persist_restore_token(handle, tok);
                }
                if let Ok(mut guard) = STATE.lock() {
                    guard.status = PortalPasteState::Authorized;
                    guard.active = Some(ActiveSession { proxy, session });
                }
                if let Some(handle) = app {
                    mark_platform_auto_paste(handle, true, None);
                }
                diag_log::info(
                    "wayland-paste",
                    "Sessão XDG RemoteDesktop (teclado) autorizada para colagem automática.",
                );
                Ok(())
            }
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
                // Se o restore_token anterior era inválido/expirado e foi rejeitado ou cancelado,
                // não apagamos automaticamente a menos que outro seja salvo; apenas registramos.
                let reason = "Permissão de colagem automática no Wayland cancelada. O texto permanece na área de transferência para colar com Ctrl+V.".to_string();
                diag_log::warn("wayland-paste", &reason);
                if let Ok(mut guard) = STATE.lock() {
                    guard.status = PortalPasteState::Denied(reason.clone());
                    guard.active = None;
                }
                if let Some(handle) = app {
                    mark_platform_auto_paste(handle, false, Some(reason.clone()));
                }
                Err(PasteFailure::Cancelled(reason))
            }
            Err(err) => {
                let reason = format!(
                    "Portal RemoteDesktop do Wayland indisponível nesta sessão ({err}). O texto foi copiado para a área de transferência."
                );
                diag_log::warn("wayland-paste", &reason);
                if let Ok(mut guard) = STATE.lock() {
                    guard.status = PortalPasteState::Unavailable(reason.clone());
                    guard.active = None;
                }
                if let Some(handle) = app {
                    mark_platform_auto_paste(handle, false, Some(reason.clone()));
                }
                Err(PasteFailure::Unavailable(reason))
            }
        }
    }

    async fn send_ctrl_v(
        proxy: &RemoteDesktop,
        session: &Session<RemoteDesktop>,
    ) -> Result<(), ashpd::Error> {
        proxy
            .notify_keyboard_keycode(session, EVDEV_KEY_LEFTCTRL, KeyState::Pressed, Default::default())
            .await?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        proxy
            .notify_keyboard_keycode(session, EVDEV_KEY_V, KeyState::Pressed, Default::default())
            .await?;
        tokio::time::sleep(Duration::from_millis(15)).await;
        proxy
            .notify_keyboard_keycode(session, EVDEV_KEY_V, KeyState::Released, Default::default())
            .await?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        proxy
            .notify_keyboard_keycode(session, EVDEV_KEY_LEFTCTRL, KeyState::Released, Default::default())
            .await?;
        Ok(())
    }

    fn try_ydotool_available() -> bool {
        platform::command_exists("ydotool")
    }

    fn try_ydotool_ctrl_v() -> Result<(), ()> {
        if !try_ydotool_available() {
            return Err(());
        }
        let status = Command::new("ydotool")
            .args(["key", "29:1", "47:1", "47:0", "29:0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| ())?;
        if status.success() {
            diag_log::info("wayland-paste", "Ctrl+V simulado via fallback ydotool.");
            Ok(())
        } else {
            Err(())
        }
    }

    fn read_saved_restore_token<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
        let state = app.try_state::<SharedConfig>()?;
        let token = state
            .lock()
            .ok()
            .map(|cfg| cfg.wayland_portal_restore_token.clone())?;
        if token.trim().is_empty() {
            None
        } else {
            Some(token)
        }
    }

    fn persist_restore_token<R: Runtime>(app: &AppHandle<R>, token: &str) {
        if let Some(next) = super::next_restore_token_if_changed(
            &read_saved_restore_token(app).unwrap_or_default(),
            Some(tok_or_empty(token)),
        ) {
            if let Some(state) = app.try_state::<SharedConfig>() {
                if let Ok(mut cfg) = state.lock() {
                    cfg.wayland_portal_restore_token = next.clone();
                    let snapshot = cfg.clone();
                    drop(cfg);
                    if let Err(e) = config::save(app, &snapshot) {
                        diag_log::warn("wayland-paste", &format!("Falha ao salvar restore_token: {e}"));
                    } else {
                        let _ = app.emit("config-changed", &snapshot);
                    }
                }
            }
        }
    }

    fn tok_or_empty(s: &str) -> &str {
        s.trim()
    }

    fn mark_platform_auto_paste<R: Runtime>(
        app: &AppHandle<R>,
        available: bool,
        partial_reason: Option<String>,
    ) {
        if let Some(state) = app.try_state::<SharedPlatformStatus>() {
            if let Ok(mut guard) = state.lock() {
                guard.auto_paste = if available {
                    FeatureCapability::available()
                } else {
                    FeatureCapability::partial(partial_reason.unwrap_or_else(|| {
                        "No Wayland, a colagem automática depende da permissão do portal RemoteDesktop ou ydotool."
                            .to_string()
                    }))
                };
                guard.rebuild_warnings();
                let snapshot = guard.clone();
                drop(guard);
                let _ = app.emit("platform-status-updated", &snapshot);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{authorize_interactive, is_authorized, try_paste_ctrl_v, WaylandPasteAuthResult};

/// Retorna `Some(new_token)` apenas se o token retornado pelo portal for
/// não-vazio e diferente do valor já armazenado.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn next_restore_token_if_changed(
    current: &str,
    returned: Option<&str>,
) -> Option<String> {
    let candidate = returned?.trim();
    if candidate.is_empty() || candidate == current.trim() {
        return None;
    }
    Some(candidate.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_token_updates_only_when_non_empty_and_different() {
        assert_eq!(next_restore_token_if_changed("", None), None);
        assert_eq!(next_restore_token_if_changed("", Some("   ")), None);
        assert_eq!(
            next_restore_token_if_changed("", Some("tok-123")),
            Some("tok-123".to_string())
        );
        assert_eq!(
            next_restore_token_if_changed("tok-123", Some("tok-123")),
            None
        );
        assert_eq!(
            next_restore_token_if_changed("tok-123", Some("tok-456")),
            Some("tok-456".to_string())
        );
    }
}
