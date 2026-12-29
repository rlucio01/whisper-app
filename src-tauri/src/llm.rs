//! Formatação (+ tradução opcional) do texto transcrito via API de LLM.
//!
//! Suporta seis providers, escolhidos pelo `provider` do config:
//!   - **OpenAI** (`gpt-6-luna` por padrão) — Chat Completions API
//!   - **Anthropic** (`claude-haiku-4-5` por padrão) — Messages API
//!   - **OpenRouter** — gateway com centenas de modelos, API compatível OpenAI
//!   - **Groq** — inferência ultra-rápida (LPU), API compatível OpenAI
//!   - **Google Gemini** — API própria `generateContent`
//!   - **xAI** (Grok) — API compatível OpenAI
//!
//! Os quatro OpenAI-compat compartilham `call_openai_compatible()` — mudam
//! só o endpoint, a chave e alguns headers. Gemini e Anthropic têm as suas.
//!
//! ## Comportamento
//!
//! - Se a chave do provider ativo estiver **vazia**, ou se
//!   `config.skip_llm_formatting` estiver ligado, este serviço vira
//!   passthrough: emite `format-complete` com o texto original, sem chamar
//!   API alguma. O MVP funciona sem chave — a transcrição bruta ainda é útil.
//! - Com chave, envia o texto pro LLM com um prompt system que instrui:
//!   reformatar (remover hesitações, corrigir pontuação, manter tom informal)
//!   e opcionalmente traduzir para outro idioma.
//!
//! ## Thread dedicada
//!
//! Mesmo padrão de [`crate::audio`] e [`crate::transcription`]. A thread
//! escuta em um `mpsc::channel` — cada mensagem é o texto bruto para formatar.
//! A chamada HTTP é bloqueante (via `reqwest::blocking`), então cada request
//! bloqueia essa thread — não bloqueia o UI nem o hotkey.

use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::active_app::{ActiveApp, AppCategory, SharedActiveApp};
use crate::config::{AppConfig, LlmProvider, SharedConfig};
use crate::insert;
use crate::sound;
use crate::visual;

const OPENAI_ENDPOINT: &str = "https://api.openai.com/v1/chat/completions";
const ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const OPENROUTER_ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
const GROQ_ENDPOINT: &str = "https://api.groq.com/openai/v1/chat/completions";
const XAI_ENDPOINT: &str = "https://api.x.ai/v1/chat/completions";
/// Gemini usa `{endpoint}/{model}:generateContent?key={api_key}` — não é o
/// mesmo formato de POST + Bearer dos outros. Ver `call_gemini`.
const GEMINI_ENDPOINT_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Headers opcionais que o OpenRouter recomenda para aparecer nos rankings
/// deles e ajudar em atribuição de tráfego. Não são obrigatórios pra API
/// funcionar, mas custam quase nada.
const OPENROUTER_APP_URL: &str = "https://github.com/rlucio01/whisper-app";
const OPENROUTER_APP_TITLE: &str = "Whisper App";

/// Limite de tokens da resposta. Ditado curto raramente passa de algumas
/// centenas — 2048 dá folga sem correr risco de truncar.
const MAX_TOKENS: u32 = 2048;

/// Timeout total da chamada HTTP (conexão + resposta). Se o LLM demorar
/// mais que isso, aborta e o usuário vê "format-error".
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Último texto formatado com sucesso — lido pelo atalho "recolar última
/// transcrição" em `hotkey.rs`. `None` até o primeiro ditado da sessão (ou
/// semeado com a entrada mais recente do histórico no boot — ver `lib.rs`).
pub type SharedLastTranscript = Arc<Mutex<Option<String>>>;

pub struct LlmService {
    cmd_tx: mpsc::Sender<String>,
}

impl LlmService {
    pub fn spawn<R: Runtime>(app: AppHandle<R>, config: SharedConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();

        // Um único client reutilizado entre todas as chamadas. Isso mantém
        // o pool de conexões (com keep-alive TLS) quente — economiza o
        // handshake em cada request. Diferença é significativa: ~200-400ms
        // por chamada em vez de estabelecer TLS do zero toda vez.
        let (http_proxy, danger_accept_invalid_certs) = config
            .lock()
            .map(|g| (g.http_proxy.trim().to_string(), g.danger_accept_invalid_certs))
            .unwrap_or_else(|_| (String::new(), false));

        let mut builder = reqwest::blocking::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(4);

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
                "llm",
                &format!("Falha ao construir HTTP client customizado ({e}); usando cliente padrão."),
            );
            reqwest::blocking::Client::new()
        });

        thread::spawn(move || llm_thread_loop(cmd_rx, app, config, client));
        Self { cmd_tx }
    }

    /// Enfileira uma formatação. Não bloqueia.
    pub fn format(&self, raw_text: String) {
        let _ = self.cmd_tx.send(raw_text);
    }
}

