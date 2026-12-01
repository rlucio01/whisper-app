//! Atalhos globais compostos só por teclas modificadoras (ex: `Ctrl+Super`
//! para "Ctrl+Windows").
//!
//! A API que o `tauri-plugin-global-shortcut` usa por baixo (`RegisterHotKey`
//! no Windows) exige que toda combinação tenha pelo menos uma tecla
//! não-modificadora — "Ctrl+Windows" sozinho não é uma combinação válida
//! pra ela, não importa como a string é formatada. Apps concorrentes que
//! conseguem esse tipo de atalho usam outra abordagem: um low-level keyboard
//! hook, que recebe todo evento de tecla do sistema e decide na mão se a
//! combinação bateu. É isso que este módulo implementa, como complemento ao
//! `hotkey.rs` (que continua cuidando de combinações com tecla final via
//! `RegisterHotKey`, mais eficiente e já testado).
//!
//! ## Portabilidade
//!
//! - Windows: `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` numa thread dedicada
//!   com seu próprio loop de mensagens (exigido pela API — sem isso o hook
//!   instalado nunca recebe eventos).
//! - Linux (opt-in): leitura não-bloqueante de `/dev/input/event*` via `evdev`
//!   quando `linux_evdev_enabled` está ativo nas configurações (requer grupo
//!   `input` no usuário).
//! - macOS: stub. `hotkey::classify_hotkey` aceita combinações só de
//!   modificador no Windows ou no Linux com modo evdev habilitado.

use std::sync::Arc;

/// Bitmask das quatro teclas modificadoras que o parser de atalho aceita.
pub type ModSet = u8;
pub const CTRL: ModSet = 1;
pub const SHIFT: ModSet = 2;
pub const ALT: ModSet = 4;
pub const SUPER: ModSet = 8;

/// Tenta interpretar `s` como uma combinação só de modificadores (2 ou mais
/// distintos, ex: `"Ctrl+Super"`). Retorna `None` se houver qualquer tecla
/// não-modificadora ou só um modificador sozinho (fácil demais de disparar
/// sem querer) — nesses casos quem chamou deve cair no parser padrão.
pub fn parse_modifiers_only(s: &str) -> Option<ModSet> {
    let mut set: ModSet = 0;
    for raw in s.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return None;
        }
        let bit = match token.to_uppercase().as_str() {
            "CTRL" | "CONTROL" => CTRL,
            "SHIFT" => SHIFT,
            "ALT" | "OPTION" => ALT,
            "SUPER" | "CMD" | "COMMAND" | "WIN" | "WINDOWS" | "META" => SUPER,
            _ => return None,
        };
        set |= bit;
    }
    if set.count_ones() >= 2 {
        Some(set)
    } else {
        None
    }
}

/// Botões extras do mouse suportados como atalho push-to-talk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseTargetButton {
    Mouse4, // XButton1 (voltar/retroceder)
    Mouse5, // XButton2 (avançar)
    Middle, // Botão do meio (scroll click)
}

/// Tenta interpretar uma string como botão de mouse (ex: "Mouse4", "Mouse5", "MiddleClick").
pub fn parse_mouse_button(s: &str) -> Option<MouseTargetButton> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("Mouse4")
        || trimmed.eq_ignore_ascii_case("XButton1")
        || trimmed.eq_ignore_ascii_case("MouseBack")
    {
        Some(MouseTargetButton::Mouse4)
    } else if trimmed.eq_ignore_ascii_case("Mouse5")
        || trimmed.eq_ignore_ascii_case("XButton2")
        || trimmed.eq_ignore_ascii_case("MouseForward")
    {
        Some(MouseTargetButton::Mouse5)
    } else if trimmed.eq_ignore_ascii_case("MiddleClick")
        || trimmed.eq_ignore_ascii_case("Mouse3")
        || trimmed.eq_ignore_ascii_case("Middle")
    {
        Some(MouseTargetButton::Middle)
    } else {
        None
    }
}

/// Alvo de botão do mouse com callbacks de pressionar e soltar (push-to-talk).
pub struct MouseTarget {
    pub button: MouseTargetButton,
    pub on_press: Arc<dyn Fn() + Send + Sync>,
    pub on_release: Arc<dyn Fn() + Send + Sync>,
}

