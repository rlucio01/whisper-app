//! Config do usuário — carregada de um arquivo JSON no `app_data_dir`.
//!
//! Path por SO:
//!   - Windows: `%APPDATA%\com.rlucio.whisperapp\config.json`
//!   - macOS:   `~/Library/Application Support/com.rlucio.whisperapp/config.json`
//!   - Linux:   `~/.config/com.rlucio.whisperapp/config.json`
//!
//! Design:
//!   - Todos os campos têm `#[serde(default)]` para que um `config.json` legado
//!     (sem um campo novo) continue funcionando após updates. Não quebramos
//!     retrocompatibilidade nem forçamos migrações.
//!   - Suporta seis providers de LLM: OpenAI, Anthropic, OpenRouter, Groq,
//!     Google Gemini e xAI (Grok). O campo `provider` escolhe qual é usado;
//!     cada um tem seu próprio campo de chave para o usuário poder trocar sem
//!     precisar reconfigurar as outras.
//!   - A UI de settings chama `load` / `save` via comandos Tauri.
//!   - Envolvido em `Arc<Mutex<AppConfig>>` como state Tauri — assim o LLM
//!     service lê a versão mais recente a cada chamada, sem restart do app.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

/// Modelos padrão para cada provider. Trocar aqui muda o default para novos
/// users; users existentes mantêm o que estiver salvo no `config.json`.
const DEFAULT_OPENAI_MODEL: &str = "gpt-6-luna";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-3-5-haiku-20241022";
const DEFAULT_OPENROUTER_MODEL: &str = "openai/gpt-4o-mini";
const DEFAULT_GROQ_MODEL: &str = "openai/gpt-oss-20b";
const DEFAULT_GEMINI_MODEL: &str = "gemini-2.0-flash";
const DEFAULT_XAI_MODEL: &str = "grok-3-mini";

/// Qual API de LLM usar para reformatar/traduzir.
///
/// Os quatro últimos (OpenRouter, Groq, xAI) usam a API compatível com o
/// Chat Completions da OpenAI — mudam só endpoint, chave e headers. Gemini
/// tem formato próprio (`generateContent`). Anthropic tem o `messages` dela.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    Openai,
    Anthropic,
    Openrouter,
    Groq,
    Gemini,
    Xai,
}

/// Onde a transcrição acontece.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionProvider {
    /// Whisper.cpp local — offline, sem enviar áudio pra fora.
    Local,
    /// OpenAI Transcription API (gpt-transcribe) — mais preciso, mas depende de rede
    /// e da chave da OpenAI. Envia o áudio pro servidor da OpenAI.
    OpenaiCloud,
    /// Groq Whisper API (whisper-large-v3-turbo) — mesmo formato de request
    /// da OpenAI (multipart), mas a inferência roda em LPU: normalmente bem
    /// mais rápida que a OpenAI pra áudios curtos. Usa `groq_api_key`.
    GroqCloud,
}

impl Default for TranscriptionProvider {
    fn default() -> Self {
        TranscriptionProvider::Local
    }
}

/// Tamanhos de modelo do whisper.cpp que oferecemos. Cada um é uma variante
/// quantizada (q5) — o melhor compromisso tamanho/qualidade. O usuário pode
/// escolher outro tamanho depois pelo settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhisperModel {
    Tiny,
    Base,
    Small,
    Medium,
    /// `large-v3-turbo` quantizado — precisão de large com metade do tamanho
    /// e ~2x mais rápido que large-v3 normal.
    LargeTurbo,
    /// NVIDIA Parakeet-TDT 0.6B v3 (INT8 via sherpa-onnx) — rápido e preciso em CPU.
    ParakeetV3,
}

impl Default for WhisperModel {
    fn default() -> Self {
        // NVIDIA Parakeet-TDT 0.6B v3 é o modelo local padrão a partir da v1.4.
        WhisperModel::ParakeetV3
    }
}

/// Preferência de dispositivo para execução do modelo Whisper local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceDevice {
    /// Detecção automática: usa GPU se uma GPU dedicada for encontrada, senão CPU.
    Auto,
    /// Força aceleração por GPU.
    Gpu,
    /// Força execução exclusiva em CPU.
    Cpu,
}

impl Default for InferenceDevice {
    fn default() -> Self {
        InferenceDevice::Auto
    }
}