fn llm_thread_loop<R: Runtime>(
    cmd_rx: mpsc::Receiver<String>,
    app: AppHandle<R>,
    config: SharedConfig,
    client: reqwest::blocking::Client,
) {
    while let Ok(raw_text) = cmd_rx.recv() {
        // Snapshot do config no momento da chamada. Se a UI de settings
        // mudar algo enquanto uma request está em curso, a próxima usa
        // a nova config — não afeta a atual.
        let cfg = match config.lock() {
            Ok(g) => g.clone(),
            Err(_) => {
                let _ = app.emit("format-error", "config mutex envenenado".to_string());
                continue;
            }
        };

        // App que estava em foco no F9 (capturado por `hotkey.rs`). Sempre
        // lido — o `target_hwnd` dele é usado mais abaixo pra restaurar o
        // foco antes de colar, independente do hint pro LLM estar ligado.
        let captured_active_app = app
            .state::<SharedActiveApp>()
            .lock()
            .ok()
            .and_then(|g| g.clone());

        // Se o usuário tem "adaptar ao app ativo" ligado, passamos o app pra
        // enriquecer o prompt. Se estiver desligado, passa `None` pro LLM
        // mesmo tendo a info (ela ainda serve pra restaurar o foco).
        let active_app = if cfg.adapt_prompt_to_active_app {
            captured_active_app.clone()
        } else {
            None
        };

        // Clona antes do if/else abaixo — `raw_text` é movido pro branch de
        // passthrough, então sem isso ficaria inacessível depois pro histórico.
        let raw_text_for_history = raw_text.clone();

        // Determina o texto final: LLM formatado, ou passthrough se sem chave
        // ou se o usuário pediu explicitamente pra pular a formatação.
        let final_text = if cfg.skip_llm_formatting || cfg.active_api_key().trim().is_empty() {
            raw_text
        } else {
            let _ = app.emit("formatting-started", ());
            let result = match cfg.provider {
                LlmProvider::Openai => call_openai_compatible(
                    &app,
                    &client,
                    &raw_text,
                    &cfg,
                    active_app.as_ref(),
                    OpenaiCompatConfig::openai(&cfg.openai_api_key),
                ),
                LlmProvider::Openrouter => call_openai_compatible(
                    &app,
                    &client,
                    &raw_text,
                    &cfg,
                    active_app.as_ref(),
                    OpenaiCompatConfig::openrouter(&cfg.openrouter_api_key),
                ),
                LlmProvider::Groq => call_openai_compatible(
                    &app,
                    &client,
                    &raw_text,
                    &cfg,
                    active_app.as_ref(),
                    OpenaiCompatConfig::groq(&cfg.groq_api_key),
                ),
                LlmProvider::Xai => call_openai_compatible(
                    &app,
                    &client,
                    &raw_text,
                    &cfg,
                    active_app.as_ref(),
                    OpenaiCompatConfig::xai(&cfg.xai_api_key),
                ),
                LlmProvider::Anthropic => {
                    call_anthropic(&client, &raw_text, &cfg, active_app.as_ref())
                }
                LlmProvider::Gemini => {
                    call_gemini(&client, &raw_text, &cfg, active_app.as_ref())
                }
            };
            match result {
                Ok(t) => t,
                Err(e) => {
                    let _ = app.emit("format-error", format!("{:#}", e));
                    visual::set(&app, visual::State::Idle);
                    continue;
                }
            }
        };

        // Remove travessões automáticos inseridos por modelos de IA
        let final_text = final_text
            .replace(" — ", ", ")
            .replace(" – ", ", ")
            .replace('—', ",")
            .replace('–', "-");

        // Aplica substituições configuradas no dicionário pessoal
        let final_text = if cfg.dictionary.enabled {
            crate::dictionary::apply_replacements(&final_text, &cfg.dictionary.replacements)
        } else {
            final_text
        };

        // Remove ponto final do término da frase caso configurado pelo usuário
        let final_text = if cfg.remove_trailing_period {
            strip_trailing_period(&final_text)
        } else {
            final_text
        };

        // Registra no rastreador de frequência para sugerir vocabulário
        crate::dictionary::record_dictated_text(&app, &final_text);

        // Sempre emite o texto pronto — a UI mostra antes da colagem.
        let _ = app.emit("format-complete", final_text.clone());

        // Salva no histórico e atualiza o "último texto" (se não for vazio —
        // evita poluir com toques acidentais de hotkey que não capturaram
        // fala nenhuma).
        if !final_text.trim().is_empty() {
            crate::history::append(&app, &raw_text_for_history, &final_text);
            if let Some(state) = app.try_state::<SharedLastTranscript>() {
                if let Ok(mut guard) = state.lock() {
                    *guard = Some(final_text.clone());
                }
            }
        }

        // Cola no app ativo, restaurando o foco pra janela que estava ativa
        // no F9 (protege contra qualquer coisa que tenha roubado o foco
        // durante os segundos de transcrição/formatação). Falha aqui não
        // bloqueia — o usuário ainda vê o texto na UI e pode copiar manualmente.
        let target_hwnd = captured_active_app.as_ref().and_then(|a| a.target_hwnd);
        let pasted = match insert::paste_text_with_app(Some(&app), &final_text, target_hwnd) {
            Ok(insert::PasteOutcome::Pasted) => {
                let _ = app.emit("text-inserted", ());
                true
            }
            Ok(insert::PasteOutcome::CopiedOnly { reason }) => {
                let _ = app.emit("text-copied-only", reason);
                true
            }
            Err(e) => {
                let _ = app.emit("insert-error", format!("{:#}", e));
                false
            }
        };

        // Pipeline concluído — esconde overlay e restaura tray.
        visual::set(&app, visual::State::Idle);

        // Beep de fim só toca se realmente coubemos o texto no app. Erro
        // já foi sinalizado por `insert-error` (e o overlay some).
        if pasted {
            sound::play(&app, sound::Kind::End);
        }
    }
}

