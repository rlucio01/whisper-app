// Entry point da lógica Rust do app.
//
// Responsabilidades desta função:
//   1. Registrar os plugins Tauri (opener, global-shortcut).
//   2. Carregar o config do disco e guardar como state (compartilhado).
//   3. Subir os serviços de background (áudio + transcrição + LLM).
//   4. Criar o ícone na bandeja do sistema com menu (Mostrar / Sair).
//   5. Interceptar o "fechar janela" para esconder no tray em vez de sair —
//      o app precisa continuar rodando em background para o hotkey funcionar.
//   6. Registrar o atalho global (F9 push-to-talk).

mod active_app;
mod audio;
pub mod audio_decode;
mod commands;
mod config;
mod diag_log;
mod hardware;
mod history;
mod hotkey;
mod insert;
mod llm;
mod modkey;
mod models;
mod platform;
mod sound;
mod system_audio;
mod transcription;
mod usage;
mod visual;
mod gpu_runtime;
pub mod dictionary;
pub mod meeting;
pub mod media_download;
pub mod parakeet;
#[cfg(target_os = "windows")]
mod parakeet_ffi;
mod wayland_paste;
mod wayland_shortcuts;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, WindowEvent,
};
use tauri_plugin_autostart::ManagerExt;

/// Indica se o ícone na bandeja do sistema foi criado com sucesso nesta sessão.
#[derive(Clone)]
struct TrayAvailable(Arc<AtomicBool>);

/// Mantém uma referência ao item de tradução do tray para que alterações
/// feitas tanto pelo menu quanto pela tela de Configurações atualizem a marca.
#[derive(Clone)]
struct TranslationTrayItem(Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>>);

/// Decide se a janela principal deve ficar visível no boot: se `start_minimized`
/// estiver ativo mas o tray falhou, mostramos a janela para o usuário não ficar
/// sem acesso ao app.
fn should_show_main_on_boot(start_minimized: bool, tray_available: bool) -> bool {
    !start_minimized || !tray_available
}

/// Decide se fechar a janela principal deve esconder pro tray em vez de encerrar.
fn should_hide_main_on_close(tray_available: bool) -> bool {
    tray_available
}

/// Grava panics em `crash.log` (pasta de dados do app) e no `stderr` antes do
/// processo morrer. Sem isso, um panic em qualquer thread — incluindo o
/// `setup()` — é invisível: o binário roda com `panic = "abort"` (ver
/// Cargo.toml), então o processo inteiro some sem deixar rastro nenhum.
fn install_panic_hook() {
    let log_dir = diag_log::default_data_dir();
    std::panic::set_hook(Box::new(move |info| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        eprintln!("[PANIC] [{now}] {info}");
        let Some(dir) = &log_dir else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("crash.log"))
        {
            use std::io::Write;
            let _ = writeln!(f, "[{now}] {info}");
        }
    }));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliAction {
    ToggleRecord,
    StartRecord,
    StopRecord,
    Repaste,
    ToggleTranslation,
    ShowWindow,
}

/// Interpreta flags de linha de comando enviadas ao binário (ex: via atalho
/// personalizado do GNOME/KDE no Linux: `whisper_app --toggle-record`).
fn parse_cli_action(args: &[String]) -> Option<CliAction> {
    for arg in args.iter().skip(1) {
        let normalized = arg.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "--toggle-record" | "--toggle" | "-t" => return Some(CliAction::ToggleRecord),
            "--start-record" => return Some(CliAction::StartRecord),
            "--stop-record" => return Some(CliAction::StopRecord),
            "--repaste" => return Some(CliAction::Repaste),
            "--toggle-translation" => return Some(CliAction::ToggleTranslation),
            "--show" => return Some(CliAction::ShowWindow),
            _ => {}
        }
    }
    None
}

