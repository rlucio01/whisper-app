//! Inserção do texto formatado no aplicativo ativo.
//!
//! ## Estratégia
//!
//! Clipboard + Ctrl+V (Cmd+V no macOS). Funciona em ~95% dos apps
//! cross-platform sem precisar detectar qual é o aplicativo em foco.
//!
//! Fluxo:
//!   1. Salva o conteúdo atual do clipboard (se for texto).
//!   2. Coloca o texto formatado no clipboard.
//!   3. Espera ~50ms para o clipboard propagar.
//!   4. (Windows) Restaura o foco na janela alvo, se uma foi passada.
//!   5. Simula Ctrl+V (Cmd+V no macOS).
//!   6. Espera ~200ms para o app processar o paste.
//!   7. Restaura o clipboard original.
//!
//! ## Por que o texto vai pro app "certo"
//!
//! O Whisper App nunca ganha foco durante o ciclo (a janela fica escondida
//! no tray, ou pelo menos não é ativada pelo hotkey). Então quando o usuário
//! solta F9, o Windows mantém o foco no app anterior — e é lá que o Ctrl+V
//! vai colar. Mas o pipeline (transcrição + LLM) leva alguns segundos, e
//! nesse meio tempo QUALQUER coisa pode roubar o foco — inclusive um clique
//! nos controles do overlay (`visual.rs`/`Overlay.tsx`). Por isso o chamador
//! pode passar o HWND capturado no momento do hotkey (`active_app::detect`)
//! e, no Windows, o restauramos como foreground logo antes do Ctrl+V.
//!
//! ## Limitações conhecidas
//!
//! - Se o usuário tinha uma imagem/arquivo no clipboard antes, o "restore"
//!   só recupera texto (arboard tem API limitada para outros tipos). Aceito
//!   no MVP.
//! - No Linux Wayland, isto pode falhar (Wayland restringe simulação de
//!   teclado). Precisa `ydotool` daemon ou portal XDG. PLATAFORMA: Wayland
//!   ainda não é suportado.

use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use arboard::Clipboard;
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

#[cfg(target_os = "linux")]
use crate::diag_log;
#[cfg(target_os = "linux")]
use crate::platform::{self, DisplayServer};
use tauri::{AppHandle, Runtime};

/// Resultado da tentativa de inserção no aplicativo ativo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteOutcome {
    /// Texto copiado e colado automaticamente via Ctrl+V / Cmd+V.
    Pasted,
    /// Texto mantido na área de transferência sem colagem automática
    /// (ex: restrição de segurança do Wayland ou falha na simulação de teclado).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    CopiedOnly { reason: String },
}

/// Cola o texto formatado no aplicativo ativo (via clipboard + Ctrl+V).
///
/// `target_hwnd` (Windows only, `None` nos outros SOs ou quando não há uma
/// janela capturada) é restaurado como foreground antes do Ctrl+V — ver
/// comentário do módulo. Passar `None` mantém o comportamento antigo: cola
/// em qualquer janela que já estiver em foco no momento da chamada.
///
/// Bloqueia por ~250ms (waits do clipboard/paste). Chamar em uma thread
/// dedicada (não bloqueia UI porque já é chamado do LlmService thread).
#[allow(dead_code)]
pub fn paste_text(text: &str, target_hwnd: Option<isize>) -> Result<PasteOutcome> {
    paste_text_with_app::<tauri::Wry>(None, text, target_hwnd)
}

/// Variante com `AppHandle` opcional: no Linux Wayland permite consultar e
/// salvar o `restore_token` do portal RemoteDesktop no `config.json`.
pub fn paste_text_with_app<R: Runtime>(
    app: Option<&AppHandle<R>>,
    text: &str,
    target_hwnd: Option<isize>,
) -> Result<PasteOutcome> {
    #[cfg(target_os = "linux")]
    {
        match platform::current_display_server() {
            DisplayServer::Wayland => return paste_text_wayland(app, text),
            DisplayServer::Headless => {
                return Err(anyhow!(
                    "Nenhuma sessão gráfica ativa para acessar a área de transferência."
                ));
            }
            DisplayServer::X11 => return paste_text_x11(text),
            DisplayServer::Windows | DisplayServer::MacOS => {}
        }
    }

    #[cfg(not(target_os = "linux"))]
    let _ = app;

    paste_text_standard(text, target_hwnd)
}

