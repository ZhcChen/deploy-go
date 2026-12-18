#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO_ROOT"

# --- 日志留存与分阶段耗时 -------------------------------------------------------
# 文件名带进程号：同一秒内的两次运行不会写进同一个文件。
# 完整输出同时写入本机忽略目录 .data/deploy-logs/，保留最近 DEPLOY_LOG_KEEP 份（默认 20），
# 便于事后分析部署为什么慢。日志只含本脚本与 ssh/rsync/docker 的输出：install.env（部署参数）
# 只写入本地临时目录并上传，从不打印；不可写时降级为不留存日志，部署继续。
DEPLOY_LOG_DIR="${DEPLOY_LOG_DIR:-$REPO_ROOT/.data/deploy-logs}"
DEPLOY_LOG_KEEP="${DEPLOY_LOG_KEEP:-20}"
DEPLOY_LOG_FILE=""
if [[ "$DEPLOY_LOG_KEEP" =~ ^[0-9]+$ ]] && mkdir -p "$DEPLOY_LOG_DIR" 2>/dev/null && [[ -w "$DEPLOY_LOG_DIR" ]]; then
  DEPLOY_LOG_FILE="$DEPLOY_LOG_DIR/deploy-$(date +%Y%m%d-%H%M%S)-$(git rev-parse --short HEAD 2>/dev/null || echo nogit)-$$.log"
  # 先建好本次的日志文件：tee 在后台进程里才创建它，下面清点时可能还不存在，就会多留一份旧日志。
  : >> "$DEPLOY_LOG_FILE"
  # stdout 与 stderr 分别 tee，保持原有的流语义（DEPLOY_ERROR 仍走 stderr，供调用方捕获）。
  exec > >(tee -a "$DEPLOY_LOG_FILE") 2> >(tee -a "$DEPLOY_LOG_FILE" >&2)
  # 删除超出保留数量的旧日志（文件名固定为 deploy-*.log，不含空白）。
  # shellcheck disable=SC2012
  # 目录里还没有日志时 glob 不匹配、ls 返回非零；在 pipefail 加 set -e 下会让脚本在输出任何内容前静默退出，
  # 因此清理失败一律不影响部署。
  { ls -1t "$DEPLOY_LOG_DIR"/deploy-*.log 2>/dev/null || true; } | tail -n +"$((DEPLOY_LOG_KEEP + 1))" | while IFS= read -r old_log; do
    rm -f -- "$old_log"
  done || true
else
  printf '提示：无法写入部署日志目录 %s（或 DEPLOY_LOG_KEEP 不是整数），本次不留存日志\n' "$DEPLOY_LOG_DIR" >&2
fi

DEPLOY_STARTED_AT="$SECONDS"
DEPLOY_STAGE_NAMES=()
DEPLOY_STAGE_SECONDS=()
deploy_stage_name=""
deploy_stage_started_at=0
stage_end() {
  [[ -n "$deploy_stage_name" ]] || return 0
  DEPLOY_STAGE_NAMES+=("$deploy_stage_name")
  DEPLOY_STAGE_SECONDS+=("$((SECONDS - deploy_stage_started_at))")
  deploy_stage_name=""
}
stage() {
  stage_end
  deploy_stage_name="$1"
  deploy_stage_started_at="$SECONDS"
  printf 'DEPLOY_STAGE_START %s\n' "$1"
}
print_stage_summary() {
  stage_end
  local index
  [[ "${#DEPLOY_STAGE_NAMES[@]}" -gt 0 ]] || return 0
  for index in "${!DEPLOY_STAGE_NAMES[@]}"; do
    printf 'DEPLOY_TIMING stage=%s seconds=%s\n' "${DEPLOY_STAGE_NAMES[$index]}" "${DEPLOY_STAGE_SECONDS[$index]}"
  done
  printf 'DEPLOY_TIMING stage=total seconds=%s\n' "$((SECONDS - DEPLOY_STARTED_AT))"
  if [[ -n "$DEPLOY_LOG_FILE" ]]; then
    printf 'DEPLOY_LOG file=%s\n' "$DEPLOY_LOG_FILE"
  fi
}
stage preflight