// ---------- OpenAI-compatível (OpenAI, OpenRouter, Groq, xAI) ----------

/// Configuração de um endpoint OpenAI-compatível. Os quatro providers
/// (OpenAI, OpenRouter, Groq, xAI) compartilham o mesmo request/response;
/// só variam URL, chave e alguns headers.
struct OpenaiCompatConfig<'a> {
    endpoint: &'static str,
    api_key: &'a str,
    /// Nome do provider — só usado em mensagens de erro pra facilitar debug.
    label: &'static str,
    /// Headers extras que alguns providers pedem/aceitam (ex: OpenRouter
    /// recomenda `HTTP-Referer` e `X-Title` pra atribuição de tráfego).
    extra_headers: &'static [(&'static str, &'static str)],
}

impl<'a> OpenaiCompatConfig<'a> {
    fn openai(api_key: &'a str) -> Self {
        Self {
            endpoint: OPENAI_ENDPOINT,
            api_key,
            label: "OpenAI",
            extra_headers: &[],
        }
    }
    fn openrouter(api_key: &'a str) -> Self {
        Self {
            endpoint: OPENROUTER_ENDPOINT,
            api_key,
            label: "OpenRouter",
            extra_headers: &[
                ("HTTP-Referer", OPENROUTER_APP_URL),
                ("X-Title", OPENROUTER_APP_TITLE),
            ],
        }
    }
    fn groq(api_key: &'a str) -> Self {
        Self {
            endpoint: GROQ_ENDPOINT,
            api_key,
            label: "Groq",
            extra_headers: &[],
        }
    }
    fn xai(api_key: &'a str) -> Self {
        Self {
            endpoint: XAI_ENDPOINT,
            api_key,
            label: "xAI",
            extra_headers: &[],
        }
    }
}

fn call_openai_compatible<R: Runtime>(
    app: &AppHandle<R>,
    client: &reqwest::blocking::Client,
    raw_text: &str,
    cfg: &AppConfig,
    active_app: Option<&ActiveApp>,
    provider: OpenaiCompatConfig<'_>,
) -> Result<String> {
    let system_prompt = build_system_prompt(cfg, active_app);

    let model_name = cfg.active_model();
    let is_openai_new = is_openai_reasoning_model(cfg.provider, model_name);
    let is_openai_gpt6 = cfg.provider == LlmProvider::Openai && model_name.starts_with("gpt-6");

    let body = OpenaiRequest {
        model: model_name,
        max_tokens: if is_openai_new { None } else { Some(MAX_TOKENS) },
        max_completion_tokens: if is_openai_new { Some(MAX_TOKENS) } else { None },
        reasoning_effort: if is_openai_gpt6 { Some("none") } else { None },
        messages: vec![
            OpenaiMessage {
                role: "system",
                content: &system_prompt,
            },
            OpenaiMessage {
                role: "user",
                content: raw_text,
            },
        ],
    };

    let mut req = client
        .post(provider.endpoint)
        .bearer_auth(provider.api_key)
        .header("content-type", "application/json");
    for (k, v) in provider.extra_headers {
        req = req.header(*k, *v);
    }

    let response = req
        .json(&body)
        .send()
        .with_context(|| format!("falha ao enviar request para a API {}", provider.label))?;

    let headers = response.headers().clone();
    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .unwrap_or_else(|_| "(sem corpo de resposta)".to_string());
        return Err(format_llm_error(provider.label, status, &body));
    }

    let parsed: OpenaiResponse = response
        .json()
        .with_context(|| format!("resposta da {} não é JSON válido", provider.label))?;

    let total_tokens = parsed.usage.as_ref().map(|u| u.total_tokens).unwrap_or(0);
    if let Some(usage_state) = app.try_state::<crate::usage::SharedUsage>() {
        if let Ok(mut u) = usage_state.lock() {
            u.record_llm(provider.label, total_tokens, Some(&headers));
        }
    }

    let text = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("resposta da {} veio sem `choices`", provider.label))?
        .message
        .content;

    if text.trim().is_empty() {
        return Err(anyhow!("resposta da {} veio sem texto", provider.label));
    }

    Ok(text.trim().to_string())
}

