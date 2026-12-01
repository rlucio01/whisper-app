Esta versão leva ao Linux Desktop (Ubuntu/GNOME Wayland) a experiência completa de ditado e colagem global sem exigir foco na janela do aplicativo, preservando o comportamento existente no Windows, macOS e Linux X11.

---

### O que há de novo na v1.4.4:

- **Atalhos globais via CLI para GNOME / Wayland (`single-instance`)**:
  - Suporte às flags `whisper_app --toggle-record` (`--toggle`, `-t`), `--start-record`, `--stop-record`, `--repaste` e `--toggle-translation`.
  - Quando o aplicativo já estiver rodando em segundo plano, os comandos são executados diretamente sem roubar o foco do navegador, terminal ou editor de texto ativo.
  - Pode ser vinculado diretamente em **Configurações do GNOME > Teclado > Atalhos Personalizados**.

- **Colagem automática nativa no Wayland (`RemoteDesktop` + `ydotool`)**:
  - Integração nativa com `org.freedesktop.portal.RemoteDesktop` (XDG Desktop Portal) com `PersistMode::ExplicitlyRevoked` e persistência segura do `restore_token` no `config.json` para não solicitar permissão a cada ditado.
  - Fallback automático para `ydotool` (quando instalado) e manutenção segura do texto na área de transferência caso o usuário recuse ou o ambiente não suporte o portal.
  - Novo botão **Autorizar colagem automática (RemoteDesktop)** em **Configurações > Atalhos > Integração Avançada Linux**.

- **Atalhos globais nativos no Wayland e Modo Avançado Linux (`evdev`)**:
  - Suporte ao portal `org.freedesktop.portal.GlobalShortcuts` em compositores Wayland compatíveis (GNOME 48+ / KDE 6+) com botão dedicado em Configurações.
  - Novo modo opcional **evdev** (`/dev/input`, desativado por padrão) que habilita atalhos apenas com modificadores (`Ctrl+Super`) e botões laterais do mouse (`Mouse4`, `Mouse5`, `MiddleClick`) em qualquer janela Linux.
