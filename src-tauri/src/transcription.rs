//! Transcrição de áudio.
//!
//! Suporta três modos (escolhidos pelo config `transcription_provider`):
//!   - **Local** — whisper.cpp via `whisper-rs`, offline. Usa o modelo
//!     escolhido em `config.whisper_model` (tiny/base/small/medium/large-turbo);
//!     o arquivo é baixado pela UI de settings.
//!   - **OpenAI Cloud** — API `POST /v1/audio/transcriptions` com o modelo
//!     `whisper-1`. Envia o WAV como multipart/form-data. Depende da
//!     `openai_api_key` do config.
//!   - **Groq Cloud** — mesmo formato de request (a API do Groq é compatível
//!     com a da OpenAI), mas roda `whisper-large-v3-turbo` em LPU — bem mais
//!     rápido pra áudios curtos. Depende da `groq_api_key` do config.
//!
//! ## Thread dedicada
//!
//! Uma thread possui o `WhisperContext` (para modo local) e recebe caminhos
//! de WAV via `mpsc::channel`. O modelo é recarregado lazy: só na primeira
//! transcrição local, ou quando o usuário troca o modelo em settings.
//!
//! ## Pipeline de áudio (só modo local)
//!
//! Whisper.cpp exige 16kHz mono f32. O WAV que o [`crate::audio`] gera pode
//! estar em qualquer sample rate/channels, então convertemos aqui.
//! No modo cloud, mandamos o WAV como está — a API aceita qualquer sample rate.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::config::{SharedConfig, TranscriptionProvider, WhisperModel};
use crate::llm::LlmService;
use crate::models;
use crate::visual;

/// Sample rate exigido pelo whisper.cpp local.
const WHISPER_SAMPLE_RATE: u32 = 16_000;

/// Endpoint da OpenAI Whisper API. Modelo `whisper-1` é o único público.
const OPENAI_ENDPOINT: &str = "https://api.openai.com/v1/audio/transcriptions";
const OPENAI_MODEL: &str = "whisper-1";

/// Endpoint do Groq — compatível com o formato multipart da OpenAI.
/// `whisper-large-v3-turbo` é o melhor custo/latência do catálogo deles
/// pra transcrição (o `whisper-large-v3` normal é mais preciso mas mais lento).
const GROQ_ENDPOINT: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
const GROQ_MODEL: &str = "whisper-large-v3-turbo";

/// Timeout total pra chamada cloud. Áudios longos podem levar dezenas de
/// segundos; 5min é folgado o suficiente pra qualquer ditado normal.
const CLOUD_REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Comandos aceitos pela thread de transcrição.
enum Command {
    /// Pede pra carregar o modelo local (do config atual) sem transcrever nada.
    /// Usado no boot pra eliminar o custo da 1ª transcrição — o load leva
    /// ~1-2s e sem warmup isso vira latência visível pro usuário.
    Warmup,
    /// Transcreve o WAV apontado por esse path.
    Transcribe(PathBuf),
}

/// Handle público para pedir transcrições.
pub struct TranscriptionService {
    cmd_tx: mpsc::Sender<Command>,
}

impl TranscriptionService {
    pub fn spawn<R: Runtime>(app: AppHandle<R>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();

        // HTTP client reutilizado para chamadas cloud — mantém keep-alive
        // TLS quente entre requests. Timeout generoso pra áudios longos.
        let (http_proxy, danger_accept_invalid_certs) =
            match app.try_state::<crate::config::SharedConfig>() {
                Some(state) => state
                    .lock()
                    .map(|g| (g.http_proxy.trim().to_string(), g.danger_accept_invalid_certs))
                    .unwrap_or_else(|_| (String::new(), false)),
                None => (String::new(), false),
            };

        let mut builder = reqwest::blocking::Client::builder()
            .timeout(CLOUD_REQUEST_TIMEOUT)
            .pool_max_idle_per_host(2);

        if !http_proxy.is_empty() {
            if let Ok(proxy) = reqwest::Proxy::all(&http_proxy) {
                builder = builder.proxy(proxy);
            }
        }
        if danger_accept_invalid_certs {
            builder = builder.danger_accept_invalid_certs(true);
        }

        let client = builder.build().unwrap_or_else(|e| {
            crate::diag_log::error(
                "transcription",
                &format!("Falha ao construir HTTP client de transcrição ({e}); usando cliente padrão."),
            );
            reqwest::blocking::Client::new()
        });

        thread::spawn(move || transcription_thread_loop(cmd_rx, app, client));

        // Dispara o warmup imediatamente — vai carregar o modelo em paralelo
        // com o resto da inicialização do app. Se o provider for cloud, o
        // loop simplesmente ignora (não faz nada).
        let _ = cmd_tx.send(Command::Warmup);

        Self { cmd_tx }
    }

    /// Enfileira uma transcrição. Não bloqueia.
    pub fn transcribe(&self, wav_path: PathBuf) {
        let _ = self.cmd_tx.send(Command::Transcribe(wav_path));
    }