fn dispatch_cli_action<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    action: Option<CliAction>,
    from_second_instance: bool,
) {
    match action {
        Some(CliAction::ToggleRecord) => {
            diag_log::info("cli", "Executando ação CLI: toggle-record.");
            hotkey::toggle_recording(app);
        }
        Some(CliAction::StartRecord) => {
            diag_log::info("cli", "Executando ação CLI: start-record.");
            hotkey::begin_recording(app);
        }
        Some(CliAction::StopRecord) => {
            diag_log::info("cli", "Executando ação CLI: stop-record.");
            hotkey::end_recording(app);
        }
        Some(CliAction::Repaste) => {
            diag_log::info("cli", "Executando ação CLI: repaste.");
            hotkey::do_repaste(app);
        }
        Some(CliAction::ToggleTranslation) => {
            diag_log::info("cli", "Executando ação CLI: toggle-translation.");
            hotkey::do_toggle_translation(app);
        }
        Some(CliAction::ShowWindow) | None => {
            if from_second_instance || matches!(action, Some(CliAction::ShowWindow)) {
                show_main_window(app);
            }
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    install_panic_hook();

    tauri::Builder::default()
        // Precisa ser o primeiro plugin registrado. Se já existir uma
        // instância rodando, o callback dispara nela (em vez de deixar o
        // processo novo continuar) — usado para focar a janela ou executar
        // comandos CLI remotos (ex: `whisper_app --toggle-record` no GNOME).
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            let action = parse_cli_action(&args);
            dispatch_cli_action(app, action, true);
        }))
        .plugin(tauri_plugin_opener::init())
        // Auto-update: expõe `check()` / `downloadAndInstall()` pro frontend
        // (ver Settings.tsx e App.tsx). Não sobe thread nem processo próprio —
        // só faz uma requisição HTTP quando chamado, então não pesa no app
        // parado no tray.
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Reinicia o app depois de instalar a atualização (`relaunch()`).
        .plugin(tauri_plugin_process::init())
        // Autostart: registra o app no Startup do SO. No Windows escreve em
        // `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` — não precisa
        // de admin. `LaunchAgent` só afeta macOS.
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // O plugin de atalho global precisa ser adicionado no Builder ANTES
        // de qualquer chamada a `app.global_shortcut()`.
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        // `setup` roda uma vez após o app inicializar. É o lugar canônico para
        // criar tray icons, subir threads de background, registrar atalhos etc.
        .setup(|app| {
            let app_data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            diag_log::init(app_data_dir.clone());

            let log_path_str = diag_log::log_file_path()
                .map(|p| p.to_string_lossy().to_string());
            let initial_platform = platform::PlatformStatus::detect_initial(log_path_str);

            diag_log::info(
                "boot",
                &format!(
                    "Whisper App v{} iniciando (os={}, arch={}, distro={}, session={}, xwayland={}, desktop={})",
                    app.package_info().version,
                    initial_platform.os,
                    initial_platform.arch,
                    initial_platform.distro_name.as_deref().unwrap_or("n/a"),
                    initial_platform.session_type,
                    initial_platform.has_xwayland,
                    initial_platform.desktop_env.as_deref().unwrap_or("n/a"),
                ),
            );
            #[cfg(target_os = "linux")]
            {
                let gdk_backend = std::env::var("GDK_BACKEND").unwrap_or_else(|_| "auto".to_string());
                let dmabuf_dis = std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER")
                    .unwrap_or_else(|_| "unset".to_string());
                diag_log::info(
                    "linux-env",
                    &format!(
                        "WAYLAND_DISPLAY={}, DISPLAY={}, GDK_BACKEND={}, WEBKIT_DISABLE_DMABUF_RENDERER={}",
                        std::env::var_os("WAYLAND_DISPLAY").is_some(),
                        std::env::var_os("DISPLAY").is_some(),
                        gdk_backend,
                        dmabuf_dis
                    ),
                );
            }

            let shared_platform: platform::SharedPlatformStatus =
                Arc::new(Mutex::new(initial_platform));
            app.manage(shared_platform.clone());

            // Carrega config do disco (ou defaults se ainda não existe).
            // Um erro aqui é logado mas não fatal — seguimos com defaults.
            let mut loaded = config::load(app.handle()).unwrap_or_else(|e| {
                diag_log::warn("config", &format!("Falha ao carregar config, usando defaults: {:#}", e));
                config::AppConfig::default()
            });

            // Ativa inicialização com o sistema por padrão na primeira execução
            if !loaded.autostart_initialized {
                if let Err(e) = app.autolaunch().enable() {
                    diag_log::warn("autostart", &format!("Falha ao registrar autostart padrão: {:#}", e));
                } else {
                    diag_log::info("autostart", "Autostart padrão habilitado.");
                }
                loaded.autostart_initialized = true;
                let _ = config::save(app.handle(), &loaded);
            }

            let start_minimized = loaded.start_minimized;
            if platform::current_display_server() == platform::DisplayServer::Wayland
                && !loaded.wayland_portal_restore_token.trim().is_empty()
            {
                if let Ok(mut guard) = shared_platform.lock() {
                    guard.auto_paste = platform::FeatureCapability::available();
                    guard.rebuild_warnings();
                }
            }
            let shared_config: config::SharedConfig = Arc::new(Mutex::new(loaded));
            app.manage(shared_config.clone());

            // State para o app em foco no último hotkey. O hotkey escreve, o LLM lê.
            let shared_active_app: active_app::SharedActiveApp =
                Arc::new(Mutex::new(None));
            app.manage(shared_active_app);

            // Flag compartilhado entre push-to-talk e hands-free.
            let shared_recording_active: hotkey::SharedRecordingActive =
                Arc::new(Mutex::new(false));
            app.manage(shared_recording_active);

            // Último texto formatado, usado pelo atalho "recolar última transcrição".
            let last_transcript_seed = history::list(app.handle())
                .ok()
                .and_then(|list| list.into_iter().next())
                .map(|e| e.formatted_text);
            let shared_last_transcript: llm::SharedLastTranscript =
                Arc::new(Mutex::new(last_transcript_seed));
            app.manage(shared_last_transcript);

            let usage_tracker: usage::SharedUsage =
                Arc::new(Mutex::new(usage::UsageTracker::load_or_new(&app_data_dir)));
            app.manage(usage_tracker);

            app.manage(meeting::MeetingService::spawn(app.handle().clone()));
            app.manage(llm::LlmService::spawn(app.handle().clone(), shared_config));
            app.manage(transcription::TranscriptionService::spawn(
                app.handle().clone(),
            ));
            app.manage(audio::AudioService::spawn(app.handle().clone()));
            diag_log::info("services", "Serviços de áudio, transcrição, LLM e reunião inicializados.");

            let tray_flag = Arc::new(AtomicBool::new(false));
            app.manage(TrayAvailable(tray_flag.clone()));
            app.manage(TranslationTrayItem(Arc::new(Mutex::new(None))));

            match build_tray(app) {
                Ok(()) => {
                    tray_flag.store(true, Ordering::SeqCst);
                    diag_log::info("tray", "System tray inicializado com sucesso.");
                }
                Err(e) => {
                    tray_flag.store(false, Ordering::SeqCst);
                    let msg = format!(
                        "System tray indisponível nesta sessão ({:#}). Fechar a janela principal encerrará o aplicativo.",
                        e
                    );
                    diag_log::warn("tray", &msg);
                    if let Ok(mut guard) = shared_platform.lock() {
                        guard.tray = platform::FeatureCapability::unavailable(msg);
                        guard.rebuild_warnings();
                    }
                }
            }

            // Registro de atalhos globais nunca deve encerrar o processo no boot.
            let hotkey_report = hotkey::register(app.handle());
            diag_log::info(
                "boot",
                &format!(
                    "Estado dos atalhos no boot: registrados={}, falhas={}",
                    hotkey_report.registered_count,
                    hotkey_report.failed.len()
                ),
            );

            if let Some(overlay) = app.get_webview_window("overlay") {
                visual::init_overlay(&overlay);
            } else {
                diag_log::warn("overlay", "Janela 'overlay' não encontrada no startup.");
                if let Ok(mut guard) = shared_platform.lock() {
                    guard.overlay = platform::FeatureCapability::unavailable(
                        "A janela flutuante de status não foi criada pelo runtime gráfico.",
                    );
                    guard.rebuild_warnings();
                }
            }

            // A janela principal nasce escondida (`"visible": false` no
            // tauri.conf.json). Se `start_minimized` estiver ligado mas o tray
            // não pôde ser criado, exibimos a janela mesmo assim.
            let tray_ok = tray_flag.load(Ordering::SeqCst);
            if should_show_main_on_boot(start_minimized, tray_ok) {
                if start_minimized && !tray_ok {
                    diag_log::warn(
                        "boot",
                        "start_minimized ignorado porque o system tray não está disponível.",
                    );
                }
                show_main_window(app.handle());
            }

            let launch_args: Vec<String> = std::env::args().collect();
            if let Some(action) = parse_cli_action(&launch_args) {
                dispatch_cli_action(app.handle(), Some(action), false);
            }
            Ok(())
        })
        // Interceptar o fechamento da janela: quando o tray está disponível,
        // apenas escondemos — o app continua rodando no tray. Sem tray,
        // permitimos o fechamento normal da janela principal para o usuário não
        // perder o controle do processo.
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "overlay" {
                    let _ = window.hide();
                    api.prevent_close();
                } else if window.label() == "main" {
                    let tray_ok = window
                        .app_handle()
                        .try_state::<TrayAvailable>()
                        .map(|t| t.0.load(Ordering::SeqCst))
                        .unwrap_or(true);
                    if should_hide_main_on_close(tray_ok) {
                        let _ = window.hide();
                        api.prevent_close();
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_version,
            commands::get_platform_status,
            commands::open_logs_folder,
            commands::get_config,
            commands::save_config,
            commands::open_config_folder,
            commands::open_models_folder,
            commands::import_whisper_model,
            commands::test_overlay,
            commands::pause_hotkey,
            commands::resume_hotkey,
            commands::list_microphones,
            commands::list_whisper_models,
            commands::download_whisper_model,
            commands::delete_whisper_model,
            commands::is_autostart_enabled,
            commands::set_autostart,
            commands::get_history,
            commands::delete_history_entry,
            commands::clear_history,
            commands::repaste_text,
            commands::cancel_recording,
            commands::confirm_recording,
            commands::start_recording,
            commands::stop_recording,
            commands::toggle_recording,
            commands::set_tray_update_available,
            commands::get_hardware_info,
            commands::run_benchmark,
            commands::get_api_usage,
            commands::clear_api_usage,
            commands::get_gpu_runtime_status,
            commands::download_gpu_runtime,
            commands::delete_gpu_runtime,
            commands::get_frequent_words,
            commands::clear_frequent_words,
            commands::toggle_translation,
            commands::pick_audio_file,
            commands::transcribe_audio_file,
            commands::transcribe_media_url,
            commands::check_media_downloader,
            commands::install_media_downloader,
            commands::start_meeting_recording,
            commands::stop_meeting_recording,
            commands::cancel_meeting_recording,
            commands::process_meeting,
            commands::process_meeting_url,
            commands::get_meetings,
            commands::delete_meeting,
            commands::set_meeting_action_done,
            commands::reprocess_meeting,
            commands::test_api_key,
            commands::authorize_wayland_paste,
            commands::configure_wayland_shortcuts,
            commands::get_linux_evdev_status,
            commands::get_parakeet_status,
            commands::download_parakeet_model,
            commands::delete_parakeet_model,
        ])
        .run(tauri::generate_context!())
        .expect("erro ao rodar o app Tauri");
}

