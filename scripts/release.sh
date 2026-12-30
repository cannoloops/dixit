#!/usr/bin/env bash
# Dixit release: build, sign, notarize if the Apple ID is set, publish on cannoloops/dixit.
# Usage: scripts/release.sh <version> [--dry-run]     (see docs/RELEASE.md)
set -euo pipefail

VERSION="${1:?usage: scripts/release.sh <version> [--dry-run]}"
DRY_RUN=false
case "${2:-}" in
  "") ;;
  --dry-run) DRY_RUN=true ;;
  # Un refuso («--dryrun») pubblicava davvero.
  *) echo "Argomento sconosciuto: $2 (usage: scripts/release.sh <version> [--dry-run])"; exit 1 ;;
esac
[[ $# -le 2 ]] || { echo "Troppi argomenti (usage: scripts/release.sh <version> [--dry-run])"; exit 1; }
RELEASES_REPO="cannoloops/dixit"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KEY="$HOME/.tauri/trascrivi.key"
TRIPLE="aarch64-apple-darwin"

# Ogni release ha il suo changelog breve in testa a docs/release-notes.md («**Novità in <versione>**»).
# La riga intera, come la cerca più sotto chi scrive latest.json.
grep -qxF "**Novità in $VERSION**" "$ROOT/docs/release-notes.md" || { echo "Manca il changelog di $VERSION in docs/release-notes.md"; exit 1; }
[[ -f "$KEY" ]] || { echo "Chiave updater mancante: $KEY"; exit 1; }
# La release finisce in un commit su develop e in un merge in main: si parte da develop pulito (changelog a parte).
if ! $DRY_RUN; then
  [[ "$(git -C "$ROOT" branch --show-current)" == develop ]] || { echo "Lancia la release da develop"; exit 1; }
  [[ -z "$(git -C "$ROOT" status --porcelain --untracked-files=no -- . ':!docs/release-notes.md')" ]] \
    || { echo "Ci sono modifiche non committate oltre al changelog"; exit 1; }
  # Prima di toccare main: senza gh, o con il tag già pubblicato, ci si fermava a push fatto.
  gh auth status >/dev/null 2>&1 || { echo "gh non è autenticato: gh auth login"; exit 1; }
  if gh release view "v$VERSION" --repo "$RELEASES_REPO" >/dev/null 2>&1; then
    echo "La release v$VERSION esiste già su $RELEASES_REPO"; exit 1
  fi
fi
export TAURI_SIGNING_PRIVATE_KEY="$(cat "$KEY")"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=""

# Developer ID + APPLE_ID/APPLE_PASSWORD/APPLE_TEAM_ID: firmata e notarizzata.
# Altrimenti firma con APPLE_SIGNING_IDENTITY (es. «Dixit Local Signing») o ad hoc, senza notarizzazione.
SIGNING_IDENTITY="${APPLE_SIGNING_IDENTITY:--}"
if [[ "$SIGNING_IDENTITY" == "-" ]]; then
  echo "ATTENZIONE: APPLE_SIGNING_IDENTITY non è impostata, firma ad hoc."
  echo "  Chi aggiorna dovrà togliere e riaggiungere Dixit in Accessibilità. Per evitarlo:"
  echo "  APPLE_SIGNING_IDENTITY=\"Dixit Local Signing\" scripts/release.sh $*"
fi
[[ -n "${APPLE_ID:-}" ]] || echo "Nessun APPLE_ID: release non notarizzata"
$DRY_RUN && unset APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID

# La versione si scrive nei file prima della build: se la build fallisce, o in --dry-run, tornano
# com'erano (altrimenti il rilascio successivo trovava «modifiche non committate»).
VERSION_FILES=(frontend/src-tauri/tauri.conf.json frontend/package.json frontend/src-tauri/Cargo.toml Cargo.lock)
BACKUP="$(mktemp -d)"
for f in "${VERSION_FILES[@]}"; do cp "$ROOT/$f" "$BACKUP/$(basename "$f")"; done
KEEP_VERSION=false
restore_version() {
  if ! $KEEP_VERSION; then
    for f in "${VERSION_FILES[@]}"; do cp "$BACKUP/$(basename "$f")" "$ROOT/$f"; done
  fi
  rm -rf "$BACKUP"
}
trap restore_version EXIT

echo "==> Versione $VERSION"
python3 - "$ROOT" "$VERSION" <<'PY'
import json, re, sys
root, version = sys.argv[1], sys.argv[2]
for path in (f"{root}/frontend/src-tauri/tauri.conf.json", f"{root}/frontend/package.json"):
    data = json.load(open(path))
    data["version"] = version
    with open(path, "w") as f:
        json.dump(data, f, indent=4, ensure_ascii=False)
        f.write("\n")
cargo = f"{root}/frontend/src-tauri/Cargo.toml"
text = open(cargo).read()
text = re.sub(r'(?m)^version = "[^"]+"', f'version = "{version}"', text, count=1)
open(cargo, "w").write(text)
PY

echo "==> Sidecar llama-helper"
(cd "$ROOT/llama-helper" && cargo build --release --features metal)
cp "$ROOT/target/release/llama-helper" "$ROOT/frontend/src-tauri/binaries/llama-helper-$TRIPLE"

echo "==> Build app + dmg (firma: $SIGNING_IDENTITY)"
# ponytail: CI=true fa passare a Tauri --skip-jenkins: da macOS 27 Finder rifiuta l'AppleScript che
# impagina la finestra del dmg (-10006). Il dmg resta valido, senza disposizione delle icone.
(cd "$ROOT/frontend" && CI=true pnpm tauri build --bundles app,dmg \
  --config "{\"bundle\":{\"macOS\":{\"signingIdentity\":\"$SIGNING_IDENTITY\"}}}")

BUNDLE="$ROOT/target/release/bundle"
DMG="$(ls "$BUNDLE"/dmg/Dixit_"${VERSION}"_*.dmg)"
TARBALL="$BUNDLE/macos/Dixit.app.tar.gz"
[[ -f "$TARBALL.sig" ]] || { echo "Firma updater mancante: $TARBALL.sig"; exit 1; }

echo "==> latest.json"
python3 - "$VERSION" "$TARBALL.sig" "https://github.com/$RELEASES_REPO/releases/download/v$VERSION/Dixit.app.tar.gz" "$ROOT/docs/release-notes.md" > "$BUNDLE/latest.json" <<'PY'
import datetime, json, sys
version, sig_path, url, notes_path = sys.argv[1:5]
# The "Novità in <version>" bullets: the update dialog shows them before the user installs.
lines = open(notes_path).read().split("\n")
start = lines.index(f"**Novità in {version}**") + 1
notes = []
for line in lines[start:]:
    if not line.strip():
        break
    notes.append(line)
print(json.dumps({
    "version": version,
    "notes": "\n".join(notes),
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": {"darwin-aarch64": {"signature": open(sig_path).read().strip(), "url": url}},
}, indent=2))
PY

if $DRY_RUN; then
  echo "Dry run completato: $DMG"
  exit 0
fi

echo "==> Commit di versione su develop e merge in main"
KEEP_VERSION=true
git -C "$ROOT" diff --quiet || git -C "$ROOT" commit -qam "chore: versione $VERSION"
git -C "$ROOT" checkout -q main
git -C "$ROOT" pull -q --ff-only origin main
git -C "$ROOT" merge -q --no-ff develop -m "Merge branch 'develop': $VERSION"
TARGET="$(git -C "$ROOT" rev-parse HEAD)"
git -C "$ROOT" push -q origin main develop
git -C "$ROOT" checkout -q develop

echo "==> Pubblicazione su $RELEASES_REPO (tag su $TARGET)"
gh release create "v$VERSION" --repo "$RELEASES_REPO" --target "$TARGET" --title "Dixit $VERSION" \
  --notes-file "$ROOT/docs/release-notes.md" "$DMG" "$TARBALL" "$TARBALL.sig" "$BUNDLE/latest.json"
