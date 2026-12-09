#!/bin/sh
# git-fs-watcher (git-fs-watcher + git-watch) installer
#
# Pipe to a shell:
#   curl -fsSL https://raw.githubusercontent.com/acharneski/git-fs-watcher/main/install.sh | sh
#
# Or source directly in your current shell (also updates PATH immediately):
#   . /dev/stdin <<EOF
#   $(curl -fsSL https://raw.githubusercontent.com/acharneski/git-fs-watcher/main/install.sh)
#   EOF
#   # In bash/zsh:
#   source <(curl -fsSL https://raw.githubusercontent.com/acharneski/git-fs-watcher/main/install.sh)
#
# Environment variables:
#   GIT_FS_WATCHER_VERSION      Pin a specific release tag (e.g. v0.1.0). Defaults to latest.
#   GIT_FS_WATCHER_INSTALL_DIR  Installation directory. Defaults to ${XDG_BIN_HOME:-$HOME/.local/bin}.
#   GIT_FS_WATCHER_REPO         GitHub owner/repo. Defaults to acharneski/git-fs-watcher.
#   GIT_FS_WATCHER_SKIP_VERIFY  Set to 1 to skip SHA-256 checksum verification.
#   GIT_FS_WATCHER_MODIFY_PATH  Set to 1 to append to shell rc file without prompting,
#                               or 0 to skip modifying shell rc files.
#   GIT_FS_WATCHER_LOCAL        Set to 1 to force local cargo build, or 0 to force remote download.
#   GITHUB_TOKEN                Optional GitHub token for API fallback requests.

# Wrapped in functions so partial downloads never execute and sourcing never
# calls `exit` or mutates the caller's shell options.

_gfw_log() {
    printf '%s\n' "git-fs-watcher: $*"
}

_gfw_err() {
    printf '%s\n' "git-fs-watcher: error: $*" >&2
}

_gfw_have() {
    command -v "$1" >/dev/null 2>&1
}

_gfw_usage() {
    cat <<'EOF'
Usage: install.sh [OPTIONS]

Install the latest git-fs-watcher (and git-watch) release from GitHub for Linux.

Options:
  --local               Build and install from the local workspace (auto when run inside repo)
  --remote              Force downloading a prebuilt GitHub release even inside a local checkout
  --version <tag>       Install a specific release tag (e.g. v0.1.0; implies --remote)
  --install-dir <dir>   Target directory for binaries (default: ~/.local/bin)
  --repo <owner/repo>   GitHub repository (default: acharneski/git-fs-watcher)
  --skip-verify         Skip SHA-256 checksum verification
  --modify-path         Append install directory to shell rc file without prompting
  --no-modify-path      Do not modify shell rc files or prompt
  -h, --help            Show this help message

Environment variables:
  GIT_FS_WATCHER_VERSION
  GIT_FS_WATCHER_INSTALL_DIR
  GIT_FS_WATCHER_REPO
  GIT_FS_WATCHER_SKIP_VERIFY
  GIT_FS_WATCHER_MODIFY_PATH
  GIT_FS_WATCHER_LOCAL
  GITHUB_TOKEN
EOF
}

_gfw_detect_target() {
    _gfw_os="$(uname -s 2>/dev/null)" || return 1
    _gfw_arch="$(uname -m 2>/dev/null)" || return 1

    case "$_gfw_os" in
        Linux) ;;
        *)
            _gfw_err "unsupported operating system: ${_gfw_os} (git-fs-watcher requires Linux inotify/eventfd)"
            return 1
            ;;
    esac

    case "$_gfw_arch" in
        x86_64|amd64)
            _gfw_arch_norm="x86_64"
            ;;
        aarch64|arm64)
            _gfw_arch_norm="aarch64"
            ;;
        *)
            _gfw_err "unsupported Linux architecture: ${_gfw_arch}"
            _gfw_err "you can build from source with: cargo install --git https://github.com/${_gfw_repo} git-fs-watcher-cli"
            return 1
            ;;
    esac

    _gfw_target="${_gfw_arch_norm}-unknown-linux-gnu"
    _gfw_archive_ext="tar.gz"
    return 0
}