/// Cria o menu de contexto do tray com a opção "Abrir" destacada no topo.
/// Se `update_version` for informado, insere um item no topo indicando que
/// há uma atualização pronta para instalar.
fn create_tray_menu<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    update_version: Option<&str>,
) -> tauri::Result<Menu<R>> {
    let menu = Menu::new(app)?;

    // Se houver update disponível, coloca o aviso de atualização no topo
    if let Some(ver) = update_version {
        let update_label = format!("Atualização v{} disponível", ver);
        let update_item =
            MenuItem::with_id(app, "update_available", &update_label, true, None::<&str>)?;
        menu.append(&update_item)?;
        let sep0 = PredefinedMenuItem::separator(app)?;
        menu.append(&sep0)?;
    }

    // 1. "Abrir" em destaque no topo das opções
    let show = MenuItem::with_id(app, "show", "Abrir", true, None::<&str>)?;
    menu.append(&show)?;

    let sep1 = PredefinedMenuItem::separator(app)?;
    menu.append(&sep1)?;

    // 2. Tradução automática (com checkbox)
    let translate_enabled = app
        .try_state::<config::SharedConfig>()
        .and_then(|state| state.lock().ok().map(|cfg| cfg.translate.enabled))
        .unwrap_or(false);
    let translation = CheckMenuItem::with_id(
        app,
        "toggle-translation",
        "Tradução automática",
        true,
        translate_enabled,
        None::<&str>,
    )?;
    menu.append(&translation)?;

    if let Some(holder) = app.try_state::<TranslationTrayItem>() {
        if let Ok(mut guard) = holder.0.lock() {
            *guard = Some(Box::new(translation));
        }
    }

    let sep2 = PredefinedMenuItem::separator(app)?;
    menu.append(&sep2)?;

    // 3. Versão atual instalada (informativo, disabled)
    let version_label = format!("v{}", app.package_info().version);
    let version = MenuItem::with_id(app, "version", &version_label, false, None::<&str>)?;
    menu.append(&version)?;

    // 4. Sair
    let quit = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
    menu.append(&quit)?;

    Ok(menu)
}

