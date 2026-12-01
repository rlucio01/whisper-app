//! Comandos Tauri chamáveis do frontend React via `invoke("nome", args)`.
//!
//! Esses são a "ponte" entre a UI (JS/TS) e a lógica Rust. Cada `#[tauri::command]`
//! vira uma função async no lado JS.
//!
//! Convenção: erros são retornados como `String` (não `anyhow::Error`) porque
//! só tipos serializáveis atravessam a ponte JSON pra o JS.

use tauri::{AppHandle, Emitter, Runtime, State};
use tauri_plugin_autostart::ManagerExt;

use crate::audio;
use crate::config::{self, AppConfig, SharedConfig, WhisperModel};
use crate::history::{self, HistoryEntry};
use crate::hotkey;
use crate::insert;
use crate::models::{self, ModelStatus};

/// Retorna a versão do app (de `tauri.conf.json`), pra exibir na UI e
/// facilitar identificar qual build está rodando.
#[tauri::command]
pub fn get_app_version<R: Runtime>(app: AppHandle<R>) -> String {
    app.package_info().version.to_string()
}

/// Retorna o config atual (do state em memória, não relê do disco).
///
/// Usado pela tela de settings para popular os campos com os valores salvos.
#[tauri::command]
pub fn get_config(state: State<'_, SharedConfig>) -> Result<AppConfig, String> {
    let guard = state
        .lock()
        .map_err(|_| "config mutex envenenado".to_string())?;
    Ok(guard.clone())
}

/// Salva um novo config: persiste no disco E atualiza o state em memória.
/// A mudança pega imediatamente — a próxima chamada de LLM já usa o novo.
///
/// Se algum dos dois atalhos (push-to-talk ou hands-free) mudou, também
/// re-registra os atalhos globais. Se alguma combinação for inválida,
/// retornamos erro ANTES de salvar/re-registrar — os atalhos anteriores
/// continuam ativos e nada é persistido.
#[tauri::command]
pub fn save_config<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, SharedConfig>,
    new_config: AppConfig,
) -> Result<(), String> {
    // Descobre se algum atalho mudou (só re-registra se necessário — evita
    // blip nos atalhos ativos quando o usuário só mexeu em outros campos).
    let hotkeys_changed = {
        let guard = state
            .lock()
            .map_err(|_| "config mutex envenenado".to_string())?;
        guard.hotkey.trim() != new_config.hotkey.trim()
            || guard.hands_free_hotkey.trim() != new_config.hands_free_hotkey.trim()
            || guard.repaste_hotkey.trim() != new_config.repaste_hotkey.trim()
            || guard.secondary_hotkey.trim() != new_config.secondary_hotkey.trim()
            || guard.translate_toggle_hotkey.trim() != new_config.translate_toggle_hotkey.trim()
    };

    if hotkeys_changed {
        // Valida + re-registra os dois. Se falhar, retorna e nada mais é feito.
        hotkey::sync(&app, &new_config)?;
    }

    // Primeiro salva no disco. Se falhar, não atualizamos o state em memória —
    // assim os dois ficam consistentes.
    config::save(&app, &new_config).map_err(|e| format!("{:#}", e))?;

    // Só o necessário pro evento abaixo — evita clonar o `AppConfig` inteiro
    // (chaves de API incluídas) só pra isso.
    let overlay_for_event = new_config.overlay.clone();
    let translation_enabled = new_config.translate.enabled;

    let mut guard = state
        .lock()
        .map_err(|_| "config mutex envenenado".to_string())?;
    *guard = new_config;
    drop(guard);

    crate::set_translation_tray_checked(&app, translation_enabled);

    // A janela do overlay já está carregada (só escondida) desde o boot, e
    // lê a config uma vez no mount — sem isso, mudar opacidade/cor em
    // settings só valeria depois de reiniciar o app.
    let _ = app.emit("config-updated", overlay_for_event);
    Ok(())
}