DEPLOY_HOST="${DEPLOY_HOST:-qfy-test2}"
DEPLOY_BUILD_MODE="${DEPLOY_BUILD_MODE:-remote}"
DEPLOY_BUILD_HOST="${DEPLOY_BUILD_HOST:-$DEPLOY_HOST}"
# 默认经构建机本机的 mihomo 构建代理（systemd 服务 mihomo-build-proxy，只监听 127.0.0.1:17890，不写入全局环境变量）：
# 冷构建拉基础镜像最快（2026-11-25 实测约 15–20 MB/s，国内镜像站 1.4–3.2 MB/s）。国内源（apk/crates/rustup/npm）
# 由 remote-build.sh 设为 NO_PROXY，不绕经代理。代理没有 SLA：默认代理探测失败时自动回退到国内镜像站
# （那次会换 builder 冷构建一次），不阻断部署；显式设置的代理探测失败则直接报错。设为空字符串则固定直连镜像站。
DEPLOY_BUILD_PROXY_DEFAULT="http://127.0.0.1:17890"
DEPLOY_BUILD_PROXY_EXPLICIT="${DEPLOY_BUILD_PROXY_URL+1}"
DEPLOY_BUILD_PROXY_URL="${DEPLOY_BUILD_PROXY_URL-$DEPLOY_BUILD_PROXY_DEFAULT}"
# BuildKit（docker-container 驱动）不继承 daemon 的 registry-mirrors，需单独配置；逗号分隔、按序尝试，均失败才回退 Docker Hub。
# 使用构建代理时默认不配镜像站（代理直连 Docker Hub 更快）；未使用代理（含自动回退）时默认 docker.m.daocloud.io
# （docker.1ms.run 实测仅约 0.09 MB/s，已移除）。显式设为空字符串可关闭。默认值在代理探测之后确定。
DEPLOY_BUILD_REGISTRY_MIRROR_EXPLICIT="${DEPLOY_BUILD_REGISTRY_MIRROR+1}"
resolve_registry_mirror() {
  [[ -n "$DEPLOY_BUILD_REGISTRY_MIRROR_EXPLICIT" ]] && return 0
  if [[ -n "$DEPLOY_BUILD_PROXY_URL" ]]; then
    DEPLOY_BUILD_REGISTRY_MIRROR=""
  else
    DEPLOY_BUILD_REGISTRY_MIRROR="docker.m.daocloud.io"
  fi
}
# 远程构建结束后是否清理构建机上本脚本遗留的过期 builder、产物镜像并把构建缓存收敛到上限；设为 0 可关闭。
DEPLOY_BUILD_CLEANUP="${DEPLOY_BUILD_CLEANUP:-1}"
DEPLOY_ARCH="${DEPLOY_ARCH:-}"
DEPLOY_PLATFORM="${DEPLOY_PLATFORM:-}"
DEPLOY_API_PORT="${DEPLOY_API_PORT:-30100}"
DEPLOY_API_BIND="${DEPLOY_API_BIND:-127.0.0.1}"
DEPLOY_WEB_PORT="${DEPLOY_WEB_PORT:-30101}"
DEPLOY_WEB_BIND="${DEPLOY_WEB_BIND:-127.0.0.1}"
DEPLOY_GO_COOKIE_SECURE="${DEPLOY_GO_COOKIE_SECURE:-true}"
DEPLOY_GO_MASTER_KEY_VERSION="${DEPLOY_GO_MASTER_KEY_VERSION:-1}"
DEPLOY_GO_PUBLIC_BASE_URL="${DEPLOY_GO_PUBLIC_BASE_URL:-https://deploy.quanxinfu.com}"
DEPLOY_GO_ALLOWED_ORIGIN="${DEPLOY_GO_ALLOWED_ORIGIN:-https://deploy.quanxinfu.com}"
DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED="${DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED:-true}"
DEPLOY_GO_ARTIFACTS_ROOT="${DEPLOY_GO_ARTIFACTS_ROOT:-/var/lib/deploy-go/artifacts}"
DEPLOY_GO_ARTIFACT_MAX_FILE_BYTES="${DEPLOY_GO_ARTIFACT_MAX_FILE_BYTES:-536870912}"
DEPLOY_GO_ARTIFACT_MAX_TOTAL_BYTES="${DEPLOY_GO_ARTIFACT_MAX_TOTAL_BYTES:-2147483648}"
DEPLOY_GO_ARTIFACT_MAX_FILES="${DEPLOY_GO_ARTIFACT_MAX_FILES:-256}"
DEPLOY_GO_ARTIFACT_MAX_CHUNK_BYTES="${DEPLOY_GO_ARTIFACT_MAX_CHUNK_BYTES:-8388608}"
DEPLOY_GO_ARTIFACT_UPLOAD_TTL_SECONDS="${DEPLOY_GO_ARTIFACT_UPLOAD_TTL_SECONDS:-1800}"
DEPLOY_GO_ARTIFACT_RETENTION_TTL_SECONDS="${DEPLOY_GO_ARTIFACT_RETENTION_TTL_SECONDS:-86400}"
DEPLOY_AGENT_SYNC="${DEPLOY_AGENT_SYNC:-}"
DEPLOY_AGENT_BUILD_ONLY="${DEPLOY_AGENT_BUILD_ONLY:-0}"
DEPLOY_AGENT_OUTPUT_DIR="${DEPLOY_AGENT_OUTPUT_DIR:-target/deploy-release/agent}"
remote_host="$DEPLOY_HOST"
REMOTE_STAGING_ROOT="/var/lib/deploy-go-installer"
REMOTE_STAGING=""
LOCAL_STAGING=""
REMOTE_BUILD=""
RUST_RELEASE_IMAGE="${DEPLOY_RUST_RELEASE_IMAGE:-deploy-go-rust-release:production}"