fn paste_text_standard(text: &str, target_hwnd: Option<isize>) -> Result<PasteOutcome> {
    // 1. Salvar clipboard atual (só o texto — outros formatos ficam perdidos).
    let mut clipboard = Clipboard::new().context("falha ao acessar clipboard")?;
    let saved = clipboard.get_text().ok();

    // 2. Colocar o texto novo no clipboard.
    clipboard
        .set_text(text.to_string())
        .context("falha ao setar clipboard")?;

    // 3. Pequena espera pra garantir que o clipboard foi propagado antes
    //    do paste. Alguns apps demoram milissegundos para observar a mudança.
    thread::sleep(Duration::from_millis(50));

    // 4. Restaurar o foco na janela alvo, se houver uma (Windows only).
    #[cfg(target_os = "windows")]
    if let Some(hwnd) = target_hwnd {
        restore_foreground(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = target_hwnd;

    // 5. Simular Ctrl+V (Cmd+V no macOS).
    let mut enigo =
        Enigo::new(&Settings::default()).map_err(|e| anyhow!("falha ao criar enigo: {}", e))?;

    // PLATAFORMA: macOS usa Cmd, Windows/Linux usam Ctrl.
    let modifier = if cfg!(target_os = "macos") {
        Key::Meta
    } else {
        Key::Control
    };

    // Enigo retorna seu próprio tipo de erro. Convertemos para anyhow.
    enigo
        .key(modifier, Direction::Press)
        .map_err(|e| anyhow!("falha ao pressionar modificador: {}", e))?;
    enigo
        .key(Key::Unicode('v'), Direction::Click)
        .map_err(|e| anyhow!("falha ao pressionar V: {}", e))?;
    enigo
        .key(modifier, Direction::Release)
        .map_err(|e| anyhow!("falha ao soltar modificador: {}", e))?;

    // 6. Esperar o app-destino processar o paste antes de restaurar clipboard.
    //    200ms é suficiente para a maioria dos apps; excessivo se necessário
    //    prejudicará só experiência (não corretude).
    thread::sleep(Duration::from_millis(200));

    // 7. Restaurar clipboard original (se havia algo).
    //    `set_text` pode falhar se o clipboard estiver bloqueado por outro
    //    processo — ignoramos porque não é crítico (o pior que acontece é
    //    o usuário perder o clipboard antigo).
    if let Some(original) = saved {
        let _ = clipboard.set_text(original);
    }

    Ok(PasteOutcome::Pasted)
}

#[cfg(target_os = "linux")]
fn paste_text_x11(text: &str) -> Result<PasteOutcome> {
    let mut clipboard = Clipboard::new().context("falha ao acessar clipboard X11")?;
    let saved = clipboard.get_text().ok();
    clipboard
        .set_text(text.to_string())
        .context("falha ao escrever no clipboard X11")?;

    thread::sleep(Duration::from_millis(50));

    let sim_res = (|| -> Result<()> {
        let mut enigo =
            Enigo::new(&Settings::default()).map_err(|e| anyhow!("falha ao criar enigo: {}", e))?;
        enigo
            .key(Key::Control, Direction::Press)
            .map_err(|e| anyhow!("falha ao pressionar Ctrl: {}", e))?;
        enigo
            .key(Key::Unicode('v'), Direction::Click)
            .map_err(|e| anyhow!("falha ao pressionar V: {}", e))?;
        enigo
            .key(Key::Control, Direction::Release)
            .map_err(|e| anyhow!("falha ao soltar Ctrl: {}", e))?;
        Ok(())
    })();

    if let Err(e) = sim_res {
        // Mantém o texto transcrito no clipboard para o usuário colar manualmente.
        diag_log::warn(
            "insert",
            &format!("Falha ao simular Ctrl+V no X11; mantendo texto no clipboard: {:#}", e),
        );
        return Ok(PasteOutcome::CopiedOnly {
            reason: "Texto copiado para a área de transferência (cole manualmente com Ctrl+V)."
                .to_string(),
        });
    }

    thread::sleep(Duration::from_millis(200));
    if let Some(original) = saved {
        let _ = clipboard.set_text(original);
    }

    Ok(PasteOutcome::Pasted)
}

#[cfg(target_os = "linux")]
fn paste_text_wayland<R: Runtime>(
    app: Option<&AppHandle<R>>,
    text: &str,
) -> Result<PasteOutcome> {
    let saved = get_wayland_clipboard();
    set_wayland_clipboard(text)?;
    thread::sleep(Duration::from_millis(50));

    match crate::wayland_paste::try_paste_ctrl_v(app) {
        Ok(()) => {
            thread::sleep(Duration::from_millis(200));
            if let Some(original) = saved {
                let _ = set_wayland_clipboard(&original);
            }
            Ok(PasteOutcome::Pasted)
        }
        Err(failure) => {
            // Não restauramos o clipboard anterior: o usuário precisa do texto
            // pronto na área de transferência para colar manualmente com Ctrl+V.
            let reason = failure.user_reason();
            Ok(PasteOutcome::CopiedOnly {
                reason: if reason.trim().is_empty() {
                    "Texto copiado para a área de transferência. No Wayland, cole com Ctrl+V."
                        .to_string()
                } else {
                    reason
                },
            })
        }
    }
}

#[cfg(target_os = "linux")]
fn get_wayland_clipboard() -> Option<String> {
    if platform::command_exists("wl-paste") {
        use std::process::{Command, Stdio};
        if let Ok(output) = Command::new("wl-paste")
            .arg("-n")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    return Some(text);
                }
            }
        }
    }
    if platform::has_x11_display() {
        if let Ok(mut clipboard) = Clipboard::new() {
            return clipboard.get_text().ok();
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn set_wayland_clipboard(text: &str) -> Result<()> {
    // 1. Tenta `wl-copy` (Wayland nativo, não depende de XWayland).
    if platform::command_exists("wl-copy") {
        if let Ok(()) = copy_via_wl_copy(text) {
            return Ok(());
        }
        diag_log::warn("insert", "wl-copy falhou; tentando fallback via XWayland clipboard.");
    }

    // 2. Fallback via arboard (XWayland bridge quando $DISPLAY está ativo).
    if platform::has_x11_display() {
        let mut clipboard =
            Clipboard::new().context("falha ao acessar clipboard via XWayland")?;
        clipboard
            .set_text(text.to_string())
            .context("falha ao copiar texto para o clipboard via XWayland")?;
        return Ok(());
    }

    Err(anyhow!(
        "Não foi possível copiar para a área de transferência no Wayland (instale 'wl-clipboard' para suporte nativo)."
    ))
}

#[cfg(target_os = "linux")]
fn copy_via_wl_copy(text: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("falha ao iniciar wl-copy")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .context("falha ao enviar texto para wl-copy")?;
    }

    let output = child
        .wait_with_output()
        .context("falha ao aguardar wl-copy")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("wl-copy retornou erro: {}", stderr.trim()));
    }
    Ok(())
}