/// Pausa o atalho global. A UI de settings chama isso ao entrar em modo de
/// captura de tecla — evita que apertar o atalho atual (ex: F9) dispare a
/// gravação enquanto o usuário está configurando o novo.
#[tauri::command]
pub fn pause_hotkey<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    hotkey::pause(&app)
}

/// Restaura o atalho para o que está salvo no config (o valor pré-captura).
/// Complementa `pause_hotkey` — chamado ao sair do modo de captura.
#[tauri::command]
pub fn resume_hotkey<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    hotkey::resume(&app)
}

/// Lista todos os modelos suportados com status (baixado ou não, tamanho).
#[tauri::command]
pub fn list_whisper_models<R: Runtime>(app: AppHandle<R>) -> Result<Vec<ModelStatus>, String> {
    models::list_status(&app).map_err(|e| format!("{:#}", e))
}

/// Dispara download de um modelo em background. Retorna imediatamente;
/// o progresso vem via eventos `model-download-progress` / `-complete` / `-error`.
#[tauri::command]
pub fn download_whisper_model<R: Runtime>(app: AppHandle<R>, name: String) -> Result<(), String> {
    let m = WhisperModel::from_slug(&name)
        .ok_or_else(|| format!("modelo desconhecido: {}", name))?;
    if m == WhisperModel::ParakeetV3 {
        return crate::parakeet::spawn_download(app).map_err(|e| format!("{:#}", e));
    }
    models::spawn_download(app, m);
    Ok(())
}

/// Apaga o arquivo de um modelo baixado. Usado se o usuário quer liberar disco.
#[tauri::command]
pub fn delete_whisper_model<R: Runtime>(app: AppHandle<R>, name: String) -> Result<(), String> {
    let m = WhisperModel::from_slug(&name)
        .ok_or_else(|| format!("modelo desconhecido: {}", name))?;
    if m == WhisperModel::ParakeetV3 {
        return crate::parakeet::delete_parakeet_model(&app).map_err(|e| format!("{:#}", e));
    }
    models::delete(&app, m).map_err(|e| format!("{:#}", e))
}

/// Retorna se o app está atualmente registrado para iniciar com o SO.
/// Consulta o registro do SO (não o config em memória) — assim se o usuário
/// removeu manualmente pelo Task Manager do Windows, a UI reflete a verdade.
#[tauri::command]
pub fn is_autostart_enabled<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    app.autolaunch()
        .is_enabled()
        .map_err(|e| format!("{:#}", e))
}

/// Ativa ou desativa o autostart. Escreve no registro do SO diretamente
/// (não passa pelo config JSON — o plugin já persiste).
#[tauri::command]
pub fn set_autostart<R: Runtime>(app: AppHandle<R>, enable: bool) -> Result<(), String> {
    let mgr = app.autolaunch();
    if enable {
        mgr.enable().map_err(|e| format!("{:#}", e))
    } else {
        mgr.disable().map_err(|e| format!("{:#}", e))
    }
}

/// Retorna as capacidades de plataforma e avisos de compatibilidade Linux/Wayland/X11.
#[tauri::command]
pub fn get_platform_status(
    state: State<'_, crate::platform::SharedPlatformStatus>,
) -> Result<crate::platform::PlatformStatus, String> {
    let guard = state
        .lock()
        .map_err(|_| "platform status mutex envenenado".to_string())?;
    Ok(guard.clone())
}

/// Abre a pasta onde ficam os logs diagnósticos (`app.log`, `crash.log`).
#[tauri::command]
pub fn open_logs_folder() -> Result<(), String> {
    let path = crate::diag_log::log_file_path()
        .ok_or_else(|| "pasta de logs indisponível".to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "caminho de logs sem diretório pai".to_string())?;
    let _ = std::fs::create_dir_all(parent);
    tauri_plugin_opener::open_path(parent, None::<&str>).map_err(|e| format!("{:#}", e))?;
    Ok(())
}