die() {
  printf 'DEPLOY_ERROR code=%s message=%s\n' "${2:-deploy_failed}" "$1" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || die "缺少命令：$1"
}

finalize_agent_release() {
  local output_dir="$1"

  cp agent/install/deploy-go-agent.service "$output_dir/deploy-go-agent.service"
  cp agent/install/deploy-go-agent-runner.service \
    "$output_dir/deploy-go-agent-runner.service"
  cp agent/install/deploy-go-agent-executor.service \
    "$output_dir/deploy-go-agent-executor.service"
  cp agent/install/deploy-go-agent-updater.service \
    "$output_dir/deploy-go-agent-updater.service"
  cp agent/install/executor.json.in "$output_dir/executor.json.in"

  local manifest_base="https://deploy-go.invalid/agent-releases/$AGENT_VERSION"
  agent/release/generate-manifest.sh \
    "$output_dir" "$manifest_base" "$AGENT_VERSION"
  jq -e --arg version "$AGENT_VERSION" \
    --argjson protocol "$AGENT_PROTOCOL_VERSION" \
    --argjson executor_protocol "$EXECUTOR_PROTOCOL_VERSION" \
    '.schema_version == 4 and .agent_version == $version and .executor_version == $version and (.systemd_units | keys | sort == ["agent","executor","runner","updater"]) and .runner_protocol == 1 and .executor_protocol == $executor_protocol and .protocol.minimum <= $protocol and .protocol.maximum >= $protocol and ([.artifacts[] | select(.component == "agent") | .architecture] == ["x86_64"]) and ([.artifacts[] | select(.component == "executor") | .architecture] == ["x86_64"]) and ([.artifacts[] | select(.component == "updater") | .architecture] == ["x86_64"])' \
    "$output_dir/deploy-go-agent-manifest.json" >/dev/null ||
    die "本地构建 Agent manifest 校验失败"
  printf 'Agent %s 已在本机构建\n' "$AGENT_VERSION"
}

finalize_deployer_release() {
  local output_dir="$1"

  local manifest_base="https://deploy-go.invalid/deployer-releases/$DEPLOYER_VERSION"
  deploy-go-deployer/release/generate-manifest.sh \
    "$output_dir" "$manifest_base" "$DEPLOYER_VERSION"
  jq -e --arg version "$DEPLOYER_VERSION" \
    '.schema_version == 1 and .deployer_version == $version and
     ([.artifacts[].architecture] == ["x86_64"]) and
     ([.artifacts[] | select(.component == "deployer")] | length == 1)' \
    "$output_dir/deploy-go-deployer-manifest.json" >/dev/null ||
    die "本地构建 deployer manifest 校验失败"
  printf 'Deployer %s 已在本机构建\n' "$DEPLOYER_VERSION"
}