/// Cria uma cópia do ícone padrão desenhando um indicador circular (badge)
/// no canto superior direito para alertar visualmente sobre uma nova versão.
pub fn create_badged_tray_icon(base_icon: &tauri::image::Image) -> tauri::image::Image<'static> {
    let width = base_icon.width();
    let height = base_icon.height();
    let mut rgba = base_icon.rgba().to_vec();

    let radius = (width.min(height) as f32 * 0.22).max(3.5);
    let border_width = 1.2f32;
    let center_x = width as f32 - radius - 1.0;
    let center_y = radius + 1.0;

    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - center_x;
            let dy = y as f32 - center_y;
            let dist = (dx * dx + dy * dy).sqrt();

            let idx = ((y * width + x) * 4) as usize;
            if idx + 3 >= rgba.len() {
                continue;
            }

            if dist <= radius {
                // Badge: Laranja vibrante chamativo (#ff6b00)
                rgba[idx] = 255;
                rgba[idx + 1] = 107;
                rgba[idx + 2] = 0;
                rgba[idx + 3] = 255;
            } else if dist <= radius + border_width {
                // Borda de contraste escura para destacar em qualquer tema da barra de tarefas
                rgba[idx] = 18;
                rgba[idx + 1] = 18;
                rgba[idx + 2] = 18;
                rgba[idx + 3] = 230;
            }
        }
    }

    tauri::image::Image::new_owned(rgba, width, height)
}

