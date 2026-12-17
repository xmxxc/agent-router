# WFC 跨机器调度 Linux 开发交接

**接手结论**　P0–P6 均有代码，整体仍在开发中。[草稿 PR #99](https://github.com/xmxxc/agent-router/pull/99) 保持开放。下一位 Linux 开发者先定位 #90 在 Ubuntu CI 上的宿主拒绝，再对照下表补验。总控暂缓合并和发布。没有完成 Windows 真机验收和独立密码学复核。

本文的测试对象固定为 `8fe5d6795cbb64bd6d7fc199994409e5ccf66502`。交接提交仅增加本文。后续请在 [#83 总纲](https://github.com/xmxxc/agent-router/issues/83) 核对最新评论，以实际测试过的 SHA 记录结果。

## 1. 先复现接收端失败

[Ubuntu 24.04 工作流及日志](https://github.com/xmxxc/agent-router/actions/runs/49124535311/job/151113181275) 的最终结果为 **failure**。校验、构建、普通 peer 用例、Rust 工作区和自然退出脚本均已跑过。最后一步在首个 SSH 工位场景失败，后续 live 模式未执行。

- B 已看到 `ready`，测试已经取得本地 owner。在 [tests/peer.py 第 228 行](https://github.com/xmxxc/agent-router/blob/8fe5d6795cbb64bd6d7fc199994409e5ccf66502/tests/peer.py#L228) 第一次执行 `wfc peer process other EVENT` 时收到 `host_refused_or_uncertain`。此处尚未验证返回的 accepted。
- [host.rs 的 local](../crates/peer/src/linux/host.rs#L84) 将子命令失败归为同一类。现有日志无法确定具体根因，不能据此归咎于 SSH、cgroup 或 bwrap。
- 先在测试临时目录清理前加诊断。仅在本机提取失败阶段、退出码、允许列出的错误类别。用 B 的原环境查 `wfc peer audit other` 和 `wfc peer status other`。若已有本机派工号，再查 `wfc status --dispatch ID` 的 `create.category`、`worker.state`。不要把原始 stderr、token、任务正文、环境或整库写进 CI 日志。
- 对比用户服务、D-Bus、cgroup v2 委派、bwrap 用户及网络命名空间、工位路径和策略、owner 代次。保留隔离和鉴权。遇到 `uncertain` 先核对原意图及宿主证据，禁止重发或换号试跑同一业务。
- 修复后用全新测试状态复跑首例及第 4 节全部模式，确认只有一个 worker、退出证据匹配、原号 processed、定向清理无残留。将失败与修复两次 run 一并回填 #90 和 #83。

完成第 3 节构建后，在有用户服务和委派的隔离 Linux 环境用普通用户执行。CI 由管理员先启动该用户的 systemd 用户服务。

```sh
umask 077
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
WFC_TEST_PEER_LIVE=ssh python3 -Bu tests/peer.py target/release/wfc -v Peer.test_live_workstation
```

**CI 固定了产品版本。** [工作流文件](https://github.com/xmxxc/agent-router/blob/8c0ad782c915ad27dec8931c3ce780cee434d6e2/.github/workflows/linux-owner.yml) 在独立分支 `ci/83-peer-linux-8fe5d67`，工作流提交 `8c0ad782c915ad27dec8931c3ce780cee434d6e2`。重跑原工作流仍检出旧产品。验证修复时用新 CI 分支，更新触发分支和 `WFC_BUILD_ID`，检查日志中产品 HEAD、版本及 ELF 摘要。

## 2. 从哪里继续

| 用途 | 交接时远端分支及提交 |
|---|---|
| 主线 | `main` · `7a8377a522b2e32d8d8182354bcaf622ad809ba0` |
| PR #99 目标与开发基线 | `rust-router/qqbot-followup-r5-candidate` · `ea264aad2b04e1a13ef3a9ccf0abec8bed6d761a` |
| [PR #81](https://github.com/xmxxc/agent-router/pull/81) 原分支 | `fix/80-linux-bundled-exit-status` · `556945ba8df213fe78ecf505af3feedbc853fc4c` |
| 交接分支 | `linux/83-peer-v1` · 最近测试的代码为 `8fe5d67`，其后接文档提交 |

R5 包含上述 main 并多 38 个提交。受信工位、Codex relay、续派恢复依赖 R5。#81 与 R5 从 main 分叉，已移植为 `d452f35`、`c07ecb3`、`23f421b`，勿重复移植。总控负责决定 R5 和 #81 的最终合入顺序。接手前先检查远端是否前移，保留已有工作区。

```sh
git fetch origin
git status -sb
git log --oneline --graph origin/rust-router/qqbot-followup-r5-candidate..origin/linux/83-peer-v1
git merge-base --is-ancestor 8fe5d6795cbb64bd6d7fc199994409e5ccf66502 origin/linux/83-peer-v1
git worktree add -b linux/83-next ../agent-router-next origin/linux/83-peer-v1
```

| 代码入口 | 重点提交及用途 |
|---|---|
| [公共协议](../crates/peer/src/lib.rs)、[账本](../crates/peer/src/ledger.rs) | `27165e3`、`d3b1d2f` 身份、签名、授权、持久化和向量 |
| [Linux CLI](../crates/peer/src/linux/mod.rs)、[连接](../crates/peer/src/linux/link.rs)、[邮箱](../crates/peer/src/linux/link/mailbox.rs) | `04fc868`、`9d3d3ba`、`7f59add`、`97e5a66` 三种传输、连接租约、邮箱与路由 |
| [宿主](../crates/peer/src/linux/host.rs)、[聊天](../crates/peer/src/linux/chat.rs)、[R5 适配](../src/workflow/messages/relay/peer.rs) | `784c1c7`、`7f59add`、`97e5a66` 领取原号、问答、回程、并发和故障 |
| [总纲副本](cross-machine-scheduling-v1.md)、[协议与威胁模型](peer-protocol.md)、[Linux 部署手册](peer-linux.md) | `8fe5d67` 记录测试版本边界和输入校验。总纲副本由 #83 恢复 |

## 3. 重建已测版本

在完整仓库中新建隔离 worktree。需 Rust 1.96.1、Zig 0.16.0、Python 3.12、原生构建工具和仓库 [SOURCES.md](../SOURCES.md) 所列依赖。OpenSSH 客户端和服务端、OpenSSL、bwrap 及受管工位内核能力见部署手册。首次构建需要依赖下载或完整缓存。

```sh
set -eu
umask 077
git worktree add --detach ../agent-router-8fe5d67 8fe5d6795cbb64bd6d7fc199994409e5ccf66502
cd ../agent-router-8fe5d67
export WFC_BUILD_ID="$(git rev-parse HEAD)"
rustup toolchain install 1.96.1 --profile minimal
export RUSTUP_TOOLCHAIN=1.96.1
rustc -V
zig version
python3 --version
sha256sum -c vendor/INPUTS.sha256
inputs="$(mktemp -d)"
git show dbae2c45e4ce46d528ec276de743f6d20dd1b51f:vendor/zlib-1.3.1.tar.gz > "$inputs/zlib.tar.gz"
python3 tools/prepare.py --zlib-archive "$inputs/zlib.tar.gz"
cargo build --release --locked --bin wfc
target/release/wfc --version
sha256sum target/release/wfc
cargo test --release --locked -p wfc-peer
python3 -Bu tests/peer.py target/release/wfc -v
cargo test --workspace --release --locked --no-fail-fast
```

如固定 zlib 归档提交不在浅克隆中，先补取该提交。若 Zig 下载 translate-c 或 aro 出现 TooManyHttpRedirects，可用 curl 取对应 .zon 锁定的归档，在 vendor/libghostty-vt 中用 zig fetch 导入本地缓存，逐项比对 .zon 哈希，保留原校验。

| 8fe5d67 的 x86_64 release 构建 | ELF SHA-256 |
|---|---|
| 云工作区 target/release/wfc | `a26562ebd408a1c26cbcda905430a541a664efbe262fd4b94bd4fba04e36fa2f` |
| Ubuntu Actions 日志 | `7d1b3d2603f70facdfa5c0f972ca14f163e7e2a8530e9f4d9af87e45f685f0dc` |

两个构建的摘要不同。校验时同时核对构建环境、提交和对应二进制。尚未签名、上传发行件或发布 RC。其他机器请重建，不依赖云工作区临时文件。

## 4. 验证记录和边界

| 环境 | 已观察结果 | 证据边界 |
|---|---|---|
| Debian 13 x86_64 云工作区，Python 3.12.14 | R5 全工作区 145 通过、19 失败。7f59add 为 150 通过、同名 19 失败，集中在 dispatch.rs | 缺 /proc/thread-self/children、用户 systemd 和 cgroup 委派。历史 118/19 与这两次统计口径不同 |
| 云工作区 8fe5d67 | wfc-peer 6/6。普通 tests/peer.py 8 通过、2 个 live 用例跳过 | 覆盖签名、授权过期、分帧、重放缺口、事务回滚和传输。普通测试不计入工位闭环 |
| Ubuntu Actions 8fe5d67 | Rust 全工作区 171 通过，含 dispatch 28/28。普通 peer 8 通过、2 跳过 | 嵌套 relay 37 项不重复加总。整个 job 失败见第 1 节 |
| QEMU TCG Debian 内核 6.12.117+deb13-cloud-amd64，8fe5d67 | 下列 7 个 live 场景分别通过。自然退出 23、0、SIGTERM 通过，关机前未见残留 worker 子组 | 单台虚拟机回环、独立节点进程和临时密钥、真实 OpenSSH、TLS 1.3 双向认证、实际隔离工位，Codex 为离线交互夹具。未验证独立物理主机、真实模型或 Desktop |

虚拟机无外部网卡，普通用户 UID 1000，启用 CONFIG_PROC_CHILDREN，显式委派 cgroup v2 并设置 WFC_BUNDLED_CGROUP_ROOT。使用可切根的 tmpfs 根文件系统，直接从 initramfs 运行曾导致 bwrap 的 pivot_root 失败。镜像和临时脚本未入库。早期慢速虚拟机的全量 dispatch 有一次 Codex relay 超时，单跑时出现队列计数 0 与预期 1 的差异。托管 runner 已通过该套件，保留原断言。

```sh
set -eu
umask 077
python3 -Bu tests/bundled_natural_exit.py target/release/wfc
for mode in ssh wss relay reverse qa switch
do
  WFC_TEST_PEER_LIVE="$mode" python3 -Bu tests/peer.py target/release/wfc -v Peer.test_live_workstation
done
WFC_TEST_PEER_LIVE=both python3 -Bu tests/peer.py target/release/wfc -v Peer.test_live_concurrent
```

其中 reverse 让连接发起方接收派工。qa 验原问题与一次回复输入。switch 在 accepted 后断开 SSH，经 WSS 收报告，再走中继 ACK 和关闭。both 在同一连接上让两端用相同 scope 和请求号、不同 owner 并发运行，分别确认和清理。

## 5. 逐票接手表

状态只描述已测版本。各票完整要求见 [#83 及关联票](https://github.com/xmxxc/agent-router/issues/83)。尚未逐票验收，保持开放。

| 周期与票号 | 状态和已实现内容 | 下一项验收或缺口 |
|---|---|---|
| P0 [#84](https://github.com/xmxxc/agent-router/issues/84) | 开发中。严格 JSON、JWS、版本和能力匹配、分帧、固定向量 | 跨实现验证字节序列、兼容与拒绝向量，复核后再冻结 |
| P0 [#85](https://github.com/xmxxc/agent-router/issues/85) | 开发中。Ed25519 节点卡、10 分钟 offer、独立授权最长 24 小时、撤销和轮换 | 同库防重复，跨库一次性尚无保证。补丢钥、旧备份和回滚测试 |
| P1 [#86](https://github.com/xmxxc/agent-router/issues/86) | 已实现待验证。OpenSSH 受限命令、主机密钥校验、双向标准流 | 独立主机核验 sshd 生效配置，补 PTY、转发、环境和替代登录路径拒绝用例 |
| P1 [#87](https://github.com/xmxxc/agent-router/issues/87) | 开发中。预检、后台进程、心跳、租约和有界退避 | 补 EOF 后恢复、真实休眠、重启、用户服务安装与停用 |
| P2 [#88](https://github.com/xmxxc/agent-router/issues/88) | 开发中。SQLite 事务、唯一约束、原号收据、每对端每方向 4096 条或 32 MiB 上限 | 已结算历史也占配额。补安全保留、满盘和备份恢复验证 |
| P2 [#89](https://github.com/xmxxc/agent-router/issues/89) | 开发中。逐条扫描未确认项、意图审计、证实未发送后的人工退役 | 补范围同步、依赖乱序、崩溃窗口和已发生副作用的对账 |
| P3 [#90](https://github.com/xmxxc/agent-router/issues/90) | 阻塞于托管 CI。固定工位、摘要报告、退出证据、原号 ACK 在虚拟机跑通 | 优先定位第 1 节，补启动失败映射、多机验证和故障恢复 |
| P3 [#91](https://github.com/xmxxc/agent-router/issues/91) | 开发中。原聊天本地绑定、watch、wake、提交与读回分记 | 补忙时、队列恢复、旧 owner、错误目标和重启去重 |
| P3 [#82](https://github.com/xmxxc/agent-router/issues/82) | 待 Windows 验收。提供 Linux 回程和本地聊天夹具 | Windows 接入及原线程无人工输入续轮见第 7 节 |
| P4 [#92](https://github.com/xmxxc/agent-router/issues/92) | 开发中。复用 R5 本机工位，单连接反向派工和逐项权限 | 补资源与父级约束、运行中撤权竞态和跨范围拒绝 |
| P4 [#93](https://github.com/xmxxc/agent-router/issues/93) | 开发中。双向并发、问答、查询、ACK、定向关闭 | 补接管、完成和关闭竞争、失联恢复及残留检查 |
| P5 [#94](https://github.com/xmxxc/agent-router/issues/94) | 开发中。TLS 1.3、双向证书、叶证书摘要固定、WSS 二进制帧 | 只支持透明 TCP 转发。补代理实测、过期、轮换和吊销策略 |
| P5 [#95](https://github.com/xmxxc/agent-router/issues/95) | 开发中。显式路由列表、网络不可达切换、认证失败停机 | 补双拨、延迟旧连接、多对端共存和策略一致性 |
| P6 [#96](https://github.com/xmxxc/agent-router/issues/96) | 待独立安全复核。签名事件和收据使用 crypto_box sealed box 加密 | 静态收件密钥泄露可能暴露历史密文。补离线轮换、低阶公钥、跨库向量与重放审查 |
| P6 [#97](https://github.com/xmxxc/agent-router/issues/97) | 开发中。两端出站，单库固定一对证书，每侧暂存 256 件、24 小时，测试过重启 | 补恶意密文堵塞、满盘、配额隔离和独立三机部署 |
| P6 [#98](https://github.com/xmxxc/agent-router/issues/98) | 开发中。三路切换、Linux release 构建与运维手册 | 干净安装、升级回滚、签名发行、跨平台联合验证及总控复核 |

## 6. 操作和安全边界

具体 JSON、证书配置、命令顺序和停用流程见 [Linux 部署手册](peer-linux.md)。当前 Linux 入口为 `wfc peer --help`，尚未接入总纲中的 `--node`。各端用不同的 0700 私有 WFC_PEER_HOME，独立 WFC_STATE、凭据和固定策略。先核对指纹，双向配对后由各执行端单独 grant。网络进程与本地 worker 分开，控制端另启 watch。

- SSH 接收端使用专用受限账号、restrict 和 ForceCommand，发端固定 known_hosts。WSS 由一端 listen、另一端 connect。中继 R 运行 relay，A、B 各自 connect，R 不得持有端点解密密钥、工位或派工权。
- 网络 `peerReceived`、宿主领取、聊天 `submitted`、目标 `observed`、业务 `processed` 和关闭证明分别检查。中继暂存和队列读回均不能证明目标会话已处理。本机 status 不领取原消息，ACK 前由执行端按原 dispatch 和 scope 走 WFC wait。
- 拒绝远端传入路径、环境、任意命令、运行时、凭据或转发请求。认证失败不可自动降级。断线不等于任务退出。撤权后检查在途工位的本地清理证据。
- 遇到不确定副作用保留原库及审计。仅有独立证据证明未发生时才可用手册中的 resolve not-sent。不要删除账本、清空租约、复用旧在线身份或通过放宽隔离使测试通过。仅用合成任务与临时凭据，安全复核前勿接生产数据。

## 7. Windows 和总控交接

1. Windows 开发者复用公共协议和账本，适配私有目录权限、连接生命周期、进程隔离及本地 Codex 端点身份验证。保留原有本机路径。对照 [test_chat_fixture](../tests/peer.py) 检查原号类型、scope、owner 代次、目标、clientId 和正文摘要。该用例直接写入合成的解码后事件，并通过本地模拟服务验证重复唤醒只输入一次。
2. #82 准备两个互相隔离的 Desktop 顶层聊天，记录版本和实际线程归属。Windows 经 SSH 派给 Linux，Linux 完成后验证原线程无需用户输入即续轮、另一线程无输入、读回和同号 processed 均可核对。再覆盖忙时、旧 owner、错误目标、断网重启。仅交付脱敏证据。
3. 联合验收使用独立 Linux 主机和第三台中继，再加入 Windows。三路各测正反向派工、丢失 ACK、重复与乱序、崩溃恢复、撤权和清理。检查无额外 worker、无跨工位输入、无明文落入中继。干净环境测试安装、升级、回滚、卸载和历史本机状态兼容。
4. 总控参考 [前次 #83 记录](https://github.com/xmxxc/agent-router/issues/83#issuecomment-7674373119) 和 [#82 接口记录](https://github.com/xmxxc/agent-router/issues/82#issuecomment-7674468406)。每票完成后回填对应 Issue，每周期向 #83 汇总分支、基线、当前 SHA、PR、实测结果、失败原因、安全边界和剩余工作。PR 用 Refs 关联，保留跨平台待验票。由总控安排独立安全复核和最终合并。
