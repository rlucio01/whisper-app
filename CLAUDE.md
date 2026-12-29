# Whisper App: notas de arquitetura para agentes de IA

App desktop de ditado por voz com IA (Windows-first, com portabilidade prevista
para macOS/Linux). Stack: Tauri 2 + React 19 + TypeScript + Rust.

## Arquitetura em camadas

```
React (src/)                  - UI: App (status, scratchpad), AudioFileTranscribe, MeetingsView, Settings, History, Overlay
    ↕ invoke() / events
Rust (src-tauri/src/)         - lógica de sistema:
  ├── active_app               detecção do app em foco (Win32) para hint do LLM
  ├── audio                    captura via cpal -> WAV em memória (thread própria)
  ├── audio_decode             decodificação pura em Rust (symphonia) de MP3/OGG/WAV/FLAC/M4A/AAC
  ├── commands                 comandos Tauri chamáveis do frontend
  ├── config                   settings persistentes em JSON e auto-save
  ├── diag_log                 logs diagnósticos em arquivo (`app.log` / `crash.log`) sem dados sensíveis
  ├── dictionary               dicionário pessoal, regras de substituição e frequência
  ├── gpu_runtime              gerenciamento e teste de IA local (GPU/CPU)
  ├── hardware                 detecção de adaptadores de vídeo via DXGI
  ├── history                  histórico de ditados (JSON Lines em disco)
  ├── hotkey                   atalhos globais (PTT principal/secundário, hands-free, recolar, tradução)
  ├── insert                   clipboard + Ctrl+V via enigo + arboard (com fallback Wayland)
  ├── lib                      inicialização resiliente, serviços, tray e ciclo de vida
  ├── llm                      OpenAI/Anthropic/OpenRouter/Groq/Gemini/xAI para reformatar, traduzir e atas
  ├── meeting                  gravação de reuniões ao vivo (WASAPI thread-safe), diarização e atas
  ├── models                   download e gerenciamento dos modelos Whisper
  ├── modkey                   hook Win32 de teclado e mouse de baixo nível (Mouse 4/5/Meio)
  ├── platform                 detecção de sessão Linux (Wayland vs X11), capacidades e avisos
  ├── sound                    feedback sonoro de início/fim de gravação e toggle de tradução
  ├── system_audio             captura/mute de áudio do sistema
  ├── transcription            whisper.cpp local OU cloud APIs (OpenAI/Groq)
  └── visual                   overlay flutuante + tray e badge de update
```

Fluxo do usuário:
`hotkey pressionado -> grava áudio -> solta -> transcreve (local ou cloud) -> aplica dicionário/substituições -> LLM reformata (com hint do app em foco) -> cola no app ativo`.

## Decisões tomadas

- **Tauri 2.x** (não 1.x): APIs de plugins e permissões maduras.
- **`tauri-plugin-single-instance`** registrado como o primeiro plugin do
  builder: sem ele, cada clique no ícone (ou o autostart disparando com o
  app já de pé) sobe um processo Tauri novo: hotkey registrado duas vezes,
  dois ícones na bandeja, e cada processo com seu próprio state em memória
  (fonte de bugs sutis tipo a UI mostrar um hotkey desatualizado se o
  processo errado responde ao `get_config`). O callback do plugin só foca a
  janela da instância existente.
- **Hook de panic gravando em `crash.log` e logs em `app.log`** (`install_panic_hook` em
  `lib.rs` + `diag_log.rs`): o profile de release usa `panic = "abort"`, então um
  panic em qualquer thread mata o processo sem deixar rastro se não for capturado.
  O hook resolve o diretório de dados cross-platform (`APPDATA` no Windows,
  `Application Support` no macOS, `XDG_DATA_HOME`/`~/.local/share` no Linux),
  imprime no `stderr` e grava em `crash.log`. Eventos de boot/subsistemas são
  gravados em `app.log` sem nunca registrar texto transcrito ou chaves de API.
