#!/usr/bin/env sh
# klang installer — downloads the latest release binary for this architecture.
set -eu

REPO="Rutytoi220/klang"
BASE_URL="https://github.com/${REPO}"

err() {
    printf 'klang installer: %s\n' "$*" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || err "required command not found: $1"
}

need curl
need tar
need uname
need mkdir

os=$(uname -s)
[ "$os" = "Linux" ] || err "unsupported OS: $os (klang targets Linux)"

arch=$(uname -m)
case "$arch" in
    x86_64 | amd64) target="x86_64-unknown-linux-gnu" ;;
    aarch64 | arm64) target="aarch64-unknown-linux-gnu" ;;
    *) err "unsupported architecture: $arch" ;;
esac

tag="${KLANG_VERSION:-}"
if [ -z "$tag" ]; then
    api="https://api.github.com/repos/${REPO}/releases/latest"
    json=$(curl -fsSL "$api") || err "could not query the latest release"
    tag=$(printf '%s\n' "$json" \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
        | head -n 1)
    [ -n "$tag" ] || err "could not determine the latest release tag"
fi

asset="klang-${target}.tar.gz"
url="${BASE_URL}/releases/download/${tag}/${asset}"

tmp=$(mktemp -d) || err "could not create a temporary directory"
cleanup() {
    rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

printf 'Downloading klang %s (%s)...\n' "$tag" "$target"
curl -fsSL "$url" -o "${tmp}/${asset}" || err "download failed: $url"
tar -xzf "${tmp}/${asset}" -C "$tmp" klang || err "failed to extract ${asset}"
[ -f "${tmp}/klang" ] || err "archive did not contain a klang binary"

if [ -n "${KLANG_INSTALL_DIR:-}" ]; then
    install_dir="$KLANG_INSTALL_DIR"
elif [ "$(id -u)" -eq 0 ]; then
    install_dir="/usr/local/bin"
else
    install_dir="${HOME}/.local/bin"
fi

mkdir -p "$install_dir"
if ! install -m 0755 "${tmp}/klang" "${install_dir}/klang" 2>/dev/null; then
    cp "${tmp}/klang" "${install_dir}/klang"
    chmod 0755 "${install_dir}/klang"
fi

printf 'Installed klang to %s/klang\n' "$install_dir"

case ":${PATH:-}:" in
    *":${install_dir}:"*) ;;
    *)
        printf '\nNote: %s is not in your PATH.\n' "$install_dir"
        printf 'Add it with:\n  export PATH="%s:$PATH"\n' "$install_dir"
        ;;
esac