    /// Solicita o pré-carregamento (warmup) do modelo local em background.
    pub fn warmup(&self) {
        let _ = self.cmd_tx.send(Command::Warmup);
    }
}

/// Contexto local carregado + qual modelo e dispositivo ele representa (pra saber se
/// precisamos recarregar quando o usuário troca em settings).
struct LoadedModel {
    which: WhisperModel,
    use_gpu: bool,
    ctx: WhisperContext,
}

/// Tempo de inatividade após o qual o motor Parakeet residente é descarregado
/// da memória para manter o uso de RAM em idle abaixo de ~10 MB.
#[cfg(target_os = "windows")]
const PARAKEET_IDLE_TTL: Duration = Duration::from_secs(45);

/// Loop principal da thread de transcrição.
/// Mantém o modelo local carregado entre chamadas — recarrega se o usuário
/// mudar o modelo em settings.
fn transcription_thread_loop<R: Runtime>(
    cmd_rx: mpsc::Receiver<Command>,
    app: AppHandle<R>,
    client: reqwest::blocking::Client,
) {
    let mut loaded: Option<LoadedModel> = None;
    #[cfg(target_os = "windows")]
    let mut parakeet_engine: Option<crate::parakeet_ffi::ParakeetEngine> = None;

    loop {
        let cmd = {
            #[cfg(target_os = "windows")]
            {
                if parakeet_engine.is_some() {
                    match cmd_rx.recv_timeout(PARAKEET_IDLE_TTL) {
                        Ok(c) => c,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Libera o modelo Parakeet após inatividade para manter idle < 10 MB.
                            parakeet_engine = None;
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match cmd_rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                match cmd_rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                }
            }
        };

        // Snapshot do config a cada mensagem — a UI pode ter mudado provider
        // ou modelo entre gravações. Também aproveita a chave da OpenAI.
        let cfg_snapshot = match app.state::<SharedConfig>().lock() {
            Ok(g) => g.clone(),
            Err(_) => {
                if let Command::Transcribe(wav_path) = cmd {
                    let _ = app.emit(
                        "transcription-error",
                        "config mutex envenenado".to_string(),
                    );
                    visual::set(&app, visual::State::Idle);
                    let _ = std::fs::remove_file(&wav_path);
                }
                continue;
            }
        };

        let use_gpu = cfg_snapshot.should_use_gpu();

        match cmd {
            Command::Warmup => {
                if cfg_snapshot.transcription_provider == TranscriptionProvider::Local {
                    if cfg_snapshot.whisper_model == WhisperModel::ParakeetV3 {
                        #[cfg(target_os = "windows")]
                        if parakeet_engine.is_none() {
                            match crate::parakeet::load_resident_engine(&app) {
                                Ok(eng) => parakeet_engine = Some(eng),
                                Err(e) => eprintln!("[warmup parakeet] {:#}", e),
                            }
                        }
                    } else if let Err(e) = ensure_model_loaded(
                        &app,
                        cfg_snapshot.whisper_model,
                        use_gpu,
                        &mut loaded,
                        /*emit_status=*/ false,
                    ) {
                        // Warmup falhou (ex: modelo não baixado) — não é
                        // fatal, o usuário vai receber o erro real na 1ª
                        // gravação. Só logamos.
                        eprintln!("[warmup] {:#}", e);
                    }
                }
            }
            Command::Transcribe(wav_path) => {
                let whisper_prompt = crate::dictionary::build_whisper_prompt(&cfg_snapshot.dictionary);
                let prompt_ref = whisper_prompt.as_deref();

                let result = match cfg_snapshot.transcription_provider {
                    TranscriptionProvider::Local => {
                        if cfg_snapshot.whisper_model == WhisperModel::ParakeetV3 {
                            #[cfg(target_os = "windows")]
                            {
                                transcribe_parakeet_resident(&app, &wav_path, &mut parakeet_engine)
                            }
                            #[cfg(not(target_os = "windows"))]
                            {
                                let _ = app.emit("transcription-status", "transcrevendo");
                                crate::parakeet::transcribe_parakeet_dictation(&app, &wav_path)
                            }
                        } else {
                            transcribe_local(
                                &app,
                                &wav_path,
                                cfg_snapshot.whisper_model,
                                use_gpu,
                                &cfg_snapshot.transcription_language,
                                prompt_ref,
                                &mut loaded,
                            )
                        }
                    }
                    TranscriptionProvider::OpenaiCloud => {
                        let _ = app.emit("transcription-status", "enviando_para_cloud");
                        transcribe_cloud(
                            &app,
                            &client,
                            &wav_path,
                            CloudTranscribeConfig {
                                endpoint: OPENAI_ENDPOINT,
                                model: OPENAI_MODEL,
                                api_key: &cfg_snapshot.openai_api_key,
                                language: &cfg_snapshot.transcription_language,
                                prompt: prompt_ref,
                                label: "OpenAI",
                            },
                        )
                    }
                    TranscriptionProvider::GroqCloud => {
                        let _ = app.emit("transcription-status", "enviando_para_cloud");
                        transcribe_cloud(
                            &app,
                            &client,
                            &wav_path,
                            CloudTranscribeConfig {
                                endpoint: GROQ_ENDPOINT,
                                model: GROQ_MODEL,
                                api_key: &cfg_snapshot.groq_api_key,
                                language: &cfg_snapshot.transcription_language,
                                prompt: prompt_ref,
                                label: "Groq",
                            },
                        )
                    }
                };

                match result {
                    Ok(mut text) => {
                        if cfg_snapshot.dictionary.enabled {
                            text = crate::dictionary::apply_replacements(&text, &cfg_snapshot.dictionary.replacements);
                        }
                        let _ = app.emit("transcription-complete", text.clone());
                        app.state::<LlmService>().format(text);
                    }
                    Err(e) => {
                        let _ = app.emit("transcription-error", format!("{:#}", e));
                        visual::set(&app, visual::State::Idle);
                    }
                }

                let _ = std::fs::remove_file(&wav_path);
            }
        }
    }
}

/// Garante que `loaded` contém o modelo `wanted` carregado com a configuração de GPU. Se ainda não
/// existe ou é outro modelo/dispositivo, recarrega. `emit_status=true` emite o evento
/// `transcription-status = carregando_modelo` (usado quando a UI espera
/// feedback — no warmup, silencioso).
fn ensure_model_loaded<R: Runtime>(
    app: &AppHandle<R>,
    wanted: WhisperModel,
    use_gpu: bool,
    loaded: &mut Option<LoadedModel>,
    emit_status: bool,
) -> Result<()> {
    let needs_reload = match loaded {
        Some(l) => l.which != wanted || l.use_gpu != use_gpu,
        None => true,
    };
    if !needs_reload {
        return Ok(());
    }
    if emit_status {
        let _ = app.emit("transcription-status", "carregando_modelo");
    }
    let ctx = load_local_model(app, wanted, use_gpu)?;
    *loaded = Some(LoadedModel {
        which: wanted,
        use_gpu,
        ctx,
    });
    Ok(())
}

// ---------- Modo local ----------

#[cfg(target_os = "windows")]
fn transcribe_parakeet_resident<R: Runtime>(
    app: &AppHandle<R>,
    wav_path: &Path,
    engine: &mut Option<crate::parakeet_ffi::ParakeetEngine>,
) -> Result<String> {
    if engine.is_none() {
        let _ = app.emit("transcription-status", "carregando_modelo");
        match crate::parakeet::load_resident_engine(app) {
            Ok(eng) => *engine = Some(eng),
            Err(e) => {
                eprintln!("Aviso: falha no engine FFI Parakeet, usando fallback CLI: {:#}", e);
                let _ = app.emit("transcription-status", "transcrevendo");
                return crate::parakeet::transcribe_parakeet_dictation(app, wav_path);
            }
        }
    }

    let _ = app.emit("transcription-status", "transcrevendo");
    let samples = read_and_prepare_wav(wav_path)?;
    let eng = engine.as_ref().expect("engine carregado acima");
    let raw = eng.transcribe_samples(WHISPER_SAMPLE_RATE as i32, &samples)?;
    Ok(crate::parakeet::clean_dictation_text(&raw))
}

/// Transcreve usando o modelo local, recarregando-o se o usuário mudou de
/// modelo ou dispositivo desde a última transcrição.
fn transcribe_local<R: Runtime>(
    app: &AppHandle<R>,
    wav_path: &Path,
    wanted: WhisperModel,
    use_gpu: bool,
    language: &str,
    prompt: Option<&str>,
    loaded: &mut Option<LoadedModel>,
) -> Result<String> {
    if wanted == WhisperModel::ParakeetV3 {
        let _ = app.emit("transcription-status", "transcrevendo");
        return crate::parakeet::transcribe_parakeet_dictation(app, wav_path);
    }

    // Se o modo GPU estiver ativo e o runtime CUDA estiver instalado no disco,
    // executa diretamente via engine nativa CUDA (whisper-cli com cuBLAS)
    if use_gpu && crate::gpu_runtime::is_cuda_runtime_installed(app) {
        if let Ok(model_path) = models::file_path(app, wanted) {
            if model_path.exists() {
                let _ = app.emit("transcription-status", "transcrevendo");
                match crate::gpu_runtime::transcribe_via_gpu_engine(app, &model_path, wav_path, language, prompt) {
                    Ok(text) => return Ok(text),
                    Err(e) => {
                        eprintln!("Aviso: Falha no engine GPU, caindo para CPU: {:#}", e);
                    }
                }
            }
        }
    }

    ensure_model_loaded(app, wanted, use_gpu, loaded, /*emit_status=*/ true)?;

    let ctx = &loaded
        .as_ref()
        .expect("modelo foi carregado logo acima")
        .ctx;

    let _ = app.emit("transcription-status", "transcrevendo");
    transcribe_wav_local(ctx, wav_path, language, prompt)
}

/// Carrega o modelo local do disco com os parâmetros de dispositivo (GPU vs CPU).
fn load_local_model<R: Runtime>(
    app: &AppHandle<R>,
    m: WhisperModel,
    use_gpu: bool,
) -> Result<WhisperContext> {
    #[cfg(target_arch = "x86_64")]
    {
        if !std::is_x86_feature_detected!("avx") {
            return Err(anyhow!(
                "Esta CPU não suporta instruções AVX (processador antigo ou máquina virtual).\n\
                 O modelo local do Whisper exige AVX e não pode rodar nesta máquina.\n\
                 Por favor, use a transcrição por Nuvem (Groq ou OpenAI em Configurações)."
            ));
        }
    }

    let path = models::file_path(app, m)?;
    let meta = m.meta();

    if !path.exists() {
        return Err(anyhow!(
            "Modelo \"{}\" ainda não foi baixado.\n\
             Vá em Configurações → Transcrição → Modelo Whisper e clique em Baixar.\n\
             (arquivo esperado: {})",
            meta.display_name,
            path.display()
        ));
    }

    let file_len = path.metadata().map(|m| m.len()).unwrap_or(0);
    let min_expected = (meta.size_mb as u64 * 1024 * 1024 * 6) / 10;
    if file_len < min_expected {
        return Err(anyhow!(
            "O arquivo do modelo \"{}\" parece incompleto ou corrompido (tamanho: {} MB, esperado: ~{} MB).\n\
             Vá em Configurações → Transcrição, apague o modelo e baixe novamente.",
            meta.display_name,
            file_len / (1024 * 1024),
            meta.size_mb
        ));
    }

    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("path do modelo tem caracteres inválidos"))?;

    let mut params = WhisperContextParameters::default();
    params.use_gpu(use_gpu);

    WhisperContext::new_with_params(path_str, params)
        .with_context(|| format!("falha ao carregar modelo em {}", path.display()))
}