/// Abre o file explorer na pasta que contém o `config.json`.
/// Útil para o usuário conferir onde os dados estão salvos.
#[tauri::command]
pub fn open_config_folder<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let path = config::config_file_path(&app).map_err(|e| format!("{:#}", e))?;
    let parent = path.parent().ok_or_else(|| "path sem pai".to_string())?;

    // Usa o plugin `opener` (já registrado em `lib.rs`) para abrir no
    // gerenciador de arquivos padrão do SO.
    tauri_plugin_opener::open_path(parent, None::<&str>).map_err(|e| format!("{:#}", e))?;
    Ok(())
}

/// Abre o file explorer diretamente na pasta onde os modelos do Whisper ficam salvos.
#[tauri::command]
pub fn open_models_folder<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let dir = models::models_dir(&app).map_err(|e| format!("{:#}", e))?;
    tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| format!("{:#}", e))?;
    Ok(())
}

/// Importa um arquivo de modelo (.bin) do disco diretamente para o Whisper App.
#[tauri::command]
pub fn import_whisper_model<R: Runtime>(
    app: AppHandle<R>,
    name: String,
    source_path: String,
) -> Result<(), String> {
    let m = WhisperModel::from_slug(&name)
        .ok_or_else(|| format!("modelo desconhecido: {}", name))?;
    if m == WhisperModel::ParakeetV3 {
        return Err("O modelo Parakeet-TDT v3 é composto por múltiplos arquivos ONNX. Use o botão Baixar para instalá-lo.".to_string());
    }
    let path = std::path::PathBuf::from(source_path.trim());
    models::import_model(&app, m, &path).map_err(|e| format!("{:#}", e))
}

/// Dispara uma prévia temporária da barra flutuante (overlay) para testar visibilidade na tela.
#[tauri::command]
pub fn test_overlay<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::visual::preview_overlay(&app);
    Ok(())
}

/// Lista os microfones disponíveis, pro dropdown de escolha em settings.
#[tauri::command]
pub fn list_microphones() -> Result<Vec<String>, String> {
    audio::list_devices().map_err(|e| format!("{:#}", e))
}

/// Lista o histórico de ditados, mais recente primeiro.
#[tauri::command]
pub fn get_history<R: Runtime>(app: AppHandle<R>) -> Result<Vec<HistoryEntry>, String> {
    history::list(&app).map_err(|e| format!("{:#}", e))
}

/// Apaga uma entrada específica do histórico pelo ID.
#[tauri::command]
pub fn delete_history_entry<R: Runtime>(app: AppHandle<R>, id: i64) -> Result<(), String> {
    history::delete(&app, id).map_err(|e| format!("{:#}", e))
}

/// Apaga todo o histórico de ditados.
#[tauri::command]
pub fn clear_history<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    history::clear(&app).map_err(|e| format!("{:#}", e))
}

/// Recola um texto do histórico no app ativo (mesma mecânica de colagem do
/// pipeline normal — clipboard + Ctrl/Cmd+V). Usado pelo botão "colar de
/// novo" em cada entrada do histórico.
#[tauri::command]
pub fn repaste_text<R: Runtime>(app: AppHandle<R>, text: String) -> Result<(), String> {
    match insert::paste_text_with_app(Some(&app), &text, None).map_err(|e| format!("{:#}", e))? {
        insert::PasteOutcome::Pasted => {
            let _ = app.emit("text-inserted", ());
        }
        insert::PasteOutcome::CopiedOnly { reason } => {
            let _ = app.emit("text-copied-only", reason);
        }
    }
    Ok(())
}

/// Cancela a gravação em curso sem transcrever nem colar nada. Usado pelo
/// botão ✕ do painel de hover do overlay.
#[tauri::command]
pub fn cancel_recording<R: Runtime>(app: AppHandle<R>) {
    hotkey::cancel_recording(&app);
}

