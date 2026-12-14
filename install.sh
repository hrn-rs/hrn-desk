#!/bin/sh
# Install a prebuilt hrn-desk from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/hrn-rs/hrn-desk/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/hrn-rs/hrn-desk/main/install.sh | sh -s -- --no-shortcut
#
# Env: HRN_DESK_VERSION (tag such as v0.1.3, default latest), HRN_DESK_INSTALL_DIR
# (default ~/.local/bin), HRN_DESK_NO_SHORTCUT=1 (or --no-shortcut) to skip the Linux desktop
# entry and icon. HRN_DESK_DOWNLOAD_BASE takes the archives from another URL or a local
# directory instead of the GitHub release (for tests and mirrors).
set -eu

REPO="hrn-rs/hrn-desk"

main() {
    no_shortcut="${HRN_DESK_NO_SHORTCUT:-0}"
    for arg in "$@"; do
        case "$arg" in
            --no-shortcut) no_shortcut=1 ;;
            *) die "unknown argument: $arg" ;;
        esac
    done

    need uname
    need tar
    need mktemp

    case "$(uname -s)" in
        Linux) os=unknown-linux-gnu ;;
        Darwin) os=apple-darwin ;;
        *) die "unsupported OS: $(uname -s) (use install.ps1 on Windows)" ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "unsupported architecture: $(uname -m)" ;;
    esac
    # x86_64 shell under Rosetta on Apple silicon
    if [ "$os-$arch" = apple-darwin-x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
        arch=aarch64
    fi
    target="$arch-$os"
    case "$target" in
        x86_64-unknown-linux-gnu | aarch64-apple-darwin) ;;
        *) die "no prebuilt binary for $target; build from source: https://github.com/$REPO#build-from-source" ;;
    esac

    version="${HRN_DESK_VERSION:-latest}"
    case "$version" in
        "" | *[!A-Za-z0-9.+-]*) die "invalid HRN_DESK_VERSION: $version" ;;
    esac
    case "$version" in
        latest) base="https://github.com/$REPO/releases/latest/download" ;;
        v[0-9]*) base="https://github.com/$REPO/releases/download/$version" ;;
        [0-9]*) base="https://github.com/$REPO/releases/download/v$version" ;;
        *) die "invalid HRN_DESK_VERSION: $version" ;;
    esac
    if [ -n "${HRN_DESK_DOWNLOAD_BASE:-}" ]; then
        base="${HRN_DESK_DOWNLOAD_BASE%/}"
    fi

    install_dir="${HRN_DESK_INSTALL_DIR:-${HOME:?HOME is not set}/.local/bin}"
    asset="hrn-desk-$target.tar.gz"

    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp" ${staged:+"$staged"} ${icon_tmp:+"$icon_tmp"} ${entry_tmp:+"$entry_tmp"}' EXIT
    trap 'exit 1' INT TERM

    say "downloading $asset ($version)"
    download "$base/$asset" "$tmp/$asset"
    download "$base/SHA256SUMS.txt" "$tmp/SHA256SUMS.txt"

    expected="$(awk -v n="$asset" '$2 == n || $2 == "*" n { print $1; exit }' "$tmp/SHA256SUMS.txt")"
    case "$expected" in
        "") die "$asset is not listed in SHA256SUMS.txt" ;;
    esac
    actual="$(sha256 "$tmp/$asset")"
    [ "$actual" = "$expected" ] || die "SHA-256 mismatch for $asset: expected $expected, got $actual"
    say "SHA-256 verified"

    mkdir -p "$tmp/x"
    tar -xzf "$tmp/$asset" -C "$tmp/x" hrn-desk
    mkdir -p "$install_dir"
    # Copy beside the target and rename, so a running binary is never half-written.
    staged="$(mktemp "$install_dir/.hrn-desk.XXXXXX")" || die "cannot create a temp file in $install_dir"
    cp "$tmp/x/hrn-desk" "$staged"
    chmod 755 "$staged"
    mv -f "$staged" "$install_dir/hrn-desk"

    say "installed to $install_dir"
    "$install_dir/hrn-desk" --version
    if [ "$os" = unknown-linux-gnu ]; then
        if [ "$no_shortcut" = 1 ]; then
            say "desktop entry skipped"
        else
            desktop_entry "$install_dir/hrn-desk"
        fi
    fi
    case ":${PATH:-}:" in
        *":$install_dir:"*) ;;
        *) say "note: $install_dir is not on PATH; add it to your shell profile" ;;
    esac
}