/// Fonte preferencial de download para os modelos Whisper locais.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelDownloadSource {
    /// Automático: tenta fontes resilientes (GitHub -> Hugging Face -> Espelho).
    Auto,
    /// Repositório GitHub Releases (ideal para redes corporativas que bloqueiam Hugging Face).
    Github,
    /// Apenas Hugging Face oficial (huggingface.co).
    HuggingFace,
    /// Espelho alternativo (hf-mirror.com).
    HfMirror,
    /// URL personalizada fornecida pelo usuário (intranet, servidor local ou bucket próprio).
    Custom,
}

impl Default for ModelDownloadSource {
    fn default() -> Self {
        ModelDownloadSource::Auto
    }
}

/// Como sinalizar visualmente que a gravação está em curso (importante quando
/// o app está no tray e outras janelas cobrem a UI principal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VisualIndicator {
    /// Sem nenhum indicador (só a UI da janela principal, se aberta).
    None,
    /// Só a janelinha flutuante que aparece perto do centro-inferior da tela.
    Floating,
    /// Só troca o ícone da bandeja pra vermelho enquanto grava.
    Tray,
    /// Ambos: janela flutuante + tray colorido.
    Both,
}

impl VisualIndicator {
    pub fn uses_floating(self) -> bool {
        matches!(self, Self::Floating | Self::Both)
    }
    pub fn uses_tray(self) -> bool {
        matches!(self, Self::Tray | Self::Both)
    }
}

impl Default for LlmProvider {
    fn default() -> Self {
        // OpenAI é o default por ser o mais comum. Pode ser trocado no
        // config.json ou na UI de settings (etapa 8).
        LlmProvider::Openai
    }
}

impl Default for VisualIndicator {
    fn default() -> Self {
        VisualIndicator::Both
    }
}

/// Onde a barra flutuante (overlay) aparece na tela.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayPosition {
    Top,
    Bottom,
}

impl Default for OverlayPosition {
    fn default() -> Self {
        OverlayPosition::Bottom
    }
}

/// Customização visual da barra flutuante. Separado num sub-struct (como
/// `TranslateConfig`) porque são campos relacionados que a UI de settings
/// edita juntos numa seção só.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayConfig {
    /// Topo ou fundo da tela.
    #[serde(default)]
    pub position: OverlayPosition,

    /// Fator de escala do tamanho da barra (1.0 = tamanho padrão). Aplicado
    /// redimensionando a janela nativa do overlay — ver `visual::show_overlay`.
    #[serde(default = "default_overlay_scale")]
    pub scale: f32,

    /// Opacidade do fundo da barra, de 0.0 (invisível) a 1.0 (sólido).
    #[serde(default = "default_overlay_opacity")]
    pub opacity: f32,

    /// Cor de destaque (dot de gravação, barras da onda de áudio, ícones dos
    /// botões de hover), em formato hex `"#rrggbb"`.
    #[serde(default = "default_overlay_accent")]
    pub accent_color: String,
}

fn default_overlay_scale() -> f32 {
    0.75
}

fn default_overlay_opacity() -> f32 {
    0.90
}

