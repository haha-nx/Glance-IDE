# Glance IDE — Issues 规范

> 适用范围：`haha-nx/Glance-IDE` 仓库的全部 GitHub Issues（缺陷反馈、功能建议、性能优化、文档改进与使用排障）。
> 工程实现与 UI 规范请参阅 **[开发规范.md](开发规范.md)**；项目架构与现状请参阅 **[Handoff.md](Handoff.md)**。

---

## 一、基本原则

1. **先搜后提**：新建 Issue 前请先在 [Issues 列表](https://github.com/haha-nx/Glance-IDE/issues?q=is%3Aissue) 中按关键词（含已关闭 Issue）搜索，避免重复提交；若已有同类 Issue，请在其下方补充复现环境或使用场景。
2. **一事一单（One Issue, One Topic）**：每条 Issue 只聚焦一个明确缺陷或一项独立需求，便于分诊、排期、代码评审与关联关闭。
3. **基于最新版本验证**：提交 Bug 前建议先对照 [CHANGELOG.md](../CHANGELOG.md) 确认该问题是否已在最新版本修复。
4. **敏感信息脱敏红线**：Glance IDE 涉及 SSH 连接、密钥、X11 Cookie 与本地文件系统路径。提交日志或截图前，**严禁包含**：
   - SSH 明文密码、私钥文件内容、私钥口令（Passphrase）；
   - 完整的 `.Xauthority` / `MIT-MAGIC-COOKIE-1` 认证密钥；
   - 未脱敏的公司内网公网 IP、域名或私有代码片段（可用 `<HOST>`、`<USER>`、`<PATH>` 替代）。
5. **安全漏洞私密上报**：涉及 SSH Host Key 校验绕过、凭据泄露、路径穿越、X11 越权访问或自动更新校验绕过等安全漏洞，**请勿公开创建 Issue**，请通过 GitHub 仓库的 **Security → Report a vulnerability（Private Vulnerability Reporting）** 私密提交。

---

## 二、Issue 分类与标题规范

所有 Issue 标题统一采用 **`[类型] 模块或场景：简明摘要`** 格式，控制在 **15–50 字** 以内，一眼能看出“在哪里发生了什么”。

| 类型 | 标题前缀 | 适用场景 | 自动/对应标签 |
|---|---|---|---|
| 缺陷反馈 | `[Bug]` | 功能异常、崩溃、界面错位、跨平台兼容性错误、回归问题 | `bug` |
| 功能建议 | `[Feature]` | 新功能提案、交互体验增强、工作流扩展 | `enhancement` |
| 性能优化 | `[Perf]` | 启动耗时、大仓库检索、SFTP 传输、X11 转发延迟或内存占用优化 | `perf` |
| 文档改进 | `[Docs]` | README、开发规范、更新日志、排障指引缺失或有误 | `documentation` |
| 咨询排障 | `[Question]` | 环境配置（如 macOS XQuartz、WSL、远端 `sshd`/LSP 配置）与使用疑问 | `question` |

### 标题正反例

- 推荐：
  - `[Bug] Windows 下 X11 转发连接自定义 localhost:0 地址超时`
  - `[Bug] macOS 浅色主题下终端右键菜单分隔线对比度过低`
  - `[Feature] 远程连接列表支持按分组折叠管理设备`
  - `[Perf] 大型 C++ 仓库全局搜索在含大量构建产物时内存偏高`
- 避免：
  - `连接不上`（缺少平台、场景和现象）
  - `发现几个问题和建议`（多问题混杂，无法追踪关闭）
  - `救命，打开报错了`（无有效摘要信息）

---

## 三、内容填写与日志收集指引

仓库已在 `.github/ISSUE_TEMPLATE/` 配置结构化表单模板，新建 Issue 时请选择对应模板并如实填写：

### 3.1 Bug 反馈必填项

1. **基础环境**：
   - Glance IDE 版本（可在「设置 → 关于」查看，如 `v0.2.0`）；
   - 本机操作系统与架构（如 `Windows 11 24H2 x64`、`macOS 15.2 arm64`）；
   - 远端/目标环境（如 `本机`、`WSL2 Ubuntu 24.04`、`Raspberry Pi 5 / Debian 12 / OpenSSH 9.2`）。
2. **影响模块**：从模块列表中选择最贴近的一项（如 SSH / X11 / 终端 / 资源管理器与 SFTP / 编辑器与 LSP / Git / 局域网发现 / WSL / 更新器 / 界面与主题）。
3. **最小复现步骤**：按 `1. → 2. → 3.` 写清触发路径，能稳定复现还是偶发。
4. **预期行为 vs 实际行为**：明确写出期望结果与实际表现（含完整报错弹窗或 Toast 文案）。
5. **日志与截图**：涉及连接、传输、X11、LSP、更新或崩溃问题，请附相关日志片段（脱敏后）。

### 3.2 应用日志位置与调试模式

Glance IDE 会自动写入滚动日志文件（单份上限 `2 MiB`，保留 `glance.log`、`glance.log.1`、`glance.log.2`）：

| 平台 | 日志文件路径 |
|---|---|
| Windows | `%LOCALAPPDATA%\com.glance.ide\logs\glance.log` |
| macOS | `~/Library/Logs/com.glance.ide/glance.log` |
| Linux | `~/.local/share/com.glance.ide/logs/glance.log`（或 `$XDG_DATA_HOME/com.glance.ide/logs/glance.log`） |

若默认 `INFO` 级别日志信息不足，可在启动前设置环境变量 `GLANCE_LOG=debug`（或 `trace`）复现后再截取相关时间段日志：

```powershell
# Windows PowerShell
$env:GLANCE_LOG = "debug"
& "D:\Program Files\Glance IDE\glance-ide.exe"
```

```bash
# macOS
GLANCE_LOG=debug open -a "Glance IDE"
```

### 3.3 Feature 功能建议必填项

1. **使用场景与痛点**：你在什么具体开发流程中遇到不便，当前如何绕过。
2. **期望方案**：描述期望的界面入口、交互行为或配置方式（附草图更佳）。
3. **架构与红线自查**：说明该需求是否符合 Glance IDE 的核心原则（参见 [开发规范.md](开发规范.md) §二）：
   - **100% 离线可用**（不引入云账号、在线 CDN 或外部遥测服务）；
   - **不弱化安全基线**（不绕过 SSH Host Key 校验、不落盘明文凭据、不开放无鉴权 X11）。

---

## 四、标签（Labels）体系规范

为避免标签膨胀，维护者按 **类型 / 优先级 / 模块 / 平台 / 状态** 五个正交维度进行标注（一条 Issue 通常打 1 个类型 + 1 个模块 + 1 个优先级 + 对应平台标签）：

### 4.1 类型（Type）

| 标签 | 含义 |
|---|---|
| `bug` | 确认或待确认的代码/功能缺陷 |
| `enhancement` | 新功能需求或体验改进 |
| `perf` | 性能、延迟与资源占用优化 |
| `documentation` | 文档与说明更新 |
| `question` | 使用咨询与环境排障 |

### 4.2 优先级（Priority）

| 标签 | 判定标准 | 处理预期 |
|---|---|---|
| `P0: critical` | 数据丢失、安全红线问题、启动即崩溃、核心 SSH/编辑流程完全不可用 | 最高优先，立即排查并视情况发补丁版本 |
| `P1: high` | 主要功能显著受损但存在临时替代路径，或高频交互缺陷 | 纳入下一版本计划优先处理 |
| `P2: medium` | 常规缺陷、局部 UI 瑕疵、常用功能增强 | 按版本迭代节奏排期 |
| `P3: low` | 边缘场景优化、长期规划、锦上添花类建议 | 收集反馈后择机实现 |

### 4.3 模块（Area）

| 标签 | 覆盖范围 |
|---|---|
| `area: ssh` | SSH 握手、Host Key 设备池、凭据库、断线重连 |
| `area: x11` | X11 图形转发、Windows 托管 VcXsrv、macOS XQuartz |
| `area: terminal` | 本机 / SSH / WSL 终端、分屏、xterm.js、远程任务执行 |
| `area: explorer/sftp` | 资源管理器文件树、`remote://`/`wsl://` URI、并发 SFTP 传输与拖拽 |
| `area: editor/lsp` | Monaco 编辑器、标签分屏、Markdown、全局搜索、远程 LSP |
| `area: git` | Git 更改、提交图谱、Diff、分支与 Worktrees |
| `area: discovery` | 局域网网卡识别、网段探测与 SSH 扫描 |
| `area: wsl` | Windows WSL 发行版发现、工作区映射与终端 |
| `area: updater` | 版本检测、下载校验（SHA-256）与原地/静默更新 |
| `area: ui/theme` | 标题栏、设置页、四套主题、右键菜单、多窗口隔离 |
| `area: ci/build` | GitHub Actions CI、双端打包、签名与依赖构建 |

### 4.4 平台与状态（OS & Status）

- **平台**：`os: windows`、`os: macos`、`os: linux`
- **状态**：
  - `status: needs-triage`：新提交，待维护者分诊确认
  - `status: needs-repro`：信息不足或无法复现，等待提交者补充日志/步骤
  - `status: in-progress`：已认领并正在开发/修复中
  - `good first issue` / `help wanted`：适合社区贡献者认领
  - `duplicate` / `wontfix` / `invalid`：重复、不做计划或无效关闭

---

## 五、生命周期与分诊流转

```text
新建 Issue (status: needs-triage)
   │
   ├─► 信息不足 ──► 标注 status: needs-repro ──► 14 天无回复则说明后关闭（补充信息可随时重开）
   ├─► 重复 / 违背红线 / 非本仓库问题 ──► 标注 duplicate / wontfix / invalid 并说明理由关闭
   └─► 确认有效 ──► 移除 needs-triage，补齐 area / os / P0–P3 标签
                     │
                     ▼
              认领开发 (status: in-progress)
                     │
                     ▼
              PR 关联修复并完成三端 CI + 验证
                     │
                     ▼
              合并自动关闭，并在下个版本写入 CHANGELOG.md
```

### 分诊与关闭约定

1. **分诊确认**：维护者确认问题后移除 `status: needs-triage`，补全模块、平台与优先级标签；若明确不做（例如违背离线原则或超出 IDE 定位），须在关闭前给出简洁清晰的原因。
2. **等待补充（`status: needs-repro`）**：若缺少版本号、复现步骤或关键日志，维护者列出所需补充项；若 **14 天**内无进一步回复将关闭归档，提交者后续补充完整信息后可随时重新打开（Reopen）。
3. **验证关闭**：Bug 修复合并后自动关闭 Issue；若提交者在对应发包版本中确认问题仍未解决，请直接在该 Issue 下附新版本日志回复以便重新跟进。

---

## 六、与 Commit / PR / Release 的联动

1. **PR 自动关单**：在 PR 正文或 Commit Message 中使用 GitHub 关键字关联对应 Issue：
   - 完全解决：`Fixes #123` 或 `Closes #123`
   - 仅部分推进或引用讨论：`Refs #123`
2. **修复类 PR 自检**：
   - 关闭 Bug 类 Issue 前，应尽可能在 `cargo test --lib` 或前端校验中补充回归测试，防止同问题再次回退；
   - 满足 [开发规范.md](开发规范.md) §7.1 的基线检查（`npm run check`、`cargo test --lib`、`cargo check --tests`、`cargo clippy --all-targets`）。
3. **发包归档**：重要 Bug 修复与功能需求在发包前统一汇总至 [CHANGELOG.md](../CHANGELOG.md) 对应 `## vX.Y.Z` 章节（可附 `(#123)` 索引），便于用户升级查阅。
