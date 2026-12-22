#!/usr/bin/env bash
# Downloads the pinned reference SQLite (CLI tools + amalgamation source)
# into `no rust/`. No sudo needed.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/no rust"
mkdir -p "$DEST"
cd "$DEST"

curl -s https://www.sqlite.org/download.html -o download.html
TOOLS=$(grep -oE '20[0-9]{2}/sqlite-tools-linux-x64-[0-9]+\.zip' download.html | head -1)
AMALG=$(grep -oE '20[0-9]{2}/sqlite-amalgamation-[0-9]+\.zip' download.html | head -1)
rm download.html

[ -n "$TOOLS" ] && [ -n "$AMALG" ] || { echo "could not find SQLite downloads"; exit 1; }

curl -LO "https://www.sqlite.org/$TOOLS"
curl -LO "https://www.sqlite.org/$AMALG"

if command -v unzip >/dev/null; then
  unzip -o "$(basename "$TOOLS")"
  unzip -o "$(basename "$AMALG")"
else
  python3 -m zipfile -e "$(basename "$TOOLS")" .
  python3 -m zipfile -e "$(basename "$AMALG")" .
fi

rm -f "$(basename "$TOOLS")" "$(basename "$AMALG")"
chmod +x sqlite3
./sqlite3 --version