- **Compatibilidade Linux Desktop (Wayland vs X11) e Degradação Graciosa**:
  - `default_hotkey()` usa `"Ctrl+Super"` no Windows (via `modkey.rs`) e `"F9"` em
    Linux/macOS (`Shortcut::from_str` não aceita combinações só de modificador).
  - `hotkey::register()` e `build_tray()` no `setup()` não derrubam o aplicativo em
    caso de falha: recursos opcionais indisponíveis (ex: atalhos globais em Wayland
    puro, `libayatana-appindicator3` ausente) degradam graciosamente e atualizam
    `PlatformStatus` (`get_platform_status`), exibindo aviso contextual na UI apenas
    quando há limitação real.
  - Em Wayland, `insert::paste_text()` prioriza `wl-copy` (com fallback para `arboard`
    via XWayland) e mantém o texto copiado no clipboard (sem restaurar o anterior),
    emitindo `text-copied-only` em vez de tentar XTest `Ctrl+V` que não atinge
    janelas Wayland nativas. No X11, Windows e macOS mantém clipboard + Ctrl/Cmd+V.
  - Quando o tray não está disponível, fechar a janela principal encerra o app em
    vez de escondê-la e `start_minimized` é ignorado no boot.
- **whisper-rs 0.16** (não 0.14, que tinha bug no tamanho de `whisper_full_params`).
- **cpal em thread dedicada** com `mpsc::channel`: `cpal::Stream` é `!Send`
  no Windows (WASAPI usa thread-local state), então guarda-lo num state
  compartilhado não funciona. Cada serviço (audio, transcription, llm) tem
  seu próprio pattern de thread + canal.
- **reqwest blocking** com `native-tls` e `system-proxy` (usa Schannel nativo
  no Windows, sem precisar de OpenSSL; respeita certificados corporativos Root CA
  instalados no Windows e proxies do sistema/ambiente).
  Cliente HTTP é **reutilizado** por serviço (mantém pool com keep-alive TLS
  quente: economia significativa de latência por chamada).
- **Inserção via clipboard + Ctrl+V** (`enigo` + `arboard`). Salva e restaura
  clipboard. Funciona em ~95% dos apps cross-platform.
- **Transcrição cloud usa mono 16kHz**: antes de enviar para OpenAI Whisper
  API, downsample local via `hound`: corta o payload em ~5-10x vs 48kHz
  stereo original. Economia visível em conexões medianas.
- **Warmup do modelo local no boot**: o `TranscriptionService` dispara um
  `Command::Warmup` imediatamente após spawn se o provider é local. Sem
  isso, a 1ª transcrição paga ~1-2s de load do modelo.
- **Adaptação por app ativo**: `active_app::detect()` roda no `Pressed` do
  hotkey (janela alvo ainda tem foco), classifica em Chat/Email/Code/etc.
  e o `llm::build_system_prompt` anexa um hint contextual.
- **Foco restaurado antes de colar**: `active_app::detect()` também guarda o
  `target_hwnd` da janela em foco no momento do hotkey. `insert::paste_text`
  recebe esse HWND e, no Windows, chama `SetForegroundWindow` (via
  `AttachThreadInput`, necessário porque o Windows bloqueia apps em
  background de roubar foco) logo antes do Ctrl+V: protege contra qualquer
  coisa que roube o foco durante os segundos de transcrição/formatação,
  incluindo cliques nos controles do próprio overlay.
- **Toda janela nova precisa entrar em `capabilities/*.json`**: o Tauri 2
  nega permissões (inclusive `event.listen`) por padrão para qualquer janela
  fora do array `windows` de uma capability: a falha é silenciosa (promise
  rejeitada sem crash) e não aparece em `cargo check`/`tsc`. Se uma nova janela for
  criada em `tauri.conf.json`, adicione o label dela em
  `capabilities/default.json` (ou crie uma capability dedicada).
