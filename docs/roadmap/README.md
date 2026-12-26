# WFC 开发路线

从 [#100](https://github.com/xmxxc/agent-router/issues/100) 接手。先做两件能独立验证的事。[#101](https://github.com/xmxxc/agent-router/issues/101) 在普通权限的真实桌面验证原聊天能否自动续轮。[#102](https://github.com/xmxxc/agent-router/issues/102) 让 Windows 能启动并找回 OpenCode 原生会话。两条路径汇合后再做 [#103](https://github.com/xmxxc/agent-router/issues/103)。

| 阶段 | 可观察的结果 | 工单 |
|---|---|---|
| [一 · 单机](01.md) | 在 Desktop 派工，回到 OpenCode 找到原聊天 | [#101](https://github.com/xmxxc/agent-router/issues/101) [#102](https://github.com/xmxxc/agent-router/issues/102) [#103](https://github.com/xmxxc/agent-router/issues/103) |
| [二 · 唤醒](02.md) | 提问能回答，停止有交代，重复事件不刷屏 | [#104](https://github.com/xmxxc/agent-router/issues/104) [#105](https://github.com/xmxxc/agent-router/issues/105) [#106](https://github.com/xmxxc/agent-router/issues/106) |
| [三 · 日常使用](03.md) | 加入 Claude Code，实测能否减少人工干预 | [#107](https://github.com/xmxxc/agent-router/issues/107) [#108](https://github.com/xmxxc/agent-router/issues/108) [#109](https://github.com/xmxxc/agent-router/issues/109) |
| [四 · SSH，暂停](04.md) | 在 Linux 完成，回到原 Windows 聊天 | [#110](https://github.com/xmxxc/agent-router/issues/110) |

## 下次只有半小时

1. 在本仓执行 `gh issue view 100` 和 `gh issue list --label wfc-native --label ready-for-agent`。桌面测试另查 ready-for-human。
2. 读子票及评论，只复现一个失败或打通一个验收步骤。用 `git status -sb` 和 `wfc --version` 区分检出代码与安装包。
3. 在票中记录“本次验证、证据、下一步、仍未验证”，留下可复跑的命令。只有现场证据才算真实唤醒。

## 基线与资料

规格基于 [R5 预发布版](https://github.com/xmxxc/agent-router/releases/tag/v0.1.0-r5.1) 的 ea264aad。当前文档分支保留该代码。main 与安装包可能不同。[PR #99](https://github.com/xmxxc/agent-router/pull/99) 留作实验参考。旧验收记录按 legacy-review 查，暂停方向按 parked 查。阶段规格描述目标，已发布用法见 [README](../../README.md)。

- [范围决策](../adr/0001-native-conversations.md) · [术语](../../GLOSSARY.md) · [项目技能](../../.agents/skills/wfc/SKILL.md)
- [竞品实现与可复用的测试思路](references.md)

每次验收记录系统、宿主及 WFC 版本、启动方式、测试标记、事件顺序、期望、实际值与结论。用别名代替真实线程 ID，禁止贴真实会话、令牌和私人目录。