/// Executa a transcrição local usando o modelo já carregado.
fn transcribe_wav_local(
    ctx: &WhisperContext,
    wav_path: &Path,
    language: &str,
    prompt: Option<&str>,
) -> Result<String> {
    let audio = read_and_prepare_wav(wav_path)?;

    let mut state = ctx
        .create_state()
        .context("falha ao criar state do whisper")?;

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    let language = language.trim();
    params.set_language((!language.is_empty()).then_some(language));
    if let Some(p) = prompt {
        let p_trimmed = p.trim();
        if !p_trimmed.is_empty() {
            params.set_initial_prompt(p_trimmed);
        }
    }
    params.set_print_progress(false);
    params.set_print_special(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_suppress_blank(true);

    // Em GGML / whisper.cpp, o desempenho ideal em CPUs desktop fica entre 4 e 8 threads.
    // Usar mais do que 8 threads lógicos (especialmente hyperthreads) degrada
    // drasticamente a performance devido à contenção de cache L2/L3 e barramento de memória.
    let available = std::thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(4);
    let n_threads = if available > 8 {
        (available / 2).clamp(4, 8)
    } else {
        available.clamp(2, 6)
    };
    params.set_n_threads(n_threads);

    state
        .full(params, &audio)
        .context("falha durante a transcrição")?;

    let num_segments = state.full_n_segments();
    let mut text = String::new();
    for i in 0..num_segments {
        let segment = state
            .get_segment(i)
            .ok_or_else(|| anyhow!("segmento {} não encontrado", i))?;
        let piece = segment
            .to_str()
            .with_context(|| format!("falha ao ler segmento {}", i))?;
        text.push_str(piece);
    }

    Ok(text.trim().to_string())
}

// ---------- Modo cloud (OpenAI ou Groq Whisper API — mesmo formato) ----------

/// Endpoint, modelo e chave de um provider de transcrição cloud. OpenAI e
/// Groq compartilham o mesmo formato de request/response (multipart com
/// `model` + `file`, resposta `{ text }`), então uma função só atende os dois.
struct CloudTranscribeConfig<'a> {
    endpoint: &'static str,
    model: &'static str,
    api_key: &'a str,
    /// Código ISO opcional. Vazio preserva a detecção automática da API.
    language: &'a str,
    /// Prompt opcional para guiar o vocabulário e contexto da transcrição.
    prompt: Option<&'a str>,
    /// Nome do provider — usado em mensagens de erro.
    label: &'static str,
}