// ---------- Anthropic ----------

fn call_anthropic(
    client: &reqwest::blocking::Client,
    raw_text: &str,
    cfg: &AppConfig,
    active_app: Option<&ActiveApp>,
) -> Result<String> {
    let system_prompt = build_system_prompt(cfg, active_app);

    let body = AnthropicRequest {
        model: cfg.active_model(),
        max_tokens: MAX_TOKENS,
        system: &system_prompt,
        messages: vec![AnthropicMessage {
            role: "user",
            content: raw_text,
        }],
    };

    let response = client
        .post(ANTHROPIC_ENDPOINT)
        .header("x-api-key", &cfg.anthropic_api_key)
        .header("anthropic-version", ANTHROPIC_API_VERSION)
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .context("falha ao enviar request para a API Anthropic")?;

    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .unwrap_or_else(|_| "(sem corpo de resposta)".to_string());
        return Err(format_llm_error("Anthropic", status, &body));
    }

    let parsed: AnthropicResponse = response
        .json()
        .context("resposta da Anthropic não é JSON válido")?;

    // A API retorna um array de "blocks" — normalmente só um bloco de texto
    // para nosso caso (sem tool use). Concatenamos os text blocks.
    let text: String = parsed
        .content
        .into_iter()
        .filter_map(|block| match block {
            AnthropicBlock::Text { text } => Some(text),
        })
        .collect::<Vec<_>>()
        .join("");

    if text.trim().is_empty() {
        return Err(anyhow!("resposta da Anthropic veio sem texto"));
    }

    Ok(text.trim().to_string())
}

// ---------- Google Gemini ----------

fn call_gemini(
    client: &reqwest::blocking::Client,
    raw_text: &str,
    cfg: &AppConfig,
    active_app: Option<&ActiveApp>,
) -> Result<String> {
    let system_prompt = build_system_prompt(cfg, active_app);
    let model = cfg.active_model();

    // Gemini passa a chave como query param `?key=...` (não no header).
    // O modelo entra no path: `.../models/{model}:generateContent`.
    let url = format!(
        "{}/{}:generateContent?key={}",
        GEMINI_ENDPOINT_BASE, model, cfg.gemini_api_key
    );

    let body = GeminiRequest {
        system_instruction: GeminiSystem {
            parts: vec![GeminiPart {
                text: &system_prompt,
            }],
        },
        contents: vec![GeminiContent {
            role: "user",
            parts: vec![GeminiPart { text: raw_text }],
        }],
        generation_config: GeminiGenerationConfig {
            max_output_tokens: MAX_TOKENS,
        },
    };

    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .context("falha ao enviar request para a API Gemini")?;

    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .unwrap_or_else(|_| "(sem corpo de resposta)".to_string());
        return Err(format_llm_error("Gemini", status, &body));
    }

    let parsed: GeminiResponse = response
        .json()
        .context("resposta da Gemini não é JSON válido")?;

    // Concatena todos os `parts.text` do primeiro candidato (normalmente há
    // só um). Gemini raramente devolve múltiplos parts para texto simples.
    let text: String = parsed
        .candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("resposta da Gemini veio sem `candidates`"))?
        .content
        .parts
        .into_iter()
        .map(|p| p.text)
        .collect::<Vec<_>>()
        .join("");

    if text.trim().is_empty() {
        return Err(anyhow!("resposta da Gemini veio sem texto"));
    }

    Ok(text.trim().to_string())
}