- **Dependência do Visual C++ Redistributable e hook NSIS (`src-tauri/windows/hooks.nsh`)**:
  O executável linka dinamicamente `MSVCP140.dll` (do VC++ 2015-2022 Redistributable). Em
  máquinas do usuário comum já está presente, mas ambientes limpos (como o validador do
  Winget ou VMs novas) falham com `STATUS_DLL_NOT_FOUND`. O hook NSIS verifica o registro
  do Windows e instala o redistribuível silenciosamente antes do app ser instalado.
  O arquivo `vc_redist.x64.exe` (24 MB) está no `.gitignore` e é baixado automaticamente
  pelo `scripts/dev.ps1` quando ausente.
- **Compilação do whisper.cpp e flags SIMD portáveis (`GGML_AVX=ON`, `GGML_NATIVE=OFF`, `GGML_AVX512=OFF`, `GGML_AVX2=OFF`, `GGML_FMA=OFF`)**:
  Definidas em `scripts/dev.ps1` e `src-tauri/.cargo/config.toml`. **NUNCA remova ou altere essas variáveis sem entender o seguinte contexto**:
  1. A máquina de compilação do desenvolvedor possui um processador com instruções ultra-recentes AVX-512.
  2. Se `GGML_NATIVE=ON` ou se `GGML_AVX512` for compilado, o binário conterá instruções AVX-512, resultando em crash fatal instantâneo (`0xc000001d / STATUS_ILLEGAL_INSTRUCTION` no Event Viewer) na máquina de usuários comuns (sem AVX-512).
  3. Se o AVX for totalmente desativado (`GGML_AVX=OFF`), o `whisper.cpp` cai em emulação matemática escalar em software (sem vetorização por hardware), fazendo uma transcrição demorar minutos em vez de 1 segundo ("congelando" em *Transcrevendo...*).
  4. Manter `GGML_AVX=ON` com `GGML_AVX512=OFF` e `GGML_AVX2=OFF` ativa SIMD 256-bit AVX 1.0 (presente em 100% dos processadores modernos desde 2011), entregando **alta velocidade (~1s)** com **estabilidade universal** em qualquer computador.
- **Dicionário Pessoal e Frequência de Palavras (`dictionary.rs`)**:
  - Armazenamento em JSON de vocabulário customizado (`custom_words`), regras de substituição ("De -> Para") e frequência de termos ditados (`frequency_words.json`).
  - Vocabulário é injetado como `initial_prompt` no Whisper e fornecido ao prompt de sistema do LLM.
  - Substituições textuais diretas são aplicadas sobre a transcrição antes e após o pós-processamento.
  - As palavras mais ditadas são rastreadas e podem ser adicionadas com 1 clique ao dicionário.
- **Área de Teste de Digitação na Tela Inicial (`App.tsx`)**:
  - Permite validar transcrições diretamente na UI principal.
  - Escuta local de teclado via `useRef` para acionar Push-to-Talk mesmo quando o campo de texto está focado (evitando bloqueios de eventos do WebView2).
  - Contador dinâmico de palavras, caracteres e estimativa de tokens (~BPE: ~3.8 caracteres por token para português/inglês).
  - Prevenção de duplicação: a inserção via clipboard do sistema respeita o foco nativo do campo.
- **Salvamento Automático (Auto-Save)**:
  - Settings.tsx salva mutações com debounce de 280ms, exibindo status discreto ("Salvando...", "Salvo").
- **Sincronização do System Tray e Tradução**:
  - Ao ativar a tradução automática no menu de contexto ou nas configurações, o estado original de `skip_llm_formatting` é memorizado e desmarcado temporariamente para que a IA reformate e traduza com precisão. Ao desmarcar a tradução, o estado anterior de "não reformatar" é restaurado automaticamente.
- **Diretrizes Tipográficas e Estilísticas**:
  - Sem crases e sem travessões na UI e nos prompts do sistema.
  - Sanitização automática em `llm.rs` para remover travessões gerados por modelos de linguagem.
  - Design visual sóbrio, com ícones SVG vetorizados e sem emojis informais.

## Config persistente

`Arc<Mutex<AppConfig>>` gerenciado como state Tauri. Todos os campos com
`#[serde(default)]`: arquivos antigos abrem sem migração. Campos principais:

- `provider`: qual API de LLM usar (`openai`, `anthropic`, `openrouter`, `groq`, `gemini`, `xai`).
- `openai_api_key`, `anthropic_api_key`, `openrouter_api_key`, `groq_api_key`, `gemini_api_key`, `xai_api_key`.
- `llm_model`: modelo do provider ou personalizado.
- `custom_words`: lista de palavras e termos do vocabulário do usuário.
- `replacements`: pares chave-valor para substituição pós-transcrição ("De -> Para").
- `device_selection`: preferência de dispositivo de hardware local (`auto`, `gpu`, `cpu`).
- `translate: { enabled, target_language }`: tradução automática.
- `visual_indicator: none|floating|tray|both`: indicador visual.
- `hotkey`: atalho push-to-talk (formato accelerator, default `"Ctrl+Super"`).
- `secondary_hotkey`: atalho secundário (mouse buttons: `"Mouse4"`, `"Mouse5"`, `"MiddleClick"` ou accelerator de teclado).
- `translate_toggle_hotkey`: atalho para alternar tradução (default `"F10"`).
- `hands_free_hotkey`: atalho opcional para modo hands-free.
- `repaste_hotkey`: atalho opcional para recolar o último texto transcrito.
- `transcription_provider: local|openai_cloud|groq_cloud`: backend de transcrição.
- `whisper_model`: modelo local (`tiny`, `base`, `small`, `medium`, `large_turbo`).
- `microphone`: dispositivo de entrada de áudio selecionado.
- `start_minimized`: iniciar direto na bandeja do sistema.
- `mute_system_audio`: mutar áudio do sistema durante a gravação.

## Comandos úteis

Sempre via PowerShell no Windows:

```powershell
.\scripts\dev.ps1              # dev com hot reload
.\scripts\dev.ps1 build        # bundle assinado .msi/.exe
.\scripts\dev.ps1 test         # executa testes unitários Rust (cargo test)
.\scripts\dev.ps1 check        # validação Rust rápida (cargo check)
npm test                       # testes unitários do Frontend (Vitest)
npm run test:watch             # testes do Frontend em modo watch
npm run test:rust              # testes unitários Rust via script
npm run test:all               # validação completa: tsc + Vitest + cargo test
npm run check                  # checagem rápida: tsc + cargo check
```

## Testes Automatizados e CI

A aplicação conta com uma esteira de testes contínuos automatizados para evitar que qualquer alteração quebre o app:

1. **Frontend (Vitest + JSDOM)**:
   - Configurado em `vite.config.ts` com ambiente `jsdom`.
   - Setup global em `src/test/setup.ts` simulando APIs nativas do Tauri 2 (`@tauri-apps/api/core`, `event`, `plugin-updater`, etc.).
   - Suítes em `src/*.test.ts`:
     - `hotkeyFormat.test.ts`: mapeamento de aceleradores, atalhos do Windows (`Super`), botões extras de mouse (`Mouse4`, `Mouse5`, `MiddleClick`) e regras de correspondência.
     - `useUpdater.test.ts`: ciclo de vida do auto-updater, silêncio no boot quando offline e notificações no tray.
     - `sound.test.ts`: validação dos beeps de áudio via Web Audio API.
   - Execução: `npm test` ou `npm run test:watch`.

2. **Backend (Rust `cargo test`)**:
   - Testes unitários puros integrados diretamente nos módulos:
     - `config.rs`: garantia de **retrocompatibilidade** (um `config.json` legado ou vazio deve carregar sem panics graças a `#[serde(default)]`) e integridade de serialização.
     - `dictionary.rs`: substituição textual direta case-insensitive com respeito estrito a limites de palavras (evita corrupção de substrings) e formatação de prompts de vocabulário.
     - `llm.rs`: sanitização e remoção de ponto final preservando reticências (`...`), interrogações e exclamações.
     - `usage.rs`: limites de taxa (RPM, RPD, TPM, TPD) por provedor e janelas de tempo.
   - Execução: `.\scripts\dev.ps1 test` ou `npm run test:rust`.

