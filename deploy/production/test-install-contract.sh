#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
API_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/api/Cargo.toml" | head -n 1 | tr -d '\r')"
AGENT_PROTOCOL_VERSION="$(sed -n 's/^pub const PROTOCOL_VERSION: u16 = \([0-9][0-9]*\);/\1/p' "$REPO_ROOT/agent-protocol/src/lib.rs" | head -n 1)"
DEPLOY_SCRIPT="$REPO_ROOT/deploy/production/deploy.sh"
INSTALL_SCRIPT="$REPO_ROOT/deploy/production/install.sh"
UNIFIED_DOCKERFILE="$REPO_ROOT/deploy/docker/release/Dockerfile"
TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/deploy-go-contract.XXXXXX")"
MOCK_BIN="$TEST_ROOT/bin"
MOCK_LOG="$TEST_ROOT/mock.log"
CAPTURE_DIR="$TEST_ROOT/captures"

cleanup() {
  rm -rf -- "$TEST_ROOT"
}
trap cleanup EXIT
mkdir -p "$MOCK_BIN" "$CAPTURE_DIR" "$TEST_ROOT/local"

assert_contains() {
  local file="$1"
  local expected="$2"
  grep -F -- "$expected" "$file" >/dev/null || {
    printf '缺少部署安全契约：%s\n' "$expected" >&2
    exit 1
  }
}

assert_not_contains() {
  local file="$1"
  local needle="$2"
  if grep -F -- "$needle" "$file" >/dev/null; then
    printf '不应包含会破坏构建分层的内容：%s（%s）\n' "$needle" "$file" >&2
    exit 1
  fi
}

assert_line_before() {
  local file="$1"
  local earlier="$2"
  local later="$3"
  local earlier_line later_line
  earlier_line="$(grep -nF -- "$earlier" "$file" | head -n 1 | cut -d: -f1)"
  later_line="$(grep -nF -- "$later" "$file" | head -n 1 | cut -d: -f1)"
  if [[ -z "$earlier_line" || -z "$later_line" || "$earlier_line" -ge "$later_line" ]]; then
    printf '构建分层顺序无效：%s 必须早于 %s（%s）\n' "$earlier" "$later" "$file" >&2
    exit 1
  fi
}

cat >"$MOCK_BIN/ssh" <<'EOF'
#!/usr/bin/env bash
printf 'ssh %s\n' "$*" >>"$MOCK_LOG"
if [[ "$*" == *"uname -m"* ]]; then
  printf 'x86_64\n'
fi
if [[ "$*" == *"registry-1.docker.io/v2/"* && -z "${MOCK_PROXY_DOWN:-}" ]]; then
  printf '401'
fi
if [[ "$*" == *"tar -xzf -"* ]]; then
  cat >/dev/null
fi
EOF

cat >"$MOCK_BIN/rsync" <<'EOF'
#!/usr/bin/env bash
printf 'rsync %s\n' "$*" >>"$MOCK_LOG"
source_dir="${@: -2:1}"
if [[ "$source_dir" == *:*/output/ ]]; then
  git -C "$REPO_ROOT" rev-parse HEAD >"${@: -1}/build-commit"
  exit 0
fi
[[ -f "${source_dir%/}/install.env" ]] || exit 0
if [[ "${MOCK_RSYNC_FAIL:-0}" == "1" ]]; then
  exit 23
fi
capture_count="$(find "$CAPTURE_DIR" -maxdepth 1 -name 'install.env.*' | wc -l | tr -d '[:space:]')"
cp "${source_dir%/}/install.env" "$CAPTURE_DIR/install.env.$capture_count"
EOF

