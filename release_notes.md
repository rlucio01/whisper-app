Esta versão corrige a inicialização abrupta (`SIGABRT`) do Whisper App no Linux Desktop (com foco em Ubuntu 26.04 LTS, GNOME e Wayland), implementa degradação graciosa para recursos dependentes de X11/bandeja, adiciona diagnósticos estruturados e revisa o empacotamento `.deb` mantendo o funcionamento completo no Windows e macOS.

---

### O que há de novo na v1.4.2:

- **Correção de Crash na Inicialização no Linux (`SIGABRT`)**:
  - Atalho padrão ajustado por plataforma (`F9` em Linux/macOS, mantendo `Ctrl+Super` no Windows) e fallback automático seguro no boot para configurações herdadas.
  - Inicialização resiliente de bandeja do sistema (`tray`), atalhos globais, overlay flutuante e clientes HTTP: falhas de recursos opcionais não derrubam mais o aplicativo.
  - Hook de panic cross-platform gravando no `stderr` e em `crash.log` no diretório de dados do sistema.

- **Compatibilidade Explícita com Wayland e X11**:
  - Detecção automática da sessão gráfica (`wayland`, `x11`, `headless`) e exibição de aviso claro e dispensável na tela inicial apenas quando há limitações reais na sessão.
  - No Wayland, a cópia para a área de transferência prioriza `wl-copy` (com fallback XWayland) sem sobrescrever o clipboard com o valor anterior, exibindo instrução clara de `Ctrl+V`.
  - Comportamento completo de atalhos globais, overlay e colagem automática preservado no X11, Windows e macOS.

- **Diagnósticos e Empacotamento `.deb`**:
  - Novo arquivo `app.log` com rotação automática e dados técnicos de ambiente (sem conteúdo transcrito, chaves de API ou títulos de janela) e nova seção **Diagnóstico do Ambiente** em Configurações.
  - Dependências `.deb` atualizadas para Ubuntu 22.04, 24.04 e 26.04 (`libgtk-3-0t64 | libgtk-3-0`, `libasound2t64 | libasound2`, `libssl3t64 | libssl3`) com recomendações para `libayatana-appindicator3-1`, `wl-clipboard`, `zenity` e `xdotool`.