# hrn-desk.desktop and its hicolor icon under ~/.local/share. Never fatal: the binary is in place.
desktop_entry() {
    exe="$1"
    nl='
'
    cr="$(printf '\r')"
    # The Desktop Entry spec gives % a field-code meaning and a newline ends the key.
    case "$exe" in
        *[\"\`\$\\%]* | *"$nl"* | *"$cr"*)
            say "note: no desktop entry, the install path needs escaping: $exe"
            return 0
            ;;
    esac
    data="${XDG_DATA_HOME:-$HOME/.local/share}"
    apps="$data/applications"
    icons="$data/icons/hicolor/256x256/apps"
    mkdir -p "$apps" "$icons" || return 0
    # Archives from v0.1.2 on carry the icon; older ones take it from the repo.
    if ! tar -xzf "$tmp/$asset" -C "$tmp/x" hrn-desk.png 2>/dev/null; then
        fetch "https://raw.githubusercontent.com/$REPO/main/assets/hrn-desk-256.png" "$tmp/x/hrn-desk.png" 2>/dev/null ||
            rm -f "$tmp/x/hrn-desk.png"
    fi
    if [ -s "$tmp/x/hrn-desk.png" ]; then
        icon_tmp="$(mktemp "$icons/.hrn-desk.png.XXXXXX")" || return 0
        cp "$tmp/x/hrn-desk.png" "$icon_tmp"
        chmod 644 "$icon_tmp"
        mv -f "$icon_tmp" "$icons/hrn-desk.png"
    else
        say "note: icon not found, the launcher shows a generic one"
    fi
    entry_tmp="$(mktemp "$apps/.hrn-desk.desktop.XXXXXX")" || return 0
    {
        printf '[Desktop Entry]\n'
        printf 'Type=Application\n'
        printf 'Name=hrn desk\n'
        printf 'Comment=Native client for the hrn daemon\n'
        printf 'Exec="%s"\n' "$exe"
        printf 'Icon=hrn-desk\n'
        printf 'Terminal=false\n'
        printf 'Categories=Development;\n'
        printf 'StartupWMClass=hrn.desk\n'
    } >"$entry_tmp"
    chmod 644 "$entry_tmp"
    mv -f "$entry_tmp" "$apps/hrn-desk.desktop"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q "$apps" 2>/dev/null || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -t "$data/icons/hicolor" 2>/dev/null || true
    fi
    say "desktop entry $apps/hrn-desk.desktop"
}

say() {
    printf 'hrn-desk-install: %s\n' "$1"
}

die() {
    printf 'hrn-desk-install: error: %s\n' "$1" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

fetch() {
    case "$1" in
        /*) cp "$1" "$2" ;;
        *)
            if command -v curl >/dev/null 2>&1; then
                curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"
            elif command -v wget >/dev/null 2>&1; then
                wget --https-only -q -O "$2" "$1"
            else
                die "curl or wget is required"
            fi
            ;;
    esac
}

download() {
    fetch "$1" "$2" || die "download failed: $1"
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{ print $1 }'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 -r "$1" | awk '{ print $1 }'
    else
        die "sha256sum, shasum or openssl is required"
    fi
}

# The whole script is parsed before main runs, so a truncated `curl | sh` download does nothing.
main "$@"