/// Finaliza a gravação em curso agora, como se o atalho tivesse sido
/// solto/tocado de novo — segue o pipeline normal (transcrição → LLM →
/// colar). Usado pelo botão ✓ do painel de hover do overlay.
#[tauri::command]
pub fn confirm_recording<R: Runtime>(app: AppHandle<R>) {
    hotkey::end_recording(&app);
}

/// Inicia a gravação (acionamento manual da interface ou via atalho local).
#[tauri::command]
pub fn start_recording<R: Runtime>(app: AppHandle<R>) {
    hotkey::begin_recording(&app);
}

/// Finaliza a gravação e prossegue para transcrição.
#[tauri::command]
pub fn stop_recording<R: Runtime>(app: AppHandle<R>) {
    hotkey::end_recording(&app);
}

/// Alterna entre gravar e parar (hands-free).
#[tauri::command]
pub fn toggle_recording<R: Runtime>(app: AppHandle<R>) {
    hotkey::toggle_recording(&app);
}

/// Atualiza o sinalizador visual de update no ícone do System Tray
/// (badge laranja + tooltip informativo + atalho no menu de contexto).
#[tauri::command]
pub fn set_tray_update_available<R: Runtime>(
    app: AppHandle<R>,
    version: Option<String>,
) -> Result<(), String> {
    crate::update_tray_status(&app, version.as_deref())
        .map_err(|e| format!("falha ao atualizar indicador da bandeja: {:#}", e))
}

/// Retorna o relatório de hardware e GPUs detectadas no computador.
#[tauri::command]
pub fn get_hardware_info() -> crate::hardware::HardwareReport {
    crate::hardware::detect_hardware()
}

/// Executa um teste rápido de inferência no modelo local atual e retorna métricas de velocidade.
#[tauri::command]
pub async fn run_benchmark<R: Runtime>(
    app: AppHandle<R>,
    device: Option<String>,
) -> Result<crate::transcription::BenchmarkResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::transcription::run_local_benchmark(&app, device.as_deref())
    })
    .await
    .map_err(|e| format!("tarefa bloqueada cancelada: {:#}", e))?
    .map_err(|e| format!("{:#}", e))
}

/// Retorna o relatório de métricas de consumo e limites para um provedor (ex: "groq" ou "openai").
#[tauri::command]
pub fn get_api_usage(
    state: State<'_, crate::usage::SharedUsage>,
    provider: Option<String>,
) -> Result<crate::usage::UsageReport, String> {
    let guard = state
        .lock()
        .map_err(|_| "usage mutex envenenado".to_string())?;
    let prov = provider.unwrap_or_else(|| "groq".to_string());
    Ok(guard.get_report(&prov))
}

/// Zera o histórico de consumo acumulado no app.
#[tauri::command]
pub fn clear_api_usage(state: State<'_, crate::usage::SharedUsage>) -> Result<(), String> {
    let mut guard = state
        .lock()
        .map_err(|_| "usage mutex envenenado".to_string())?;
    guard.clear().map_err(|e| format!("{:#}", e))
}

/// Retorna o status do módulo de aceleração por GPU (CUDA).
#[tauri::command]
pub fn get_gpu_runtime_status<R: Runtime>(
    app: AppHandle<R>,
) -> crate::gpu_runtime::GpuRuntimeStatus {
    crate::gpu_runtime::get_status(&app)
}

/// Dispara o download e instalação do pacote oficial do runtime CUDA.
#[tauri::command]
pub fn download_gpu_runtime<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::gpu_runtime::spawn_download(app).map_err(|e| format!("{:#}", e))
}

/// Apaga os arquivos do runtime CUDA para liberar espaço.
#[tauri::command]
pub fn delete_gpu_runtime<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::gpu_runtime::delete_gpu_runtime(&app).map_err(|e| format!("{:#}", e))
}