fn transcribe_cloud<R: Runtime>(
    app: &AppHandle<R>,
    client: &reqwest::blocking::Client,
    wav_path: &Path,
    cfg: CloudTranscribeConfig<'_>,
) -> Result<String> {
    if cfg.api_key.trim().is_empty() {
        return Err(anyhow!(
            "Nenhuma chave da {} configurada.\n\
             Vá em Configurações e cole sua chave, ou troque a transcrição\n\
             de volta para \"Local\".",
            cfg.label
        ));
    }

    // Downsample pra mono 16kHz antes de enviar. O provider internamente já
    // converte, então mandar o original em 48kHz stereo só desperdiça upload.
    // Reduzir aqui corta o payload em ~5-10x (44.1kHz stereo → 16kHz mono),
    // o que em conexões medianas economiza alguns segundos por transcrição.
    let (send_path, _cleanup) = prepare_cloud_upload(wav_path)?;

    let audio_duration_sec = hound::WavReader::open(&send_path)
        .map(|r| r.duration() as f32 / r.spec().sample_rate as f32)
        .unwrap_or(0.0);

    // Lê os bytes do áudio para anexar com Part::bytes.
    // Isso define Content-Length fixo no multipart e evita o erro
    // "send failed because receiver is gone" que ocorre com `form.file()`
    // quando proxies corporativos ou servidores fecham a conexão prematuramente.
    let file_bytes = std::fs::read(&send_path)
        .with_context(|| format!("falha ao ler áudio em {}", send_path.display()))?;
    let file_part = reqwest::blocking::multipart::Part::bytes(file_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .with_context(|| "falha ao configurar formato do áudio multipart")?;

    let mut form = reqwest::blocking::multipart::Form::new()
        .text("model", cfg.model)
        .text("response_format", "json")
        .part("file", file_part);
    if !cfg.language.trim().is_empty() {
        form = form.text("language", cfg.language.trim().to_string());
    }
    if let Some(prompt) = cfg.prompt {
        let p = prompt.trim();
        if !p.is_empty() {
            form = form.text("prompt", p.to_string());
        }
    }

    let response = client
        .post(cfg.endpoint)
        .bearer_auth(cfg.api_key)
        .multipart(form)
        .send()
        .with_context(|| format!("falha ao enviar áudio para a API {}", cfg.label))?;

    let headers = response.headers().clone();
    if let Some(usage_state) = app.try_state::<crate::usage::SharedUsage>() {
        if let Ok(mut u) = usage_state.lock() {
            u.record_stt(cfg.label, audio_duration_sec, Some(&headers));
        }
    }

    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .unwrap_or_else(|_| "(sem corpo de resposta)".to_string());
        return Err(format_transcription_error(cfg.label, status, &body));
    }

    let parsed: CloudResponse = response
        .json()
        .with_context(|| format!("resposta da {} Whisper não é JSON válido", cfg.label))?;

    if parsed.text.trim().is_empty() {
        return Err(anyhow!("{} Whisper retornou texto vazio", cfg.label));
    }

    Ok(parsed.text.trim().to_string())
}

