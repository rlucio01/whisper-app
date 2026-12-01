Esta versão corrige a decodificação de gravações WAV locais para o modelo Parakeet-TDT v3 no Linux/macOS, amplia o suporte a formatos de captura de microfone no Linux (PipeWire/ALSA) e melhora os controles de gravação direta na interface.

---

### O que há de novo na v1.4.3:

- **Correção da Transcrição Local com Parakeet-TDT v3 no Linux/macOS**:
  - Habilitado o decoder `pcm` no `symphonia` e adicionado caminho direto via `hound` para arquivos `.wav` em `audio_decode.rs`, eliminando o erro `"Nenhuma faixa de áudio compatível encontrada no arquivo ...wav"`.
  - Configurado `LD_LIBRARY_PATH` (Linux) e `DYLD_LIBRARY_PATH` (macOS) ao invocar o binário `sherpa-onnx-offline` para localizar corretamente as bibliotecas compartilhadas em `lib/`.
  - Limpeza de arquivos temporários intermediários gerados na decodificação.

- **Captura de Áudio e Controles de Gravação mais Resilientes**:
  - Suporte completo a formatos de amostra `I32`, `U32`, `I8` e `U8` (além de `F32`, `I16` e `U16`) na captura de microfone no Linux (`audio.rs` e `meeting.rs`).
  - Restauração automática do estado de gravação caso a abertura do microfone falhe e proteção contra duplo disparo.
  - Novo botão direto **Gravar agora / Parar gravação** na barra de status principal para facilitar o ditado em sessões Wayland.
