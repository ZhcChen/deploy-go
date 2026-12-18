# 独立远端开发环境

## 环境选择与授权

本机负责编辑、格式化与轻量调试。Rust 与 Web 的构建和测试默认用下文[远端构建与测试](#远端构建与测试)在 qfy-test2 的一次性容器里执行（2026-11-20 起，依据 Obsidian 规范“本机编码与远端开发验证”）；API/Web 完整装配和浏览器验收使用 qfy-test2 的独立 Compose project。远端不可用时可回到本机执行，不能把本机结果报告成远端验收。

**qfy-test2 同时承载 Deploy Go 正式环境。** 正式 systemd 使用回环 30100/30101，运行目录 `/opt/deploy-go`、数据 `/var/lib/deploy-go`、密钥 `/etc/deploy-go` 均不属于开发 project。开发命令不得调用正式 installer、修改 systemd、复制正式库/密钥或接入业务 Agent。旧 `deploy-go-test` 和 `deploy-go-business-temp-*` 容器归属与本栈不同，不因名字相似而接管或清理。

创建、启动、停止和更新远端环境仍需要当前对话对该开发环境具体操作的授权；模板、登记和“开始开发”本身不扩张授权。2026-10-27 用户明确要求参考 Obsidian 模板调整开发环境、注意 qfy-test2 同机冲突，本次创建和合成验证按此执行。正式发布继续单独走 `docs/runbooks/systemd-deployment-production.md`。

## 结构与隔离

栈仅有初始化容器、Rust API（含进程内 worker）和 Web。SQLite 无独立数据库进程，不启动 PG/Redis/NATS。所有容器不发布任何宿主端口；容器内部 30100/8080 可重复，通过独立内部网络连接。浏览器使用 SSH 隧道连接本 project Web 容器地址。

project 为 `deploy-go-<实际分支 slug>-<unit>-<dev|int|accept>-<owner末8位>`，完整 owner 必填。无固定 container_name、外部网络/卷、host network、Docker socket 或宿主目录挂载。网络和卷自动带 project 前缀与完整归属标签；即使同名资源没有 Compose 标签也要拒绝接管。SHA 镜像 tag 含完整 project，不覆盖旧 tag。启动前核对全部 Docker 网络、主机 IPv4 路由和登记表，在独立 RFC1918 候选池中串行预留不重叠的 /28；不依赖已耗尽的默认地址池，不清理别人网络或修改 daemon 配置。已有未登记网络不会自动改造。

API/Web 以 1000:1000 运行，只读根文件系统、cap_drop=ALL、no-new-privileges、临时 /tmp；SQLite/制品/日志在独立 data 卷，合成密钥仅在 keys 卷中生成且只读供 API 使用。初始化容器没有网络，仅有修正卷属主所需权限。禁止卷 driver_opts 间接挂入宿主路径。常驻总上限 1.25 CPU/640MiB，初始化另 0.25CPU/64MiB，每容器 PID 128、Docker 日志 3×10MiB。开发制品最多 64MiB，不继承正式数据或身份。

## 构建和登记

本机已有 `orbstack` context（必须是 Unix socket）；远端 `qfy-test2` context 必须指向 `ssh://qfy-test2`。工具显式固定两个 context，不依赖 docker context use、DOCKER_CONTEXT 或目录推导 project。构建传 Git archive 的干净 HEAD，使用现有 release Dockerfile 缓存；本机构建镜像通过 image save/load 传输，远端不需要访问 Docker Hub，不把本机源码 bind mount 到远端。

Makefile 提供 `make dev-remote-build`、`dev-remote-up`、`dev-remote-status`、`dev-remote-stop`、`dev-remote-tunnel`，它们只是不带参数调用下面对应的 `remote-compose.py` 子命令；需要显式 `--owner`、`--unit`、`--purpose`、`--local-port` 时直接运行脚本。

```bash
make dev-remote-check
# owner 由当前 CODEX_THREAD_ID 提供；手工运行时显式传完整 session ID。
python3 scripts/dev/remote-compose.py build --owner <完整-session-id> --unit environment --purpose dev --local-port 30880
```

build 要求工作区干净；不会覆盖已有 project 构建记录。跨 Docker 引擎导入可能重写历史 JSON 导致 image ID 变化；传输校验绑定完整非 null Config、RootFS、OS/架构/Variant，并分别保存归档配置摘要、本机 ID、远端实际 ID 和有效内容指纹，启动时再次核对。镜像身份与配置保存在 `.data/remote-development/<project>/record.json`，Compose 副本和非敏感基础设施配置在同目录。凭据不进入这些文件。统一资源事实源为用户既有 `~/ai-space/server/dev-environments/REGISTRY.md`，build 在远端镜像传输前串行预留归属、SHA、镜像 ID、限额和责任；Obsidian 只维护链接。

执行前核对远端容器、网络、卷、端口、CPU/内存/磁盘与登记。新环境不自动继承旧 owner；交接需明确移交责任并另行核实。不运行全局 prune，不停其他环境腾资源。构建失败保留已生成镜像/登记事实待核，不掩盖成已清理。

## 启动、访问和验收

每个 project 一名写入负责人，工具用本地文件锁串行操作。所有底层 Compose 命令显式传 `--context qfy-test2 -p -f --env-file`，启动前复验配置哈希、渲染后的受限合同、远端镜像 ID 与资源标签。以下命令的 owner/unit/purpose 必须与构建一致：

```bash
python3 scripts/dev/remote-compose.py up --owner <完整-session-id> --unit environment --purpose dev
python3 scripts/dev/remote-compose.py status --owner <完整-session-id> --unit environment --purpose dev
python3 scripts/dev/remote-compose.py tunnel --owner <完整-session-id> --unit environment --purpose dev
```

tunnel 只输出经核对的 SSH 命令，人工运行后访问 `http://127.0.0.1:30880`；SSH 使用 ExitOnForwardFailure，端口占用立即失败，不抢占本机服务。Origin 绑定构建时的本机端口；更换端口须新建经核验的配置，不临时覆盖环境变量绕过哈希。默认不开放公网、不改防火墙。

空库显示首管初始化页；需要账号时只创建本 project 的合成账号，不导入正式身份。真实 Agent、业务发布、Env、迁移或远程命令不在开发页面验收范围。浏览器自动化使用 Playwright 管理的 Chromium，并在退出时关闭页面/context/browser；只做初始化页时不必创建账号。

验收分别记录 API ready、Web/代理、浏览器和专项测试，不能用进程 healthy 替代业务链路。创建、停止及恢复前后核对正式 API/Web 的 PID、健康和 30100/30101 监听，确保开发操作未重启正式服务。记录源 SHA、镜像 ID、Compose/配置哈希、项目归属和迁移事实，禁止存凭据或完整渲染后的敏感配置。

## 停止、恢复和更新

```bash
python3 scripts/dev/remote-compose.py stop --owner <完整-session-id> --unit environment --purpose dev
```

stop 仅停止本 project，保留 data/keys 卷、网络和镜像。再次 up 复用相同卷，初始化校验已有密钥而不轮换。没有 down -v、卷删除或全局清理入口。删除数据/配置需要具体授权、保留策略核对及精确资源归属验证。

更新源码用新的 unit/project 与不可变 SHA 镜像，不覆盖旧镜像或自动迁移旧卷；需保留旧数据时先设计独立兼容/备份步骤。status/stop 不依赖镜像 tag 仍在，但始终核对归属与配置，不因 tag 丢失阻止安全停止自己的环境。

## 远端构建与测试

本机编辑，qfy-test2 构建测试（规格 [021](../../specs/021-remote-build-and-test/spec.md)）。与上面的 API/Web 开发栈是两回事：这里只用一次性工具容器跑编译和测试，不启动服务，跑完即删。

```bash
make remote-check                                                   # Rust 全量检查 + Web 检查，依次执行
make remote-test REMOTE_COMMAND=rust-check                          # 只跑 Rust 全量检查
make remote-test REMOTE_COMMAND="rust-test -p deploy-go-api --test platform"
make remote-test REMOTE_COMMAND="rust-test -E 'test(=users_api::user_list_requires_administrator)'"
make remote-test REMOTE_COMMAND="web-test src/test/SseClient.test.ts"
make remote-dry-run REMOTE_COMMAND=rust-fmt                         # 只预览同步差异，不执行
make remote-status                                                  # 分支目录状态、正在运行的命令或最近一次结果
make remote-verify REMOTE_SHA=<完整SHA> REMOTE_COMMAND=rust-check     # 在固定提交上执行（正式验证）
```

登记命令只有这几个，参数走白名单（`scripts/dev/deploy_go_remote_runtime.py`）：

| 命令 | 内容 | 对应本机 |
| --- | --- | --- |
| `rust-check` | fmt、clippy `-D warnings`、nextest 全 workspace、文档测试（workspace 有文档代码块时才执行）、OpenAPI 产物漂移检查 | `make api-check`（不含 API 镜像 grep） |
| `rust-fmt`、`rust-clippy` | 单独执行格式或 clippy | 对应步骤 |
| `rust-test [参数]` | `cargo nextest run`，不带参数为 `--workspace`；只接受 `-p`、`--test`、`--lib`、`-E` 等选择用例的参数 | `cargo nextest run …` |
| `web-check` | admin：lint、typecheck、vitest、vite build | `make admin-check` |
| `web-test [文件]` | admin：vitest run | `npm --prefix admin test -- --run …` |

工作方式（通用协议 `scripts/dev/remote_sync.py`，自 qfy-finance 原样复制，不在本仓库修改）：

1. 本机为当前工作区生成快照与内容清单（`snapshot_id`），未提交的改动也包含在内，证据标记 `dirty`；快照期间源码变化则中止。
2. 增量同步到 `/opt/qfy-dev/deploy-go/dev/<分支键>/source`（当前 main 为 `main-0d6e4079`）；不同步 `.git`、`target`、`node_modules`、`.data`、`CLAUDE.md`（符号链接）、凭据与运行数据，`examples/templates/*/.env.example` 例外放行（被编进 API）。
3. 远端校验清单一致后，在该分支的操作锁内启动一次性容器：源码只读挂载，只接入既有 `dev-shared-network`，不发布端口，不建网络或 Docker 卷。
4. 结束后日志与结果取回本机 `tmp/remote-dev/<run_id>/`（`test.log`、`result.json`），远端保留在 `evidence/<run_id>/`；退出码与远端测试一致。

资源与缓存：

- Rust 容器 6 CPU、12 GiB；Node 容器 4 CPU、6 GiB；调度权重 512（默认的一半），qfy-test2 CPU 紧张时正式服务与其他容器优先。
- 工具镜像 `deploy-go-dev-tools-rust:<摘要>`、`deploy-go-dev-tools-node:<摘要>` 由 `deploy/dev-tools/Dockerfile.rust` 与 `deploy/dev-tools/Dockerfile.node` 在 qfy-test2 构建，标签是 Dockerfile 内容摘要，只在 Dockerfile 变化后构建一次。Rust 工具链固定 1.99.0（与 `rust-toolchain.toml` 一致），运行时不联网下载工具链。
- 缓存在 `/opt/qfy-dev/deploy-go/cache/`：Rust 的注册表、git 与 target 按工具镜像与架构划分（不按 `Cargo.lock`，cargo 自己按指纹增量判断）；npm 依赖按 `admin/package-lock.json` 摘要缓存。首次运行要冷编译全部依赖，之后只编改动的部分。
- Cargo 实际编译的是与 target 放在一起的构建目录 `cache/rust/<键>/tree`（状态在同目录 `tree.json`），不是实例的 `source`：同步协议把源码修改时间统一设为 1，构建目录只改写内容变化的文件并刷新修改时间，Cargo 才会重编。构建目录与 target 成对，所有实例（各分支目录、`remote-verify` 的一次性实例）共用，Rust 命令运行期间持有 `cache/rust/<键>/build.lock`，同一时刻只有一个实例在编译，后到的会提示等待。状态文件缺失或上次改写中途中断时整个构建目录重建，workspace 内的 crate 全部重编，依赖不受影响。
- 报出本仓库不存在的编译错误（例如缺少某个从未合入的字段）时，先怀疑编译缓存与源码不一致：2026-12-18 修复之前构建目录是每个实例各一份却共用 target，另一个实例编译过后（实际发生在 2026-12-04 一次按指定提交的验证之后），本实例里没改过的文件修改时间更旧，Cargo 沿用了别的源码编出的产物。改为共用构建目录后的第一次运行会重建它并重编 workspace 内的 crate；实例目录下遗留的 `runtime/rust-tree` 与 `runtime/rust-tree.json` 不再使用。
- 资源事实登记在 `~/ai-space/server/dev-environments/REGISTRY.md`。清理缓存或旧工具镜像需要另行授权，只删本项目目录与本项目镜像，不 prune。

仍在本机执行的检查：文档、Spec Kit、空白、客户端敏感模式、API client 漂移（依赖 `.git` 或只要几秒），以及需要特权的 Linux 专项（`make agent-executor-cgroup-check`、`make agent-runner-isolation-check`、`make privileged-terminal-check`、`make privileged-release-check`，需要 `--privileged` 等能力，不进远端执行器）。远端会执行 macOS 上被跳过的非特权 `cfg(target_os = "linux")` 用例；特权用例由环境变量门控，远端不传这些变量，会自动跳过。

远端测试输出在运行结束后一次性回传，运行中用 `make remote-status` 查看进度。同一分支同时只能有一个运行，第二个会提示“目标分支正在同步或测试”。

## 当前验收记录

2026-10-27 的独立开发栈已完成初始化页、停止保卷/恢复及同机正式 PID/健康对照，保留运行；细节与未测边界见 `docs/reviews/2026-10-27-isolated-remote-development-review.md`。资源状态以统一登记和实际查询为准。