/// Chamada direta ao LLM ativo com prompt e mensagens customizadas (usado para atas e diarização).
pub fn call_llm_custom<R: Runtime>(
    app: &AppHandle<R>,
    system_prompt: &str,
    user_message: &str,
    max_tokens: Option<u32>,
) -> Result<String> {
    let cfg = app
        .state::<SharedConfig>()
        .lock()
        .map_err(|_| anyhow!("mutex de config envenenado"))?
        .clone();

    if cfg.active_api_key().trim().is_empty() {
        return Err(anyhow!(
            "Nenhuma chave de API configurada para o provedor {:?}. Vá em Configurações para adicionar.",
            cfg.provider
        ));
    }

    let (http_proxy, danger_accept_invalid_certs) =
        (cfg.http_proxy.trim().to_string(), cfg.danger_accept_invalid_certs);
    let mut builder = reqwest::blocking::Client::builder().timeout(Duration::from_secs(120));

    if !http_proxy.is_empty() {
        if let Ok(proxy) = reqwest::Proxy::all(&http_proxy) {
            builder = builder.proxy(proxy);
        }
    }
    if danger_accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    let client = builder.build().context("falha ao criar client HTTP")?;
    let max_tokens = max_tokens.unwrap_or(4000);

    match cfg.provider {
        LlmProvider::Openai | LlmProvider::Openrouter | LlmProvider::Groq | LlmProvider::Xai => {
            let provider_config = match cfg.provider {
                LlmProvider::Openai => OpenaiCompatConfig::openai(&cfg.openai_api_key),
                LlmProvider::Openrouter => OpenaiCompatConfig::openrouter(&cfg.openrouter_api_key),
                LlmProvider::Groq => OpenaiCompatConfig::groq(&cfg.groq_api_key),
                LlmProvider::Xai => OpenaiCompatConfig::xai(&cfg.xai_api_key),
                _ => unreachable!(),
            };

            let model_name = cfg.active_model();
            let is_openai_new = is_openai_reasoning_model(cfg.provider, model_name);
            let is_openai_gpt6 =
                cfg.provider == LlmProvider::Openai && model_name.starts_with("gpt-6");

            let body = OpenaiRequest {
                model: model_name,
                max_tokens: if is_openai_new { None } else { Some(max_tokens) },
                max_completion_tokens: if is_openai_new { Some(max_tokens) } else { None },
                reasoning_effort: if is_openai_gpt6 { Some("none") } else { None },
                messages: vec![
                    OpenaiMessage {
                        role: "system",
                        content: system_prompt,
                    },
                    OpenaiMessage {
                        role: "user",
                        content: user_message,
                    },
                ],
            };

            let mut req = client
                .post(provider_config.endpoint)
                .bearer_auth(provider_config.api_key)
                .header("content-type", "application/json");
            for (k, v) in provider_config.extra_headers {
                req = req.header(*k, *v);
            }

            let response = req
                .json(&body)
                .send()
                .with_context(|| format!("falha ao enviar request para {}", provider_config.label))?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().unwrap_or_default();
                return Err(format_llm_error(provider_config.label, status, &body));
            }

            let parsed: OpenaiResponse = response.json().context("resposta não é JSON válido")?;
            let text = parsed
                .choices
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("resposta sem choices"))?
                .message
                .content;
            Ok(text.trim().to_string())
        }
        LlmProvider::Anthropic => {
            let body = AnthropicRequest {
                model: cfg.active_model(),
                max_tokens,
                system: system_prompt,
                messages: vec![AnthropicMessage {
                    role: "user",
                    content: user_message,
                }],
            };

            let response = client
                .post(ANTHROPIC_ENDPOINT)
                .header("x-api-key", &cfg.anthropic_api_key)
                .header("anthropic-version", ANTHROPIC_API_VERSION)
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .context("falha ao enviar request para a Anthropic")?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().unwrap_or_default();
                return Err(format_llm_error("Anthropic", status, &body));
            }

            let parsed: AnthropicResponse = response.json().context("resposta não é JSON válido")?;
            let text: String = parsed
                .content
                .into_iter()
                .filter_map(|block| match block {
                    AnthropicBlock::Text { text } => Some(text),
                })
                .collect::<Vec<_>>()
                .join("");
            Ok(text.trim().to_string())
        }
        LlmProvider::Gemini => {
            let model = cfg.active_model();
            let url = format!(
                "{}/{}:generateContent?key={}",
                GEMINI_ENDPOINT_BASE, model, cfg.gemini_api_key
            );

            let body = GeminiRequest {
                system_instruction: GeminiSystem {
                    parts: vec![GeminiPart { text: system_prompt }],
                },
                contents: vec![GeminiContent {
                    role: "user",
                    parts: vec![GeminiPart { text: user_message }],
                }],
                generation_config: GeminiGenerationConfig {
                    max_output_tokens: max_tokens,
                },
            };

            let response = client
                .post(&url)
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .context("falha ao enviar request para a Gemini")?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().unwrap_or_default();
                return Err(format_llm_error("Gemini", status, &body));
            }

            let parsed: GeminiResponse = response.json().context("resposta não é JSON válido")?;
            let text: String = parsed
                .candidates
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("resposta sem candidates"))?
                .content
                .parts
                .into_iter()
                .map(|p| p.text)
                .collect::<Vec<_>>()
                .join("");
            Ok(text.trim().to_string())
        }
    }
}

// ---------- Prompt ----------