fn default_overlay_accent() -> String {
    "#ffffff".to_string()
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            position: OverlayPosition::default(),
            scale: default_overlay_scale(),
            opacity: default_overlay_opacity(),
            accent_color: default_overlay_accent(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Qual provider está ativo. Só a chave correspondente é usada.
    #[serde(default)]
    pub provider: LlmProvider,

    /// Chave da API da OpenAI (formato `sk-...` ou `sk-proj-...`).
    /// Só é usada se `provider = "openai"`. Também é a chave usada para
    /// transcrição via `openai_cloud` (independente do provider de LLM).
    #[serde(default)]
    pub openai_api_key: String,

    /// Chave da API da Anthropic (formato `sk-ant-...`).
    /// Só é usada se `provider = "anthropic"`.
    #[serde(default)]
    pub anthropic_api_key: String,

    /// Chave da API do OpenRouter (formato `sk-or-v1-...`).
    /// Só é usada se `provider = "openrouter"`.
    #[serde(default)]
    pub openrouter_api_key: String,

    /// Chave da API do Groq (formato `gsk_...`).
    /// Só é usada se `provider = "groq"`.
    #[serde(default)]
    pub groq_api_key: String,

    /// Chave da API do Google Gemini (formato `AIza...`).
    /// Só é usada se `provider = "gemini"`.
    #[serde(default)]
    pub gemini_api_key: String,

    /// Chave da API do xAI (formato `xai-...`).
    /// Só é usada se `provider = "xai"`.
    #[serde(default)]
    pub xai_api_key: String,

    /// Modelo a usar. **Deve corresponder ao provider ativo**:
    ///   - OpenAI: "gpt-6-luna", "o3-mini", "o1", etc.
    ///   - Anthropic: "claude-haiku-4-5-20251001", "claude-sonnet-4-6", etc.
    ///   - OpenRouter: "openai/gpt-4o-mini", "anthropic/claude-haiku-4.5", etc.
    ///   - Groq: "openai/gpt-oss-120b", "openai/gpt-oss-20b", etc.
    ///   - Gemini: "gemini-2.0-flash", "gemini-2.5-pro", etc.
    ///   - xAI: "grok-3-mini", "grok-4-latest", etc.
    ///
    /// Se estiver vazio, usamos o default do provider ativo (via `active_model`).
    #[serde(default)]
    pub llm_model: String,

    /// Config de tradução automática.
    #[serde(default)]
    pub translate: TranslateConfig,

    /// Que tipo de indicador visual mostrar durante gravação/processamento.
    #[serde(default)]
    pub visual_indicator: VisualIndicator,

    /// Customização visual da barra flutuante (posição, escala, opacidade,
    /// cor de destaque). Só tem efeito se `visual_indicator` usa floating.
    #[serde(default)]
    pub overlay: OverlayConfig,

    /// Combinação de atalho global (push-to-talk). Aceita o formato de
    /// accelerator do Tauri/Electron: `"F9"`, `"CommandOrControl+Shift+K"`,
    /// `"Alt+Space"` etc. Vazio ou inválido no arquivo → volta pro default.
    #[serde(default = "default_hotkey")]
    pub hotkey: String,

    /// Combinação de atalho pro modo hands-free: toque uma vez pra começar
    /// a gravar, toque de novo pra parar (não precisa segurar). Mesmo
    /// formato de accelerator do campo `hotkey`. Vazio = desativado — só
    /// push-to-talk fica ativo.
    #[serde(default)]
    pub hands_free_hotkey: String,

    /// Combinação de atalho pra recolar a última transcrição no app ativo,
    /// sem precisar regravar. Mesmo formato de accelerator dos outros dois.
    /// Vazio = desativado.
    #[serde(default)]
    pub repaste_hotkey: String,

    /// Atalho secundário de push-to-talk (opcional). Pode ser uma tecla do teclado
    /// (ex: "F8", "Ctrl+Shift+Space") ou um botão do mouse ("Mouse4", "Mouse5", "MiddleClick").
    #[serde(default)]
    pub secondary_hotkey: String,

    /// Atalho para alternar a tradução automática (ex: F10).
    #[serde(default = "default_translate_toggle_hotkey")]
    pub translate_toggle_hotkey: String,

    /// Onde transcrever: local (whisper.cpp) ou nuvem (OpenAI API).
    #[serde(default)]
    pub transcription_provider: TranscriptionProvider,

    /// Idioma esperado da fala no reconhecimento. Vazio mantém a detecção
    /// automática do Whisper (comportamento das versões anteriores). Quando
    /// preenchido, usamos o código ISO 639-1 tanto no modo local quanto nas
    /// APIs cloud, o que costuma melhorar precisão e reduzir a latência em
    /// ditados monolíngues.
    #[serde(default)]
    pub transcription_language: String,

    /// Qual modelo local usar (só relevante se `transcription_provider = local`).
    /// Se o arquivo ainda não foi baixado, a transcrição erra com uma mensagem
    /// pedindo pra ir em settings e baixar.
    #[serde(default)]
    pub whisper_model: WhisperModel,

    /// Dispositivo para inferência local: auto (GPU se disponível), gpu ou cpu.
    #[serde(default)]
    pub inference_device: InferenceDevice,

    /// Nome do dispositivo de entrada de áudio a usar (exatamente como
    /// `cpal` reporta em `Device::name()`). Vazio = usa o device default do
    /// SO. Se o dispositivo salvo não existir mais (desconectado), a
    /// gravação falha com uma mensagem pedindo pra escolher outro.
    #[serde(default)]
    pub microphone: String,

    /// Se `true`, o LLM ganha um hint contextual baseado no app onde a
    /// gravação foi disparada (chat casual x email formal x IDE etc.).
    /// Se `false`, o prompt é o mesmo pra qualquer app.
    #[serde(default = "default_true")]
    pub adapt_prompt_to_active_app: bool,

    /// Toca um beep curto ao começar a gravação e outro ao terminar o
    /// pipeline (texto colado). Ajuda como feedback quando o app está
    /// no tray e a janela principal não está visível.
    #[serde(default = "default_true")]
    pub sound_feedback: bool,

    /// Se `true`, pula a chamada de LLM e cola a transcrição bruta — mesmo
    /// que uma chave de API válida esteja configurada. Diferente de deixar
    /// a chave em branco: o usuário mantém a chave salva (e pode religar a
    /// formatação a qualquer momento) sem precisar apagar/recolar a chave.
    /// Também desativa a tradução automática, já que ela depende do LLM.
    #[serde(default)]
    pub skip_llm_formatting: bool,

    /// Se `true`, o app sobe direto para a bandeja do sistema, sem mostrar a
    /// janela principal. O hotkey e os serviços de background funcionam
    /// normalmente — só a janela fica escondida até o usuário clicar no
    /// ícone do tray. Padrão `false` (mantém o comportamento atual).
    #[serde(default)]
    pub start_minimized: bool,

    /// Se `true`, muta temporariamente o áudio principal do Windows durante a gravação
    /// para evitar que sons tocando na máquina (música, vídeos, chamadas) vazem no microfone.
    #[serde(default)]
    pub mute_audio_while_recording: bool,

    /// Indica se a inicialização com o Windows já foi configurada no primeiro boot.
    #[serde(default)]
    pub autostart_initialized: bool,

    /// Dicionário pessoal, termos frequentes e regras de substituição automática.
    #[serde(default)]
    pub dictionary: crate::dictionary::DictionaryConfig,

    /// Fonte preferencial para download de modelos locais (auto, github, huggingface, hf_mirror, custom).
    #[serde(default)]
    pub model_download_source: ModelDownloadSource,

    /// URL base customizada para download de modelos (usada quando model_download_source = custom ou auto).
    #[serde(default)]
    pub custom_model_url: String,

    /// Se `true`, remove o ponto final automático ao término das frases ditadas.
    #[serde(default)]
    pub remove_trailing_period: bool,

    /// Proxy HTTP/HTTPS opcional para redes corporativas restritas (ex: http://proxy.empresa.com:8080).
    /// Se vazio, utiliza a detecção automática de proxy do sistema operacional e variáveis de ambiente.
    #[serde(default)]
    pub http_proxy: String,

    /// Permite certificados SSL corporativos interceptados por proxies com inspeção de pacotes ou autoassinados.
    #[serde(default)]
    pub danger_accept_invalid_certs: bool,

    /// Guarda o estado anterior de `skip_llm_formatting` antes da tradução automática ser ativada,
    /// para restaurar exatamente a preferência do usuário quando a tradução for desativada.
    #[serde(default)]
    pub previous_skip_llm_formatting: Option<bool>,

    /// Indica se o tutorial/onboarding de primeiro acesso já foi concluído ou dispensado.
    #[serde(default)]
    pub onboarding_completed: bool,

    /// Token persistente do portal XDG RemoteDesktop no Linux Wayland
    /// (evita pedir permissão do sistema a cada ditado).
    #[serde(default)]
    pub wayland_portal_restore_token: String,

    /// Habilita captura opcional via /dev/input (evdev) no Linux para atalhos
    /// só com modificadores (ex: Ctrl+Super) e botões extras do mouse.
    #[serde(default)]
    pub linux_evdev_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslateConfig {
    /// Se ligado, o LLM traduz o texto para `target_language` em vez de
    /// apenas reformatar no idioma original.
    #[serde(default)]
    pub enabled: bool,

    /// Código de idioma alvo (ex: "en", "es", "fr"). Só usado se `enabled = true`.
    #[serde(default = "default_target_language")]
    pub target_language: String,
}

impl AppConfig {
    /// Retorna a chave da API do provider ativo (ou string vazia se não configurada).
    pub fn active_api_key(&self) -> &str {
        match self.provider {
            LlmProvider::Openai => &self.openai_api_key,
            LlmProvider::Anthropic => &self.anthropic_api_key,
            LlmProvider::Openrouter => &self.openrouter_api_key,
            LlmProvider::Groq => &self.groq_api_key,
            LlmProvider::Gemini => &self.gemini_api_key,
            LlmProvider::Xai => &self.xai_api_key,
        }
    }

    /// Retorna o modelo a usar (explícito no config ou default do provider).
    pub fn active_model(&self) -> &str {
        if !self.llm_model.trim().is_empty() {
            return &self.llm_model;
        }
        match self.provider {
            LlmProvider::Openai => DEFAULT_OPENAI_MODEL,
            LlmProvider::Anthropic => DEFAULT_ANTHROPIC_MODEL,
            LlmProvider::Openrouter => DEFAULT_OPENROUTER_MODEL,
            LlmProvider::Groq => DEFAULT_GROQ_MODEL,
            LlmProvider::Gemini => DEFAULT_GEMINI_MODEL,
            LlmProvider::Xai => DEFAULT_XAI_MODEL,
        }
    }

    /// Determina se a inferência local deve tentar utilizar aceleração por GPU.
    pub fn should_use_gpu(&self) -> bool {
        let hw = crate::hardware::detect_hardware();
        let has_nvidia = hw
            .gpus
            .iter()
            .any(|g| g.vendor.to_lowercase().contains("nvidia"));

        if !has_nvidia {
            return false;
        }

        match self.inference_device {
            InferenceDevice::Gpu => true,
            InferenceDevice::Cpu => false,
            InferenceDevice::Auto => hw.recommended_device == "gpu",
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            provider: LlmProvider::default(),
            openai_api_key: String::new(),
            anthropic_api_key: String::new(),
            openrouter_api_key: String::new(),
            groq_api_key: String::new(),
            gemini_api_key: String::new(),
            xai_api_key: String::new(),
            llm_model: String::new(),
            translate: TranslateConfig::default(),
            visual_indicator: VisualIndicator::default(),
            overlay: OverlayConfig::default(),
            hotkey: default_hotkey(),
            hands_free_hotkey: String::new(),
            repaste_hotkey: String::new(),
            secondary_hotkey: String::new(),
            translate_toggle_hotkey: default_translate_toggle_hotkey(),
            transcription_provider: TranscriptionProvider::default(),
            transcription_language: String::new(),
            whisper_model: WhisperModel::default(),
            inference_device: InferenceDevice::default(),
            microphone: String::new(),
            adapt_prompt_to_active_app: true,
            sound_feedback: true,
            skip_llm_formatting: false,
            start_minimized: false,
            mute_audio_while_recording: false,
            autostart_initialized: false,
            dictionary: crate::dictionary::DictionaryConfig::default(),
            model_download_source: ModelDownloadSource::default(),
            custom_model_url: String::new(),
            remove_trailing_period: false,
            http_proxy: String::new(),
            danger_accept_invalid_certs: false,
            previous_skip_llm_formatting: None,
            onboarding_completed: false,
            wayland_portal_restore_token: String::new(),
            linux_evdev_enabled: false,
        }
    }
}

/// Ajudante para o `#[serde(default = "default_true")]` acima — serde não
/// aceita literal `true` direto.
fn default_true() -> bool {
    true
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_language: default_target_language(),
        }
    }
}