/// Uma combinação que o hook deve reconhecer, com as ações a disparar.
pub struct ModTarget {
    pub mods: ModSet,
    pub on_press: Arc<dyn Fn() + Send + Sync>,
    pub on_release: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LinuxEvdevStatus {
    pub enabled: bool,
    pub active: bool,
    pub readable_devices: usize,
    pub permission_denied: bool,
    pub detail: Option<String>,
}

impl Default for LinuxEvdevStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            active: false,
            readable_devices: 0,
            permission_denied: false,
            detail: None,
        }
    }
}

/// Códigos evdev Linux (<linux/input-event-codes.h>) para modificadores e botões
/// de mouse. Extraídos para funções puras para permitir testes multiplataforma.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn evdev_code_to_mod(code: u16) -> Option<ModSet> {
    match code {
        29 | 97 => Some(CTRL),   // KEY_LEFTCTRL | KEY_RIGHTCTRL
        42 | 54 => Some(SHIFT),  // KEY_LEFTSHIFT | KEY_RIGHTSHIFT
        56 | 100 => Some(ALT),   // KEY_LEFTALT | KEY_RIGHTALT
        125 | 126 => Some(SUPER), // KEY_LEFTMETA | KEY_RIGHTMETA
        _ => None,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn evdev_code_to_mouse(code: u16) -> Option<MouseTargetButton> {
    match code {
        0x112 => Some(MouseTargetButton::Middle), // BTN_MIDDLE
        0x113 => Some(MouseTargetButton::Mouse4), // BTN_SIDE
        0x114 => Some(MouseTargetButton::Mouse5), // BTN_EXTRA
        _ => None,
    }
}

// ---------- Estado compartilhado Windows + Linux ----------

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod shared {
    use super::{ModSet, ModTarget, MouseTarget, MouseTargetButton};
    use std::sync::{Arc, Mutex, OnceLock};

    #[derive(Default)]
    struct Targets {
        held: ModSet,
        push_to_talk: Option<ModTarget>,
        ptt_active: bool,
        hands_free: Option<ModTarget>,
        hf_active: bool,
        repaste: Option<ModTarget>,
        rp_active: bool,
        mouse_push_to_talk: Option<MouseTarget>,
        mouse_ptt_active: bool,
    }

    static TARGETS: OnceLock<Mutex<Targets>> = OnceLock::new();

    fn targets() -> &'static Mutex<Targets> {
        TARGETS.get_or_init(|| Mutex::new(Targets::default()))
    }

    pub fn set_targets(
        push_to_talk: Option<ModTarget>,
        hands_free: Option<ModTarget>,
        repaste: Option<ModTarget>,
        mouse_push_to_talk: Option<MouseTarget>,
    ) {
        if let Ok(mut t) = targets().lock() {
            t.push_to_talk = push_to_talk;
            t.ptt_active = false;
            t.hands_free = hands_free;
            t.hf_active = false;
            t.repaste = repaste;
            t.rp_active = false;
            t.mouse_push_to_talk = mouse_push_to_talk;
            t.mouse_ptt_active = false;
            t.held = 0;
        }
    }

    pub fn clear_targets() {
        set_targets(None, None, None, None);
    }

    pub fn mark_ptt_active(active: bool) {
        if let Ok(mut t) = targets().lock() {
            t.ptt_active = active;
            if !active {
                t.mouse_ptt_active = false;
            }
        }
    }

    pub fn on_mouse_event(btn: MouseTargetButton, is_down: bool) {
        let mut cb_to_call: Option<Arc<dyn Fn() + Send + Sync>> = None;
        {
            let Ok(mut t) = targets().lock() else {
                return;
            };
            let matches = t
                .mouse_push_to_talk
                .as_ref()
                .map(|tg| tg.button == btn)
                .unwrap_or(false);

            if matches {
                if is_down && !t.mouse_ptt_active {
                    t.mouse_ptt_active = true;
                    cb_to_call = t.mouse_push_to_talk.as_ref().map(|tg| tg.on_press.clone());
                } else if !is_down && t.mouse_ptt_active {
                    t.mouse_ptt_active = false;
                    cb_to_call = t.mouse_push_to_talk.as_ref().map(|tg| tg.on_release.clone());
                }
            }
        }
        if let Some(cb) = cb_to_call {
            cb();
        }
    }

    pub fn on_modifier_event(bit: ModSet, down: bool) {
        let mut to_call: Vec<Arc<dyn Fn() + Send + Sync>> = Vec::new();
        {
            let Ok(mut t) = targets().lock() else {
                return;
            };
            if down {
                t.held |= bit;
            } else {
                t.held &= !bit;
            }
            let held = t.held;

            if let Some(mods) = t.push_to_talk.as_ref().map(|tg| tg.mods) {
                let matches = held == mods;
                if matches && !t.ptt_active {
                    t.ptt_active = true;
                    if let Some(cb) = t.push_to_talk.as_ref().map(|tg| tg.on_press.clone()) {
                        to_call.push(cb);
                    }
                } else if !matches && t.ptt_active {
                    t.ptt_active = false;
                    if let Some(cb) = t.push_to_talk.as_ref().and_then(|tg| tg.on_release.clone()) {
                        to_call.push(cb);
                    }
                }
            }

            if let Some(mods) = t.hands_free.as_ref().map(|tg| tg.mods) {
                let matches = held == mods;
                if matches && !t.hf_active {
                    t.hf_active = true;
                    if let Some(cb) = t.hands_free.as_ref().map(|tg| tg.on_press.clone()) {
                        to_call.push(cb);
                    }
                } else if !matches {
                    t.hf_active = false;
                }
            }

            if let Some(mods) = t.repaste.as_ref().map(|tg| tg.mods) {
                let matches = held == mods;
                if matches && !t.rp_active {
                    t.rp_active = true;
                    if let Some(cb) = t.repaste.as_ref().map(|tg| tg.on_press.clone()) {
                        to_call.push(cb);
                    }
                } else if !matches {
                    t.rp_active = false;
                }
            }
        }

        for cb in to_call {
            cb();
        }
    }
}