/// Monta o system prompt combinando reformatação + hint contextual do app +
/// tradução opcional numa única chamada (evita 2 round-trips). O prompt é o
/// mesmo para os dois providers — tanto GPT quanto Claude seguem instruções
/// em português bem.
fn build_system_prompt(cfg: &AppConfig, active_app: Option<&ActiveApp>) -> String {
    let mut rules = String::from(
        "Você reformata texto ditado por voz para deixá-lo natural, bem \
         pontuado e sem hesitações.\n\n\
         Regras:\n\
         - Corrija pontuação, capitalização e concordância gramatical.\n\
         - Remova hesitações e muletas: \"ah\", \"uhm\", \"tipo\", \"então\" \
         quando não fizer sentido, palavras repetidas por engano.\n\
         - Mantenha o significado original e o tom do usuário, sem \
         formalizar demais nem parafrasear sem necessidade.\n\
         - Não use travessões (— ou –) no texto gerado; use vírgulas, dois-pontos ou pontos quando necessário.\n\
         - Não adicione informação que não estava no áudio nem interprete \
         além do que foi dito.\n\
         - Responda APENAS com o texto reformatado, sem preâmbulo, sem \
         explicação, sem aspas ao redor.",
    );

    if let Some(app) = active_app {
        if let Some(hint) = context_hint_for(app) {
            rules.push_str("\n\n");
            rules.push_str(&hint);
        }
    }

    if cfg.translate.enabled {
        rules.push_str(&format!(
            "\n\n- Traduza o texto reformatado para o idioma cujo código ISO é \
             \"{}\". Mantenha as demais regras acima aplicadas ao texto \
             traduzido.",
            cfg.translate.target_language
        ));
    }

    if cfg.dictionary.enabled && !cfg.dictionary.custom_words.is_empty() {
        let valid_words: Vec<&str> = cfg
            .dictionary
            .custom_words
            .iter()
            .map(|w| w.trim())
            .filter(|w| !w.is_empty())
            .collect();
        if !valid_words.is_empty() {
            rules.push_str(&format!(
                "\n\n- Vocabulário preferido do usuário (mantenha a grafia e capitalização exatas destes termos caso sejam ditados): {}.",
                valid_words.join(", ")
            ));
        }
    }

    if cfg.remove_trailing_period {
        rules.push_str(
            "\n\n- NÃO coloque ponto final (.) no término da frase ou resposta, \
             a menos que seja reticências (...) ou pontuação interrogativa (?) ou exclamativa (!)."
        );
    }

    rules
}

/// Remove ponto final (.) ao término da frase ditada, preservando reticências (...),
/// ponto de interrogação (?) e ponto de exclamação (!).
pub fn strip_trailing_period(text: &str) -> String {
    let trimmed = text.trim_end();
    if trimmed.ends_with('.') && !trimmed.ends_with("...") {
        trimmed[..trimmed.len() - 1].trim_end().to_string()
    } else {
        text.to_string()
    }
}

/// Retorna um trecho adicional de prompt baseado na categoria do app em foco.
/// `None` = usar apenas as regras genéricas (não adiciona nada).
fn context_hint_for(app: &ActiveApp) -> Option<String> {
    // Se não temos nome de exe, não temos como classificar.
    if app.exe_name.is_empty() {
        return None;
    }

    // Cada categoria vira uma frase curta que orienta o tom sem sobrepor as
    // regras genéricas. Título da janela vai como contexto extra (o LLM decide
    // se usa — ex: se o título contém "Gmail" num navegador, entende email).
    let base = match app.category() {
        AppCategory::Chat => {
            "Contexto: o texto vai ser colado num app de chat/mensageria; \
             use tom informal e conversacional, mantenha frases curtas."
        }
        AppCategory::Email => {
            "Contexto: o texto vai ser colado num cliente de email; use tom \
             um pouco mais estruturado e formal do que chat, mas ainda natural. \
             Se o ditado começar como resposta, mantenha isso."
        }
        AppCategory::Code => {
            "Contexto: o texto vai ser colado num editor de código ou IDE; \
             preserve nomes técnicos, variáveis, funções, sintaxe e trechos \
             de código exatamente como ditados. Se o usuário ditar código, \
             não parafraseie."
        }
        AppCategory::Document => {
            "Contexto: o texto vai ser colado num editor de documentos; o \
             usuário provavelmente está redigindo prosa mais longa e estruturada. \
             Pode usar frases mais elaboradas, mas sem inventar conteúdo."
        }
        AppCategory::Terminal => {
            "Contexto: o texto vai ser colado num terminal/shell; se o ditado \
             for claramente um comando, mantenha a sintaxe exata (flags, paths, \
             pipes) sem \"reformatar\" gramaticalmente. Não adicione pontuação \
             que quebraria o comando."
        }
        AppCategory::Browser => {
            "Contexto: o texto vai ser colado numa página web; use tom neutro \
             e adaptável, sem assumir se é chat, email ou formulário."
        }
        AppCategory::Other => return None,
    };

    // Anexa o título da janela como pista adicional.
    let mut hint = String::from(base);
    let title = app.window_title.trim();
    if !title.is_empty() {
        hint.push_str(&format!(
            "\nApp em foco: {}, janela: \"{}\".",
            app.exe_name, title
        ));
    } else {
        hint.push_str(&format!("\nApp em foco: {}.", app.exe_name));
    }

    Some(hint)
}