3. **Pipeline GitHub Actions (`.github/workflows/ci.yml`)**:
   - Disparado automaticamente em todo `push` ou `pull_request` nas branches `main` e `master`.
   - **Job Frontend** em `ubuntu-latest`: tipagem estática com TypeScript (`tsc --noEmit`), execução do Vitest e validação do bundle de produção (`vite build`).
   - **Job Backend** em `windows-latest`: ambiente MSVC + Ninja, flags portáveis de AVX, `cargo check`, `cargo test --lib` e cache inteligente de crates (`swatinem/rust-cache`).

## Modelos do Whisper

Gerenciados via interface ou armazenados em `%APPDATA%\com.rlucio.whisperapp\models\<filename>.bin`.

| Slug | Arquivo | Tamanho | Uso |
|---|---|---|---|
| `tiny` | `ggml-tiny-q5_1.bin` | ~31 MB | Mais rápido, menor precisão |
| `base` | `ggml-base-q5_1.bin` | ~59 MB | Testes |
| `small` | `ggml-small-q5_1.bin` | ~181 MB | Padrão recomendado |
| `medium` | `ggml-medium-q5_0.bin` | ~514 MB | Mais preciso |
| `large_turbo` | `ggml-large-v3-turbo-q5_0.bin` | ~574 MB | Máxima precisão |

## Auto-update e Releases

- Releases no GitHub precisam seguir o padrão de título: `whisper_app v<versão>` (exemplo: `whisper_app v1.4.5`), configurado automaticamente em `.github/workflows/release.yml` (`name: whisper_app ${{ github.ref_name }}`).
- O workflow mantém `generate_release_notes: true` para garantir `ReleaseNotesUrl` no WinGet; após a publicação, revise o corpo em português sem iniciar com `#` ou `##` (regra anti-cabeçalho duplo em `.agents/skills/release/SKILL.md`).
- Assets obrigatórios: instalador NSIS `.exe`, assinatura `.sig`, instalador MSI `.msi`, assinatura `.msi.sig` e manifesto `latest.json`.
- Geração de manifesto: `.\scripts\make-latest-json.ps1 -Notes "..."`.

## Publicação no Winget (Windows Package Manager)

O app está publicado no repositório oficial `microsoft/winget-pkgs` como `rlucio01.WhisperApp`.
Após aprovação do PR inicial, cada nova versão precisa de um PR de atualização.

### Pré-requisitos (já instalados)

- `gh` CLI autenticado (`gh auth status`)
- `winget` CLI para validação local

### Processo para nova versão (script automatizado)

```powershell
.\scripts\submit-winget.ps1 -Version "0.4.18"
```

O script:
1. Busca os assets da release via GitHub API (`gh`)
2. Baixa os instaladores `.msi` e `.exe` e calcula o SHA256
3. Gera os 4 arquivos YAML de manifesto em `winget/manifests/r/rlucio01/WhisperApp/<versão>/`
4. Valida com `winget validate`
5. Cria um branch `add-whisperapp-<versão>` no fork `rlucio01/winget-pkgs`
6. Faz upload dos arquivos via `gh api`
7. Abre o PR em `microsoft/winget-pkgs`

### Processo manual (passo a passo)

