# Whisper App Privacy Policy

Effective date: December 6, 2026

This policy applies to Whisper App, including version 0.4.18 distributed
through the Windows Package Manager (winget) as `rlucio01.WhisperApp`.
Whisper App is a desktop dictation application developed by Rafael Lucio
(`rlucio`). It does not require a Whisper App account.

## Data the app accesses

Whisper App accesses the following data only to provide dictation and
related features that you configure:

- **Microphone audio.** The app records audio from the microphone you select
  when you start dictation with your configured hotkey or control. It does
  not record continuously in the background.
- **Dictated and transcribed text.** Audio is transcribed into text, and the
  text may be reformatted before it is pasted into the application you are
  using.
- **Focused-application context.** The app reads context about the
  application currently in focus (such as which application it is) so it can
  adapt the tone and formatting of the dictated text to that application.
- **Dictation history and personal dictionary.** If history is enabled, the
  app stores past dictations locally so you can search, copy, re-paste, or
  delete them. Words and replacement rules you add to your personal
  dictionary are also stored locally.
- **Configuration, including provider API keys.** Your settings and any API
  keys you enter for third-party providers are stored locally on your device,
  in the app configuration file (on Windows:
  `%APPDATA%\com.rlucio.whisperapp\config.json`). Local transcription models
  you download are also stored on your device.

## When data leaves your device

Whisper App does not operate a server that receives your audio, text,
history, configuration, or API keys, and it does not include advertising or
analytics trackers operated by the developer.

Data leaves your device only when you configure and use a cloud provider:

- **Cloud transcription.** If you select OpenAI or Groq for transcription,
  the recorded audio is sent to that provider to be transcribed.
- **LLM reformatting.** If you configure an LLM provider — OpenAI,
  Anthropic, Groq, Google Gemini, xAI, or OpenRouter — the transcribed text
  and focused-application context needed for formatting are sent to that
  provider.
- **Authentication.** Your API key for a provider is sent only to that
  provider, to authenticate your own requests.

You can instead use local transcription with a downloaded Whisper model, in
which case transcription happens on your device. Cloud features are used
only after you choose a provider and enter your own API key, which is your
consent to send the data described above to that provider. Each provider
processes data under its own privacy policy and retention terms; review the
policy of any provider you configure.

## Purpose

Data is used only to record and transcribe your dictation, reformat the
resulting text, paste it into the focused application, and keep the local
history, dictionary, and settings you choose to save. Your data is not sold.

## Retention and deletion

- Audio is processed for transcription and is not kept as an audio history by
  the app after transcription.
- Dictation history, dictionary entries, configuration, and API keys remain
  on your device until you delete them. You can delete individual history
  entries in the app, remove API keys and change settings in the app
  configuration, or delete the app configuration and history files from your
  device. Uninstalling the app does not necessarily delete those local files,
  so delete them manually if you want them removed.
- Data sent to a cloud provider is retained by that provider under its own
  policy. Deleting local data does not delete copies already processed by a
  provider; contact that provider about its deletion options.

## Security

API keys and other configuration are stored locally on your device, so protect
your device and operating-system account. Treat API keys like passwords: do
not share them, and revoke a key with its provider if you believe it has been
exposed. Connections to cloud providers use their HTTPS APIs.

## Your choices

- Use local transcription to keep transcription on your device.
- Do not configure a cloud provider, or remove its API key, to stop data
  being sent to that provider.
- Delete history entries, dictionary entries, and local configuration files
  at any time as described above.
- Stop dictation at any time with your configured control; the microphone is
  used only while you are dictating.

## Changes to this policy

If this policy changes, the updated version will be published at this same
address with a new effective date.

## Contact

Questions about this policy: open an issue at
https://github.com/rlucio01/whisper-app/issues

---

# Política de Privacidade do Whisper App

Data de vigência: 6 de dezembro de 2026

Esta política se aplica ao Whisper App, incluindo a versão 0.4.18 distribuída
pelo Windows Package Manager (winget) como `rlucio01.WhisperApp`. O Whisper
App é um aplicativo de ditado para desktop desenvolvido por Rafael Lucio
(`rlucio`) e não exige uma conta do Whisper App.

O aplicativo acessa o áudio do microfone apenas quando você inicia um ditado,
transcreve esse áudio em texto, pode reformatar o texto com um provedor de LLM
configurado por você e cola o resultado no aplicativo em foco. Para adaptar o
tom, ele lê o contexto do aplicativo em foco. Histórico de ditados, dicionário
pessoal, configurações e chaves de API de provedores ficam salvos localmente
no seu dispositivo (no Windows:
`%APPDATA%\com.rlucio.whisperapp\config.json`).

O desenvolvedor não opera um servidor que receba seu áudio, texto, histórico,
configuração ou chaves de API, e o aplicativo não inclui publicidade nem
rastreadores de análise do desenvolvedor. Dados só saem do dispositivo quando
você configura e usa um provedor na nuvem: OpenAI ou Groq para transcrição, e
OpenAI, Anthropic, Groq, Google Gemini, xAI ou OpenRouter para reformatação
por LLM. Nesse caso, o áudio e/ou o texto e o contexto necessários são
enviados àquele provedor, com a sua própria chave de API, sob a política de
privacidade e de retenção dele. Você pode usar a transcrição local para manter
a transcrição no dispositivo.

O áudio é processado para transcrição e não é mantido como histórico de áudio
pelo aplicativo. Histórico, dicionário, configurações e chaves permanecem no
dispositivo até você apagá-los no aplicativo ou excluir os arquivos locais.
Dados já enviados a um provedor na nuvem seguem a política de retenção e
exclusão daquele provedor. Proteja seu dispositivo e trate chaves de API como
senhas.

Dúvidas sobre esta política: abra uma issue em
https://github.com/rlucio01/whisper-app/issues