// ---------- Tipos do JSON: OpenAI Chat Completions ----------

fn is_openai_reasoning_model(provider: LlmProvider, model: &str) -> bool {
    if provider != LlmProvider::Openai {
        return false;
    }
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("gpt-5")
        || m.starts_with("gpt-6")
        || m.starts_with("o1")
        || m.starts_with("o3")
}

#[derive(Serialize)]
struct OpenaiRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    messages: Vec<OpenaiMessage<'a>>,
}

#[derive(Serialize)]
struct OpenaiMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct OpenaiResponse {
    choices: Vec<OpenaiChoice>,
    #[serde(default)]
    usage: Option<OpenaiUsage>,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct OpenaiUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    #[serde(default)]
    total_tokens: u32,
}

#[derive(Deserialize)]
struct OpenaiChoice {
    message: OpenaiResponseMessage,
}

#[derive(Deserialize)]
struct OpenaiResponseMessage {
    content: String,
}

// ---------- Tipos do JSON: Anthropic Messages ----------

#[derive(Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    system: &'a str,
    messages: Vec<AnthropicMessage<'a>>,
}

#[derive(Serialize)]
struct AnthropicMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicBlock>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum AnthropicBlock {
    #[serde(rename = "text")]
    Text { text: String },
}

// ---------- Tipos do JSON: Google Gemini generateContent ----------

#[derive(Serialize)]
struct GeminiRequest<'a> {
    system_instruction: GeminiSystem<'a>,
    contents: Vec<GeminiContent<'a>>,
    #[serde(rename = "generationConfig")]
    generation_config: GeminiGenerationConfig,
}

#[derive(Serialize)]
struct GeminiSystem<'a> {
    parts: Vec<GeminiPart<'a>>,
}

#[derive(Serialize)]
struct GeminiContent<'a> {
    role: &'a str,
    parts: Vec<GeminiPart<'a>>,
}

#[derive(Serialize)]
struct GeminiPart<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct GeminiGenerationConfig {
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: GeminiResponseContent,
}

#[derive(Deserialize)]
struct GeminiResponseContent {
    parts: Vec<GeminiResponsePart>,
}

#[derive(Deserialize)]
struct GeminiResponsePart {
    #[serde(default)]
    text: String,
}

fn format_llm_error(provider: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    if body.contains("<html") || body.contains("<!DOCTYPE") || body.contains("blocked by your organization") {
        let reason = if let Some(start) = body.find("id=\"reason-text\">") {
            let rest = &body[start + 17..];
            if let Some(end) = rest.find("</p>") {
                format!("Motivo do filtro: {}", &rest[..end].trim())
            } else {
                "Filtro corporativo: categoria de IA Generativa bloqueada.".to_string()
            }
        } else if body.contains("Forcepoint") || body.contains("Websense") || body.contains("Zscaler") {
            "Conexão interceptada pelo firewall/proxy de segurança corporativo.".to_string()
        } else {
            "Acesso bloqueado pela política de segurança da sua empresa.".to_string()
        };

        anyhow!(
            "Acesso à API da {} bloqueado pelo firewall da empresa (HTTP {}).\n{}\n\nDica: Para utilizar o aplicativo na rede corporativa sem depender de conexão externa, ative a opção \"Pular formatação por IA\" nas Configurações.",
            provider,
            status,
            reason
        )
    } else {
        anyhow!("{} API retornou {}: {}", provider, status, body)
    }
}