fn format_transcription_error(provider: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    if body.contains("<html") || body.contains("<!DOCTYPE") || body.contains("blocked by your organization") {
        let reason = if let Some(start) = body.find("id=\"reason-text\">") {
            let rest = &body[start + 17..];
            if let Some(end) = rest.find("</p>") {
                format!("Motivo do bloqueio: {}", &rest[..end].trim())
            } else {
                "Filtro corporativo: categoria de IA Generativa bloqueada.".to_string()
            }
        } else if body.contains("Forcepoint") || body.contains("Websense") || body.contains("Zscaler") {
            "Conexão interceptada pelo firewall/proxy de segurança corporativo.".to_string()
        } else {
            "Acesso bloqueado pela política de segurança da sua empresa.".to_string()
        };

        anyhow!(
            "Acesso à API da {} bloqueado pelo firewall da empresa (HTTP {}).\n{}\n\nSolução recomendada: Como os modelos locais já foram baixados, abra as Configurações (⚙️) e altere o \"Provedor de Transcrição\" para \"Local (whisper.cpp)\". O ditado funcionará 100% offline no seu computador sem depender da internet!",
            provider,
            status,
            reason
        )
    } else {
        anyhow!("{} Whisper API retornou {}: {}", provider, status, body)
    }
}

#[derive(serde::Deserialize)]
struct CloudResponse {
    text: String,
}

// ---------- Preparação do upload (só modo cloud) ----------

