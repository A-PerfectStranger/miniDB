#!/bin/sh
# Prueba sin red con un archivo local en el mismo formato que las releases.
set -eu
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export FIXTURE="$work" MINIDB_INSTALL_DIR="$work/bin" PATH="$work:$PATH"
printf 'sample binary\n' > "$work/minidb"
tar -czf "$work/archive" -C "$work" minidb
sha256sum "$work/archive" > "$work/archive.sha256"
cat > "$work/curl" <<'MOCK'
#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        https://*.tar.gz) source_file="$FIXTURE/archive" ;;
        https://*.tar.gz.sha256) source_file="$FIXTURE/archive.sha256" ;;
        -o) cp "$source_file" "$2"; exit ;;
    esac
    shift
done
exit 1
MOCK
chmod +x "$work/curl"
unset MINIDB_SHA256
sh install.sh
cmp "$work/minidb" "$work/bin/minidb"
printf 'previous version\n' > "$work/bin/minidb"
printf 'tampered\n' >> "$work/archive"
if sh install.sh; then
    echo "Accepted a modified archive" >&2
    exit 1
fi
test "$(cat "$work/bin/minidb")" = 'previous version'
if MINIDB_SHA256=invalid sh install.sh; then
    echo "Accepted an invalid digest" >&2
    exit 1
fi