_gfw_download() {
    _gfw_dl_url="$1"
    _gfw_dl_out="$2"

    if _gfw_have curl; then
        curl -fsSL --retry 3 "$_gfw_dl_url" -o "$_gfw_dl_out"
    elif _gfw_have wget; then
        wget -qO "$_gfw_dl_out" "$_gfw_dl_url"
    else
        _gfw_err "either curl or wget is required to download releases"
        return 1
    fi
}

_gfw_resolve_latest_version() {
    _gfw_latest_url="https://github.com/${_gfw_repo}/releases/latest"
    _gfw_tag=""

    # Prefer the web redirect to avoid unauthenticated GitHub API rate limits.
    if _gfw_have curl; then
        _gfw_effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$_gfw_latest_url" 2>/dev/null || true)"
        case "$_gfw_effective" in
            */releases/tag/*)
                _gfw_tag="${_gfw_effective##*/releases/tag/}"
                _gfw_tag="${_gfw_tag%%\?*}"
                _gfw_tag="${_gfw_tag%%#*}"
                ;;
        esac
    fi

    # Fallback to the GitHub Releases API.
    if [ -z "$_gfw_tag" ]; then
        _gfw_api_url="https://api.github.com/repos/${_gfw_repo}/releases/latest"
        _gfw_api_json=""
        if _gfw_have curl; then
            if [ -n "${GITHUB_TOKEN:-}" ]; then
                _gfw_api_json="$(curl -fsSL -H "Authorization: Bearer ${GITHUB_TOKEN}" -H "Accept: application/vnd.github+json" "$_gfw_api_url" 2>/dev/null || true)"
            else
                _gfw_api_json="$(curl -fsSL -H "Accept: application/vnd.github+json" "$_gfw_api_url" 2>/dev/null || true)"
            fi
        elif _gfw_have wget; then
            if [ -n "${GITHUB_TOKEN:-}" ]; then
                _gfw_api_json="$(wget -qO- --header="Authorization: Bearer ${GITHUB_TOKEN}" --header="Accept: application/vnd.github+json" "$_gfw_api_url" 2>/dev/null || true)"
            else
                _gfw_api_json="$(wget -qO- --header="Accept: application/vnd.github+json" "$_gfw_api_url" 2>/dev/null || true)"
            fi
        else
            _gfw_err "either curl or wget is required"
            return 1
        fi

        _gfw_tag="$(printf '%s\n' "$_gfw_api_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    fi

    if [ -z "$_gfw_tag" ]; then
        _gfw_err "could not determine the latest release for ${_gfw_repo}"
        _gfw_err "verify that a release exists at https://github.com/${_gfw_repo}/releases or set GIT_FS_WATCHER_VERSION"
        return 1
    fi

    _gfw_version="$_gfw_tag"
    return 0
}

_gfw_sha256() {
    _gfw_hash_file="$1"
    if _gfw_have sha256sum; then
        sha256sum "$_gfw_hash_file" | awk '{print $1}'
    elif _gfw_have shasum; then
        shasum -a 256 "$_gfw_hash_file" | awk '{print $1}'
    elif _gfw_have openssl; then
        openssl dgst -sha256 "$_gfw_hash_file" | awk '{print $NF}'
    else
        return 1
    fi
}

_gfw_verify_checksum() {
    _gfw_archive_path="$1"
    _gfw_archive_name="$2"
    _gfw_sums_path="$3"

    if [ "$_gfw_skip_verify" = "1" ]; then
        return 0
    fi

    if [ ! -f "$_gfw_sums_path" ]; then
        _gfw_log "warning: SHA256SUMS.txt not available; skipping checksum verification"
        return 0
    fi

    _gfw_expected="$(awk -v name="$_gfw_archive_name" '$2 == name || $2 == "*" name {print $1; exit}' "$_gfw_sums_path")"
    if [ -z "$_gfw_expected" ]; then
        _gfw_log "warning: ${_gfw_archive_name} not listed in SHA256SUMS.txt; skipping checksum verification"
        return 0
    fi

    _gfw_actual="$(_gfw_sha256 "$_gfw_archive_path" 2>/dev/null || true)"
    if [ -z "$_gfw_actual" ]; then
        _gfw_log "warning: no sha256 tool found (sha256sum/shasum/openssl); skipping checksum verification"
        return 0
    fi

    if [ "$_gfw_actual" != "$_gfw_expected" ]; then
        _gfw_err "SHA-256 checksum mismatch for ${_gfw_archive_name}"
        _gfw_err "  expected: ${_gfw_expected}"
        _gfw_err "  actual:   ${_gfw_actual}"
        return 1
    fi

    _gfw_log "verified SHA-256 checksum"
    return 0
}

