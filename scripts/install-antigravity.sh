#!/usr/bin/env bash
set -euo pipefail

REPO="${ANY_AUTO_REPO:-GodweiLL/any-auto}"
INSTALL_DIR="${ANY_AUTO_BIN_DIR:-$HOME/.local/bin}"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/any-auto"
CONFIG_FILE="$CONFIG_DIR/config.toml"
FROM_SOURCE=0
SKIP_AGY_CLI=0
AGENTS=""

usage() {
  cat <<'EOF'
Usage: install-antigravity.sh [options]

Options:
  --from-source       Build from local source (or git repo) using cargo instead of downloading a release binary
  --skip-agy-cli      Do not prompt/install the official `agy` CLI (e.g. if using OpenAI/Ollama/Jev backend)
  --agents LIST       Explicit agents to register (default: auto-detect agy-desktop / agy-cli)
  -h, --help          Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --from-source) FROM_SOURCE=1; shift ;;
    --skip-agy-cli) SKIP_AGY_CLI=1; shift ;;
    --agents) AGENTS="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage; exit 1 ;;
  esac
done

info() { printf '\033[1;34m[any-auto]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[any-auto]\033[0m %s\n' "$*" >&2; }
err()  { printf '\033[1;31m[any-auto]\033[0m %s\n' "$*" >&2; exit 1; }

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin) os="apple-darwin" ;;
    Linux)  os="unknown-linux-musl" ;;
    *) err "Unsupported OS: $os" ;;
  esac
  case "$arch" in
    arm64|aarch64) arch="aarch64" ;;
    x86_64|amd64)  arch="x86_64" ;;
    *) err "Unsupported architecture: $arch" ;;
  esac
  printf '%s-%s' "$arch" "$os"
}

find_agy() {
  if command -v agy >/dev/null 2>&1; then
    command -v agy
    return 0
  fi
  for p in \
    "$HOME/.local/bin/agy" \
    "$HOME/.gemini/antigravity-cli/bin/agy" \
    "/opt/homebrew/bin/agy" \
    "/usr/local/bin/agy"; do
    if [[ -x "$p" ]]; then
      printf '%s' "$p"
      return 0
    fi
  done
  return 1
}

detect_fast_model() {
  local agy_bin="$1"
  local models
  models="$("$agy_bin" models 2>/dev/null || true)"
  [[ -n "$models" ]] || return 1
  for candidate in \
    gemini-4-hydrogen-low \
    gemini-4-hydrogen-medium \
    gemini-3.8-flash-low \
    gemini-3.8-flash-medium \
    gemini-3.7-flash-low \
    gemini-3.7-flash-medium \
    gemini-3.6-flash-low \
    gemini-3.6-flash-medium; do
    if printf '%s\n' "$models" | awk '{print $1}' | grep -Fxq "$candidate"; then
      printf '%s' "$candidate"
      return 0
    fi
  done
  return 1
}

install_from_release() {
  local target="$1"
  local tmpdir
  tmpdir="$(mktemp -d)"
  trap 'rm -rf "$tmpdir"' RETURN

  info "Checking latest GitHub Release from https://github.com/$REPO ..."
  local latest_url tag
  latest_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" || return 1
  tag="${latest_url##*/tag/}"
  if [[ -z "$tag" || "$tag" == "$latest_url" ]]; then
    return 1
  fi

  local asset="any-auto-${tag}-${target}.tar.gz"
  info "Downloading $asset ..."
  curl -fsSL "https://github.com/$REPO/releases/download/$tag/$asset" -o "$tmpdir/$asset" || return 1
  curl -fsSL "https://github.com/$REPO/releases/download/$tag/SHA256SUMS" -o "$tmpdir/SHA256SUMS" || return 1

  local expected actual
  expected="$(awk -v file="$asset" '$2 == file { print $1 }' "$tmpdir/SHA256SUMS")"
  [[ -n "$expected" ]] || return 1
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmpdir/$asset" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$tmpdir/$asset" | awk '{print $1}')"
  fi
  if [[ "$actual" != "$expected" ]]; then
    err "SHA-256 verification failed for $asset"
  fi

  tar -xzf "$tmpdir/$asset" -C "$tmpdir"
  mkdir -p "$INSTALL_DIR"
  install -m 755 "$tmpdir/any-auto" "$INSTALL_DIR/any-auto"
  info "Installed any-auto ($tag) to $INSTALL_DIR/any-auto"
}

install_from_source() {
  command -v cargo >/dev/null 2>&1 || err "cargo not found. Install Rust from https://rustup.rs or download a release binary."
  local script_dir repo_root=""
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  if [[ -f "$script_dir/../Cargo.toml" ]]; then
    repo_root="$(cd "$script_dir/.." && pwd)"
  fi
  mkdir -p "$INSTALL_DIR"
  if [[ -n "$repo_root" ]]; then
    info "Building any-auto from local checkout: $repo_root"
    cargo build --release --locked --manifest-path "$repo_root/Cargo.toml"
    install -m 755 "$repo_root/target/release/any-auto" "$INSTALL_DIR/any-auto"
  else
    info "Building any-auto from https://github.com/$REPO.git ..."
    local tmpdir
    tmpdir="$(mktemp -d)"
    trap 'rm -rf "$tmpdir"' RETURN
    git clone --depth 1 "https://github.com/$REPO.git" "$tmpdir/any-auto"
    cargo build --release --locked --manifest-path "$tmpdir/any-auto/Cargo.toml"
    install -m 755 "$tmpdir/any-auto/target/release/any-auto" "$INSTALL_DIR/any-auto"
  fi
  info "Installed any-auto to $INSTALL_DIR/any-auto"
}