/// Retorna a lista de palavras mais frequentes registradas pelo rastreador de ditado.
#[tauri::command]
pub fn get_frequent_words<R: Runtime>(
    app: AppHandle<R>,
    limit: Option<usize>,
) -> Vec<(String, u32)> {
    crate::dictionary::get_top_frequent_words(&app, limit.unwrap_or(30))
}

/// Limpa o histórico do rastreador de frequência de palavras.
#[tauri::command]
pub fn clear_frequent_words<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::dictionary::clear_frequencies(&app).map_err(|e| format!("{:#}", e))
}

/// Alterna a tradução automática (usado via UI ou evento).
#[tauri::command]
pub fn toggle_translation<R: Runtime>(app: AppHandle<R>) {
    crate::toggle_translation(&app);
}

/// Abre uma caixa de diálogo nativa do Windows para seleção de arquivo de áudio ou vídeo.
#[tauri::command]
pub async fn pick_audio_file() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            // Usa codificação Hexadecimal para a saída do PowerShell para evitar corrupção
            // de acentos (á, é, ã, ç), caracteres especiais e emojis (ex: 🛜) pelo code-page OEM do console
            let ps_script = r#"[System.Reflection.Assembly]::LoadWithPartialName('System.Windows.Forms') | Out-Null; $dlg = New-Object System.Windows.Forms.OpenFileDialog; $dlg.Filter = 'Todos os Arquivos de Midia (*.mp3;*.ogg;*.opus;*.wav;*.flac;*.m4a;*.aac;*.wma;*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.m4v)|*.mp3;*.ogg;*.opus;*.wav;*.flac;*.m4a;*.aac;*.wma;*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.m4v|Arquivos de Video (*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.m4v)|*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.m4v|Arquivos de Audio (*.mp3;*.ogg;*.opus;*.wav;*.flac;*.m4a;*.aac;*.wma)|*.mp3;*.ogg;*.opus;*.wav;*.flac;*.m4a;*.aac;*.wma|Todos os Arquivos (*.*)|*.*'; $dlg.Title = 'Selecionar Arquivo de Audio ou Video'; if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { $bytes = [System.Text.Encoding]::UTF8.GetBytes($dlg.FileName); [Console]::Write(([BitConverter]::ToString($bytes) -replace '-')) }"#;
            let output = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
                .creation_flags(0x08000000)
                .output()
                .map_err(|e| format!("Falha ao invocar diálogo de arquivo: {e}"))?;

            let hex_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if hex_str.is_empty() {
                Ok(None)
            } else {
                let bytes: Vec<u8> = (0..hex_str.len())
                    .step_by(2)
                    .filter_map(|i| {
                        if i + 2 <= hex_str.len() {
                            u8::from_str_radix(&hex_str[i..i + 2], 16).ok()
                        } else {
                            None
                        }
                    })
                    .collect();
                let path_str = String::from_utf8(bytes)
                    .map_err(|e| format!("Codificação UTF-8 inválida no caminho: {e}"))?;
                Ok(Some(path_str))
            }
        }
        #[cfg(target_os = "macos")]
        {
            let script = r#"POSIX path of (choose file of type {"public.audio", "public.movie", "mp3", "wav", "m4a", "ogg", "opus", "flac", "aac", "wma", "mp4", "mov", "mkv", "webm", "avi", "m4v"} with prompt "Selecionar Arquivo de Audio ou Video")"#;
            let output = std::process::Command::new("osascript")
                .args(["-e", script])
                .output()
                .map_err(|e| format!("Falha ao invocar diálogo no macOS: {e}"))?;

            let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if path_str.is_empty() {
                Ok(None)
            } else {
                Ok(Some(path_str))
            }
        }
        #[cfg(target_os = "linux")]
        {
            let zenity_res = std::process::Command::new("zenity")
                .args(["--file-selection", "--title=Selecionar Arquivo de Audio ou Video", "--file-filter=Midia | *.mp3 *.ogg *.opus *.wav *.flac *.m4a *.aac *.wma *.mp4 *.mkv *.webm *.mov *.avi *.flv *.m4v"])
                .output();
            if let Ok(output) = zenity_res {
                if output.status.success() {
                    let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if !path_str.is_empty() {
                        return Ok(Some(path_str));
                    }
                }
            }

            let kdialog_res = std::process::Command::new("kdialog")
                .args(["--getopenfilename", ".", "*.mp3 *.ogg *.opus *.wav *.flac *.m4a *.aac *.wma *.mp4 *.mkv *.webm *.mov *.avi *.flv *.m4v"])
                .output();
            if let Ok(output) = kdialog_res {
                if output.status.success() {
                    let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if !path_str.is_empty() {
                        return Ok(Some(path_str));
                    }
                }
            }

            Ok(None)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            Ok(None)
        }
    })
    .await
    .map_err(|e| format!("Falha na tarefa de diálogo: {e}"))?
}

