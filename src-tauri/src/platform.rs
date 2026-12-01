//! Detecção de plataforma, sessão gráfica Linux (Wayland vs X11) e
//! capacidades reais do ambiente em execução.
//!
//! Mantém uma visão explícita do que funciona nativamente, o que funciona
//! parcialmente e o que não é suportado na sessão atual, permitindo degradação
//! graciosa sem abortar o aplicativo.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Serialize;

/// Tipo de sessão gráfica detectado em runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayServer {
    Windows,
    MacOS,
    Wayland,
    X11,
    Headless,
}

impl DisplayServer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOS => "macos",
            Self::Wayland => "wayland",
            Self::X11 => "x11",
            Self::Headless => "headless",
        }
    }
}

/// Disponibilidade de um recurso no ambiente atual.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureAvailability {
    Available,
    Partial,
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct FeatureCapability {
    pub status: FeatureAvailability,
    pub detail: Option<String>,
}

impl FeatureCapability {
    pub fn available() -> Self {
        Self {
            status: FeatureAvailability::Available,
            detail: None,
        }
    }

    pub fn partial(detail: impl Into<String>) -> Self {
        Self {
            status: FeatureAvailability::Partial,
            detail: Some(detail.into()),
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            status: FeatureAvailability::Unavailable,
            detail: Some(detail.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlatformWarning {
    pub code: String,
    pub severity: String,
    pub title: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DistroInfo {
    pub pretty_name: Option<String>,
    pub id: Option<String>,
    pub version_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlatformStatus {
    pub os: String,
    pub arch: String,
    pub distro_name: Option<String>,
    pub distro_version: Option<String>,
    pub desktop_env: Option<String>,
    pub session_type: String,
    pub has_xwayland: bool,
    pub tray: FeatureCapability,
    pub global_hotkeys: FeatureCapability,
    pub auto_paste: FeatureCapability,
    pub overlay: FeatureCapability,
    pub active_app_detection: FeatureCapability,
    pub warnings: Vec<PlatformWarning>,
    pub log_path: Option<String>,
}

pub type SharedPlatformStatus = Arc<Mutex<PlatformStatus>>;

/// Função pura para detectar o servidor gráfico a partir de variáveis de ambiente.
pub fn detect_display_server(
    os: &str,
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
) -> DisplayServer {
    if os == "windows" {
        return DisplayServer::Windows;
    }
    if os == "macos" {
        return DisplayServer::MacOS;
    }

    let session_norm = xdg_session_type
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let has_wayland_display = wayland_display.map(str::trim).is_some_and(|s| !s.is_empty());
    let has_x_display = display.map(str::trim).is_some_and(|s| !s.is_empty());

    if session_norm.as_deref() == Some("wayland") || has_wayland_display {
        DisplayServer::Wayland
    } else if session_norm.as_deref() == Some("x11") || has_x_display {
        DisplayServer::X11
    } else {
        DisplayServer::Headless
    }
}

/// Detecta o servidor gráfico do processo atual.
pub fn current_display_server() -> DisplayServer {
    let xdg_session = std::env::var("XDG_SESSION_TYPE").ok();
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let display = std::env::var("DISPLAY").ok();
    detect_display_server(
        std::env::consts::OS,
        xdg_session.as_deref(),
        wayland_display.as_deref(),
        display.as_deref(),
    )
}

pub fn has_x11_display() -> bool {
    std::env::var("DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Faz parse do conteúdo de `/etc/os-release` sem depender de crates externos.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_os_release(content: &str) -> DistroInfo {
    let mut info = DistroInfo::default();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let val = raw_val
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if val.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => info.pretty_name = Some(val),
            "ID" => info.id = Some(val),
            "VERSION_ID" => info.version_id = Some(val),
            _ => {}
        }
    }
    info
}

pub fn read_distro_info() -> DistroInfo {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
            return parse_os_release(&content);
        }
    }
    DistroInfo::default()
}

pub fn desktop_environment() -> Option<String> {
    for key in ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP", "DESKTOP_SESSION"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Verifica se um binário executável existe no `PATH` (sem disparar processos).
pub fn command_exists(bin_name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin_name);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl PlatformStatus {
    /// Constrói o status inicial do ambiente antes da inicialização dos subsistemas.
    pub fn detect_initial(log_path: Option<String>) -> Self {
        let os = std::env::consts::OS.to_string();
        let arch = std::env::consts::ARCH.to_string();
        let display_server = current_display_server();
        let has_xwayland = display_server == DisplayServer::Wayland && has_x11_display();
        let distro = read_distro_info();
        let desktop_env = desktop_environment();

        let auto_paste = match display_server {
            DisplayServer::Windows | DisplayServer::MacOS | DisplayServer::X11 => {
                FeatureCapability::available()
            }
            DisplayServer::Wayland => {
                if command_exists("ydotool") {
                    FeatureCapability::available()
                } else {
                    FeatureCapability::partial(
                        "No Wayland, a colagem automática usa o portal RemoteDesktop do sistema (ou ydotool). Enquanto não autorizada, o texto transcrito permanece na área de transferência para colar com Ctrl+V.",
                    )
                }
            }
            DisplayServer::Headless => FeatureCapability::unavailable(
                "Sessão gráfica não detectada; inserção automática indisponível.",
            ),
        };

        let active_app_detection = match display_server {
            DisplayServer::Windows | DisplayServer::MacOS => FeatureCapability::available(),
            DisplayServer::X11 => {
                if command_exists("xdotool") {
                    FeatureCapability::available()
                } else {
                    FeatureCapability::partial(
                        "Instale 'xdotool' para detecção automática do aplicativo em foco no X11.",
                    )
                }
            }
            DisplayServer::Wayland | DisplayServer::Headless => FeatureCapability::unavailable(
                "Wayland restringe leitura global da janela em foco por outros aplicativos.",
            ),
        };

        let overlay = match display_server {
            DisplayServer::Wayland => FeatureCapability::partial(
                "No Wayland, o compositor controla o posicionamento e empilhamento das janelas; a barra flutuante funciona em modo melhor esforço.",
            ),
            DisplayServer::Headless => {
                FeatureCapability::unavailable("Sem servidor gráfico ativo para exibir overlay.")
            }
            _ => FeatureCapability::available(),
        };

        let mut status = Self {
            os,
            arch,
            distro_name: distro.pretty_name,
            distro_version: distro.version_id,
            desktop_env,
            session_type: display_server.as_str().to_string(),
            has_xwayland,
            tray: FeatureCapability::available(),
            global_hotkeys: FeatureCapability::available(),
            auto_paste,
            overlay,
            active_app_detection,
            warnings: Vec::new(),
            log_path,
        };
        status.rebuild_warnings();
        status
    }

    /// Recalcula a lista de avisos exibidos ao usuário com base nas falhas e
    /// limitações reais detectadas nesta sessão. Nunca gera avisos em sessões
    /// Windows/macOS ou Linux X11 saudáveis.
    pub fn rebuild_warnings(&mut self) {
        let mut warnings = Vec::new();

        if self.session_type == "wayland" {
            let mut parts: Vec<String> = Vec::new();
            if self.global_hotkeys.status == FeatureAvailability::Unavailable {
                parts.push(
                    "atalhos globais do sistema não estão disponíveis nesta sessão Wayland (use o botão Gravar ou os atalhos locais com a janela em foco)".to_string(),
                );
            } else if self.global_hotkeys.status == FeatureAvailability::Partial {
                parts.push(
                    "atalhos globais via XWayland funcionam apenas quando uma janela X11 está em foco (janelas Wayland nativas exigem usar a janela do app)".to_string(),
                );
            }
            if self.auto_paste.status != FeatureAvailability::Available {
                parts.push(
                    "a colagem automática em outros programas é limitada pelo Wayland (o texto permanece na área de transferência para colar com Ctrl+V)".to_string(),
                );
            }
            if !parts.is_empty() {
                warnings.push(PlatformWarning {
                    code: "wayland_limitations".to_string(),
                    severity: "info".to_string(),
                    title: "Sessão Linux Wayland detectada".to_string(),
                    message: format!(
                        "Seu ambiente gráfico Linux ({}) possui limitações de segurança do Wayland: {}. O Whisper App continuará funcionando normalmente para gravação, transcrição e cópia para a área de transferência.",
                        self.desktop_env.as_deref().unwrap_or("Wayland"),
                        parts.join("; ")
                    ),
                });
            }
        } else if self.session_type == "headless" {
            warnings.push(PlatformWarning {
                code: "headless_session".to_string(),
                severity: "warning".to_string(),
                title: "Sessão gráfica não detectada".to_string(),
                message: "Nenhuma sessão Wayland ou X11 foi detectada. Atalhos globais e colagem automática estão desativados.".to_string(),
            });
        } else if self.global_hotkeys.status != FeatureAvailability::Available {
            if let Some(detail) = &self.global_hotkeys.detail {
                warnings.push(PlatformWarning {
                    code: "global_hotkeys_degraded".to_string(),
                    severity: "warning".to_string(),
                    title: "Atalhos globais com restrição".to_string(),
                    message: format!(
                        "{} Você ainda pode gravar pelo botão da janela principal ou pelo menu da bandeja.",
                        detail
                    ),
                });
            }
        }

        if self.tray.status == FeatureAvailability::Unavailable {
            warnings.push(PlatformWarning {
                code: "tray_unavailable".to_string(),
                severity: "warning".to_string(),
                title: "Ícone na bandeja do sistema indisponível".to_string(),
                message: self.tray.detail.clone().unwrap_or_else(|| {
                    "Não foi possível inicializar o ícone na bandeja do sistema. Fechar a janela principal encerrará o aplicativo.".to_string()
                }),
            });
        }

        if self.overlay.status == FeatureAvailability::Unavailable && self.session_type != "headless" {
            warnings.push(PlatformWarning {
                code: "overlay_unavailable".to_string(),
                severity: "warning".to_string(),
                title: "Indicador flutuante indisponível".to_string(),
                message: self.overlay.detail.clone().unwrap_or_else(|| {
                    "A janela flutuante de status não pôde ser inicializada.".to_string()
                }),
            });
        }

        self.warnings = warnings;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_wayland_via_xdg_session_type() {
        assert_eq!(
            detect_display_server("linux", Some("wayland"), None, Some(":0")),
            DisplayServer::Wayland
        );
    }

    #[test]
    fn detect_wayland_via_wayland_display_without_xdg() {
        assert_eq!(
            detect_display_server("linux", None, Some("wayland-0"), None),
            DisplayServer::Wayland
        );
    }

    #[test]
    fn detect_x11_via_xdg_or_display() {
        assert_eq!(
            detect_display_server("linux", Some("x11"), None, Some(":0")),
            DisplayServer::X11
        );
        assert_eq!(
            detect_display_server("linux", None, None, Some(":1")),
            DisplayServer::X11
        );
    }

    #[test]
    fn detect_headless_when_no_display_vars() {
        assert_eq!(
            detect_display_server("linux", None, None, None),
            DisplayServer::Headless
        );
        assert_eq!(
            detect_display_server("linux", Some(""), Some("  "), Some("")),
            DisplayServer::Headless
        );
    }

    #[test]
    fn detect_windows_and_macos_regardless_of_env() {
        assert_eq!(
            detect_display_server("windows", Some("wayland"), Some("wayland-0"), None),
            DisplayServer::Windows
        );
        assert_eq!(
            detect_display_server("macos", None, None, Some(":0")),
            DisplayServer::MacOS
        );
    }

    #[test]
    fn parse_ubuntu_os_release() {
        let sample = r#"
PRETTY_NAME="Ubuntu 26.04 LTS"
NAME="Ubuntu"
VERSION_ID="26.04"
ID=ubuntu
"#;
        let info = parse_os_release(sample);
        assert_eq!(info.pretty_name.as_deref(), Some("Ubuntu 26.04 LTS"));
        assert_eq!(info.id.as_deref(), Some("ubuntu"));
        assert_eq!(info.version_id.as_deref(), Some("26.04"));
    }

    #[test]
    fn healthy_windows_or_x11_produces_no_warnings() {
        let mut status = PlatformStatus {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            distro_name: Some("Ubuntu 24.04 LTS".to_string()),
            distro_version: Some("24.04".to_string()),
            desktop_env: Some("ubuntu:GNOME".to_string()),
            session_type: "x11".to_string(),
            has_xwayland: false,
            tray: FeatureCapability::available(),
            global_hotkeys: FeatureCapability::available(),
            auto_paste: FeatureCapability::available(),
            overlay: FeatureCapability::available(),
            active_app_detection: FeatureCapability::available(),
            warnings: Vec::new(),
            log_path: None,
        };
        status.rebuild_warnings();
        assert!(status.warnings.is_empty());
    }

    #[test]
    fn degraded_tray_and_wayland_produce_targeted_warnings() {
        let mut status = PlatformStatus {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            distro_name: Some("Ubuntu 26.04 LTS".to_string()),
            distro_version: Some("26.04".to_string()),
            desktop_env: Some("ubuntu:GNOME".to_string()),
            session_type: "wayland".to_string(),
            has_xwayland: true,
            tray: FeatureCapability::unavailable("libayatana-appindicator3 ausente"),
            global_hotkeys: FeatureCapability::partial("XWayland parcial"),
            auto_paste: FeatureCapability::partial("Clipboard only"),
            overlay: FeatureCapability::partial("Compositor placement"),
            active_app_detection: FeatureCapability::unavailable("Wayland"),
            warnings: Vec::new(),
            log_path: None,
        };
        status.rebuild_warnings();
        assert_eq!(status.warnings.len(), 2);
        assert!(status.warnings.iter().any(|w| w.code == "wayland_limitations"));
        assert!(status.warnings.iter().any(|w| w.code == "tray_unavailable"));
    }

    #[test]
    fn overlay_unavailable_on_x11_produces_overlay_warning_without_crashing() {
        let mut status = PlatformStatus {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            distro_name: Some("Ubuntu 24.04 LTS".to_string()),
            distro_version: Some("24.04".to_string()),
            desktop_env: Some("ubuntu:GNOME".to_string()),
            session_type: "x11".to_string(),
            has_xwayland: false,
            tray: FeatureCapability::available(),
            global_hotkeys: FeatureCapability::available(),
            auto_paste: FeatureCapability::available(),
            overlay: FeatureCapability::unavailable("janela overlay ausente"),
            active_app_detection: FeatureCapability::available(),
            warnings: Vec::new(),
            log_path: None,
        };
        status.rebuild_warnings();
        assert_eq!(status.warnings.len(), 1);
        assert_eq!(status.warnings[0].code, "overlay_unavailable");
    }
}
