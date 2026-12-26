# 分流标签

| 默认角色与同名标签 | 含义 |
|---|---|
| needs-triage | 维护者判断范围 |
| needs-info | 缺复现信息或环境证据 |
| ready-for-agent | 规格明确、前置完成，可独立实施 |
| ready-for-human | 需要人工操作或真实桌面验证 |
| wontfix | 明确决定不做 |

wfc-native 标记当前路线。legacy-review 为历史验收资料，核对证据后逐票处理。parked 表示暂停，可恢复。等待依赖时不加 ready 标签。前置关闭后按剩余验收条件分流下一张票。