TARGET="$(detect_target)"
info "Detected platform: $TARGET"

if [[ "$FROM_SOURCE" -eq 1 ]]; then
  install_from_source
else
  if ! install_from_release "$TARGET"; then
    warn "Pre-built release for $TARGET not found yet; falling back to building from source with cargo..."
    install_from_source
  fi
fi

export PATH="$INSTALL_DIR:$HOME/.local/bin:$HOME/.gemini/antigravity-cli/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

AGY_JUST_INSTALLED=0
if [[ "$SKIP_AGY_CLI" -eq 0 ]]; then
  if AGY_BIN="$(find_agy)"; then
    info "Found agy CLI: $AGY_BIN"
  else
    info "Official agy CLI not found. Installing so any-auto can reuse your Antigravity account (zero extra API keys)..."
    curl -fsSL https://antigravity.google/cli/install.sh | bash
    AGY_JUST_INSTALLED=1
  fi
fi

if [[ ! -f "$CONFIG_FILE" ]]; then
  mkdir -p "$CONFIG_DIR"
  umask 077
  FAST_MODEL=""
  if [[ "$SKIP_AGY_CLI" -eq 0 ]] && AGY_BIN="$(find_agy)"; then
    FAST_MODEL="$(detect_fast_model "$AGY_BIN" || true)"
  fi
  if [[ -n "$FAST_MODEL" ]]; then
    info "Detected fast Antigravity model: $FAST_MODEL"
    MODEL_LINE="model = \"$FAST_MODEL\""
  else
    MODEL_LINE="effort = \"low\""
  fi
  cat > "$CONFIG_FILE" <<EOF
# Generated by install-antigravity.sh
# Reuses your existing Antigravity CLI login (no third-party API key needed).
# Safe/authorized calls -> auto_approve (no popup)
# Prohibited/critical calls -> deny (hard blocked)
# Ambiguous/high-risk calls -> force_ask (prompts you for confirmation)
# Tip: run \`agy models\` to inspect fast models available on your account.

[agents.agy-desktop.approver]
provider = "cli"
$MODEL_LINE
agy_allow_decision = "auto_approve"
uncertain_decision = "force_ask"
review_scope = "prompts_only"
only_in_auto_mode = true

[agents.agy-cli.approver]
provider = "cli"
$MODEL_LINE
agy_allow_decision = "auto_approve"
uncertain_decision = "force_ask"
review_scope = "prompts_only"
only_in_auto_mode = true
EOF
  info "Created default config at $CONFIG_FILE"
else
  info "Preserving existing config at $CONFIG_FILE"
fi

if [[ -z "$AGENTS" ]]; then
  selected=()
  if [[ -d "/Applications/Antigravity.app" || -d "$HOME/Applications/Antigravity.app" ]] || command -v antigravity >/dev/null 2>&1; then
    selected+=("agy-desktop")
  fi
  if find_agy >/dev/null 2>&1; then
    selected+=("agy-cli")
  fi
  if [[ ${#selected[@]} -eq 0 ]]; then
    selected=("agy-desktop")
  fi
  AGENTS="$(IFS=,; echo "${selected[*]}")"
fi

info "Registering Antigravity integration (--agents $AGENTS)..."
"$INSTALL_DIR/any-auto" install --agents "$AGENTS"

info "Running any-auto doctor..."
"$INSTALL_DIR/any-auto" doctor || true

cat <<EOF

====================================================================
安装完成！最后还有两步（只需做一次）：

1. $(if [[ "$AGY_JUST_INSTALLED" -eq 1 ]]; then echo "在终端运行 \`agy models\` 检查是否已自动复用桌面端登录；如提示未登录，运行一次 \`agy\` 完成 Google 登录（登录后按两次 Ctrl+D 退出）。"; else echo "确认 \`agy\` 已完成 Google 登录（可在终端执行 \`agy models\` 验证）。"; fi)
2. 完全重启 Antigravity 桌面端（Cmd+Q 退出再重新打开），让新装的 Hook 与 Sidecar 生效。
3. 保持 Antigravity 在「Auto」或「Request Review」模式即可，**不需要**开启 Turbo 模式！

常用命令：
  any-auto logs -f        # 实时查看 AI 审批记录与理由
  any-auto stats          # 查看审批耗时与 Token 统计
  any-auto doctor         # 检查安装与环境健康状态
  any-auto config --edit  # 切换审批模型（如 OpenAI 兼容接口 / Ollama）
  any-auto uninstall --all # 一键干净卸载
====================================================================
EOF