/// Atualiza o ícone, tooltip e menu da bandeja de acordo com o status de atualização.
pub fn update_tray_status<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    version: Option<&str>,
) -> tauri::Result<()> {
    let Some(tray) = app.tray_by_id("main-tray") else {
        return Ok(());
    };

    if let Some(ver) = version {
        if let Some(default_icon) = app.default_window_icon() {
            let badged = create_badged_tray_icon(default_icon);
            let _ = tray.set_icon(Some(badged));
        }
        let _ = tray.set_tooltip(Some(format!(
            "Whisper App: Nova versão v{} disponível!",
            ver
        )));
    } else {
        if let Some(default_icon) = app.default_window_icon() {
            let _ = tray.set_icon(Some(default_icon.clone()));
        }
        let _ = tray.set_tooltip(Some("Whisper App"));
    }

    let menu = create_tray_menu(app, version)?;
    let _ = tray.set_menu(Some(menu));

    Ok(())
}

/// Gera um ícone simples caso `default_window_icon()` não esteja disponível.
fn make_fallback_tray_icon() -> tauri::image::Image<'static> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 4..28 {
        for x in 4..28 {
            let idx = ((y * SIZE + x) * 4) as usize;
            rgba[idx] = 240;
            rgba[idx + 1] = 240;
            rgba[idx + 2] = 240;
            rgba[idx + 3] = 255;
        }
    }
    tauri::image::Image::new_owned(rgba, SIZE, SIZE)
}

/// Cria o ícone da bandeja com menu de contexto e handlers de clique.
fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let menu = create_tray_menu(app.handle(), None)?;
    let icon = app
        .default_window_icon()
        .map(|i| {
            tauri::image::Image::new_owned(i.rgba().to_vec(), i.width(), i.height())
        })
        .unwrap_or_else(make_fallback_tray_icon);

    TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("Whisper App")
        .menu(&menu)
        // No Windows a convenção é: clique esquerdo abre a janela, clique
        // direito abre o menu. Sem isso, o menu abriria em ambos os cliques.
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "update_available" => {
                show_main_window(app);
                let _ = app.emit("open-updates-tab", ());
            }
            "toggle-translation" => toggle_translation(app),
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            // Clique esquerdo (evento `Up` = ao soltar o botão) abre a janela.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