_gfw_install_bin() {
    _gfw_src="$1"
    _gfw_dst="$2"
    if _gfw_have install; then
        install -m 755 "$_gfw_src" "$_gfw_dst"
    else
        cp "$_gfw_src" "$_gfw_dst" && chmod 755 "$_gfw_dst"
    fi
}

_gfw_detect_rc_file() {
    _gfw_shell_name="${SHELL:-}"
    _gfw_shell_name="${_gfw_shell_name##*/}"

    case "$_gfw_shell_name" in
        zsh)
            _gfw_rc_file="${ZDOTDIR:-${HOME}}/.zshrc"
            _gfw_path_line="export PATH=\"${_gfw_install_dir}:\$PATH\""
            ;;
        bash)
            if [ -f "${HOME}/.bashrc" ] || [ ! -f "${HOME}/.bash_profile" ]; then
                _gfw_rc_file="${HOME}/.bashrc"
            else
                _gfw_rc_file="${HOME}/.bash_profile"
            fi
            _gfw_path_line="export PATH=\"${_gfw_install_dir}:\$PATH\""
            ;;
        fish)
            _gfw_rc_file="${XDG_CONFIG_HOME:-${HOME}/.config}/fish/config.fish"
            _gfw_path_line="set -gx PATH \"${_gfw_install_dir}\" \$PATH"
            ;;
        ksh|mksh)
            if [ -f "${HOME}/.kshrc" ]; then
                _gfw_rc_file="${HOME}/.kshrc"
            else
                _gfw_rc_file="${HOME}/.profile"
            fi
            _gfw_path_line="export PATH=\"${_gfw_install_dir}:\$PATH\""
            ;;
        *)
            _gfw_rc_file="${HOME}/.profile"
            _gfw_path_line="export PATH=\"${_gfw_install_dir}:\$PATH\""
            ;;
    esac
}

_gfw_append_path_to_rc() {
    _gfw_rc_dir="${_gfw_rc_file%/*}"
    if [ -n "$_gfw_rc_dir" ] && [ "$_gfw_rc_dir" != "$_gfw_rc_file" ]; then
        mkdir -p "$_gfw_rc_dir" || {
            _gfw_err "failed to create directory: ${_gfw_rc_dir}"
            return 1
        }
    fi

    if {
        printf '\n# Added by git-fs-watcher installer\n'
        printf '%s\n' "$_gfw_path_line"
    } >> "$_gfw_rc_file"; then
        _gfw_log "added ${_gfw_install_dir} to ${_gfw_rc_file}"
        _gfw_log "restart your shell or run: . \"${_gfw_rc_file}\""
        return 0
    else
        _gfw_err "failed to update ${_gfw_rc_file}"
        return 1
    fi
}