/// Traz `hwnd` de volta pro foreground, se ele ainda existir.
///
/// `SetForegroundWindow` sozinho costuma falhar quando o processo chamador
/// não é (e não acabou de ser) o processo em foreground — é uma restrição
/// deliberada do Windows contra apps em background "roubando" foco. O
/// workaround padrão é anexar temporariamente o input state da nossa thread
/// ao da thread dona da janela atualmente em foreground (`AttachThreadInput`),
/// o que concede a permissão; desanexamos logo em seguida. `IsWindow` evita
/// tentar restaurar uma janela que já foi fechada (o HWND pode até ter sido
/// reciclado para outra janela pelo Windows).
#[cfg(target_os = "windows")]
fn restore_foreground(hwnd: isize) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SetForegroundWindow,
    };

    let target = hwnd as HWND;
    if target.is_null() || unsafe { IsWindow(target) } == 0 {
        return;
    }

    let foreground = unsafe { GetForegroundWindow() };
    if foreground == target {
        return; // já está lá, nada a fazer.
    }

    unsafe {
        let fg_tid = GetWindowThreadProcessId(foreground, std::ptr::null_mut());
        let our_tid = GetCurrentThreadId();

        let attached = fg_tid != 0 && fg_tid != our_tid && {
            AttachThreadInput(our_tid, fg_tid, 1) != 0
        };
        SetForegroundWindow(target);
        if attached {
            AttachThreadInput(our_tid, fg_tid, 0);
        }
    }
}