/// Alterna a tradução pelo tray ou atalho global, persistindo exatamente no mesmo config que
/// a tela de Configurações usa. Se a escrita falhar, o item visual volta ao
/// estado anterior para não prometer uma mudança que não foi salva.
pub fn toggle_translation<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let state = app.state::<config::SharedConfig>();
    let Ok(mut guard) = state.lock() else {
        return;
    };
    let previous_enabled = guard.translate.enabled;
    let new_enabled = !previous_enabled;
    guard.translate.enabled = new_enabled;
    if new_enabled {
        // Ao ativar tradução, salva o estado anterior de skip_llm_formatting e desmarca
        // para que a LLM processe a reformatação e tradução perfeitamente.
        guard.previous_skip_llm_formatting = Some(guard.skip_llm_formatting);
        guard.skip_llm_formatting = false;
    } else {
        // Ao desativar tradução, restaura o estado anterior de "não reformatar" configurado pelo usuário.
        if let Some(prev) = guard.previous_skip_llm_formatting.take() {
            guard.skip_llm_formatting = prev;
        }
    }
    let updated = guard.clone();
    drop(guard);

    if config::save(app, &updated).is_err() {
        if let Ok(mut guard) = state.lock() {
            guard.translate.enabled = previous_enabled;
        }
    } else {
        let _ = app.emit("config-changed", &updated);
        let _ = app.emit("translation-toggled", new_enabled);
        if updated.sound_feedback {
            sound::play(app, sound::Kind::End);
        }
    }
    let current_enabled = state
        .lock()
        .map(|cfg| cfg.translate.enabled)
        .unwrap_or(previous_enabled);
    set_translation_tray_checked(app, current_enabled);
}

/// Sincroniza a marca do item de tray quando o config é salvo por qualquer
/// caminho (menu ou tela de Configurações).
pub(crate) fn set_translation_tray_checked<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    enabled: bool,
) {
    if let Some(item) = app.try_state::<TranslationTrayItem>() {
        if let Ok(guard) = item.0.lock() {
            if let Some(ref boxed) = *guard {
                if let Some(check_item) = boxed.downcast_ref::<CheckMenuItem<R>>() {
                    let _ = check_item.set_checked(enabled);
                }
            }
        }
    }
}

/// Mostra a janela principal e traz para o foco.
/// Usado tanto pelo menu "Mostrar" quanto pelo clique esquerdo no tray.
fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_visibility_shows_window_when_tray_unavailable() {
        assert!(should_show_main_on_boot(false, true));
        assert!(!should_show_main_on_boot(true, true));
        assert!(should_show_main_on_boot(true, false));
        assert!(should_show_main_on_boot(false, false));
    }

    #[test]
    fn close_behavior_hides_only_when_tray_available() {
        assert!(should_hide_main_on_close(true));
        assert!(!should_hide_main_on_close(false));
    }

    #[test]
    fn cli_action_parses_supported_flags() {
        let args = |flag: &str| vec!["whisper_app".to_string(), flag.to_string()];
        assert_eq!(parse_cli_action(&args("--toggle-record")), Some(CliAction::ToggleRecord));
        assert_eq!(parse_cli_action(&args("--toggle")), Some(CliAction::ToggleRecord));
        assert_eq!(parse_cli_action(&args("-t")), Some(CliAction::ToggleRecord));
        assert_eq!(parse_cli_action(&args("--start-record")), Some(CliAction::StartRecord));
        assert_eq!(parse_cli_action(&args("--stop-record")), Some(CliAction::StopRecord));
        assert_eq!(parse_cli_action(&args("--repaste")), Some(CliAction::Repaste));
        assert_eq!(parse_cli_action(&args("--toggle-translation")), Some(CliAction::ToggleTranslation));
        assert_eq!(parse_cli_action(&args("--show")), Some(CliAction::ShowWindow));
        assert_eq!(parse_cli_action(&["whisper_app".to_string()]), None);
    }
}