/// Testa a conectividade e a validade de uma chave de API para o provedor selecionado.
pub fn test_api_key_connection(provider: &str, api_key: &str) -> Result<String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err(anyhow!("A chave de API não pode estar vazia."));
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .context("Falha ao inicializar o cliente HTTP.")?;

    match provider.to_lowercase().as_str() {
        "groq" => {
            let body = serde_json::json!({
                "model": "openai/gpt-oss-20b",
                "max_tokens": 5,
                "messages": [{"role": "user", "content": "ping"}]
            });
            let resp = client
                .post(GROQ_ENDPOINT)
                .bearer_auth(key)
                .json(&body)
                .send()
                .context("Falha ao comunicar com os servidores do Groq. Verifique sua conexão à internet.")?;

            let status = resp.status();
            if status.is_success() {
                Ok("Conexão com o Groq estabelecida com sucesso! IA gratuita pronta para uso.".to_string())
            } else if status.as_u16() == 401 {
                Err(anyhow!("Chave inválida. Verifique se copiou a chave completa começando com 'gsk_'."))
            } else if status.as_u16() == 429 {
                Err(anyhow!("Chave válida, mas o limite temporário de requisições foi atingido. Aguarde alguns instantes."))
            } else {
                let err_text = resp.text().unwrap_or_default();
                Err(anyhow!("Erro ao validar chave com o Groq (HTTP {}): {}", status, err_text))
            }
        }
        "openai" => {
            let body = serde_json::json!({
                "model": "gpt-6-luna",
                "max_completion_tokens": 16,
                "reasoning_effort": "none",
                "messages": [{"role": "user", "content": "ping"}]
            });
            let resp = client
                .post(OPENAI_ENDPOINT)
                .bearer_auth(key)
                .json(&body)
                .send()
                .context("Falha ao comunicar com os servidores da OpenAI. Verifique sua conexão à internet.")?;

            let status = resp.status();
            if status.is_success() {
                Ok("Conexão com a OpenAI estabelecida com sucesso! IA pronta para uso.".to_string())
            } else if status.as_u16() == 401 {
                Err(anyhow!("Chave inválida. Verifique se copiou a chave completa começando com 'sk-'."))
            } else if status.as_u16() == 429 {
                Err(anyhow!("Chave reconhecida, mas os créditos da sua conta OpenAI acabaram ou o limite de requisições foi atingido."))
            } else {
                let err_text = resp.text().unwrap_or_default();
                Err(anyhow!("Erro ao validar chave com a OpenAI (HTTP {}): {}", status, err_text))
            }
        }
        "gemini" => {
            let url = format!(
                "{}/gemini-2.0-flash:generateContent?key={}",
                GEMINI_ENDPOINT_BASE, key
            );
            let body = serde_json::json!({
                "contents": [{"parts": [{"text": "ping"}]}]
            });
            let resp = client
                .post(&url)
                .json(&body)
                .send()
                .context("Falha ao comunicar com a API do Google Gemini.")?;

            let status = resp.status();
            if status.is_success() {
                Ok("Conexão com o Google Gemini estabelecida com sucesso!".to_string())
            } else {
                Err(anyhow!("Chave do Google Gemini inválida ou sem permissão de acesso."))
            }
        }
        "anthropic" => {
            let body = serde_json::json!({
                "model": "claude-3-5-haiku-20241022",
                "max_tokens": 5,
                "messages": [{"role": "user", "content": "ping"}]
            });
            let resp = client
                .post(ANTHROPIC_ENDPOINT)
                .header("x-api-key", key)
                .header("anthropic-version", ANTHROPIC_API_VERSION)
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .context("Falha ao comunicar com os servidores da Anthropic.")?;

            let status = resp.status();
            if status.is_success() {
                Ok("Conexão com a Anthropic estabelecida com sucesso!".to_string())
            } else {
                Err(anyhow!("Chave da Anthropic inválida ou sem permissão."))
            }
        }
        "openrouter" => {
            let body = serde_json::json!({
                "model": "openai/gpt-4o-mini",
                "max_tokens": 5,
                "messages": [{"role": "user", "content": "ping"}]
            });
            let resp = client
                .post(OPENROUTER_ENDPOINT)
                .bearer_auth(key)
                .header("content-type", "application/json")
                .header("HTTP-Referer", OPENROUTER_APP_URL)
                .header("X-Title", OPENROUTER_APP_TITLE)
                .json(&body)
                .send()
                .context("Falha ao comunicar com o OpenRouter.")?;

            let status = resp.status();
            if status.is_success() {
                Ok("Conexão com o OpenRouter estabelecida com sucesso!".to_string())
            } else {
                Err(anyhow!("Chave do OpenRouter inválida ou sem saldo disponível."))
            }
        }
        "xai" => {
            let body = serde_json::json!({
                "model": "grok-3-mini",
                "max_tokens": 5,
                "messages": [{"role": "user", "content": "ping"}]
            });
            let resp = client
                .post(XAI_ENDPOINT)
                .bearer_auth(key)
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .context("Falha ao comunicar com a xAI (Grok).")?;

            let status = resp.status();
            if status.is_success() {
                Ok("Conexão com a xAI (Grok) estabelecida com sucesso!".to_string())
            } else {
                Err(anyhow!("Chave da xAI inválida ou sem permissão."))
            }
        }
        _ => Err(anyhow!("Provedor não suportado para teste automatizado.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_trailing_period() {
        assert_eq!(strip_trailing_period("Olá mundo."), "Olá mundo");
        assert_eq!(strip_trailing_period("Olá mundo.  "), "Olá mundo");
        assert_eq!(strip_trailing_period("Aguarde..."), "Aguarde...");
        assert_eq!(strip_trailing_period("Como vai?"), "Como vai?");
        assert_eq!(strip_trailing_period("Atenção!"), "Atenção!");
        assert_eq!(strip_trailing_period("Texto sem ponto"), "Texto sem ponto");
        assert_eq!(strip_trailing_period(""), "");
    }
}

