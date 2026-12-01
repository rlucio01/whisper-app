#!/usr/bin/env bash
set -euo pipefail

REPO="rlucio01/whisper-app"
API_URL="https://api.github.com/repos/${REPO}/releases/latest"

echo "==> Verificando arquitetura do sistema..."
ARCH="$(dpkg --print-architecture 2>/dev/null || uname -m)"
if [ "$ARCH" != "amd64" ] && [ "$ARCH" != "x86_64" ]; then
  echo "Erro: pacote .deb disponivel apenas para arquitetura amd64 (detectado: $ARCH)." >&2
  exit 1
fi

if ! command -v curl >/dev/null 2>&1; then
  echo "==> Instalando curl..."
  sudo apt-get update
  sudo apt-get install -y curl
fi

echo "==> Buscando a versao mais recente do Whisper App..."
DEB_URL="$(curl -fsSL "$API_URL" | grep 'browser_download_url.*amd64\.deb"' | cut -d '"' -f 4 | head -n 1)"

if [ -z "$DEB_URL" ]; then
  echo "Erro: nao foi possivel localizar o pacote .deb na ultima release." >&2
  exit 1
fi

TMP_DEB="$(mktemp /tmp/whisper_app_XXXXXX.deb)"
cleanup() {
  rm -f "$TMP_DEB"
}
trap cleanup EXIT

echo "==> Baixando: $DEB_URL"
curl -fL --progress-bar -o "$TMP_DEB" "$DEB_URL"

echo "==> Instalando pacote e dependencias via apt..."
sudo apt-get update
sudo apt-get install -y "$TMP_DEB"

echo ""
echo "Whisper App instalado com sucesso!"
echo "Execute 'whisper_app' no terminal ou abra pelo menu de aplicativos."
