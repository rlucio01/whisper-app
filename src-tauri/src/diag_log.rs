//! Sistema de logs diagnósticos estruturados e seguros para privacidade.
//!
//! Grava eventos de ciclo de vida e erros de subsistemas (OS, sessão gráfica,
//! tray, overlay, atalhos, serviços de background e bibliotecas nativas) em
//! `<app_data_dir>/app.log` e no `stderr`.
//!
//! ## Privacidade
//!
//! Este módulo NUNCA deve receber nem gravar conteúdo transcrito, prompts,
//! saídas de LLM, chaves de API, títulos de janelas ou dados pessoais.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MB antes de rotacionar

static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();
static LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock() -> &'static Mutex<()> {
    LOG_LOCK.get_or_init(|| Mutex::new(()))
}

/// Resolve a pasta padrão de logs/crash antes mesmo do Tauri `AppHandle` existir
/// (usada no `install_panic_hook()` bem no início de `run()`).
pub fn default_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join("com.rlucio.whisperapp"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|p| {
                PathBuf::from(p)
                    .join("Library")
                    .join("Application Support")
                    .join("com.rlucio.whisperapp")
            })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("com.rlucio.whisperapp"));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return Some(
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("com.rlucio.whisperapp"),
            );
        }
        Some(std::env::temp_dir().join("com.rlucio.whisperapp"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        Some(std::env::temp_dir().join("com.rlucio.whisperapp"))
    }
}

/// Inicializa o diretório de logs com o `app_data_dir` resolvido pelo Tauri.
pub fn init(dir: PathBuf) {
    let _ = fs::create_dir_all(&dir);
    let _ = LOG_DIR.set(dir.clone());
    rotate_if_needed(&dir.join("app.log"));
}

/// Retorna o caminho completo do `app.log` ativo, se inicializado.
pub fn log_file_path() -> Option<PathBuf> {
    LOG_DIR
        .get()
        .cloned()
        .or_else(default_data_dir)
        .map(|d| d.join("app.log"))
}

pub fn info(component: &str, message: &str) {
    write_entry("INFO", component, message);
}

pub fn warn(component: &str, message: &str) {
    write_entry("WARN", component, message);
}

pub fn error(component: &str, message: &str) {
    write_entry("ERROR", component, message);
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn rotate_if_needed(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() >= MAX_LOG_BYTES {
        let backup = path.with_extension("log.1");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(path, backup);
    }
}

fn write_entry(level: &str, component: &str, message: &str) {
    let ts = unix_timestamp_secs();
    let line = format!("[{ts}] [{level}] [{component}] {message}");
    eprintln!("{line}");

    let Some(path) = log_file_path() else {
        return;
    };
    let Ok(_guard) = lock().lock() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    rotate_if_needed(&path);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_data_dir_resolves_to_whisperapp_folder() {
        if let Some(dir) = default_data_dir() {
            let name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
            assert_eq!(name, "com.rlucio.whisperapp");
        }
    }
}