// ---------- Windows ----------

#[cfg(target_os = "windows")]
mod imp {
    use super::shared::{on_modifier_event, on_mouse_event};
    use super::{ModSet, MouseTargetButton, ALT, CTRL, SHIFT, SUPER};
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, SetWindowsHookExW, HC_ACTION, KBDLLHOOKSTRUCT, MSG,
        MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_MBUTTONDOWN,
        WM_MBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };

    /// Instala os hooks numa thread dedicada com seu próprio loop de mensagens.
    /// Chamado uma vez no setup do app; fica ativo até o processo terminar
    /// (o Windows desinstala os hooks sozinho na saída).
    pub fn start() {
        std::thread::spawn(|| unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let kbd_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hinstance, 0);
            let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hinstance, 0);
            if kbd_hook.is_null() && mouse_hook.is_null() {
                eprintln!("modkey: falha ao instalar low-level hooks de teclado/mouse");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            // Loop de mensagens exigido pela API — sem isso os hooks
            // instalados nesta thread nunca recebem nenhum evento.
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        });
    }

    fn vk_to_bit(vk: u32) -> Option<ModSet> {
        match vk as u16 {
            VK_LCONTROL | VK_RCONTROL => Some(CTRL),
            VK_LSHIFT | VK_RSHIFT => Some(SHIFT),
            VK_LMENU | VK_RMENU => Some(ALT),
            VK_LWIN | VK_RWIN => Some(SUPER),
            _ => None,
        }
    }

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let info = &*(lparam as *const KBDLLHOOKSTRUCT);
            if let Some(bit) = vk_to_bit(info.vkCode) {
                let msg = wparam as u32;
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
                if down || up {
                    on_modifier_event(bit, down);
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let msg = wparam as u32;
            let info = &*(lparam as *const MSLLHOOKSTRUCT);
            let event = match msg {
                WM_XBUTTONDOWN => {
                    let xbtn = (info.mouseData >> 16) as u16;
                    let target = if xbtn == 1 {
                        Some(MouseTargetButton::Mouse4)
                    } else if xbtn == 2 {
                        Some(MouseTargetButton::Mouse5)
                    } else {
                        None
                    };
                    target.map(|b| (b, true))
                }
                WM_XBUTTONUP => {
                    let xbtn = (info.mouseData >> 16) as u16;
                    let target = if xbtn == 1 {
                        Some(MouseTargetButton::Mouse4)
                    } else if xbtn == 2 {
                        Some(MouseTargetButton::Mouse5)
                    } else {
                        None
                    };
                    target.map(|b| (b, false))
                }
                WM_MBUTTONDOWN => Some((MouseTargetButton::Middle, true)),
                WM_MBUTTONUP => Some((MouseTargetButton::Middle, false)),
                _ => None,
            };

            if let Some((btn, is_down)) = event {
                on_mouse_event(btn, is_down);
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }
}

#[cfg(target_os = "windows")]
pub use imp::start;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use shared::{clear_targets, mark_ptt_active, set_targets};

// ---------- Linux (opt-in evdev) ----------

#[cfg(target_os = "linux")]
mod linux_evdev {
    use std::io::ErrorKind;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    use evdev::{Device, EventSummary, KeyCode};

    use super::shared::{on_modifier_event, on_mouse_event};
    use super::{evdev_code_to_mod, evdev_code_to_mouse, LinuxEvdevStatus};
    use crate::diag_log;

    static ENABLED: AtomicBool = AtomicBool::new(false);
    static THREAD_RUNNING: AtomicBool = AtomicBool::new(false);
    static STATUS: LazyLock<Mutex<LinuxEvdevStatus>> =
        LazyLock::new(|| Mutex::new(LinuxEvdevStatus::default()));

    pub fn start() {
        // Inicia sob demanda quando `set_linux_evdev_enabled(true)` for chamado.
    }

    pub fn status() -> LinuxEvdevStatus {
        STATUS.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn is_active() -> bool {
        STATUS.lock().map(|g| g.active).unwrap_or(false)
    }

    pub fn set_enabled(enabled: bool) -> LinuxEvdevStatus {
        ENABLED.store(enabled, Ordering::SeqCst);
        if !enabled {
            let next = LinuxEvdevStatus::default();
            if let Ok(mut g) = STATUS.lock() {
                *g = next.clone();
            }
            return next;
        }

        let (devices, probe_status) = probe_devices();
        let has_devices = !devices.is_empty();
        if let Ok(mut g) = STATUS.lock() {
            *g = probe_status.clone();
        }

        if let Some(detail) = &probe_status.detail {
            diag_log::warn("evdev", detail);
        } else {
            diag_log::info(
                "evdev",
                &format!(
                    "Listener Linux evdev ativo com {} dispositivo(s) de entrada.",
                    probe_status.readable_devices
                ),
            );
        }

        if has_devices && !THREAD_RUNNING.swap(true, Ordering::SeqCst) {
            std::thread::spawn(move || {
                run_evdev_loop(devices);
                THREAD_RUNNING.store(false, Ordering::SeqCst);
            });
        }

        probe_status
    }

    fn device_is_relevant(dev: &Device) -> bool {
        let Some(keys) = dev.supported_keys() else {
            return false;
        };
        [
            KeyCode::KEY_LEFTCTRL,
            KeyCode::KEY_RIGHTCTRL,
            KeyCode::KEY_LEFTSHIFT,
            KeyCode::KEY_RIGHTSHIFT,
            KeyCode::KEY_LEFTALT,
            KeyCode::KEY_RIGHTALT,
            KeyCode::KEY_LEFTMETA,
            KeyCode::KEY_RIGHTMETA,
            KeyCode::BTN_MIDDLE,
            KeyCode::BTN_SIDE,
            KeyCode::BTN_EXTRA,
        ]
        .iter()
        .any(|kc| keys.contains(*kc))
    }

    fn probe_devices() -> (Vec<Device>, LinuxEvdevStatus) {
        let mut devices = Vec::new();
        let mut permission_denied_count = 0usize;

        if let Ok(entries) = std::fs::read_dir("/dev/input") {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !name.starts_with("event") {
                    continue;
                }
                match Device::open(&path) {
                    Ok(dev) => {
                        if device_is_relevant(&dev) && dev.set_nonblocking(true).is_ok() {
                            devices.push(dev);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                        permission_denied_count += 1;
                    }
                    Err(_) => {}
                }
            }
        }

        let readable_devices = devices.len();
        let permission_denied = readable_devices == 0 && permission_denied_count > 0;
        let active = readable_devices > 0;
        let detail = if permission_denied {
            Some(
                "Sem permissão de leitura em /dev/input. Execute no terminal: sudo usermod -aG input $USER e reinicie a sessão."
                    .to_string(),
            )
        } else if !active {
            Some(
                "Nenhum teclado ou mouse compatível pôde ser aberto via /dev/input.".to_string(),
            )
        } else {
            None
        };

        let status = LinuxEvdevStatus {
            enabled: true,
            active,
            readable_devices,
            permission_denied,
            detail,
        };
        (devices, status)
    }

    fn run_evdev_loop(mut devices: Vec<Device>) {
        let mut last_rescan = Instant::now();
        while ENABLED.load(Ordering::Relaxed) {
            let mut needs_rescan = last_rescan.elapsed() >= Duration::from_secs(5);

            for dev in &mut devices {
                match dev.fetch_events() {
                    Ok(events) => {
                        for ev in events {
                            if let EventSummary::Key(_, key_code, value) = ev.destructure() {
                                // Ignora repeat automático (value == 2).
                                if value != 0 && value != 1 {
                                    continue;
                                }
                                let is_down = value == 1;
                                if let Some(bit) = evdev_code_to_mod(key_code.code()) {
                                    on_modifier_event(bit, is_down);
                                } else if let Some(btn) = evdev_code_to_mouse(key_code.code()) {
                                    on_mouse_event(btn, is_down);
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => {
                        needs_rescan = true;
                    }
                }
            }

            if needs_rescan && ENABLED.load(Ordering::Relaxed) {
                let (fresh, st) = probe_devices();
                devices = fresh;
                if let Ok(mut g) = STATUS.lock() {
                    *g = st;
                }
                last_rescan = Instant::now();
                if devices.is_empty() {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }

            std::thread::sleep(Duration::from_millis(8));
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_evdev::{
    is_active as is_linux_evdev_active, set_enabled as set_linux_evdev_enabled,
    start, status as linux_evdev_status,
};

#[cfg(not(target_os = "linux"))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn set_linux_evdev_enabled(_enabled: bool) -> LinuxEvdevStatus {
    LinuxEvdevStatus::default()
}

#[cfg(not(target_os = "linux"))]
pub fn linux_evdev_status() -> LinuxEvdevStatus {
    LinuxEvdevStatus::default()
}

#[cfg(not(target_os = "linux"))]
pub fn is_linux_evdev_active() -> bool {
    false
}

// ---------- macOS (stub) ----------

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn start() {}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn set_targets(
    _push_to_talk: Option<ModTarget>,
    _hands_free: Option<ModTarget>,
    _repaste: Option<ModTarget>,
    _mouse_push_to_talk: Option<MouseTarget>,
) {
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn clear_targets() {}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn mark_ptt_active(_active: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_linux_evdev_modifiers_and_mouse_codes() {
        assert_eq!(evdev_code_to_mod(29), Some(CTRL));
        assert_eq!(evdev_code_to_mod(97), Some(CTRL));
        assert_eq!(evdev_code_to_mod(42), Some(SHIFT));
        assert_eq!(evdev_code_to_mod(56), Some(ALT));
        assert_eq!(evdev_code_to_mod(125), Some(SUPER));
        assert_eq!(evdev_code_to_mod(126), Some(SUPER));
        assert_eq!(evdev_code_to_mod(67), None);

        assert_eq!(evdev_code_to_mouse(0x113), Some(MouseTargetButton::Mouse4));
        assert_eq!(evdev_code_to_mouse(0x114), Some(MouseTargetButton::Mouse5));
        assert_eq!(evdev_code_to_mouse(0x112), Some(MouseTargetButton::Middle));
        assert_eq!(evdev_code_to_mouse(0x110), None);
    }
}