_gfw_configure_path() {
    _gfw_norm_dir="$_gfw_install_dir"
    while [ "$_gfw_norm_dir" != "/" ]; do
        case "$_gfw_norm_dir" in
            */) _gfw_norm_dir="${_gfw_norm_dir%/}" ;;
            *) break ;;
        esac
    done
    _gfw_install_dir="$_gfw_norm_dir"

    case ":${PATH}:" in
        *":${_gfw_install_dir}:"*|*":${_gfw_install_dir}/:"*)
            return 0
            ;;
    esac

    # Export PATH so sourcing this script makes the binaries available immediately.
    PATH="${_gfw_install_dir}:${PATH}"
    export PATH

    _gfw_detect_rc_file

    if [ -f "$_gfw_rc_file" ] && grep -Fq "$_gfw_path_line" "$_gfw_rc_file" 2>/dev/null; then
        _gfw_log ""
        _gfw_log "${_gfw_install_dir} is not yet in your current PATH, but ${_gfw_rc_file} already configures it."
        _gfw_log "Restart your shell or run: . \"${_gfw_rc_file}\""
        return 0
    fi

    _gfw_log ""
    _gfw_log "${_gfw_install_dir} is not in your PATH."

    case "$_gfw_modify_path" in
        1|yes|true)
            _gfw_append_path_to_rc || true
            return 0
            ;;
        0|no|false)
            _gfw_log "Add the following line to ${_gfw_rc_file}:"
            _gfw_log "  ${_gfw_path_line}"
            return 0
            ;;
    esac

    _gfw_reply=""
    if [ -t 0 ]; then
        printf '%s' "git-fs-watcher: append '${_gfw_path_line}' to ${_gfw_rc_file}? [Y/n] "
        IFS= read -r _gfw_reply || _gfw_reply="n"
    elif ( : </dev/tty && : >/dev/tty ) 2>/dev/null; then
        printf '%s' "git-fs-watcher: append '${_gfw_path_line}' to ${_gfw_rc_file}? [Y/n] " >/dev/tty
        IFS= read -r _gfw_reply </dev/tty || _gfw_reply="n"
    else
        _gfw_log "Add the following line to ${_gfw_rc_file}:"
        _gfw_log "  ${_gfw_path_line}"
        return 0
    fi

    case "$_gfw_reply" in
        ""|[Yy]|[Yy][Ee][Ss])
            _gfw_append_path_to_rc || true
            ;;
        *)
            _gfw_log "Skipped updating ${_gfw_rc_file}. To add it manually, append:"
            _gfw_log "  ${_gfw_path_line}"
            ;;
    esac
    return 0
}

_gfw_cleanup() {
    if [ -n "${_gfw_tmpdir:-}" ] && [ -d "${_gfw_tmpdir}" ]; then
        rm -rf "$_gfw_tmpdir"
    fi
    unset _gfw_repo _gfw_version _gfw_install_dir _gfw_skip_verify _gfw_modify_path \
        _gfw_local_mode _gfw_os _gfw_arch _gfw_arch_norm _gfw_target _gfw_archive_ext \
        _gfw_dl_url _gfw_dl_out _gfw_latest_url _gfw_tag _gfw_effective \
        _gfw_api_url _gfw_api_json _gfw_hash_file _gfw_archive_path _gfw_archive_name \
        _gfw_sums_path _gfw_expected _gfw_actual _gfw_tmpdir _gfw_base_url \
        _gfw_stage_name _gfw_stage_dir _gfw_bin _gfw_bin_name _gfw_installed_bins \
        _gfw_cargo_bin _gfw_src _gfw_dst _gfw_shell_name _gfw_rc_file \
        _gfw_path_line _gfw_reply _gfw_rc_dir _gfw_norm_dir \
        2>/dev/null || true
}