build_rust_releases() {
  local api_output="$1"
  local agent_output="$2"
  local deployer_output="$3"
  local arch platform image spec build_api build_agent build_deployer

  [[ -z "$agent_output" ]] || mkdir -p "$agent_output"
  [[ -z "$deployer_output" ]] || mkdir -p "$deployer_output"
  for spec in "x86_64 linux/amd64"; do
    arch="${spec%% *}"
    platform="${spec##* }"
    image="$RUST_RELEASE_IMAGE-$arch"
    build_api=0
    build_agent=0
    build_deployer=0
    [[ -z "$api_output" || "$platform" != "${DEPLOY_PLATFORM:-}" ]] || build_api=1
    [[ -z "$agent_output" ]] || build_agent=1
    [[ -z "$deployer_output" ]] || build_deployer=1
    [[ "$build_api:$build_agent:$build_deployer" != "0:0:0" ]] || continue

    container_id=""
    trap '[[ -z "$container_id" ]] || docker rm -f "$container_id" >/dev/null 2>&1 || true' RETURN
    docker build \
      --platform "$platform" \
      --build-arg "BUILD_API=$build_api" \
      --build-arg "BUILD_AGENT=$build_agent" \
      --build-arg "BUILD_DEPLOYER=$build_deployer" \
      --tag "$image" \
      --file deploy/docker/release/Dockerfile \
      .
    container_id="$(docker create "$image")"
    if [[ "$build_api" == "1" ]]; then
      docker cp "$container_id:/out/deploy-go-api" "$api_output"
      chmod 0755 "$api_output"
    fi
    if [[ "$build_agent" == "1" ]]; then
      docker cp "$container_id:/out/deploy-go-agent" \
        "$agent_output/deploy-go-agent-linux-$arch"
      docker cp "$container_id:/out/deploy-go-agent-executor" \
        "$agent_output/deploy-go-agent-executor-linux-$arch"
      docker cp "$container_id:/out/deploy-go-agent-updater" \
        "$agent_output/deploy-go-agent-updater-linux-$arch"
      chmod 0755 \
        "$agent_output/deploy-go-agent-linux-$arch" \
        "$agent_output/deploy-go-agent-executor-linux-$arch" \
        "$agent_output/deploy-go-agent-updater-linux-$arch"
    fi
    if [[ "$build_deployer" == "1" ]]; then
      docker cp "$container_id:/out/deploy-go-deployer" \
        "$deployer_output/deploy-go-deployer-linux-$arch"
      chmod 0755 "$deployer_output/deploy-go-deployer-linux-$arch"
    fi
    docker rm -f "$container_id" >/dev/null
    container_id=""
    trap - RETURN
  done

  [[ -z "$agent_output" ]] || finalize_agent_release "$agent_output"
  [[ -z "$deployer_output" ]] || finalize_deployer_release "$deployer_output"
}

API_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' api/Cargo.toml | head -n 1 | tr -d '\r')"
AGENT_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' agent/Cargo.toml | head -n 1 | tr -d '\r')"
EXECUTOR_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' agent-executor/Cargo.toml | head -n 1 | tr -d '\r')"
DEPLOYER_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' deploy-go-deployer/Cargo.toml | head -n 1 | tr -d '\r')"
AGENT_PROTOCOL_VERSION="$(sed -n 's/^pub const PROTOCOL_VERSION: u16 = \([0-9][0-9]*\);/\1/p' agent-protocol/src/lib.rs | head -n 1)"
AGENT_PROTOCOL_MINIMUM="$(sed -n 's/^pub const MIN_SUPPORTED_PROTOCOL_VERSION: u16 = \([0-9][0-9]*\);/\1/p' agent-protocol/src/lib.rs | head -n 1)"
EXECUTOR_PROTOCOL_VERSION="$(sed -n 's/^pub const PROTOCOL_VERSION: u16 = \([0-9][0-9]*\);/\1/p' agent-executor/src/protocol.rs | head -n 1)"
[[ -n "$API_VERSION" && "$API_VERSION" == "$AGENT_VERSION" ]] ||
  die "API 与 Agent 版本不一致：$API_VERSION != $AGENT_VERSION"
[[ -n "$EXECUTOR_VERSION" && "$EXECUTOR_VERSION" == "$AGENT_VERSION" ]] ||
  die "Agent 与 executor 版本不一致：$AGENT_VERSION != $EXECUTOR_VERSION"
[[ -n "$DEPLOYER_VERSION" && "$DEPLOYER_VERSION" == "$API_VERSION" ]] ||
  die "API 与 deployer 版本不一致：$API_VERSION != $DEPLOYER_VERSION"