fn default_target_language() -> String {
    "en".to_string()
}

fn default_hotkey() -> String {
    #[cfg(target_os = "windows")]
    {
        "Ctrl+Super".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        "F9".to_string()
    }
}

fn default_translate_toggle_hotkey() -> String {
    "F10".to_string()
}

/// Handle compartilhado para o config — guardado como state do Tauri.
pub type SharedConfig = Arc<Mutex<AppConfig>>;

/// Path do arquivo de config no disco.
pub fn config_file_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf> {
    let dir = app
        .path()
        .app_data_dir()
        .context("falha ao obter app data dir")?;
    // `create_dir_all` é idempotente — não erra se a pasta já existe.
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("falha ao criar app data dir em {}", dir.display()))?;
    Ok(dir.join("config.json"))
}

/// Carrega o config do disco. Se o arquivo não existir, retorna defaults
/// (não erra — é o caso normal na primeira execução).
pub fn load<R: Runtime>(app: &AppHandle<R>) -> Result<AppConfig> {
    let path = config_file_path(app)?;
    let bak_path = path.with_extension("json.bak");

    let parse_file = |p: &std::path::Path| -> Result<AppConfig> {
        let s = std::fs::read_to_string(p)
            .with_context(|| format!("falha ao ler config em {}", p.display()))?;
        let mut cfg: AppConfig = serde_json::from_str(&s)
            .with_context(|| format!("config.json inválido em {}", p.display()))?;
        if cfg.llm_model == "llama-3.3-70b-versatile" || cfg.llm_model == "llama-3.1-8b-instant" {
            cfg.llm_model = "openai/gpt-oss-20b".to_string();
        }
        Ok(cfg)
    };

    if !path.exists() {
        if bak_path.exists() {
            if let Ok(cfg) = parse_file(&bak_path) {
                return Ok(cfg);
            }
        }
        return Ok(AppConfig::default());
    }

    match parse_file(&path) {
        Ok(cfg) => Ok(cfg),
        Err(primary_err) => {
            if bak_path.exists() {
                if let Ok(cfg) = parse_file(&bak_path) {
                    eprintln!("[config] config.json corrompido ({:#}), restaurando backup", primary_err);
                    return Ok(cfg);
                }
            }
            // Preserva o arquivo corrompido para diagnóstico em vez de sobrescrevê-lo.
            let _ = std::fs::copy(&path, path.with_extension("json.corrupt"));
            Err(primary_err)
        }
    }
}