/// Transcreve um arquivo de áudio ou vídeo (MP3, OGG, WAV, FLAC, M4A, MP4, MKV, etc.) em thread de background.
#[tauri::command]
pub async fn transcribe_audio_file<R: Runtime>(
    app: AppHandle<R>,
    file_path: String,
    engine: Option<String>,
) -> Result<crate::transcription::TranscriptionFileResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = std::path::PathBuf::from(file_path.trim());
        if engine.as_deref() == Some("parakeet") {
            crate::parakeet::transcribe_parakeet(&app, &path).map_err(|e| format!("{:#}", e))
        } else {
            crate::transcription::transcribe_file_standalone(&app, &path).map_err(|e| format!("{:#}", e))
        }
    })
    .await
    .map_err(|e| format!("tarefa assíncrona falhou: {:#}", e))?
}

/// Transcreve um vídeo ou áudio diretamente de um link da web (YouTube, TikTok, Instagram, etc.).
#[tauri::command]
pub async fn transcribe_media_url<R: Runtime>(
    app: AppHandle<R>,
    url: String,
    engine: Option<String>,
) -> Result<crate::transcription::TranscriptionFileResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let clean_url = url.trim();
        if clean_url.is_empty() {
            return Err("URL não informada".to_string());
        }

        // 1. Download do fluxo de áudio via yt-dlp
        let downloaded_file = crate::media_download::download_audio_from_url(&app, clean_url)
            .map_err(|e| format!("Falha ao extrair áudio da URL: {:#}", e))?;

        // 2. Transcrição do arquivo de áudio extraído
        let result = if engine.as_deref() == Some("parakeet") {
            crate::parakeet::transcribe_parakeet(&app, &downloaded_file)
                .map_err(|e| format!("{:#}", e))
        } else {
            crate::transcription::transcribe_file_standalone(&app, &downloaded_file)
                .map_err(|e| format!("{:#}", e))
        };

        // 3. Limpeza do arquivo e pasta temporária
        if let Some(parent) = downloaded_file.parent() {
            let _ = std::fs::remove_dir_all(parent);
        } else {
            let _ = std::fs::remove_file(&downloaded_file);
        }

        result
    })
    .await
    .map_err(|e| format!("tarefa assíncrona falhou: {:#}", e))?
}

/// Consulta o status e a versão do yt-dlp para download de mídias online.
#[tauri::command]
pub fn check_media_downloader<R: Runtime>(
    app: AppHandle<R>,
) -> Result<crate::media_download::DownloaderStatus, String> {
    Ok(crate::media_download::get_downloader_status(&app))
}

/// Baixa e instala o executável oficial do yt-dlp se ainda não estiver presente.
#[tauri::command]
pub async fn install_media_downloader<R: Runtime>(
    app: AppHandle<R>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::media_download::install_yt_dlp(&app)
            .map(|p| p.to_string_lossy().to_string())
            .map_err(|e| format!("{:#}", e))
    })
    .await
    .map_err(|e| format!("tarefa assíncrona falhou: {:#}", e))?
}