/// Guard RAII: apaga o WAV temporário no drop se `Some`. `None` quando o
/// arquivo original já tá no formato ideal e não geramos um temp.
struct TempWavCleanup(Option<PathBuf>);
impl Drop for TempWavCleanup {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Se necessário, cria um WAV downsampled (mono 16kHz) num arquivo temp e
/// retorna esse path. Se o original já é mono 16kHz, retorna o próprio path
/// original (o `TempWavCleanup` fica vazio, nada é apagado).
fn prepare_cloud_upload(original: &Path) -> Result<(PathBuf, TempWavCleanup)> {
    // Peek na spec sem carregar samples ainda — se já for 16kHz mono, atalho.
    let spec = hound::WavReader::open(original)
        .with_context(|| format!("falha ao abrir WAV em {}", original.display()))?
        .spec();

    if spec.sample_rate == WHISPER_SAMPLE_RATE && spec.channels == 1 {
        return Ok((original.to_path_buf(), TempWavCleanup(None)));
    }

    // Caso contrário, converte via a mesma pipeline que usamos pro modo local
    // (mono + resample linear 16kHz) e escreve como PCM 16-bit num temp.
    let samples = read_and_prepare_wav(original)?;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp = std::env::temp_dir().join(format!("whisper_upload_{}.wav", ts));

    let spec_out = hound::WavSpec {
        channels: 1,
        sample_rate: WHISPER_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&temp, spec_out)
        .with_context(|| format!("falha ao criar {} para upload", temp.display()))?;
    for f in samples {
        let clamped = f.clamp(-1.0, 1.0);
        let s = (clamped * i16::MAX as f32) as i16;
        writer.write_sample(s)?;
    }
    writer.finalize().context("falha ao finalizar WAV do upload")?;

    Ok((temp.clone(), TempWavCleanup(Some(temp))))
}

// ---------- Preparação do WAV (só modo local) ----------

/// Lê o WAV, converte pra mono e resamplea pra 16kHz.
fn read_and_prepare_wav(path: &Path) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("falha ao abrir WAV em {}", path.display()))?;
    let spec = reader.spec();

    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => match spec.bits_per_sample {
            16 => reader
                .samples::<i16>()
                .map(|s| s.map(|s| s as f32 / i16::MAX as f32))
                .collect::<std::result::Result<Vec<_>, _>>()?,
            other => return Err(anyhow!("WAV int {}bit não suportado", other)),
        },
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };

    let mono = downmix_to_mono(&raw, spec.channels);

    let resampled = if spec.sample_rate == WHISPER_SAMPLE_RATE {
        mono
    } else {
        linear_resample(&mono, spec.sample_rate, WHISPER_SAMPLE_RATE)
    };

    Ok(resampled)
}

pub(crate) fn downmix_to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    if channels == 1 {
        return samples.to_vec();
    }
    let ch = channels as usize;
    samples
        .chunks_exact(ch)
        .map(|frame| frame.iter().sum::<f32>() / ch as f32)
        .collect()
}

pub(crate) fn linear_resample(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let out_len = (samples.len() as f64 / ratio).round() as usize;

    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let src_idx = src_pos as usize;
        let frac = (src_pos - src_idx as f64) as f32;

        let s0 = samples[src_idx.min(samples.len() - 1)];
        let s1 = samples.get(src_idx + 1).copied().unwrap_or(s0);

        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

/// Resultado da medição de desempenho da inferência local.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchmarkResult {
    /// Duração da inferência em milissegundos.
    pub duration_ms: u64,
    /// Duração do áudio testado em segundos.
    pub audio_duration_sec: f32,
    /// Fator de aceleração em relação ao tempo real (ex: 5.0x = 5 vezes mais rápido que o áudio).
    pub speedup_factor: f32,
    /// Nome amigável do modelo testado.
    pub model: String,
    /// Dispositivo utilizado ("GPU" ou "CPU").
    pub device_used: String,
    /// Mensagem amigável com o resumo do teste.
    pub message: String,
}

