#!/usr/bin/env bash
# Installs Zig into ~/.local and configures it as the Rust linker via
# `zig cc`, for systems without a C toolchain and without sudo.
set -euo pipefail

mkdir -p "$HOME/.local/bin" "$HOME/.local/share" "$HOME/.cargo"
cd "$HOME/.local/share"

curl -s https://ziglang.org/download/index.json -o zig-index.json
URL=$(python3 - <<'PY'
import json, re
d = json.load(open('zig-index.json'))
keys = [k for k in d if re.fullmatch(r'\d+\.\d+\.\d+', k)]
latest = max(keys, key=lambda k: tuple(map(int, k.split('.'))))
print(d[latest]['x86_64-linux']['tarball'])
PY
)

curl -LO "$URL"
tar -xf "$(basename "$URL")"
DIR=$(basename "$URL" .tar.xz)
rm -f "$(basename "$URL")" zig-index.json

ln -sfn "$HOME/.local/share/$DIR/zig" "$HOME/.local/bin/zig"
printf '#!/bin/sh\nexec "%s" cc "$@"\n' "$HOME/.local/share/$DIR/zig" \
  > "$HOME/.local/bin/zigcc"
chmod +x "$HOME/.local/bin/zigcc"

if ! grep -q 'linker = "zigcc"' "$HOME/.cargo/config.toml" 2>/dev/null; then
  cat >> "$HOME/.cargo/config.toml" <<'EOF'
[target.x86_64-unknown-linux-gnu]
linker = "zigcc"
EOF
fi

"$HOME/.local/bin/zig" version