[[ "$AGENT_PROTOCOL_VERSION" =~ ^[1-9][0-9]*$ && "$AGENT_PROTOCOL_MINIMUM" =~ ^[1-9][0-9]*$ ]] ||
  die "无法读取 Agent 协议版本"
[[ "$EXECUTOR_PROTOCOL_VERSION" =~ ^[2-9][0-9]*$ ]] ||
  die "无法读取 executor 本机协议版本"
((AGENT_PROTOCOL_MINIMUM <= AGENT_PROTOCOL_VERSION)) || die "Agent 协议范围无效"

case "$DEPLOY_AGENT_BUILD_ONLY" in
  0 | 1) ;;
  *) die "DEPLOY_AGENT_BUILD_ONLY 必须为 0 或 1" ;;
esac
if [[ "$DEPLOY_AGENT_BUILD_ONLY" == "1" ]]; then
  require_command docker
  require_command jq
  build_rust_releases "" "$DEPLOY_AGENT_OUTPUT_DIR" ""
  printf 'Agent %s 本机构建完成，产物目录：%s\n' \
    "$AGENT_VERSION" "$DEPLOY_AGENT_OUTPUT_DIR"
  exit 0
fi

require_command ssh
require_command rsync
require_command mktemp
require_command openssl
require_command jq

if [[ -z "$DEPLOY_ARCH" ]]; then
  remote_arch="$(ssh "$DEPLOY_HOST" 'uname -m' 2>/dev/null | tr -d '\r\n' || true)"
  case "$remote_arch" in
    x86_64) DEPLOY_ARCH="x86_64" ;;
    *) die "正式环境仅支持 x86_64" ;;
  esac
fi

case "$DEPLOY_ARCH" in
  x86_64)
    expected_deploy_platform="linux/amd64"
    ;;
  *) die "不支持的 DEPLOY_ARCH：$DEPLOY_ARCH" ;;
esac
DEPLOY_PLATFORM="${DEPLOY_PLATFORM:-$expected_deploy_platform}"
[[ "$DEPLOY_PLATFORM" == "$expected_deploy_platform" ]] ||
  die "DEPLOY_PLATFORM 与 DEPLOY_ARCH 不一致：$DEPLOY_PLATFORM != $expected_deploy_platform"

DEPLOY_AGENT_SYNC="${DEPLOY_AGENT_SYNC:-1}"
case "$DEPLOY_AGENT_SYNC" in
  0 | 1) ;;
  *) die "DEPLOY_AGENT_SYNC 必须为 0 或 1" ;;
esac
case "$DEPLOY_BUILD_MODE" in
  remote | local) ;;
  *) die "DEPLOY_BUILD_MODE 只支持 remote 或 local" ;;
esac
case "$DEPLOY_BUILD_CLEANUP" in
  0 | 1) ;;
  *) die "DEPLOY_BUILD_CLEANUP 必须为 0 或 1" ;;
esac
if [[ "$DEPLOY_AGENT_SYNC" == "1" && "$DEPLOY_BUILD_MODE" == "local" ]]; then
  require_command docker
  require_command jq
fi

[[ "$DEPLOY_API_PORT" =~ ^[0-9]+$ ]] || die "DEPLOY_API_PORT 无效"
[[ "$DEPLOY_WEB_PORT" =~ ^[0-9]+$ ]] || die "DEPLOY_WEB_PORT 无效"
[[ "$DEPLOY_GO_COOKIE_SECURE" == "true" || "$DEPLOY_GO_COOKIE_SECURE" == "false" ]] ||
  die "DEPLOY_GO_COOKIE_SECURE 必须为 true 或 false"
[[ "$DEPLOY_GO_MASTER_KEY_VERSION" =~ ^[1-9][0-9]*$ ]] ||
  die "DEPLOY_GO_MASTER_KEY_VERSION 必须为正整数"
[[ "$DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED" == "true" ]] ||
  die "正式部署必须启用 DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED"
[[ "$DEPLOY_GO_ARTIFACTS_ROOT" == /var/lib/deploy-go/artifacts ]] ||
  die "正式制品目录必须为 /var/lib/deploy-go/artifacts"
