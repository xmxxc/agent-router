# 从竞品实现提取回归用例

以下链接固定到本次查看的提交。先用本仓公开入口复现对应问题，再决定是否改动实现。没有引入第三方源码。

| 来源 | 值得参考的处理 | WFC 要验证的问题 |
|---|---|---|
| [T3 Code 的 Codex 适配器](https://github.com/pingdotgg/t3code/blob/2b9b62d/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L10231-L10276) | 通过 App Server 持有原生线程身份 | 重启后能否按原 ID 继续，目录不同会否拒绝 |
| [Orca 目录信任](https://github.com/stablyai/orca/blob/9c07985/src/main/codex/trust/project-trust/codex-project-trust-transaction.ts) · [Codex ACP 会话设置](https://github.com/agentclientprotocol/codex-acp/blob/17f3656/src/CodexConfigOverride.ts#L33-L73) | 前者管理持久信任记录，后者可给未决目录加会话级默认值 | WFC 只沿用宿主原有信任时，注册工作树能否加载项目配置，普通目录能否保持隔离 |
| [Orca 唤醒记录](https://github.com/stablyai/orca/blob/9c07985/src/main/runtime/orchestration/db/messages/mail-wake-attempt-store.ts) | 为休眠目标登记正在进行的唤醒 | 三个 Worker 同时完成会不会启动三次处理 |
| [Orca 退出处理](https://github.com/stablyai/orca/blob/9c07985/src/main/runtime/orchestration/workers/lifecycle/worker-exit-settlement.ts) | 分辨终端退出、Agent 结束与重启 | 同一进程结束是否重复报错 |
| [T3 Code 提问](https://github.com/pingdotgg/t3code/blob/2b9b62d/apps/server/src/orchestration-v2/DelegatedTaskQuestionReactor.ts) | 用问题身份定位待唤醒消息，取消失效请求 | 已经回答的问题是否又触发一轮 |
| [T3 Code 完成投递](https://github.com/pingdotgg/t3code/blob/2b9b62d/apps/server/src/orchestration-v2/Orchestrator.ts) | 关联父执行轮次、待交付子任务及消息 | 旧轮次事件能否误触发新任务 |
| [acpx 会话恢复](https://github.com/openclaw/acpx/blob/8abf89b/src/runtime/engine/manager.ts) | 按宿主能力选择 resume 或 load | 不支持恢复时会不会偷偷创建新对话 |

Orca 和 T3 Code 掌握自己的聊天运行环境。WFC 对外部 Desktop 的控制能力需单独验证。ACP 能恢复会话也不能证明它会出现在原生历史列表。