```powershell
# 1. Calcular SHA256 dos instaladores da nova versão
$ver = "0.4.18"
$baseUrl = "https://github.com/rlucio01/whisper-app/releases/download/v$ver"
$tmpDir = "$env:TEMP\whisper_winget"
New-Item -Force -ItemType Directory $tmpDir | Out-Null
Invoke-WebRequest "$baseUrl/whisper_app_${ver}_x64_en-US.msi" -OutFile "$tmpDir\app.msi" -UseBasicParsing
Invoke-WebRequest "$baseUrl/whisper_app_${ver}_x64-setup.exe" -OutFile "$tmpDir\app.exe" -UseBasicParsing
(Get-FileHash "$tmpDir\app.msi" -Algorithm SHA256).Hash  # SHA256 do MSI
(Get-FileHash "$tmpDir\app.exe" -Algorithm SHA256).Hash  # SHA256 do EXE

# 2. Gerar os manifests (atualizar os YAMLs em winget/manifests/r/rlucio01/WhisperApp/<versão>/)
#    - PackageVersion em todos os 4 arquivos
#    - InstallerUrl e InstallerSha256 no installer.yaml
#    - ReleaseNotesUrl nos locales

# 3. Validar localmente
winget validate --manifest "winget\manifests\r\rlucio01\WhisperApp\$ver"

# 4. Sincronizar fork com upstream
gh repo sync rlucio01/winget-pkgs --source microsoft/winget-pkgs --branch master

# 5. Criar branch no fork
$sha = gh api repos/rlucio01/winget-pkgs/git/refs/heads/master --jq '.object.sha'
$body = @{ ref = "refs/heads/add-whisperapp-$ver"; sha = $sha } | ConvertTo-Json
$body | Out-File "$env:TEMP\gh_ref.json" -Encoding utf8
gh api repos/rlucio01/winget-pkgs/git/refs -X POST --input "$env:TEMP\gh_ref.json"

# 6. Fazer upload dos 4 arquivos via gh API
$files = @("rlucio01.WhisperApp.yaml","rlucio01.WhisperApp.installer.yaml",
           "rlucio01.WhisperApp.locale.en-US.yaml","rlucio01.WhisperApp.locale.pt-BR.yaml")
foreach ($file in $files) {
    $localPath = "winget\manifests\r\rlucio01\WhisperApp\$ver\$file"
    $remotePath = "manifests/r/rlucio01/WhisperApp/$ver/$file"
    $content = [Convert]::ToBase64String([IO.File]::ReadAllBytes($localPath))
    $existing = gh api "repos/rlucio01/winget-pkgs/contents/$remotePath" --jq '.sha' 2>$null
    $body = @{ message = "Add $file for v$ver"; content = $content; branch = "add-whisperapp-$ver" }
    if ($existing) { $body["sha"] = $existing.Trim() }
    $body | ConvertTo-Json | Out-File "$env:TEMP\gh_file.json" -Encoding utf8
    gh api "repos/rlucio01/winget-pkgs/contents/$remotePath" -X PUT --input "$env:TEMP\gh_file.json"
}

# 7. Abrir PR
gh pr create `
  --repo microsoft/winget-pkgs `
  --head "rlucio01:add-whisperapp-$ver" `
  --base master `
  --title "New package: rlucio01.WhisperApp version $ver" `
  --body "Update Whisper App to v$ver. Release: https://github.com/rlucio01/whisper-app/releases/tag/v$ver"
```

### Estrutura dos manifestos Winget

```
winget/manifests/r/rlucio01/WhisperApp/<versão>/
  rlucio01.WhisperApp.yaml                 # versão raiz (DefaultLocale)
  rlucio01.WhisperApp.installer.yaml       # URLs + SHA256 do MSI e EXE
  rlucio01.WhisperApp.locale.en-US.yaml   # descrição em inglês (obrigatório)
  rlucio01.WhisperApp.locale.pt-BR.yaml   # descrição em português
```

### Identificadores importantes

- **Package ID:** `rlucio01.WhisperApp`
- **Fork:** https://github.com/rlucio01/winget-pkgs
- **Repositório oficial:** https://github.com/microsoft/winget-pkgs
- **Manifests path:** `manifests/r/rlucio01/WhisperApp/`
- **Workflow automático:** `.github/workflows/winget.yml` (dispara após `.github/workflows/release.yml` via `winget-releaser`)
- **PR ativa (v1.4.5):** https://github.com/microsoft/winget-pkgs/pull/520814
- **PRs anteriores:** `#449091` (v0.4.18, mergeado), `#498778` (v1.4.4, fechado como substituído por `#520814`), `#437785` (v0.4.17, arquivada)

### Aviso importante sobre YAML

**NUNCA edite os arquivos YAML pelo browser do GitHub.** O editor CodeMirror do GitHub
adiciona indentação extra ao digitar, corrompendo silenciosamente o YAML.
Use sempre o script PowerShell ou o processo manual via `gh api` acima.