/// Salva o config no disco de forma atômica (escreve em `.tmp`, faz backup `.bak` e renomeia).
#[allow(dead_code)] // usado a partir da etapa 8 (UI de settings)
pub fn save<R: Runtime>(app: &AppHandle<R>, cfg: &AppConfig) -> Result<()> {
    let path = config_file_path(app)?;
    let tmp_path = path.with_extension("json.tmp");
    let bak_path = path.with_extension("json.bak");
    let s = serde_json::to_string_pretty(cfg).context("falha ao serializar config")?;
    std::fs::write(&tmp_path, &s)
        .with_context(|| format!("falha ao escrever config temporário em {}", tmp_path.display()))?;
    if path.exists() {
        let _ = std::fs::copy(&path, &bak_path);
    }
    std::fs::rename(&tmp_path, &path)
        .with_context(|| format!("falha ao atualizar config em {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_validity() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.provider, LlmProvider::Openai);
        if cfg!(target_os = "windows") {
            assert_eq!(cfg.hotkey, "Ctrl+Super");
        } else {
            assert_eq!(cfg.hotkey, "F9");
        }
        assert_eq!(cfg.transcription_provider, TranscriptionProvider::Local);
        assert_eq!(cfg.whisper_model, WhisperModel::ParakeetV3);
        assert_eq!(cfg.overlay.scale, 0.75);
    }

    #[test]
    fn test_backward_compatibility_empty_json() {
        // Garantia crítica: um config.json legado ou vazio ({}) deve ser deserializado
        // perfeitamente usando defaults para todos os campos, sem quebrar o app após updates.
        let empty_json = "{}";
        let parsed: Result<AppConfig, _> = serde_json::from_str(empty_json);
        assert!(parsed.is_ok(), "Falha ao deserializar JSON vazio: {:?}", parsed.err());
        let cfg = parsed.unwrap();
        assert_eq!(cfg.provider, LlmProvider::Openai);
        if cfg!(target_os = "windows") {
            assert_eq!(cfg.hotkey, "Ctrl+Super");
        } else {
            assert_eq!(cfg.hotkey, "F9");
        }
        assert_eq!(cfg.transcription_provider, TranscriptionProvider::Local);
    }

    #[test]
    fn test_config_serialization_roundtrip() {
        let original = AppConfig::default();
        let serialized = serde_json::to_string(&original).expect("falha ao serializar");
        let deserialized: AppConfig = serde_json::from_str(&serialized).expect("falha ao deserializar");
        assert_eq!(original.provider, deserialized.provider);
        assert_eq!(original.hotkey, deserialized.hotkey);
        assert_eq!(original.whisper_model, deserialized.whisper_model);
    }
}