/// Inicia a gravação ao vivo de uma reunião.
#[tauri::command]
pub fn start_meeting_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::meeting::start_meeting_recording(&app).map_err(|e| format!("{:#}", e))
}

/// Finaliza a gravação ao vivo de uma reunião e retorna o caminho do arquivo WAV gerado.
#[tauri::command]
pub fn stop_meeting_recording<R: Runtime>(app: AppHandle<R>) -> Result<String, String> {
    crate::meeting::stop_meeting_recording(&app)
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| format!("{:#}", e))
}

/// Cancela a gravação da reunião descartando o áudio capturado.
#[tauri::command]
pub fn cancel_meeting_recording<R: Runtime>(app: AppHandle<R>) {
    crate::meeting::cancel_meeting_recording(&app);
}

/// Processa um áudio de reunião gerando transcrição, diarização por orador e ata com ações.
#[tauri::command]
pub async fn process_meeting<R: Runtime>(
    app: AppHandle<R>,
    audio_path: String,
    context_hint: Option<String>,
    engine: Option<String>,
) -> Result<crate::meeting::MeetingMinutes, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = std::path::PathBuf::from(audio_path.trim());
        crate::meeting::process_meeting_audio(&app, &path, context_hint.as_deref(), engine.as_deref())
    })
    .await
    .map_err(|e| format!("tarefa de processamento de reunião cancelada: {:#}", e))?
    .map_err(|e| format!("{:#}", e))
}

/// Processa uma reunião a partir de uma URL web (YouTube, Teams, Zoom, Drive, etc.), extrai áudio e gera ata com oradores.
#[tauri::command]
pub async fn process_meeting_url<R: Runtime>(
    app: AppHandle<R>,
    url: String,
    context_hint: Option<String>,
    engine: Option<String>,
) -> Result<crate::meeting::MeetingMinutes, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let clean_url = url.trim();
        if clean_url.is_empty() {
            return Err("URL da reunião não informada".to_string());
        }

        let _ = app.emit("meeting-status", "Extraindo áudio da URL da reunião...");

        // 1. Download do áudio via yt-dlp
        let downloaded_file = crate::media_download::download_audio_from_url(&app, clean_url)
            .map_err(|e| format!("Falha ao extrair áudio da URL: {:#}", e))?;

        // 2. Processa o áudio extraído como reunião
        let minutes_res = crate::meeting::process_meeting_audio(
            &app,
            &downloaded_file,
            context_hint.as_deref(),
            engine.as_deref(),
        );

        // 3. Limpeza do arquivo e pasta temporária
        if let Some(parent) = downloaded_file.parent() {
            let _ = std::fs::remove_dir_all(parent);
        } else {
            let _ = std::fs::remove_file(&downloaded_file);
        }

        minutes_res.map_err(|e| format!("{:#}", e))
    })
    .await
    .map_err(|e| format!("tarefa assíncrona falhou: {:#}", e))?
}

/// Retorna o status do modelo e runtime NVIDIA Parakeet-TDT 0.6B v3.
#[tauri::command]
pub fn get_parakeet_status<R: Runtime>(
    app: AppHandle<R>,
) -> crate::parakeet::ParakeetStatus {
    crate::parakeet::get_status(&app)
}

/// Dispara o download e instalação em background do Parakeet-TDT v3 e sherpa-onnx.
#[tauri::command]
pub fn download_parakeet_model<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::parakeet::spawn_download(app).map_err(|e| format!("{:#}", e))
}

/// Exclui os arquivos do modelo Parakeet-TDT para liberar espaço.
#[tauri::command]
pub fn delete_parakeet_model<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    crate::parakeet::delete_parakeet_model(&app).map_err(|e| format!("{:#}", e))
}

