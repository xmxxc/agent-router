# SSH 原型的本机断线演练

[实验 #119](https://github.com/xmxxc/agent-router/issues/119) 复用了 [草稿 #99](https://github.com/xmxxc/agent-router/pull/99) 的 Linux 原型。在一台机器上经回环地址执行，验证同一份工作能否断线续收。正常测试和修补后的故障测试都通过了。开发分支只存测试和[供旧版使用的小补丁](peer-claim-v1.patch)，没有启用跨机产品。

## 旧版首次派工为什么会失败

[原交接](https://github.com/xmxxc/agent-router/blob/d0c0f45/docs/linux-peer-handoff.md) 在接收端第一次 `process` 收到 `host_refused_or_uncertain`。这表示调用宿主的命令未成功，单凭它无法判断 Worker 有没有启动。不要重派，也不要换一个请求号试同一份工作。应核对接收端的原始派工、回执和清理证据。测试用全新临时任务，每次只打印允许公开的状态词。

在本机四种独立的隔离条件下都复现了同一句报错。SSH 已握手，接收端的事件状态为 `uncertain`，对应本地派工为 `definitely-not-sent` 和 `not_started`。只有接收端的记录能进一步区分原因。

| 运行条件 | 本地 create.category | 测试诊断 |
|---|---|---|
| 临时普通目录无法提供进程组委派 | bundled_delegation_unavailable | preflight |
| 缺少受信的隔离程序 | workstation_unsupported | missing_bwrap |
| 系统目录中包含额外挂载 | workstation_denied | nested_mount |
| 启动进程看不到所需的隔离环境 | workstation_startup_rejected | mount_not_ready |

这些是本机的失败证据。历史 Ubuntu CI 缺少相应的本地派工记录，仍无法判定当时的具体原因。保留隔离和身份校验，在具备条件的机器上运行。不要关闭宿主的防护去绕过报错。

## 断线和消息领取

[复跑脚本](../../tests/peer_ssh_recovery.py) 使用临时 SSH 密钥和限定为 `peer serve --stdio` 的命令，只监听 `127.0.0.1`。临时工位用本地脚本模拟 Codex。该脚本只在隔离目录写启动标记、产生一份合成报告并等待清理，没有模型登录。

1. 两次发出同一请求，接收端只接受一次。Worker 启动后断开连接，再允许它完成。
2. 离线领取完成回执，检查报告快照。换成错误的已知主机密钥时，连接失败，报告仍在本地排队。恢复原信任后重连，核对派工、尝试、轮次、原消息号和报告内容。
3. 收到报告后再次断开。离线按同号确认两次，只生成一条确认。恢复后两端核对原号 `processed`。关闭工位，检查仅一个派工、一次执行、没有待投事件，进程清理已确认。

另有一个独立于首次启动失败的问题。旧版 `collect` 先尝试无等待领取，再查历史。若领取时消息锁正忙或报告恰好在两步之间到达，历史里会出现还没领取的 `unsent` 报告。旧版会把它加入对端的发送队列。加 `--busy-inbox` 会在临时收件箱上持锁，稳定复现这个窗口。补丁要求新增转发必须是本地已领取且未撤回的原消息。释放锁后再次领取，仍用原派工和报告。

## 在 Linux 复跑

使用有可写主目录的普通用户、受信的 `/usr/bin/bwrap`、OpenSSH 客户端和 `/usr/sbin/sshd`。需要可用的用户命名空间及已有的 systemd 用户管理器或专用的已委派 cgroup v2。只在专供测试的环境中执行。用户名、主目录和原型程序路径使用简单 ASCII 字符且不含空格。脚本不安装软件、不改登录配置，临时目录位于本用户主目录。清理不明时报告 `private_fixture_retained`，在本机核对后处理。

从当前开发分支的仓库根目录起步。在另一份干净检出中按[原构建说明](https://github.com/xmxxc/agent-router/blob/d0c0f45/docs/linux-peer-handoff.md)准备固定依赖和编译器。设置 `OLD` 指向这份实验检出。以下命令只给该检出应用补丁。

```bash
set -eu
umask 077
lab="$PWD"
cd "${OLD:?set OLD to the separate prototype checkout}"
test "$(git rev-parse HEAD)" = 8fe5d6795cbb64bd6d7fc199994409e5ccf66502
test -z "$(git status --porcelain)"
sha256sum --check --strict vendor/INPUTS.sha256
WFC_BUILD_ID="$(git rev-parse HEAD)" cargo build --release --locked --bin wfc
bin="$(realpath "${CARGO_TARGET_DIR:-target}/release/wfc")"
testfile="$lab/tests/peer_ssh_recovery.py"

# 仅这次调用故意指向一个空的普通目录，验证接收端会在启动 Worker 前拒绝。
empty=$(mktemp -d)
if denial=$(WFC_BUNDLED_CGROUP_ROOT="$empty" python3 -I "$testfile" "$bin" 2>&1); then
    rmdir "$empty"
    exit 1
fi
rmdir "$empty"
printf '%s\n' "$denial"
printf '%s\n' "$denial" | grep -Fx 'FAIL host_refused_or_uncertain'
printf '%s\n' "$denial" | grep -F 'create.result=definitely-not-sent create.category=bundled_delegation_unavailable worker.state=not_started'

# 恢复调用者原有的委派条件，使用新的合成任务。
python3 -I "$testfile" "$bin"
# 旧版预期仅在锁竞争时报告 unclaimed_report_queued。
if failure=$(python3 -I "$testfile" "$bin" --busy-inbox 2>&1); then exit 1; fi
printf '%s\n' "$failure"
printf '%s\n' "$failure" | grep -Fx 'FAIL unclaimed_report_queued'
git apply --check "$lab/docs/roadmap/peer-claim-v1.patch"
git apply "$lab/docs/roadmap/peer-claim-v1.patch"
sha256sum --check --strict vendor/INPUTS.sha256
WFC_BUILD_ID=8fe5d67-claim-v1 cargo build --release --locked --bin wfc
cargo test --release --locked -p wfc-peer
python3 -I "$testfile" "$bin"
python3 -I "$testfile" "$bin" --busy-inbox
```

若旧版报的是环境错误，先核对工位，不把任何非零退出都当成复现。使用显式 cgroup 委派时，调用进程本身也要处于允许迁移进程的用户服务子树。本次在同一个已委派用户服务下创建独立空子组，设置 `WFC_BUNDLED_CGROUP_ROOT`，通过 `systemd-run --user --scope --quiet` 运行 Python。测试后验空并移除测试子组。

## 实测边界

2026-12-27，WSL2 Ubuntu 22.04.5 x86_64，Rust 1.96.1，Zig 0.16.0，Python 3.10.12，OpenSSH 8.9p1，bubblewrap 0.6.1，WFC 0.1.0 release。测试依赖只在临时挂载命名空间可见，测试以普通用户运行。原型和补丁版均通过 191 项输入校验与 6 项 peer 单元测试。

| 二进制 | SHA-256 | 结果 |
|---|---|---|
| 8fe5d67 原版 | `b0bcb64a653a346bf21afa1f87c2e21616df4689d95c5944721c563e7edabf95` | 正常断线通过，锁竞争时错误入队 |
| 8fe5d67-claim-v1 | `3f32e1d3ab3468c4331557600e301908e35078e148f71c63c33f41b915c0428a` | 正常断线通过，锁竞争独立复跑两次通过 |

成功标记为 `disconnects=2 host_key=rejected dispatches=1 workers=1 snapshot=verified original_message=processed closed cleanup=confirmed`。临时 SSH 监听和测试进程均已退出，测试目录已清理。未验证 Windows 到独立 Linux 设备、真实模型、远端原生聊天、真实 Desktop 自动续轮和整机断电。[第四阶段 #110](https://github.com/xmxxc/agent-router/issues/110) 仍等日常使用结论。