for artifact_limit in \
  "$DEPLOY_GO_ARTIFACT_MAX_FILE_BYTES" \
  "$DEPLOY_GO_ARTIFACT_MAX_TOTAL_BYTES" \
  "$DEPLOY_GO_ARTIFACT_MAX_FILES" \
  "$DEPLOY_GO_ARTIFACT_MAX_CHUNK_BYTES" \
  "$DEPLOY_GO_ARTIFACT_UPLOAD_TTL_SECONDS" \
  "$DEPLOY_GO_ARTIFACT_RETENTION_TTL_SECONDS"; do
  [[ "$artifact_limit" =~ ^[1-9][0-9]*$ ]] || die "制品限额与 TTL 必须为正整数"
done
if [[ -z "$DEPLOY_GO_ALLOWED_ORIGIN" ]]; then
  remote_host="$(ssh -G "$DEPLOY_HOST" 2>/dev/null |
    awk '$1 == "hostname" {print $2; exit}')"
  remote_host="${remote_host:-$DEPLOY_HOST}"
  DEPLOY_GO_ALLOWED_ORIGIN="http://${remote_host}:${DEPLOY_WEB_PORT}"
fi
[[ "$DEPLOY_GO_ALLOWED_ORIGIN" =~ ^https?://[^/[:space:]]+$ ]] ||
  die "DEPLOY_GO_ALLOWED_ORIGIN 必须是 http(s) origin"
if [[ -n "$DEPLOY_GO_PUBLIC_BASE_URL" ]]; then
  [[ "$DEPLOY_GO_PUBLIC_BASE_URL" =~ ^https://[^/[:space:]]+/?$ ]] ||
    die "DEPLOY_GO_PUBLIC_BASE_URL 必须是 HTTPS origin"
fi
for config_value in "$DEPLOY_API_BIND" "$DEPLOY_WEB_BIND"; do
  [[ "$config_value" != *$'\n'* && "$config_value" != *$'\r'* ]] ||
    die "监听地址不得包含换行符"
done

container_id=""
remote_staging_created="0"
remote_build_created="0"
cleanup() {
  # 先汇总耗时再做清理：成功、失败与被中断都会输出，清理本身的耗时不计入。
  print_stage_summary
  if [[ -n "$container_id" ]]; then
    docker rm -f "$container_id" >/dev/null 2>&1 || true
  fi
  if [[ -n "$LOCAL_STAGING" ]]; then
    rm -rf -- "$LOCAL_STAGING"
  fi
  if [[ "$remote_staging_created" == "1" ]]; then
    ssh "$DEPLOY_HOST" "rm -rf -- '$REMOTE_STAGING'" >/dev/null 2>&1 || true
  fi
  if [[ "$remote_build_created" == "1" ]]; then
    ssh "$DEPLOY_BUILD_HOST" "rm -rf -- '$REMOTE_BUILD'" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

LOCAL_STAGING="$(mktemp -d "${TMPDIR:-/tmp}/deploy-go-production.XXXXXX")"
mkdir -p "$LOCAL_STAGING/web"

case "$DEPLOY_BUILD_MODE" in
  remote)
    require_command git
    if [[ -n "$DEPLOY_BUILD_PROXY_URL" ]]; then
      [[ "$DEPLOY_BUILD_PROXY_URL" =~ ^http://[A-Za-z0-9.:-]+$ ]] || die "DEPLOY_BUILD_PROXY_URL 只支持 http://主机:端口"
      # 代理没有 SLA：构建前先经代理访问 Docker Hub（401 即通），失败立即退出，避免在不通的网络上空等数十分钟。
      proxy_probe_status="$(ssh "$DEPLOY_BUILD_HOST" "curl -s -m 20 -o /dev/null -w '%{http_code}' -x '$DEPLOY_BUILD_PROXY_URL' https://registry-1.docker.io/v2/" 2>/dev/null || true)"
      if [[ "$proxy_probe_status" != "401" && "$proxy_probe_status" != "200" ]]; then
        if [[ -n "$DEPLOY_BUILD_PROXY_EXPLICIT" ]]; then
          die "构建代理 $DEPLOY_BUILD_PROXY_URL 在 $DEPLOY_BUILD_HOST 上不可用（探测返回 '${proxy_probe_status:-无响应}'）。请按 docs/runbooks/systemd-deployment-production.md 的“构建代理”一节更换节点；或去掉 DEPLOY_BUILD_PROXY_URL 使用默认（代理不可用时自动回退国内镜像站）"
        fi
        printf 'DEPLOY_WARNING 默认构建代理 %s 在 %s 上不可用（探测返回 %s），本次回退到国内镜像站；会换 builder 冷构建一次。请按 docs/runbooks/systemd-deployment-production.md 的“构建代理”一节检查节点\n' \
          "$DEPLOY_BUILD_PROXY_URL" "$DEPLOY_BUILD_HOST" "'${proxy_probe_status:-无响应}'" >&2
        DEPLOY_BUILD_PROXY_URL=""
      fi
    fi
    resolve_registry_mirror
    printf 'DEPLOY_BUILD_NETWORK proxy=%s registry_mirror=%s\n' "${DEPLOY_BUILD_PROXY_URL:-无}" "${DEPLOY_BUILD_REGISTRY_MIRROR:-无}"
    source_commit="$(git rev-parse HEAD)"
    stage source-upload
    REMOTE_BUILD="/var/lib/deploy-go-builder/build.$(openssl rand -hex 12)"
    remote_build_created="1"
    ssh "$DEPLOY_BUILD_HOST" \
      "install -d -m 0700 -o root -g root /var/lib/deploy-go-builder '$REMOTE_BUILD/source' '$REMOTE_BUILD/output'"
    git archive --format=tar HEAD | gzip | \
      ssh "$DEPLOY_BUILD_HOST" "tar -xzf - -C '$REMOTE_BUILD/source'"
    ssh "$DEPLOY_BUILD_HOST" \
      "printf '%s\\n' '$source_commit' > '$REMOTE_BUILD/source/.deploy-go-source-commit' && chmod 0600 '$REMOTE_BUILD/source/.deploy-go-source-commit'"
    rsync -a deploy/production/remote-build.sh \
      "$DEPLOY_BUILD_HOST:$REMOTE_BUILD/source/deploy/production/remote-build.sh"
    ssh "$DEPLOY_BUILD_HOST" "chmod 0700 '$REMOTE_BUILD/source/deploy/production/remote-build.sh'"
    remote_build_args=(
      --source-dir "$REMOTE_BUILD/source"
      --output-dir "$REMOTE_BUILD/output"
      --deploy-platform "$DEPLOY_PLATFORM"
      --expected-commit "$source_commit"
      --api-version "$API_VERSION"
      --agent-version "$AGENT_VERSION"
      --executor-version "$EXECUTOR_VERSION"
      --deployer-version "$DEPLOYER_VERSION"
      --agent-sync "$DEPLOY_AGENT_SYNC"
    )
    if [[ -n "$DEPLOY_BUILD_PROXY_URL" ]]; then
      remote_build_args+=(--proxy-url "$DEPLOY_BUILD_PROXY_URL")
    fi
    if [[ -n "$DEPLOY_BUILD_REGISTRY_MIRROR" ]]; then
      remote_build_args+=(--registry-mirror "$DEPLOY_BUILD_REGISTRY_MIRROR")
    fi
    if [[ "$DEPLOY_BUILD_CLEANUP" == "0" ]]; then
      remote_build_args+=(--no-cleanup)
    fi
    stage remote-build
    ssh "$DEPLOY_BUILD_HOST" bash "$REMOTE_BUILD/source/deploy/production/remote-build.sh" \
      "${remote_build_args[@]}"
    stage artifact-fetch
    rsync -a "$DEPLOY_BUILD_HOST:$REMOTE_BUILD/output/" "$LOCAL_STAGING/"
    [[ "$(cat "$LOCAL_STAGING/build-commit")" == "$source_commit" ]] ||
      die "远程构建产物 commit 校验失败"
    rm -f "$LOCAL_STAGING/build-commit"
    ;;
  local)
    stage local-build
    require_command docker
    require_command npm
    require_command node
    npm ci --prefix admin
    npm run build --prefix admin
    node scripts/check-client-sensitive-data.mjs admin/dist
    cp -R admin/dist/. "$LOCAL_STAGING/web/"
    agent_output=""
    if [[ "$DEPLOY_AGENT_SYNC" == "1" ]]; then
      agent_output="$LOCAL_STAGING/agent-release"
    fi
    build_rust_releases \
      "$LOCAL_STAGING/deploy-go-api" \
      "$agent_output" \
      "$LOCAL_STAGING/deployer-release"
    ;;
  *)
    die "DEPLOY_BUILD_MODE 只支持 remote 或 local"
    ;;
esac

cp deploy/production/web_server.py "$LOCAL_STAGING/web_server.py"
cp deploy/production/install.sh "$LOCAL_STAGING/install.sh"

stage install
REMOTE_STAGING="$REMOTE_STAGING_ROOT/staging.$(openssl rand -hex 12)"
remote_staging_created="1"
ssh "$DEPLOY_HOST" \
  "install -d -m 0700 -o root -g root '$REMOTE_STAGING_ROOT' '$REMOTE_STAGING'"

{
  printf 'DEPLOY_GO_API_PORT=%s\n' "$DEPLOY_API_PORT"
  printf 'DEPLOY_GO_API_BIND=%s\n' "$DEPLOY_API_BIND"
  printf 'DEPLOY_GO_WEB_PORT=%s\n' "$DEPLOY_WEB_PORT"
  printf 'DEPLOY_GO_WEB_BIND=%s\n' "$DEPLOY_WEB_BIND"
  printf 'DEPLOY_GO_ALLOWED_ORIGIN=%s\n' "$DEPLOY_GO_ALLOWED_ORIGIN"
  printf 'DEPLOY_GO_COOKIE_SECURE=%s\n' "$DEPLOY_GO_COOKIE_SECURE"
  printf 'DEPLOY_GO_MASTER_KEY_VERSION=%s\n' "$DEPLOY_GO_MASTER_KEY_VERSION"
  printf 'DEPLOY_GO_PUBLIC_BASE_URL=%s\n' "$DEPLOY_GO_PUBLIC_BASE_URL"
  printf 'DEPLOY_GO_AGENT_PROTOCOL_VERSION=%s\n' "$AGENT_PROTOCOL_VERSION"
  printf 'DEPLOY_GO_DEPLOYER_VERSION=%s\n' "$DEPLOYER_VERSION"
  printf 'DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED=%s\n' "$DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED"
  printf 'DEPLOY_GO_ARTIFACTS_ROOT=%s\n' "$DEPLOY_GO_ARTIFACTS_ROOT"
  printf 'DEPLOY_GO_ARTIFACT_MAX_FILE_BYTES=%s\n' "$DEPLOY_GO_ARTIFACT_MAX_FILE_BYTES"
  printf 'DEPLOY_GO_ARTIFACT_MAX_TOTAL_BYTES=%s\n' "$DEPLOY_GO_ARTIFACT_MAX_TOTAL_BYTES"
  printf 'DEPLOY_GO_ARTIFACT_MAX_FILES=%s\n' "$DEPLOY_GO_ARTIFACT_MAX_FILES"
  printf 'DEPLOY_GO_ARTIFACT_MAX_CHUNK_BYTES=%s\n' "$DEPLOY_GO_ARTIFACT_MAX_CHUNK_BYTES"
  printf 'DEPLOY_GO_ARTIFACT_UPLOAD_TTL_SECONDS=%s\n' "$DEPLOY_GO_ARTIFACT_UPLOAD_TTL_SECONDS"
  printf 'DEPLOY_GO_ARTIFACT_RETENTION_TTL_SECONDS=%s\n' "$DEPLOY_GO_ARTIFACT_RETENTION_TTL_SECONDS"
  if [[ "$DEPLOY_AGENT_SYNC" == "1" ]]; then
    printf 'DEPLOY_GO_AGENT_VERSION=%s\n' "$AGENT_VERSION"
  else
    printf 'DEPLOY_GO_AGENT_VERSION=\n'
  fi
} >"$LOCAL_STAGING/install.env"
chmod 0600 "$LOCAL_STAGING/install.env"

rsync -az --delete "$LOCAL_STAGING/" "$DEPLOY_HOST:$REMOTE_STAGING/"
ssh "$DEPLOY_HOST" \
  "chown -R root:root '$REMOTE_STAGING' && chmod 0700 '$REMOTE_STAGING' && chmod 0600 '$REMOTE_STAGING/install.env'"

ssh "$DEPLOY_HOST" "bash '$REMOTE_STAGING/install.sh'"
ssh "$DEPLOY_HOST" "rm -rf -- '$REMOTE_STAGING'"
remote_staging_created="0"

printf '正式环境部署完成\n'
printf '  API：http://%s:%s\n' "$remote_host" "$DEPLOY_API_PORT"
printf '  Web：http://%s:%s\n' "$remote_host" "$DEPLOY_WEB_PORT"
if [[ "$DEPLOY_AGENT_SYNC" == "1" ]]; then
  printf '  Agent：%s（本机构建上传）\n' "$AGENT_VERSION"
fi