/// Lista todas as atas de reuniões salvas.
#[tauri::command]
pub fn get_meetings<R: Runtime>(app: AppHandle<R>) -> Result<Vec<crate::meeting::MeetingMinutes>, String> {
    crate::meeting::load_all_meetings(&app).map_err(|e| format!("{:#}", e))
}

/// Exclui uma ata de reunião.
#[tauri::command]
pub fn delete_meeting<R: Runtime>(app: AppHandle<R>, id: String) -> Result<(), String> {
    crate::meeting::delete_meeting(&app, &id).map_err(|e| format!("{:#}", e))
}

/// Alterna o status de concluído de um item de ação de uma reunião.
#[tauri::command]
pub fn set_meeting_action_done<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    action_idx: usize,
    done: bool,
) -> Result<(), String> {
    crate::meeting::set_action_item_done(&app, &meeting_id, action_idx, done).map_err(|e| format!("{:#}", e))
}

/// Reprocessa uma ata de reunião existente aplicando novo contexto e identificação de oradores com IA.
#[tauri::command]
pub async fn reprocess_meeting<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    context_hint: Option<String>,
) -> Result<crate::meeting::MeetingMinutes, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::meeting::reprocess_meeting_transcript(&app, id.trim(), context_hint.as_deref())
    })
    .await
    .map_err(|e| format!("tarefa cancelada: {:#}", e))?
    .map_err(|e| format!("{:#}", e))
}

/// Testa a conectividade e validade de uma chave de API para o provedor selecionado.
#[tauri::command]
pub async fn test_api_key(provider: String, api_key: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::llm::test_api_key_connection(&provider, &api_key)
    })
    .await
    .map_err(|e| format!("Tarefa de teste cancelada: {e}"))?
    .map_err(|e| format!("{:#}", e))
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WaylandPasteAuthResponse {
    pub authorized: bool,
    pub method: String,
    pub message: String,
}

/// Solicita autorização interativa do portal RemoteDesktop no Linux Wayland
/// para habilitar Ctrl+V automático e salvar o restore_token no config.
#[tauri::command]
pub async fn authorize_wayland_paste<R: Runtime>(
    app: AppHandle<R>,
) -> Result<WaylandPasteAuthResponse, String> {
    #[cfg(target_os = "linux")]
    {
        let res = tauri::async_runtime::spawn_blocking(move || {
            crate::wayland_paste::authorize_interactive(&app)
        })
        .await
        .map_err(|e| format!("Tarefa cancelada: {e}"))??;
        return Ok(WaylandPasteAuthResponse {
            authorized: res.authorized,
            method: res.method,
            message: res.message,
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        Ok(WaylandPasteAuthResponse {
            authorized: false,
            method: "unsupported".to_string(),
            message: "Portal Wayland aplica-se apenas ao Linux Wayland.".to_string(),
        })
    }
}

/// Configura ou abre o diálogo nativo do portal GlobalShortcuts no Linux Wayland.
#[tauri::command]
pub async fn configure_wayland_shortcuts<R: Runtime>(
    app: AppHandle<R>,
) -> Result<String, String> {
    #[cfg(target_os = "linux")]
    {
        use tauri::Manager;
        let cfg = app
            .try_state::<SharedConfig>()
            .and_then(|s| s.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        return tauri::async_runtime::spawn_blocking(move || {
            crate::wayland_shortcuts::configure_interactive(&app, &cfg)
        })
        .await
        .map_err(|e| format!("Tarefa cancelada: {e}"))?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        Err("Portal GlobalShortcuts aplica-se apenas ao Linux Wayland.".to_string())
    }
}

/// Retorna o status atual do listener opt-in `/dev/input` (evdev) no Linux.
#[tauri::command]
pub fn get_linux_evdev_status() -> crate::modkey::LinuxEvdevStatus {
    crate::modkey::linux_evdev_status()
}


