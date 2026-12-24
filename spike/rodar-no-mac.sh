#!/bin/bash
# Teste de viabilidade no Mac. Não mexe no MouseX instalado e se limpa sozinho.
# Na primeira vez o macOS pede a permissão de Gravação de Tela; autorize e rode de novo.
set -euo pipefail
cd "$(dirname "$0")"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
command -v cargo >/dev/null || { echo "Falta o Rust (https://rustup.rs)."; exit 1; }

echo "macOS $(sw_vers -productVersion), $(uname -m)"
DIR="$HOME/mousex-spike"
LABEL="com.mousex.spike"
PLIST="$DIR/$LABEL.plist"
LOG="$DIR/saida.log"
mkdir -p "$DIR"
# Recompilar muda a assinatura e o macOS esquece a permissão: só compila se o código mudou.
STAMP="$(cat src/*.rs Cargo.toml | shasum -a 256 | cut -d' ' -f1)"
if [ "$(cat "$DIR/versao" 2>/dev/null || true)" != "$STAMP" ]; then
    echo "Compilando ..."
    cargo build --release -q
    # Dois binários com identidades diferentes, como mousex-agent e mousex-window.
    for name in pai filho; do
        cp target/release/mousex-window-spike "$DIR/spike-$name"
        codesign --force -s - --identifier "com.mousex.spike-$name" "$DIR/spike-$name"
    done
    echo "$STAMP" > "$DIR/versao"
fi

cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$DIR/spike-pai</string><string>mac-pai</string><string>$DIR/spike-filho</string></array>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>$LOG</string>
  <key>StandardErrorPath</key><string>$LOG</string>
</dict></plist>
EOF
: > "$LOG"
DOMAIN="gui/$(id -u)"
launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
trap 'launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true; rm -f "$PLIST"' EXIT
launchctl bootstrap "$DOMAIN" "$PLIST"
launchctl kickstart "$DOMAIN/$LABEL"
echo "Rodando (até 25 s); uma janela branca de teste aparece por alguns segundos ..."
for _ in $(seq 1 50); do
    grep -q '^filho \(terminou\|não iniciou\)' "$LOG" && break
    sleep 0.5
done
echo "----- resultado"
cat "$LOG"
echo "-----"
echo "Para remover tudo depois: rm -rf $DIR, e tire os itens \"spike\" da lista de Gravação de Tela."