chmod +x "$MOCK_BIN"/*
export MOCK_LOG CAPTURE_DIR
# 部署脚本会把日志写入 DEPLOY_LOG_DIR 并按数量保留；测试必须使用独立目录，
# 否则会污染并按保留数量误删真实的部署日志。
export DEPLOY_LOG_DIR="$TEST_ROOT/deploy-logs"

for _ in 1 2; do
  PATH="$MOCK_BIN:$PATH" \
    TMPDIR="$TEST_ROOT/local" \
    DEPLOY_ARCH=x86_64 \
    DEPLOY_AGENT_SYNC=0 \
    DEPLOY_GO_ALLOWED_ORIGIN=https://deploy.example.test \
    DEPLOY_GO_COOKIE_SECURE=true \
    DEPLOY_API_BIND='127.0.0.1;touch /tmp/should-not-run' \
    bash "$DEPLOY_SCRIPT" >/dev/null
done

# 构建网络：默认走构建代理；默认代理不可用时自动回退国内镜像站；显式代理不可用直接失败；显式清空不探测。
mkdir -p "$TEST_ROOT/proxy-captures"
PROXY_TEST_LOG="$TEST_ROOT/proxy-mock.log"
run_proxy_case() {
  : >"$PROXY_TEST_LOG"
  env MOCK_LOG="$PROXY_TEST_LOG" CAPTURE_DIR="$TEST_ROOT/proxy-captures" PATH="$MOCK_BIN:$PATH" TMPDIR="$TEST_ROOT/local" \
    DEPLOY_ARCH=x86_64 DEPLOY_AGENT_SYNC=0 "$@" bash "$DEPLOY_SCRIPT" 2>&1 >/dev/null || true
}
remote_build_line() { grep -F 'remote-build.sh' "$PROXY_TEST_LOG" | grep -F -- '--source-dir' || true; }

run_proxy_case >/dev/null
build_line="$(remote_build_line)"
[[ "$build_line" == *"--proxy-url http://127.0.0.1:17890"* && "$build_line" != *"--registry-mirror"* ]] || {
  printf '默认应经构建代理且不配镜像站：%s\n' "$build_line" >&2; exit 1; }

fallback_output="$(run_proxy_case MOCK_PROXY_DOWN=1)"
build_line="$(remote_build_line)"
[[ "$fallback_output" == *"DEPLOY_WARNING 默认构建代理"*"回退到国内镜像站"* ]] || {
  printf '默认代理不可用时应告警并回退：%s\n' "$fallback_output" >&2; exit 1; }
[[ "$build_line" == *"--registry-mirror docker.m.daocloud.io"* && "$build_line" != *"--proxy-url"* ]] || {
  printf '回退后应只用国内镜像站：%s\n' "$build_line" >&2; exit 1; }

proxy_down_output="$(run_proxy_case MOCK_PROXY_DOWN=1 DEPLOY_BUILD_PROXY_URL=http://127.0.0.1:17890)"
case "$proxy_down_output" in
  *"构建代理 http://127.0.0.1:17890"*"不可用"*) ;;
  *) printf '显式代理不可用时应在构建前失败并提示：%s\n' "$proxy_down_output" >&2; exit 1 ;;
esac
[[ -z "$(remote_build_line)" ]] || { printf '显式代理不可用时不应开始远程构建\n' >&2; exit 1; }

run_proxy_case MOCK_PROXY_DOWN=1 DEPLOY_BUILD_PROXY_URL= >/dev/null
if grep -F 'registry-1.docker.io/v2/' "$PROXY_TEST_LOG" >/dev/null; then
  printf '显式清空 DEPLOY_BUILD_PROXY_URL 后不应探测代理\n' >&2; exit 1
fi
[[ "$(remote_build_line)" == *"--registry-mirror docker.m.daocloud.io"* ]] || {
  printf '显式清空代理后应使用国内镜像站\n' >&2; exit 1; }

# 分阶段耗时与日志留存：成功的部署必须留下完整日志，且有每阶段与总耗时行，不含 install.env 内容。
success_logs=0
for deploy_log in "$DEPLOY_LOG_DIR"/deploy-*.log; do
  [[ -f "$deploy_log" ]] || continue
  # 每份日志（含预检失败的运行）都必须有总耗时；只有走到安装阶段的才算一次成功部署。
  grep -q '^DEPLOY_TIMING stage=total seconds=' "$deploy_log" || {
    printf '部署日志缺少总耗时：%s\n' "$deploy_log" >&2; exit 1; }
  grep -q '^DEPLOY_TIMING stage=install seconds=' "$deploy_log" || continue
  success_logs=$((success_logs + 1))
  for expected_stage in preflight source-upload remote-build artifact-fetch install; do
    grep -q "^DEPLOY_TIMING stage=$expected_stage seconds=" "$deploy_log" || {
      printf '部署日志缺少阶段耗时：%s（%s）\n' "$expected_stage" "$deploy_log" >&2; exit 1; }
  done
  if grep -E -q '^DEPLOY_GO_[A-Z_]+=|MASTER_KEY|PRIVATE KEY' "$deploy_log"; then
    printf '部署日志不应包含 install.env 内容或密钥：%s\n' "$deploy_log" >&2; exit 1
  fi
done
[[ "$success_logs" -ge 2 ]] || { printf '应留存两次成功部署的完整日志，实际 %s 份\n' "$success_logs" >&2; exit 1; }
# 日志目录不可写时降级：给出提示，部署照常继续并输出耗时。
degraded_output="$(MOCK_LOG="$PROXY_TEST_LOG" CAPTURE_DIR="$TEST_ROOT/proxy-captures" PATH="$MOCK_BIN:$PATH" TMPDIR="$TEST_ROOT/local" DEPLOY_ARCH=x86_64 DEPLOY_AGENT_SYNC=0 DEPLOY_LOG_DIR="$MOCK_LOG/not-a-directory" bash "$DEPLOY_SCRIPT" 2>&1 || true)"
case "$degraded_output" in
  *"无法写入部署日志目录"*"DEPLOY_TIMING stage=total"*) ;;
  *) printf '日志目录不可写时应降级并继续部署：%s\n' "$degraded_output" >&2; exit 1 ;;
esac
# 回归：日志目录为空（首次部署）时，清理旧日志的 ls 不匹配任何文件，不能让脚本在 pipefail 下静默退出。
# 用不存在的子目录确保每次都从空目录开始，与 tee 是否已创建当前日志文件的时序无关。
empty_log_output="$(MOCK_LOG="$PROXY_TEST_LOG" CAPTURE_DIR="$TEST_ROOT/proxy-captures" PATH="$MOCK_BIN:$PATH" TMPDIR="$TEST_ROOT/local" DEPLOY_ARCH=x86_64 DEPLOY_AGENT_SYNC=0 DEPLOY_LOG_DIR="$TEST_ROOT/fresh-logs/sub" bash "$DEPLOY_SCRIPT" 2>&1 || true)"
case "$empty_log_output" in
  *"DEPLOY_STAGE_START preflight"*"DEPLOY_TIMING stage=total"*) ;;
  *) printf '空日志目录（首次部署）不应让部署静默退出：%s\n' "$empty_log_output" >&2; exit 1 ;;
esac
# 上面的行为测试受 tee 创建日志文件的时序影响，未必能稳定复现；另以源码契约锁定防护写法。
assert_contains "$DEPLOY_SCRIPT" '{ ls -1t "$DEPLOY_LOG_DIR"/deploy-*.log 2>/dev/null || true; }'
# 保留数量：只保留最近 DEPLOY_LOG_KEEP 份。
retention_dir="$TEST_ROOT/retention-logs"
mkdir -p "$retention_dir"
for index in 01 02 03 04 05 06 07 08 09 10 11 12; do
  : >"$retention_dir/deploy-20200101-0000$index-old.log"
  touch -t "202001010000.$index" "$retention_dir/deploy-20200101-0000$index-old.log"
done
MOCK_LOG="$PROXY_TEST_LOG" CAPTURE_DIR="$TEST_ROOT/proxy-captures" PATH="$MOCK_BIN:$PATH" TMPDIR="$TEST_ROOT/local" DEPLOY_ARCH=x86_64 DEPLOY_AGENT_SYNC=0 DEPLOY_LOG_DIR="$retention_dir" DEPLOY_LOG_KEEP=5 bash "$DEPLOY_SCRIPT" >/dev/null 2>&1 || true
retained="$(find "$retention_dir" -name 'deploy-*.log' | wc -l | tr -d '[:space:]')"
[[ "$retained" == 5 ]] || { printf '日志应只保留最近 5 份，实际 %s 份\n' "$retained" >&2; exit 1; }
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_TIMING stage=%s seconds=%s'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'REMOTE_BUILD_TIMING rust_seconds=%s'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'REMOTE_BUILD_TIMING web_seconds=%s'

remote_staging_paths=()
while IFS= read -r remote_staging_path; do
  remote_staging_paths+=("$remote_staging_path")
done < <(
  grep '^ssh .*install -d ' "$MOCK_LOG" |
    grep -o '/var/lib/deploy-go-installer/staging\.[0-9a-f]\{24\}'
)
[[ "${#remote_staging_paths[@]}" -eq 2 ]] || {
  printf '未记录两次远端随机 staging\n' >&2
  exit 1
}
[[ "${remote_staging_paths[0]}" != "${remote_staging_paths[1]}" ]] || {
  printf '两次部署复用了远端 staging\n' >&2
  exit 1
}

local_staging_paths=()
while IFS= read -r local_staging_path; do
  local_staging_paths+=("$local_staging_path")
done < <(
  grep '^rsync ' "$MOCK_LOG" | sed -n 's#^rsync -az --delete \([^ ]*\)/ .*#\1#p'
)
[[ "${#local_staging_paths[@]}" -eq 2 ]] || {
  printf '未记录两次本地随机 staging\n' >&2
  exit 1
}
[[ "${local_staging_paths[0]}" != "${local_staging_paths[1]}" ]] || {
  printf '两次部署复用了本地 staging\n' >&2
  exit 1
}
for local_staging in "${local_staging_paths[@]}"; do
  [[ ! -e "$local_staging" ]] || {
    printf '正常退出后遗留本地 staging：%s\n' "$local_staging" >&2
    exit 1
  }
done
for remote_staging in "${remote_staging_paths[@]}"; do
  grep -F "rm -rf -- '$remote_staging'" "$MOCK_LOG" >/dev/null || {
    printf '正常退出后未清理远端 staging：%s\n' "$remote_staging" >&2
    exit 1
  }
done

set +e
PATH="$MOCK_BIN:$PATH" \
  TMPDIR="$TEST_ROOT/local" \
  MOCK_RSYNC_FAIL=1 \
  DEPLOY_ARCH=x86_64 \
  DEPLOY_AGENT_SYNC=0 \
  DEPLOY_GO_ALLOWED_ORIGIN=https://deploy.example.test \
  bash "$DEPLOY_SCRIPT" >/dev/null 2>&1
failure_status=$?
set -e
[[ "$failure_status" -ne 0 ]] || {
  printf 'rsync 失败时部署脚本应返回非零\n' >&2
  exit 1
}
failed_remote_staging="$(grep '^ssh .*install -d ' "$MOCK_LOG" | tail -n 1 | grep -o '/var/lib/deploy-go-installer/staging\.[0-9a-f]\{24\}')"
grep -F "rm -rf -- '$failed_remote_staging'" "$MOCK_LOG" >/dev/null || {
  printf 'rsync 失败后未清理远端 staging\n' >&2
  exit 1
}

set +e
PATH="$MOCK_BIN:$PATH" \
  DEPLOY_ARCH=x86_64 \
  DEPLOY_PLATFORM=linux/arm64 \
  DEPLOY_AGENT_SYNC=0 \
  bash "$DEPLOY_SCRIPT" >/dev/null 2>&1
platform_mismatch_status=$?
set -e
[[ "$platform_mismatch_status" -ne 0 ]] || {
  printf 'DEPLOY_ARCH 与 DEPLOY_PLATFORM 不一致时必须拒绝部署\n' >&2
  exit 1
}

if grep -E 'ssh .*env .*DEPLOY_GO_' "$MOCK_LOG" >/dev/null; then
  printf '部署配置不得拼入 SSH 远端 shell 命令\n' >&2
  exit 1
fi
assert_contains "$CAPTURE_DIR/install.env.0" 'DEPLOY_GO_API_BIND=127.0.0.1;touch /tmp/should-not-run'
assert_contains "$CAPTURE_DIR/install.env.0" 'DEPLOY_GO_ALLOWED_ORIGIN=https://deploy.example.test'
assert_contains "$CAPTURE_DIR/install.env.0" 'DEPLOY_GO_CROSS_NODE_ARTIFACTS_ENABLED=true'
assert_contains "$CAPTURE_DIR/install.env.0" 'DEPLOY_GO_ARTIFACTS_ROOT=/var/lib/deploy-go/artifacts'
assert_contains "$CAPTURE_DIR/install.env.0" "DEPLOY_GO_AGENT_PROTOCOL_VERSION=$AGENT_PROTOCOL_VERSION"
assert_contains "$CAPTURE_DIR/install.env.0" "DEPLOY_GO_DEPLOYER_VERSION=$API_VERSION"

cat >"$MOCK_BIN/docker" <<'EOF'
#!/usr/bin/env bash
printf 'docker %s\n' "$*" >>"$MOCK_LOG"
case "$1" in
  build)
    exit 0
    ;;
  create)
    printf 'mock-container\n'
    ;;
  cp)
    destination="$3"
    mkdir -p "$(dirname "$destination")"
    printf 'mock release artifact\n' >"$destination"
    ;;
  rm)
    exit 0
    ;;
  *)
    printf 'unexpected docker command: %s\n' "$*" >&2
    exit 1
    ;;
esac
EOF
chmod +x "$MOCK_BIN/docker"
: >"$MOCK_LOG"

agent_output="$TEST_ROOT/agent-release"
PATH="$MOCK_BIN:$PATH" \
  DEPLOY_AGENT_BUILD_ONLY=1 \
  DEPLOY_AGENT_OUTPUT_DIR="$agent_output" \
  bash "$DEPLOY_SCRIPT" >/dev/null

[[ "$(grep -c '^docker build ' "$MOCK_LOG")" -eq 1 ]] || {
  printf 'Agent build-only 必须执行一次 amd64 构建\n' >&2
  exit 1
}
assert_contains "$MOCK_LOG" 'docker build --platform linux/amd64 --build-arg BUILD_API=0 --build-arg BUILD_AGENT=1 --build-arg BUILD_DEPLOYER=0'
[[ "$(grep -c '^docker cp .*:/out/deploy-go-agent ' "$MOCK_LOG")" -eq 1 ]] || {
  printf 'Agent build-only 未导出 amd64 Agent\n' >&2
  exit 1
}
[[ "$(grep -c '^docker cp .*:/out/deploy-go-agent-executor ' "$MOCK_LOG")" -eq 1 ]] || {
  printf 'Agent build-only 未导出 amd64 executor\n' >&2
  exit 1
}
[[ "$(grep -c '^docker create ' "$MOCK_LOG")" -eq 1 ]] || {
  printf 'Agent build-only 必须创建产物容器\n' >&2
  exit 1
}
[[ "$(grep -c '^docker rm -f ' "$MOCK_LOG")" -eq 1 ]] || {
  printf 'Agent build-only 必须清理产物容器\n' >&2
  exit 1
}
if grep -E '^(ssh|rsync) ' "$MOCK_LOG" >/dev/null; then
  printf 'Agent build-only 不得连接远端或上传文件\n' >&2
  exit 1
fi
for artifact in \
  deploy-go-agent-linux-x86_64 \
  deploy-go-agent-executor-linux-x86_64 \
  deploy-go-agent.service \
  deploy-go-agent-runner.service \
  deploy-go-agent-executor.service \
  executor.json.in \
  deploy-go-agent-manifest.json; do
  [[ -f "$agent_output/$artifact" ]] || {
    printf 'Agent build-only 缺少产物：%s\n' "$artifact" >&2
    exit 1
  }
done

assert_contains "$DEPLOY_SCRIPT" 'REMOTE_STAGING_ROOT="/var/lib/deploy-go-installer"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_API_BIND="${DEPLOY_API_BIND:-127.0.0.1}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_WEB_BIND="${DEPLOY_WEB_BIND:-127.0.0.1}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_GO_COOKIE_SECURE="${DEPLOY_GO_COOKIE_SECURE:-true}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_GO_PUBLIC_BASE_URL="${DEPLOY_GO_PUBLIC_BASE_URL:-https://deploy.quanxinfu.com}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_GO_ALLOWED_ORIGIN="${DEPLOY_GO_ALLOWED_ORIGIN:-https://deploy.quanxinfu.com}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_AGENT_SYNC="${DEPLOY_AGENT_SYNC:-1}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_AGENT_BUILD_ONLY="${DEPLOY_AGENT_BUILD_ONLY:-0}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_AGENT_OUTPUT_DIR="${DEPLOY_AGENT_OUTPUT_DIR:-target/deploy-release/agent}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_BUILD_MODE="${DEPLOY_BUILD_MODE:-remote}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_BUILD_CLEANUP="${DEPLOY_BUILD_CLEANUP:-1}"'
assert_contains "$DEPLOY_SCRIPT" 'remote_build_args+=(--no-cleanup)'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_BUILD_HOST="${DEPLOY_BUILD_HOST:-$DEPLOY_HOST}"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_BUILD_PROXY_DEFAULT="http://127.0.0.1:17890"'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_BUILD_PROXY_URL="${DEPLOY_BUILD_PROXY_URL-$DEPLOY_BUILD_PROXY_DEFAULT}"'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '--build-arg "NO_PROXY=$build_no_proxy"'
assert_contains "$DEPLOY_SCRIPT" 'registry-1.docker.io/v2/'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_BUILD_REGISTRY_MIRROR="docker.m.daocloud.io"'
assert_contains "$DEPLOY_SCRIPT" 'git archive --format=tar HEAD'
assert_contains "$DEPLOY_SCRIPT" '/var/lib/deploy-go-builder/build.'
assert_contains "$DEPLOY_SCRIPT" 'deploy/production/remote-build.sh'
assert_contains "$DEPLOY_SCRIPT" '--proxy-url "$DEPLOY_BUILD_PROXY_URL"'
assert_contains "$DEPLOY_SCRIPT" '--registry-mirror "$DEPLOY_BUILD_REGISTRY_MIRROR"'
assert_contains "$DEPLOY_SCRIPT" 'REMOTE_BUILD'
assert_contains "$DEPLOY_SCRIPT" 'build_rust_releases'
assert_contains "$DEPLOY_SCRIPT" 'deploy/docker/release/Dockerfile'
assert_contains "$DEPLOY_SCRIPT" 'docker cp "$container_id:/out/deploy-go-api"'
assert_contains "$DEPLOY_SCRIPT" 'docker cp "$container_id:/out/deploy-go-agent"'
assert_contains "$DEPLOY_SCRIPT" 'docker cp "$container_id:/out/deploy-go-agent-executor"'
assert_contains "$DEPLOY_SCRIPT" 'docker cp "$container_id:/out/deploy-go-deployer"'
assert_contains "$DEPLOY_SCRIPT" 'deploy-go-agent-executor-linux-$arch'
assert_contains "$DEPLOY_SCRIPT" 'deploy-go-agent-executor.service'
assert_contains "$DEPLOY_SCRIPT" 'deploy-go-agent-runner.service'
assert_contains "$DEPLOY_SCRIPT" 'executor.json.in'
assert_contains "$DEPLOY_SCRIPT" 'agent/release/generate-manifest.sh'
assert_contains "$DEPLOY_SCRIPT" '.protocol.minimum <= $protocol and .protocol.maximum >= $protocol'
assert_not_contains "$DEPLOY_SCRIPT" '--file api/docker/release/Dockerfile'
assert_not_contains "$DEPLOY_SCRIPT" '--file agent/docker/release/Dockerfile'
assert_not_contains "$DEPLOY_SCRIPT" '--file deploy-go-deployer/docker/release/Dockerfile'
assert_contains "$DEPLOY_SCRIPT" 'deploy-go-deployer/release/generate-manifest.sh'
assert_contains "$DEPLOY_SCRIPT" 'deploy-go-deployer-linux-$arch'
assert_contains "$DEPLOY_SCRIPT" 'DEPLOY_PLATFORM 与 DEPLOY_ARCH 不一致'
assert_contains "$UNIFIED_DOCKERFILE" 'ARG TARGETARCH'
assert_contains "$UNIFIED_DOCKERFILE" 'ARG BUILD_API=0'
assert_contains "$UNIFIED_DOCKERFILE" 'ARG BUILD_AGENT=0'
assert_contains "$UNIFIED_DOCKERFILE" 'ARG BUILD_DEPLOYER=0'
for manifest in agent agent-executor agent-protocol api container-template deploy-go-deployer release-authorization terminal-capability; do
  assert_contains "$UNIFIED_DOCKERFILE" "COPY --link $manifest/Cargo.toml $manifest/Cargo.toml"
done
for source in agent agent-executor agent-protocol api container-template deploy-go-deployer release-authorization terminal-capability; do
  assert_contains "$UNIFIED_DOCKERFILE" "COPY --link $source/src $source/src"
done
assert_contains "$UNIFIED_DOCKERFILE" 'COPY --link api/migrations api/migrations'
assert_contains "$UNIFIED_DOCKERFILE" 'COPY --link api/openapi/external.json api/openapi/external.json'
assert_contains "$UNIFIED_DOCKERFILE" 'COPY --link examples/templates examples/templates'
assert_contains "$UNIFIED_DOCKERFILE" 'COPY --link docs/standards/deploy-artifact-manifest.schema.json docs/standards/deploy-artifact-manifest.schema.json'
# 构建缓存必须能跨部署保留，否则每次都是全量冷编译（见 docs/runbooks/systemd-deployment-production.md“构建缓存为什么会失效”）：
# 1) 构建阶段的 COPY 必须全部 --link，前面的输入变化不能连带使后面的层失效；
# 2) 基础镜像必须按摘要固定，浮动标签被上游重新发布会让所有层失效；
# 3) BuildKit 必须显式配置缓存挂载的保留时间，默认策略 48 小时未使用就回收。
if grep -nE '^COPY ' "$UNIFIED_DOCKERFILE" | grep -vE 'COPY (--link|--from)'; then
  printf '统一 Dockerfile 的 COPY 必须使用 --link 或 --from\n' >&2; exit 1
fi
if grep -nE '^FROM ' "$UNIFIED_DOCKERFILE" | grep -vE '^[0-9]+:FROM (scratch( |$)|[^ ]+@sha256:[0-9a-f]{64})'; then
  printf '统一 Dockerfile 的基础镜像必须按 sha256 摘要固定\n' >&2; exit 1
fi
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'FROM node:22-alpine@sha256:'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'cache_mount_keep="720h"'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'type==exec.cachemount'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '[[worker.oci.gcpolicy]]'
assert_contains "$UNIFIED_DOCKERFILE" 'id=deploy-go-cargo-registry'
assert_contains "$UNIFIED_DOCKERFILE" 'id=deploy-go-cargo-git'
assert_contains "$UNIFIED_DOCKERFILE" 'id=deploy-go-rust-target-${TARGETARCH}'
assert_contains "$UNIFIED_DOCKERFILE" 'RUSTC_WRAPPER=sccache'
assert_contains "$UNIFIED_DOCKERFILE" 'id=deploy-go-sccache'
assert_contains "$UNIFIED_DOCKERFILE" "sccache --show-stats | sed -n '1,8p'"
assert_not_contains "$UNIFIED_DOCKERFILE" 'show-stats | head'
assert_contains "$UNIFIED_DOCKERFILE" 'cargo fetch --locked'
assert_contains "$UNIFIED_DOCKERFILE" 'cargo build --locked --release $packages'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'docker buildx version'
assert_not_contains "$REPO_ROOT/deploy/production/remote-build.sh" '127.0.0.1:10808'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '--driver docker-container'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'builder_name="deploy-go-production-$config_digest"'
# 构建缓存与残留清理：builder 固定缓存上限、构建串行化、只删本脚本自己遗留的 builder 与镜像、不再 --load 产物镜像。
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'maxUsedSpace'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'flock -w 1800 9'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '^deploy-go-production(-[0-9a-f]{12}|-direct)?$'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '^deploy-go-rust-release-remote-[0-9a-f]{40}-x86_64:latest$'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'docker buildx prune --builder "$builder_name"'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '--target artifacts'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '--output "type=local,dest=$export_dir"'
assert_not_contains "$REPO_ROOT/deploy/production/remote-build.sh" '--load \'
assert_not_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'docker create'
assert_contains "$UNIFIED_DOCKERFILE" 'FROM scratch AS artifacts'
assert_line_before "$UNIFIED_DOCKERFILE" 'FROM scratch AS artifacts' 'FROM alpine:3.22'
# Web 阶段：依赖层先于源码层，Rust 或前端源码变化不得让 npm ci 重跑。
assert_line_before "$REPO_ROOT/deploy/production/remote-build.sh" 'COPY admin/package.json admin/package-lock.json admin/' 'RUN --mount=type=cache,target=/root/.npm npm ci'
assert_line_before "$REPO_ROOT/deploy/production/remote-build.sh" 'npm ci --prefix admin --ignore-scripts' 'COPY admin admin'
assert_not_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'COPY . .'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'BUILD_API=$build_api'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'env.http_proxy'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '--buildkitd-config'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'type=local,dest=$output_dir/web'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'node:22-alpine'
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" '/var/lib/deploy-go-builder/'
assert_contains "$UNIFIED_DOCKERFILE" 'cp target/release/deploy-go-api /out/deploy-go-api'
assert_contains "$UNIFIED_DOCKERFILE" 'cp target/release/deploy-go-agent /out/deploy-go-agent'
assert_contains "$UNIFIED_DOCKERFILE" 'cp target/release/deploy-go-agent-executor /out/deploy-go-agent-executor'
assert_contains "$UNIFIED_DOCKERFILE" 'cp target/release/deploy-go-deployer /out/deploy-go-deployer'
assert_contains "$REPO_ROOT/agent/docker/release/Dockerfile" \
  'COPY docs/standards/deploy-artifact-manifest.schema.json docs/standards/deploy-artifact-manifest.schema.json'
assert_contains "$REPO_ROOT/agent/docker/release/Dockerfile" 'COPY agent-executor/src agent-executor/src'
assert_contains "$REPO_ROOT/api/docker/release/Dockerfile" \
  'COPY docs/standards/deploy-artifact-manifest.schema.json docs/standards/deploy-artifact-manifest.schema.json'
assert_contains "$REPO_ROOT/api/docker/release/Dockerfile" 'COPY agent-executor/src agent-executor/src'
assert_contains "$REPO_ROOT/.dockerignore" \
  '!docs/standards/deploy-artifact-manifest.schema.json'
assert_contains "$INSTALL_SCRIPT" 'LOCK_FILE="/run/lock/deploy-go-install.lock"'
assert_contains "$INSTALL_SCRIPT" '"install_locked"'
assert_contains "$INSTALL_SCRIPT" 'install_agent_release'
assert_contains "$INSTALL_SCRIPT" 'install_deployer_release'
assert_contains "$INSTALL_SCRIPT" 'deploy-go-agent-executor-linux-x86_64'
assert_contains "$INSTALL_SCRIPT" 'deploy-go-agent-executor.service'
assert_contains "$INSTALL_SCRIPT" 'deploy-go-agent-runner.service'
assert_contains "$INSTALL_SCRIPT" 'executor.json.in'
assert_contains "$INSTALL_SCRIPT" 'manifest.get("protocol", {}).get("minimum", 0) <= protocol'
assert_contains "$INSTALL_SCRIPT" 'manifest.get("protocol", {}).get("maximum", 0) >= protocol'
assert_contains "$INSTALL_SCRIPT" 'deploy-go-deployer-linux-x86_64'
assert_contains "$INSTALL_SCRIPT" 'deploy-go-deployer-manifest.json'
assert_contains "$INSTALL_SCRIPT" 'manifest.get("deployer_version") == sys.argv[2]'
assert_contains "$INSTALL_SCRIPT" 'chown deploy-go:deploy-go "$MASTER_KEY_FILE"'
assert_contains "$INSTALL_SCRIPT" 'chmod 0400 "$MASTER_KEY_FILE"'
assert_contains "$INSTALL_SCRIPT" 'ReadOnlyPaths=$MASTER_KEY_FILE'
assert_contains "$INSTALL_SCRIPT" 'TERMINAL_SIGNING_KEY_FILE="/etc/deploy-go/terminal-signing.key"'
assert_contains "$INSTALL_SCRIPT" 'openssl rand -base64 32 >"$key_tmp"'
assert_contains "$INSTALL_SCRIPT" 'chown root:deploy-go "$TERMINAL_SIGNING_KEY_FILE"'
assert_contains "$INSTALL_SCRIPT" 'chmod 0440 "$TERMINAL_SIGNING_KEY_FILE"'
assert_contains "$INSTALL_SCRIPT" 'DEPLOY_GO_TERMINAL_SIGNING_KEY_FILE=$TERMINAL_SIGNING_KEY_FILE'
assert_contains "$INSTALL_SCRIPT" 'ReadOnlyPaths=$TERMINAL_SIGNING_KEY_FILE'
assert_contains "$INSTALL_SCRIPT" 'RELEASE_SIGNING_KEY_FILE="/etc/deploy-go/release-signing.key"'
assert_contains "$INSTALL_SCRIPT" '特权发布签名密钥必须是普通文件'
assert_contains "$INSTALL_SCRIPT" 'mktemp /etc/deploy-go/.release-signing.key.XXXXXX'
assert_contains "$INSTALL_SCRIPT" 'chown root:deploy-go "$RELEASE_SIGNING_KEY_FILE"'
assert_contains "$INSTALL_SCRIPT" 'chmod 0440 "$RELEASE_SIGNING_KEY_FILE"'
assert_contains "$INSTALL_SCRIPT" 'DEPLOY_GO_RELEASE_SIGNING_KEY_FILE=$RELEASE_SIGNING_KEY_FILE'
assert_contains "$INSTALL_SCRIPT" 'ReadOnlyPaths=$RELEASE_SIGNING_KEY_FILE'
assert_contains "$INSTALL_SCRIPT" 'restore_backup release_signing_key "$RELEASE_SIGNING_KEY_FILE"'
release_key_line="$(grep -n 'mktemp /etc/deploy-go/.release-signing.key' "$INSTALL_SCRIPT" | head -n 1 | cut -d: -f1)"
rollback_armed_line="$(grep -n 'rollback_armed="1"' "$INSTALL_SCRIPT" | head -n 1 | cut -d: -f1)"
if [[ -z "$release_key_line" || -z "$rollback_armed_line" || "$release_key_line" -le "$rollback_armed_line" ]]; then
  printf '特权发布签名密钥必须在回滚备份建立后生成\n' >&2
  exit 1
fi
if grep -F 'cat "$RELEASE_SIGNING_KEY_FILE"' "$INSTALL_SCRIPT" >/dev/null; then
  printf 'install.sh 不得输出特权发布私钥正文\n' >&2
  exit 1
fi
assert_contains "$INSTALL_SCRIPT" 'StateDirectoryMode=0750'
assert_contains "$INSTALL_SCRIPT" 'ReadWritePaths=$DATA_DIR'
assert_contains "$INSTALL_SCRIPT" 'DEPLOY_GO_ARTIFACT_RETENTION_TTL_SECONDS=$ARTIFACT_RETENTION_TTL_SECONDS'
assert_contains "$INSTALL_SCRIPT" 'DEPLOY_GO_DEPLOYER_RELEASE_DIR=$DATA_DIR/deployer-releases'
assert_contains "$INSTALL_SCRIPT" 'wait_for_url "http://127.0.0.1:$API_PORT/api/v1/deployer/download/$deployer_download_version/manifest.json"'
# 慢启动不是失败：基础时限之后，服务仍在正常运行且没有崩溃重启就继续等；API 的健康检查必须带上服务名。
assert_contains "$INSTALL_SCRIPT" 'DEPLOY_HEALTH_MAX_WAIT_SECONDS:-900'
assert_contains "$INSTALL_SCRIPT" 'unit_still_starting "$unit" "$restarts_at_start"'
assert_contains "$INSTALL_SCRIPT" 'wait_for_url "http://127.0.0.1:$API_PORT/healthz" deploy-go-api'
assert_contains "$INSTALL_SCRIPT" 'wait_for_url "http://127.0.0.1:$API_PORT/readyz" deploy-go-api'
assert_contains "$INSTALL_SCRIPT" 'restore_backup web "$WEB_DIR"'
assert_contains "$INSTALL_SCRIPT" 'restore_backup agent_release "$DATA_DIR/agent-releases/$AGENT_VERSION"'
assert_contains "$INSTALL_SCRIPT" 'restore_backup deployer_release "$DATA_DIR/deployer-releases/$DEPLOYER_VERSION"'
assert_contains "$INSTALL_SCRIPT" 'cp -a -- "$agent_release_path" "$rollback_dir/agent_release"'
assert_contains "$INSTALL_SCRIPT" 'cp -a -- "$deployer_release_path" "$rollback_dir/deployer_release"'
assert_contains "$INSTALL_SCRIPT" ': >"$rollback_dir/agent_release.absent"'
assert_contains "$INSTALL_SCRIPT" 'curl --fail --silent --connect-timeout 1 --max-time 2'
assert_contains "$INSTALL_SCRIPT" 'rollback_armed="1"'
API_DOCKERFILE="$REPO_ROOT/api/docker/release/Dockerfile"
AGENT_DOCKERFILE="$REPO_ROOT/agent/docker/release/Dockerfile"
DEPLOYER_DOCKERFILE="$REPO_ROOT/deploy-go-deployer/docker/release/Dockerfile"
assert_contains "$API_DOCKERFILE" 'COPY release-authorization/src release-authorization/src'
assert_contains "$API_DOCKERFILE" 'COPY agent/release agent/release'
assert_contains "$API_DOCKERFILE" 'COPY agent/install/install.sh agent/install/install.sh'
assert_contains "$API_DOCKERFILE" 'COPY deploy-go-deployer/release/manifest.schema.json deploy-go-deployer/release/manifest.schema.json'
assert_contains "$API_DOCKERFILE" 'COPY deploy-go-deployer/src deploy-go-deployer/src'
assert_contains "$AGENT_DOCKERFILE" 'COPY release-authorization/src release-authorization/src'
assert_contains "$AGENT_DOCKERFILE" 'COPY deploy-go-deployer/Cargo.toml deploy-go-deployer/Cargo.toml'
assert_contains "$AGENT_DOCKERFILE" 'COPY deploy-go-deployer/src deploy-go-deployer/src'
assert_contains "$DEPLOYER_DOCKERFILE" 'COPY agent/src agent/src'
assert_contains "$DEPLOYER_DOCKERFILE" 'COPY agent-executor/src agent-executor/src'
assert_contains "$DEPLOYER_DOCKERFILE" 'COPY agent-protocol/src agent-protocol/src'
assert_contains "$DEPLOYER_DOCKERFILE" 'COPY api/src api/src'
assert_contains "$DEPLOYER_DOCKERFILE" 'COPY release-authorization/src release-authorization/src'
assert_contains "$DEPLOYER_DOCKERFILE" 'COPY terminal-capability/src terminal-capability/src'
for source in \
  'COPY agent/src agent/src' \
  'COPY agent-executor/src agent-executor/src' \
  'COPY agent-protocol/src agent-protocol/src' \
  'COPY release-authorization/src release-authorization/src' \
  'COPY terminal-capability/src terminal-capability/src' \
  'COPY container-template/src container-template/src' \
  'COPY examples/templates examples/templates' \
  'COPY deploy-go-deployer/src deploy-go-deployer/src' \
  'COPY api/src api/src'; do
  assert_contains "$API_DOCKERFILE" "$source"
  assert_contains "$AGENT_DOCKERFILE" "$source"
done
for source in \
  'COPY api/migrations api/migrations' \
  'COPY agent/release agent/release' \
  'COPY agent/install/install.sh agent/install/install.sh' \
  'COPY deploy-go-deployer/release/manifest.schema.json deploy-go-deployer/release/manifest.schema.json'; do
  assert_contains "$API_DOCKERFILE" "$source"
done
for source in \
  'COPY deploy-go-deployer/src deploy-go-deployer/src' \
  'COPY deploy-go-deployer/release deploy-go-deployer/release' \
  'COPY container-template/src container-template/src' \
  'COPY examples/templates examples/templates' \
  'COPY api/openapi/external.json api/openapi/external.json'; do
  assert_contains "$DEPLOYER_DOCKERFILE" "$source"
done
for dockerfile in "$API_DOCKERFILE" "$AGENT_DOCKERFILE" "$DEPLOYER_DOCKERFILE"; do
  assert_contains "$dockerfile" 'ARG TARGETARCH'
  assert_contains "$dockerfile" 'COPY agent/Cargo.toml agent/Cargo.toml'
  assert_contains "$dockerfile" 'COPY agent-executor/Cargo.toml agent-executor/Cargo.toml'
  assert_contains "$dockerfile" 'COPY agent-protocol/Cargo.toml agent-protocol/Cargo.toml'
  assert_contains "$dockerfile" 'COPY api/Cargo.toml api/Cargo.toml'
  assert_contains "$dockerfile" 'COPY container-template/Cargo.toml container-template/Cargo.toml'
  assert_contains "$dockerfile" 'COPY deploy-go-deployer/Cargo.toml deploy-go-deployer/Cargo.toml'
  assert_contains "$dockerfile" 'COPY release-authorization/Cargo.toml release-authorization/Cargo.toml'
  assert_contains "$dockerfile" 'COPY terminal-capability/Cargo.toml terminal-capability/Cargo.toml'
  assert_contains "$dockerfile" 'touch agent/src/lib.rs agent/src/main.rs'
  assert_contains "$dockerfile" 'id=deploy-go-cargo-registry'
  assert_contains "$dockerfile" 'id=deploy-go-cargo-git'
  assert_contains "$dockerfile" 'id=deploy-go-rust-target-${TARGETARCH}'
  assert_contains "$dockerfile" 'RUSTC_WRAPPER=sccache'
  assert_contains "$dockerfile" 'id=deploy-go-sccache'
  assert_contains "$dockerfile" "sccache --show-stats | sed -n '1,8p'"
  assert_not_contains "$dockerfile" 'show-stats | head'
  assert_contains "$dockerfile" 'sharing=locked'
  assert_contains "$dockerfile" 'cargo fetch --locked'
  assert_line_before "$dockerfile" 'cargo fetch --locked' 'COPY agent/src'
  assert_line_before "$dockerfile" 'cargo fetch --locked' 'cargo build --locked --release'
  assert_not_contains "$dockerfile" 'COPY agent agent'
  assert_not_contains "$dockerfile" 'COPY agent-executor agent-executor'
  assert_not_contains "$dockerfile" 'COPY agent-protocol agent-protocol'
  assert_not_contains "$dockerfile" 'COPY container-template container-template'
  assert_not_contains "$dockerfile" 'COPY deploy-go-deployer deploy-go-deployer'
  assert_not_contains "$dockerfile" 'COPY release-authorization release-authorization'
  assert_not_contains "$dockerfile" 'COPY terminal-capability terminal-capability'
done
assert_contains "$INSTALL_SCRIPT" '检测到未完成部署，请先按 runbook 恢复'
assert_contains "$INSTALL_SCRIPT" 'DEPLOY_ERROR code=%s message=%s'
if grep -F 'sync-agent-release.sh' "$INSTALL_SCRIPT" >/dev/null; then
  printf 'install.sh 不应再引用 GitHub 同步脚本\n' >&2
  exit 1
fi
if grep -F 'require_command jq' "$INSTALL_SCRIPT" >/dev/null; then
  printf 'install.sh 不应依赖服务器 jq\n' >&2
  exit 1
fi
if grep -F 'DEPLOY_GO_GITHUB_REPOSITORY' "$CAPTURE_DIR/install.env.0" >/dev/null; then
  printf 'install.env 不应再包含 GitHub 仓库配置\n' >&2
  exit 1
fi

# builder 启动：从 remote-build.sh 取出 ensure_builder 原文，配假 docker 实际执行。
# 2026-12-18 新建 builder 时卡在拉取会移动的 BuildKit 标签 19 分钟：本机有镜像就固定摘要、启动有超时、空 builder 不遗留。
BUILDER_TEST_DIR="$TEST_ROOT/builder"
BUILDER_BIN="$BUILDER_TEST_DIR/bin"
mkdir -p "$BUILDER_BIN"
cat > "$BUILDER_BIN/docker" <<'MOCK'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$BUILDER_STATE/docker.log"
case "$1 $2" in
  "buildx inspect")
    if [[ "$3" == "--bootstrap" ]]; then
      [[ ! -e "$BUILDER_STATE/boot-hang" ]] || exec sleep 30
      [[ ! -e "$BUILDER_STATE/boot-fail" ]] || exit 1
      exit 0
    fi
    [[ -e "$BUILDER_STATE/builder-exists" ]] ;;
  "image inspect") [[ -e "$BUILDER_STATE/repo-digests" ]] && cat "$BUILDER_STATE/repo-digests" ;;
  "buildx create") touch "$BUILDER_STATE/builder-exists" ;;
  "buildx rm") rm -f "$BUILDER_STATE/builder-exists" ;;
  "container ls")
    [[ ! -e "$BUILDER_STATE/docker-down" ]] || exit 1
    [[ ! -e "$BUILDER_STATE/has-container" ]] || printf 'buildx_buildkit_deploy-go-production-0123456789ab0\n' ;;
  "volume ls")
    [[ ! -e "$BUILDER_STATE/docker-down" ]] || exit 1
    [[ ! -e "$BUILDER_STATE/has-volume" ]] || printf 'buildx_buildkit_deploy-go-production-0123456789ab0_state\n' ;;
  *) exit 2 ;;
esac
MOCK
chmod +x "$BUILDER_BIN/docker"
if ! command -v timeout >/dev/null 2>&1; then
  cat > "$BUILDER_BIN/timeout" <<'MOCK'
#!/usr/bin/env python3
import subprocess, sys
args = sys.argv[1:]
if args[0] == '-k':
    args = args[2:]
try:
    sys.exit(subprocess.run(args[1:], timeout=float(args[0])).returncode)
except subprocess.TimeoutExpired:
    sys.exit(124)
MOCK
  chmod +x "$BUILDER_BIN/timeout"
fi
{
  printf '#!/usr/bin/env bash\nset -euo pipefail\n'
  printf 'die() { printf "REMOTE_BUILD_ERROR %%s\\n" "$1" >&2; exit 1; }\n'
  printf 'warn() { printf "REMOTE_BUILD_WARN %%s\\n" "$1" >&2; }\n'
  printf 'builder_name=deploy-go-production-0123456789ab\nproxy_url=\nbuildkit_config_body=x\nbuildkit_config="$BUILDER_STATE/buildkitd.toml"\n'
  sed -n '/^buildkit_image=/,/^# ensure_builder 结束$/p' "$REPO_ROOT/deploy/production/remote-build.sh"
  printf 'builder_boot_timeout="${BUILDER_TEST_TIMEOUT:-300}"\nensure_builder\n'
} > "$BUILDER_TEST_DIR/harness.sh"
grep -Fq 'ensure_builder() {' "$BUILDER_TEST_DIR/harness.sh" || { printf '未能从 remote-build.sh 取出 ensure_builder\n' >&2; exit 1; }
assert_contains "$REPO_ROOT/deploy/production/remote-build.sh" 'command -v timeout >/dev/null 2>&1 || die'
builder_case() {
  # 用法：builder_case <状态文件...>；输出写入 $BUILDER_STATE/output，返回 ensure_builder 的退出码。
  export BUILDER_STATE="$BUILDER_TEST_DIR/state"
  rm -rf "$BUILDER_STATE"
  mkdir -p "$BUILDER_STATE"
  local name
  for name in "$@"; do
    if [[ "$name" == "repo-digests" ]]; then
      printf 'docker.io/library/other@sha256:%064d\nmoby/buildkit@sha256:%064d\n' 1 2 > "$BUILDER_STATE/$name"
    else
      touch "$BUILDER_STATE/$name"
    fi
  done
  : > "$BUILDER_STATE/docker.log"
  local status=0
  PATH="$BUILDER_BIN:$PATH" bash "$BUILDER_TEST_DIR/harness.sh" > "$BUILDER_STATE/output" 2>&1 || status=$?
  return "$status"
}
builder_fail() {
  printf '%s\n' "$1" >&2
  sed 's/^/  docker: /' "$BUILDER_STATE/docker.log" >&2
  sed 's/^/  output: /' "$BUILDER_STATE/output" >&2
  exit 1
}
builder_case repo-digests || builder_fail "本机已有 BuildKit 镜像时新建 builder 应成功"
grep -Eq -- "--driver-opt image=moby/buildkit@sha256:0{63}2 " "$BUILDER_STATE/docker.log" || builder_fail "本机已有 BuildKit 镜像时必须固定到它的摘要"
! grep -q '^buildx rm' "$BUILDER_STATE/docker.log" || builder_fail "启动成功不应删除 builder"
builder_case || builder_fail "本机没有 BuildKit 镜像时新建 builder 应成功"
grep -Fq -- "--driver-opt image=moby/buildkit:buildx-stable-1 " "$BUILDER_STATE/docker.log" || builder_fail "本机没有镜像时使用默认标签"
builder_case builder-exists has-container has-volume repo-digests || builder_fail "已有 builder 时应直接启动"
! grep -q '^buildx create' "$BUILDER_STATE/docker.log" || builder_fail "已有 builder 时不应重新创建"
grep -q '^buildx inspect --bootstrap' "$BUILDER_STATE/docker.log" || builder_fail "已有 builder 也要确认已启动"
builder_started=$SECONDS
if BUILDER_TEST_TIMEOUT=1 builder_case boot-hang; then builder_fail "启动卡住时必须失败，不能无限等待"; fi
[[ $((SECONDS - builder_started)) -lt 20 ]] || builder_fail "启动卡住时应在超时后立即结束"
grep -Fq '启动超时' "$BUILDER_STATE/output" || builder_fail "启动超时要给出明确原因"
grep -q '^buildx rm --force deploy-go-production-0123456789ab' "$BUILDER_STATE/docker.log" || builder_fail "本次新建却没启动成功的 builder 必须删除"
# 缓存在状态卷里：容器或状态卷任一存在、或 docker 查询失败无法确认时，都不得删除。
for builder_state in "has-container has-volume" "has-volume" "has-container" "docker-down"; do
  # shellcheck disable=SC2086
  if builder_case builder-exists boot-fail $builder_state; then builder_fail "启动失败时必须失败（$builder_state）"; fi
  grep -Fq '启动失败' "$BUILDER_STATE/output" || builder_fail "启动失败要给出明确原因（$builder_state）"
  ! grep -q '^buildx rm' "$BUILDER_STATE/docker.log" || builder_fail "可能带缓存的 builder 启动失败时不得删除（$builder_state）"
done
if builder_case builder-exists boot-fail; then builder_fail "空壳 builder 启动失败时必须失败"; fi
grep -q '^buildx rm --force' "$BUILDER_STATE/docker.log" || builder_fail "上次中断留下的空壳 builder 应删除"
# builder 记录丢失但同名状态卷还在：新建会接管旧缓存，启动失败也不得删除。
for builder_state in "has-volume" "has-container" "docker-down"; do
  # shellcheck disable=SC2086
  if builder_case boot-fail $builder_state; then builder_fail "新建后启动失败时必须失败（$builder_state）"; fi
  grep -q '^buildx create' "$BUILDER_STATE/docker.log" || builder_fail "没有 builder 记录时应新建（$builder_state）"
  ! grep -q '^buildx rm' "$BUILDER_STATE/docker.log" || builder_fail "接管了旧状态的 builder 启动失败时不得删除（$builder_state）"
done

printf '正式环境部署安全契约检查通过\n'