git_fs_watcher_install() {
    if [ -n "${ZSH_VERSION:-}" ]; then
        setopt local_options null_glob
    fi

    _gfw_repo="${GIT_FS_WATCHER_REPO:-acharneski/git-fs-watcher}"
    _gfw_version="${GIT_FS_WATCHER_VERSION:-}"
    _gfw_install_dir="${GIT_FS_WATCHER_INSTALL_DIR:-${XDG_BIN_HOME:-${HOME}/.local/bin}}"
    _gfw_skip_verify="${GIT_FS_WATCHER_SKIP_VERIFY:-0}"
    _gfw_modify_path="${GIT_FS_WATCHER_MODIFY_PATH:-}"
    _gfw_local_mode="${GIT_FS_WATCHER_LOCAL:-auto}"
    _gfw_tmpdir=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --local)
                _gfw_local_mode="1"
                shift
                ;;
            --remote)
                _gfw_local_mode="0"
                shift
                ;;
            --version)
                if [ $# -lt 2 ]; then
                    _gfw_err "--version requires a value"
                    _gfw_cleanup
                    return 1
                fi
                _gfw_version="$2"
                _gfw_local_mode="0"
                shift 2
                ;;
            --install-dir)
                if [ $# -lt 2 ]; then
                    _gfw_err "--install-dir requires a value"
                    _gfw_cleanup
                    return 1
                fi
                _gfw_install_dir="$2"
                shift 2
                ;;
            --repo)
                if [ $# -lt 2 ]; then
                    _gfw_err "--repo requires a value"
                    _gfw_cleanup
                    return 1
                fi
                _gfw_repo="$2"
                shift 2
                ;;
            --skip-verify)
                _gfw_skip_verify="1"
                shift
                ;;
            --modify-path)
                _gfw_modify_path="1"
                shift
                ;;
            --no-modify-path)
                _gfw_modify_path="0"
                shift
                ;;
            -h|--help)
                _gfw_usage
                _gfw_cleanup
                return 0
                ;;
            *)
                _gfw_err "unknown option: $1 (use --help for usage)"
                _gfw_cleanup
                return 1
                ;;
        esac
    done

    if ! _gfw_detect_target; then
        _gfw_cleanup
        return 1
    fi

    # Auto-detect local workspace checkout when no explicit release version was requested.
    if [ "$_gfw_local_mode" = "auto" ]; then
        if [ -z "$_gfw_version" ] && [ -f "./Cargo.toml" ] && [ -f "./crates/git-fs-watcher-cli/Cargo.toml" ] && _gfw_have cargo; then
            _gfw_local_mode="1"
        else
            _gfw_local_mode="0"
        fi
    fi

    if [ "$_gfw_local_mode" = "1" ]; then
        if ! _gfw_have cargo; then
            _gfw_err "--local requires cargo in PATH"
            _gfw_cleanup
            return 1
        fi
        _gfw_log "building local workspace release binaries (git-fs-watcher, git-watch)..."
        if ! cargo build --release -p git-fs-watcher-cli --bin git-fs-watcher --bin git-watch; then
            _gfw_err "cargo build failed"
            _gfw_cleanup
            return 1
        fi
        if ! mkdir -p "$_gfw_install_dir"; then
            _gfw_err "failed to create install directory: ${_gfw_install_dir}"
            _gfw_cleanup
            return 1
        fi
        _gfw_installed_bins=""
        for _gfw_bin_name in git-fs-watcher git-watch; do
            _gfw_bin="./target/release/${_gfw_bin_name}"
            if [ ! -f "$_gfw_bin" ]; then
                _gfw_err "expected binary not found: ${_gfw_bin}"
                _gfw_cleanup
                return 1
            fi
            if ! _gfw_install_bin "$_gfw_bin" "${_gfw_install_dir}/${_gfw_bin_name}"; then
                _gfw_err "failed to install ${_gfw_bin_name} to ${_gfw_install_dir}"
                _gfw_cleanup
                return 1
            fi
            _gfw_installed_bins="${_gfw_installed_bins:+${_gfw_installed_bins}, }${_gfw_bin_name}"
        done
        _gfw_log "installed local build (${_gfw_installed_bins}) to ${_gfw_install_dir}"

        _gfw_cargo_bin="${CARGO_HOME:-${HOME}/.cargo}/bin"
        if [ "$_gfw_cargo_bin" != "$_gfw_install_dir" ] && [ -d "$_gfw_cargo_bin" ]; then
            for _gfw_bin_name in git-fs-watcher git-watch; do
                if [ -f "${_gfw_cargo_bin}/${_gfw_bin_name}" ] && [ -f "${_gfw_install_dir}/${_gfw_bin_name}" ]; then
                    if _gfw_install_bin "${_gfw_install_dir}/${_gfw_bin_name}" "${_gfw_cargo_bin}/${_gfw_bin_name}" 2>/dev/null; then
                        _gfw_log "updated shadowed ${_gfw_cargo_bin}/${_gfw_bin_name}"
                    else
                        _gfw_log "warning: stale ${_gfw_cargo_bin}/${_gfw_bin_name} may shadow ${_gfw_install_dir}/${_gfw_bin_name}"
                    fi
                fi
            done
        fi

        _gfw_configure_path
        _gfw_cleanup
        return 0
    fi

    if [ -z "$_gfw_version" ]; then
        _gfw_log "resolving latest release from ${_gfw_repo}..."
        if ! _gfw_resolve_latest_version; then
            _gfw_cleanup
            return 1
        fi
    else
        case "$_gfw_version" in
            v*) ;;
            *) _gfw_version="v${_gfw_version}" ;;
        esac
    fi

    _gfw_stage_name="git-fs-watcher-${_gfw_version}-${_gfw_target}"
    _gfw_archive_name="${_gfw_stage_name}.${_gfw_archive_ext}"
    _gfw_base_url="${GIT_FS_WATCHER_DOWNLOAD_BASE_URL:-https://github.com/${_gfw_repo}/releases/download/${_gfw_version}}"

    _gfw_tmpdir="$(mktemp -d 2>/dev/null || mktemp -d -t git-fs-watcher)" || {
        _gfw_err "failed to create temporary directory"
        _gfw_cleanup
        return 1
    }

    _gfw_log "downloading ${_gfw_archive_name}..."
    if ! _gfw_download "${_gfw_base_url}/${_gfw_archive_name}" "${_gfw_tmpdir}/${_gfw_archive_name}"; then
        _gfw_err "failed to download ${_gfw_base_url}/${_gfw_archive_name}"
        _gfw_cleanup
        return 1
    fi

    if [ "$_gfw_skip_verify" != "1" ]; then
        _gfw_download "${_gfw_base_url}/SHA256SUMS.txt" "${_gfw_tmpdir}/SHA256SUMS.txt" 2>/dev/null || true
        if ! _gfw_verify_checksum "${_gfw_tmpdir}/${_gfw_archive_name}" "$_gfw_archive_name" "${_gfw_tmpdir}/SHA256SUMS.txt"; then
            _gfw_cleanup
            return 1
        fi
    fi

    _gfw_log "extracting ${_gfw_archive_name}..."
    if ! _gfw_have tar; then
        _gfw_err "tar is required to extract ${_gfw_archive_name}"
        _gfw_cleanup
        return 1
    fi
    mkdir -p "${_gfw_tmpdir}/extract" || {
        _gfw_err "failed to create extraction directory"
        _gfw_cleanup
        return 1
    }
    if ! tar -xzf "${_gfw_tmpdir}/${_gfw_archive_name}" -C "${_gfw_tmpdir}/extract"; then
        _gfw_err "failed to extract ${_gfw_archive_name}"
        _gfw_cleanup
        return 1
    fi

    _gfw_stage_dir="${_gfw_tmpdir}/extract/${_gfw_stage_name}"
    if [ ! -d "$_gfw_stage_dir" ]; then
        _gfw_stage_dir="${_gfw_tmpdir}/extract"
    fi

    if ! mkdir -p "$_gfw_install_dir"; then
        _gfw_err "failed to create install directory: ${_gfw_install_dir}"
        _gfw_cleanup
        return 1
    fi

    _gfw_installed_bins=""
    for _gfw_bin_name in git-fs-watcher git-watch; do
        _gfw_bin="${_gfw_stage_dir}/${_gfw_bin_name}"
        if [ ! -f "$_gfw_bin" ]; then
            _gfw_err "${_gfw_bin_name} binary not found in ${_gfw_archive_name}"
            _gfw_cleanup
            return 1
        fi
        if ! _gfw_install_bin "$_gfw_bin" "${_gfw_install_dir}/${_gfw_bin_name}"; then
            _gfw_err "failed to install ${_gfw_bin_name} to ${_gfw_install_dir}"
            _gfw_cleanup
            return 1
        fi
        _gfw_installed_bins="${_gfw_installed_bins:+${_gfw_installed_bins}, }${_gfw_bin_name}"
    done

    _gfw_log "installed ${_gfw_version} (${_gfw_installed_bins}) to ${_gfw_install_dir}"

    _gfw_configure_path

    _gfw_cleanup
    return 0
}

git_fs_watcher_install "$@"