/// Executa um teste rápido de inferência no modelo local atual para medir o desempenho na máquina.
pub fn run_local_benchmark<R: Runtime>(
    app: &AppHandle<R>,
    device_override: Option<&str>,
) -> Result<BenchmarkResult> {
    let cfg = match app.state::<SharedConfig>().lock() {
        Ok(g) => g.clone(),
        Err(_) => return Err(anyhow!("mutex de config envenenado")),
    };

    let use_gpu = match device_override {
        Some("gpu") => true,
        Some("cpu") => false,
        _ => cfg.should_use_gpu(),
    };

    if cfg.whisper_model == WhisperModel::ParakeetV3 {
        if !crate::parakeet::is_runtime_installed(app) || !crate::parakeet::is_model_installed(app) {
            return Err(anyhow!(
                "O modelo NVIDIA Parakeet-TDT v3 ainda não está instalado.\n\
                 Vá em Configurações → Transcrição e clique em Baixar antes de testar."
            ));
        }

        let sample_rate = 16_000u32;
        let temp_wav = std::env::temp_dir().join("parakeet_benchmark.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut writer = hound::WavWriter::create(&temp_wav, spec)
                .context("falha ao criar wav temporário de benchmark")?;
            for i in 0..sample_rate {
                let t = i as f32 / sample_rate as f32;
                let s = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.05 * 32767.0) as i16;
                writer.write_sample(s)?;
            }
            writer.finalize()?;
        }

        let start = std::time::Instant::now();
        let res = crate::parakeet::transcribe_parakeet_dictation(app, &temp_wav);
        let _ = std::fs::remove_file(&temp_wav);
        res?;

        let duration = start.elapsed();
        let duration_ms = duration.as_millis() as u64;
        let audio_duration_sec = 1.0f32;
        let duration_secs = duration.as_secs_f32().max(0.001);
        let speedup_factor = audio_duration_sec / duration_secs;

        return Ok(BenchmarkResult {
            duration_ms,
            audio_duration_sec,
            speedup_factor,
            model: cfg.whisper_model.meta().display_name.to_string(),
            device_used: "CPU (ONNX)".to_string(),
            message: format!(
                "Inferência concluída em {}ms ({:.1}x tempo real) via CPU (ONNX).",
                duration_ms, speedup_factor
            ),
        });
    }

    let model_path = models::file_path(app, cfg.whisper_model)?;
    if !model_path.exists() {
        return Err(anyhow!(
            "Modelo \"{}\" ainda não foi baixado.\n\
             Vá em Configurações → Transcrição e baixe o modelo antes de testar.",
            cfg.whisper_model.meta().display_name
        ));
    }

    if use_gpu {
        let hw = crate::hardware::detect_hardware();
        let is_nvidia = hw
            .gpus
            .iter()
            .any(|g| g.vendor.to_lowercase().contains("nvidia"));

        if !is_nvidia {
            let gpu_name = hw
                .primary_gpu
                .map(|g| g.name)
                .unwrap_or_else(|| "Integrada".to_string());
            return Err(anyhow!(
                "Este computador possui gráficos integrados ({}), que não possuem suporte a NVIDIA CUDA.\n\
                 Selecione o modo \"Automático\" ou \"CPU\" para testar o processador com aceleração AVX.",
                gpu_name
            ));
        }

        if !crate::gpu_runtime::is_cuda_runtime_installed(app) {
            return Err(anyhow!(
                "Aceleração por GPU selecionada, mas o Módulo NVIDIA CUDA ainda não foi baixado.\n\
                 Clique no botão \"Baixar Módulo NVIDIA CUDA\" acima para instalar o suporte para GPU."
            ));
        }

        let (duration_ms, speedup_factor) =
            crate::gpu_runtime::run_gpu_benchmark(app, &model_path)?;
        let device_used = "GPU (CUDA)".to_string();
        let message = format!(
            "Inferência concluída em {}ms ({:.1}x tempo real) via GPU NVIDIA CUDA.",
            duration_ms, speedup_factor
        );

        return Ok(BenchmarkResult {
            duration_ms,
            audio_duration_sec: 1.0,
            speedup_factor,
            model: cfg.whisper_model.meta().display_name.to_string(),
            device_used,
            message,
        });
    }

    // Execução via CPU (AVX)
    let device_used = "CPU".to_string();
    let ctx = load_local_model(app, cfg.whisper_model, false)?;

    // Sintetiza 1.0s de áudio 16kHz mono (tom suave de 440Hz)
    let sample_rate = 16_000;
    let n_samples = sample_rate as usize;
    let mut audio = Vec::with_capacity(n_samples);
    for i in 0..n_samples {
        let t = i as f32 / sample_rate as f32;
        let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.05;
        audio.push(s);
    }

    let start = std::time::Instant::now();
    let mut state = ctx.create_state().context("falha ao criar state do whisper")?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_print_progress(false);
    params.set_print_special(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_suppress_blank(true);
    // Configurações cruciais para o benchmark rodar em <0.5s sem congelar a UI:
    params.set_temperature(0.0);
    params.set_temperature_inc(0.0); // Desativa loops de retry de temperatura em áudio sintético
    params.set_max_tokens(12);
    params.set_single_segment(true);
    params.set_n_threads(4);

    state
        .full(params, &audio)
        .context("falha durante a execução do benchmark")?;
    let duration = start.elapsed();
    let duration_ms = duration.as_millis() as u64;
    let audio_duration_sec = 1.0f32;
    let duration_secs = duration.as_secs_f32().max(0.001);
    let speedup_factor = audio_duration_sec / duration_secs;

    let message = format!(
        "Inferência concluída em {}ms ({:.1}x tempo real) via CPU.",
        duration_ms, speedup_factor
    );

    Ok(BenchmarkResult {
        duration_ms,
        audio_duration_sec,
        speedup_factor,
        model: cfg.whisper_model.meta().display_name.to_string(),
        device_used,
        message,
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TranscriptSegment {
    pub start_sec: f32,
    pub end_sec: f32,
    pub text: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TranscriptionFileResult {
    pub text: String,
    pub duration_sec: f32,
    pub segments: Vec<TranscriptSegment>,
}

#[derive(serde::Deserialize)]
struct CloudVerboseSegment {
    start: f32,
    end: f32,
    text: String,
}

#[derive(serde::Deserialize)]
struct CloudVerboseResponse {
    text: String,
    #[serde(default)]
    segments: Vec<CloudVerboseSegment>,
}

/// Transcreve um arquivo de áudio arbitrário (OGG, MP3, WAV, FLAC, M4A/AAC)
/// retornando o texto consolidado e os segmentos com marcadores de tempo.
pub fn transcribe_file_standalone<R: Runtime>(
    app: &AppHandle<R>,
    file_path: &Path,
) -> Result<TranscriptionFileResult> {
    let decoded = crate::audio_decode::decode_audio_file(file_path)?;

    let cfg_snapshot = app
        .state::<SharedConfig>()
        .lock()
        .map_err(|_| anyhow!("falha ao acessar configuração"))?
        .clone();

    let whisper_prompt = crate::dictionary::build_whisper_prompt(&cfg_snapshot.dictionary);
    let prompt_ref = whisper_prompt.as_deref();
    let language = cfg_snapshot.transcription_language.trim();

    let mut segments = Vec::<TranscriptSegment>::new();
    let mut full_text = String::new();

    match cfg_snapshot.transcription_provider {
        TranscriptionProvider::Local => {
            if cfg_snapshot.whisper_model == WhisperModel::ParakeetV3 {
                let pk_res = crate::parakeet::transcribe_parakeet(app, file_path)?;
                full_text = pk_res.text;
                segments = pk_res.segments;
            } else {
                let use_gpu = cfg_snapshot.should_use_gpu();
                let ctx = load_local_model(app, cfg_snapshot.whisper_model, use_gpu)?;
                let mut state = ctx
                    .create_state()
                    .context("falha ao criar estado do whisper local")?;

                let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
                params.set_language((!language.is_empty()).then_some(language));
                if let Some(p) = prompt_ref {
                    let pt = p.trim();
                    if !pt.is_empty() {
                        params.set_initial_prompt(pt);
                    }
                }
                params.set_print_progress(false);
                params.set_print_special(false);
                params.set_print_timestamps(true);
                params.set_suppress_blank(true);

                let available = std::thread::available_parallelism()
                    .map(|n| n.get() as i32)
                    .unwrap_or(4);
                let n_threads = if available > 8 {
                    (available / 2).clamp(4, 8)
                } else {
                    available.clamp(2, 6)
                };
                params.set_n_threads(n_threads);

                state
                    .full(params, &decoded.samples)
                    .context("falha durante transcrição do arquivo")?;

                let n_segments = state.full_n_segments();
                for i in 0..n_segments {
                    if let Some(seg) = state.get_segment(i) {
                        let text = seg.to_str().unwrap_or_default().trim().to_string();
                        let t0 = seg.start_timestamp() as f32 * 0.01;
                        let t1 = seg.end_timestamp() as f32 * 0.01;
                        if !text.is_empty() {
                            full_text.push_str(&text);
                            full_text.push(' ');
                            segments.push(TranscriptSegment {
                                start_sec: t0,
                                end_sec: t1,
                                text,
                            });
                        }
                    }
                }
            }
        }
        TranscriptionProvider::OpenaiCloud | TranscriptionProvider::GroqCloud => {
            let is_openai = cfg_snapshot.transcription_provider == TranscriptionProvider::OpenaiCloud;
            let (endpoint, model, api_key, label) = if is_openai {
                (
                    OPENAI_ENDPOINT,
                    OPENAI_MODEL,
                    &cfg_snapshot.openai_api_key,
                    "OpenAI",
                )
            } else {
                (
                    GROQ_ENDPOINT,
                    GROQ_MODEL,
                    &cfg_snapshot.groq_api_key,
                    "Groq",
                )
            };

            if api_key.trim().is_empty() {
                let _ = std::fs::remove_file(&decoded.wav_16k_path);
                return Err(anyhow!("Chave da API {} não configurada em Configurações.", label));
            }

            let client = reqwest::blocking::Client::builder()
                .timeout(CLOUD_REQUEST_TIMEOUT)
                .build()
                .context("falha ao criar client HTTP")?;

            let file_bytes = std::fs::read(&decoded.wav_16k_path)
                .with_context(|| "falha ao ler áudio para envio cloud")?;
            let file_part = reqwest::blocking::multipart::Part::bytes(file_bytes)
                .file_name("audio.wav")
                .mime_str("audio/wav")
                .context("falha ao preparar multipart")?;

            let mut form = reqwest::blocking::multipart::Form::new()
                .text("model", model)
                .text("response_format", "verbose_json")
                .part("file", file_part);

            if !language.is_empty() {
                form = form.text("language", language.to_string());
            }
            if let Some(p) = prompt_ref {
                if !p.trim().is_empty() {
                    form = form.text("prompt", p.trim().to_string());
                }
            }

            let response = client
                .post(endpoint)
                .bearer_auth(api_key)
                .multipart(form)
                .send()
                .with_context(|| format!("falha ao conectar na API {}", label))?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().unwrap_or_default();
                let _ = std::fs::remove_file(&decoded.wav_16k_path);
                return Err(format_transcription_error(label, status, &body));
            }

            let parsed: CloudVerboseResponse = response
                .json()
                .with_context(|| format!("resposta da {} não é JSON válido", label))?;

            full_text = parsed.text;
            for seg in parsed.segments {
                segments.push(TranscriptSegment {
                    start_sec: seg.start,
                    end_sec: seg.end,
                    text: seg.text.trim().to_string(),
                });
            }
        }
    }

    let _ = std::fs::remove_file(&decoded.wav_16k_path);

    // Aplica regras de substituição do dicionário
    if cfg_snapshot.dictionary.enabled {
        full_text = crate::dictionary::apply_replacements(
            &full_text,
            &cfg_snapshot.dictionary.replacements,
        );
        for seg in &mut segments {
            seg.text = crate::dictionary::apply_replacements(
                &seg.text,
                &cfg_snapshot.dictionary.replacements,
            );
        }
    }

    Ok(TranscriptionFileResult {
        text: full_text.trim().to_string(),
        duration_sec: decoded.duration_sec,
        segments,
    })
}

