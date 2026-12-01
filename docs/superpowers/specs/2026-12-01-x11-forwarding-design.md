# Glance IDE SSH X11 转发设计规格

> 日期：2026-12-01  
> 适用范围：`Glance-IDE`（Tauri 2 + Rust 后端 + React 前端，支持 Windows 与 macOS）

---

## 一、目标与范围

为 Glance IDE 增加开箱即用的 SSH X11 图形转发能力，使开发者在连接远程 Linux / 嵌入式设备（如 ROS / RViz2、OpenCV 调试窗口、`xeyes` 等 GUI 工具）时，可直接将远端 GUI 窗口显示到本机桌面，无需额外配置外部 SSH 客户端或手动安装配置复杂的 X Server 转发链路。

### 已确认设计边界
1. **本地 X Server 方案**：
   - **Windows**：在 GitHub Actions 发布打包阶段自动下载并校验固定版本 VcXsrv 精简运行文件打入安装包（不把二进制提交进 Git 仓库）；提供一键本地准备脚本供开发期使用，并支持回退使用本机已安装的 VcXsrv 或已有监听端口。
   - **macOS**：直接对接本机 XQuartz（优先复用 launchd Unix Socket，兼容 TCP 监听）。
2. **开关与配置粒度**：
   - 采用**全局统一 X11 转发开关**（**默认开启**）+ **全局本地 X Server 地址配置**（默认留空，留空即走自动托管/自动探测），统一作用于所有 SSH 会话，不增加逐条 Connection Profile 配置复杂度。
3. **生效范围**：
   - 同时覆盖 **交互式 SSH 终端**（`open_pty`）与 **远程任务执行**（`run_exec`）。
4. **生命周期管理**：
   - 打开 SSH 终端或运行远程任务且全局 X11 开关开启时，按需自动启动 Windows 托管 VcXsrv；
   - 用户关闭全局 X11 开关或退出 Glance IDE（含进程意外崩溃）时，自动停止托管的 VcXsrv 进程并清理临时 `.Xauthority` 文件；不干涉或关闭用户外部自行启动的 X Server / XQuartz。

---

## 二、整体架构与模块边界

严格遵循 [开发规范.md](../../开发规范.md) §1.1 的分层约束：
- `commands/` 仅保留极薄的 IPC 参数校验与服务转发；
- 协议解析、本地 X Server 探测/托管与转发桥接全部封装在领域层 `src-tauri/src/app_services/x11/` 与传输层 `src-tauri/src/ssh/`；
- 前端组件只通过 `src/services/x11.ts` 与 `src/stores/settings.ts` 同 Rust 通信，不直接拼接底层细节。

### 2.1 数据流概览

```text
[Settings UI / App 启动]
   │ settingsStore.hydrate() / update()
   ▼ (invoke: x11_set_config)
[Rust AppState.x11: Arc<X11Manager>]
   │
   ├─► 终端打开 (terminal.rs::open_pty) / 远程任务 (terminal.rs::run_exec)
   │     1. 若 enabled=true，调用 X11Manager::prepare_for_session(session_id, resource_dir)
   │        - 解析或按需拉起本地 X Server → 获得 X11Target (TCP / UnixSocket) + real_cookie
   │        - 为当前 SSH 会话生成或复用 16 字节强随机 spoofed_cookie
   │        - 注册进 X11ForwardRegistry (session_id → X11SessionRoute)
   │     2. 调用 russh channel.request_x11(true, false, "MIT-MAGIC-COOKIE-1", &spoofed_hex, 0)
   │        - 若失败，记录日志并通过事件/状态提示非阻塞告警，继续打开 shell / exec
   │
   └─► 远端 SSH 程序连接 $DISPLAY → sshd 发起 `x11` 反向通道
         ▼
       [ssh/client.rs ClientHandler::server_channel_open_x11]
         1. 查询 X11ForwardRegistry 中当前会话是否激活 X11 route
            - 未激活 → reply.reject(AdministrativelyProhibited)
         2. 激活 → reply.accept() + tokio::spawn 异步桥接任务
         3. 读取远端首个 X11 Connection Setup 包（大端 'B' / 小端 'l'）
         4. 验证包内 MIT-MAGIC-COOKIE-1 与 spoofed_cookie 完全一致（恒定时间对比）
         5. 重写认证段为本地 X11Target 的 real_cookie（若外部服务器无需鉴权则重写为空认证）
         6. 建立本地 TCP / UnixSocket 连接，写出重写后的首包 + 余量字节，启动 copy_bidirectional
```

### 2.2 新增与变更模块清单

#### Rust 后端
1. **`src-tauri/src/app_services/x11/mod.rs`**（领域总入口）
   - 核心数据结构：
     - `X11Config`：`enabled: bool`、`display_address: String`
     - `X11Mode`：`ManagedVcXsrv` | `External` | `Disabled` | `Unavailable`
     - `X11StatusDto`（camelCase 序列化给前端）：`enabled: bool`、`running: bool`、`mode: String`、`resolvedDisplay: Option<String>`、`message: String`
     - `X11Target`：本地连接目标（`Tcp(SocketAddr)` 或 `#[cfg(unix)] Unix(PathBuf)`）+ `real_cookie: Option<[u8; 16]>` + `display_label: String`
     - `X11SessionRoute`：保存该会话的 `spoofed_cookie: [u8; 16]` 与当前有效 `X11Target` 快照
   - 核心服务 `X11Manager`：
     - 持有配置互斥锁、当前托管进程句柄 `Option<ManagedXServer>`、资源目录 `Option<PathBuf>` 与 `X11ForwardRegistry`（按 `session_id` 关联）。
     - `set_config(enabled, display_address)`：更新全局配置；当 `enabled` 变为 `false` 或切换为非空自定义 `display_address` 时，停止托管 VcXsrv 并清除所有已注册会话路由中的活动允许标记。
     - `prepare_for_session(session_id) -> Result<String, String>`：返回 32 位小写十六进制 `spoofed_cookie` 字符串供 `request_x11` 使用；内部使用 `Uuid::new_v4()` 配合 `sha2::Sha256` 加盐派生 128-bit 强随机 Cookie，无需引入新加密依赖。
     - `get_status() -> X11StatusDto`：只读探测（或检查现有托管进程与本地可达性），绝不在用户仅查看设置页时强行弹窗报错。
     - `shutdown()`：终止托管进程并删除临时 `.Xauthority` 文件。

2. **`src-tauri/src/app_services/x11/protocol.rs`**（纯函数协议与 `.Xauthority` 编解码）
   - **X11 Connection Setup 解析与 Cookie 重写**：
     - 根据首字节识别字节序：`0x42 ('B')` 为大端，`0x6c ('l')` 为小端；其余字节判为非法握手立即断开。
     - 读取固定 12 字节头部：`byte_order(1) + pad(1) + proto_major(2) + proto_minor(2) + auth_name_len(2) + auth_data_len(2) + pad(2)`。
     - 计算 4 字节对齐填充：`pad4(n) = (4 - (n % 4)) % 4`。
     - 完整读取 `12 + auth_name_len + pad4(auth_name_len) + auth_data_len + pad4(auth_data_len)`（设置上限 4096 字节防止恶意超大头内存耗尽）。
     - 核对协议名是否为 `"MIT-MAGIC-COOKIE-1"` 且 `auth_data` 与期望的 16 字节 `spoofed_cookie` 一致；不一致则拒绝连接。
     - 重新编码握手包认证段：
       - 若本地目标需要 `real_cookie`：写入 `"MIT-MAGIC-COOKIE-1"` + 16 字节 `real_cookie`（含对应对齐填充与字节序长度字段）；
       - 若外部本地服务器无鉴权信息（`real_cookie` 为 `None`）：将 `auth_name_len` 与 `auth_data_len` 均重写为 `0`。
     - 将重写后的头部字节与缓冲区内多余的预读字节拼接返回，无缝交给后续双向流转发。
   - **`.Xauthority` 二进制编解码**：
     - 实现标准 X11 `.Xauthority` 记录读写：每条记录按大端编排 `family(u16) + addr_len(u16) + addr + num_len(u16) + num + name_len(u16) + name + data_len(u16) + data`。
     - 写入函数（Windows 托管 VcXsrv 用）：同时写入 `FamilyInternet(0)`（地址 `127.0.0.1`，显示号 `display_str`）与 `FamilyWild(65535)` 两条记录，确保 `vcxsrv.exe` 在本地 loopback 握手校验通过。
     - 读取查找函数（macOS XQuartz / 外部 server 用）：解析 `~/.Xauthority`（或 `$XAUTHORITY`），按显示号匹配 `FamilyLocal(256)` / `FamilyInternet(0)` / `FamilyWild(65535)` 的 `MIT-MAGIC-COOKIE-1` 16 字节密钥。

3. **`src-tauri/src/app_services/x11/server.rs`**（目标解析与跨平台本地 X Server 管理）
   - **自定义地址解析（`parse_x11_address`）**：
     - `host:port`（如 `127.0.0.1:6000`、`127.0.0.1:6010`）→ 当端口 `>= 6000` 时直接连接 TCP `host:port`；
     - `host:display[.screen]`（如 `localhost:0`、`127.0.0.1:1.0`，数字 `< 6000`）→ 连接 TCP `host:(6000 + display)`；
     - `:display[.screen]`（如 `:0`、`:10.0`）→ macOS 优先解析为 `/tmp/.X11-unix/X<display>`（若存在则 Unix Socket，否则回退 `127.0.0.1:(6000 + display)`）；Windows 解析为 `127.0.0.1:(6000 + display)`；
     - `/...`（macOS Unix Socket 绝对路径，兼容 launchd 路径如 `/private/tmp/com.apple.launchd.xxx/org.xquartz:0`）→ 直接验证并连接 Unix Domain Socket。
   - **Windows 自动托管模式**：
     - 若配置地址为空，查找 `vcxsrv.exe`：
       1. Tauri 安装包资源目录 `<resource_dir>/vcxsrv/vcxsrv.exe`
       2. 开发环境本地目录 `src-tauri/resources/vcxsrv/vcxsrv.exe`
       3. 本机常见安装目录 `C:\Program Files\VcXsrv\vcxsrv.exe`、`C:\Program Files (x86)\VcXsrv\vcxsrv.exe`
     - 若未找到可执行文件但 `127.0.0.1:6000` 已有用户自启 X Server 在监听，则自动复用 `127.0.0.1:6000`；否则返回明确提示。
     - 启动托管 `vcxsrv.exe` 流程：
       1. 从端口 `6010..=6099` 顺序绑定测试，挑选一个空闲 TCP 端口，换算出显示号 `N = port - 6000`（`:10`–`:99`），避免与本机常规 `:0` 占用冲突；
       2. 在应用临时目录生成 `glance-xauth-<pid>-<display>` 并写入随机 16 字节 `real_cookie`；
       3. 使用 `tokio::process::Command`（不弹出额外控制台窗口）执行：  
          `vcxsrv.exe :<N> -multiwindow -clipboard -wgl -noreset -silent-dup-error -auth <xauth_path>`  
          > 说明：默认不添加 `-ac`，强制启用 `-auth` 鉴权，只允许持有临时 Cookie 的 Glance IDE 转发流连接。
       4. 在 Windows 上通过 `kernel32` 最小化 Win32 FFI 创建匿名 Job Object，设置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 并将刚拉起的 `vcxsrv.exe` 进程句柄加入该 Job（`AssignProcessToJobObject`），保障 Glance IDE 崩溃或被任务管理器强杀时由操作系统内核同步回收 `vcxsrv.exe`；
       5. 轮询探测 `127.0.0.1:<6000+N>`（总超时 5 秒，每 100ms 一次），就绪即返回 `X11Target`。若期间子进程提前退出则立即停止等待并回收临时 `.Xauthority`。
   - **macOS 自动探测模式**：
     - 探测顺序：环境变量 `DISPLAY` 解析（支持 XQuartz 自动拉起的 launchd socket）→ `/tmp/.X11-unix/X0` → `127.0.0.1:6000`；
     - 从 `$XAUTHORITY` 或 `~/.Xauthority` 匹配对应显示号的真实 Cookie；
     - 若均未连通且未发现 `/Applications/Utilities/XQuartz.app`，返回提示「未检测到运行中的 XQuartz，请先安装或启动 XQuartz」。

4. **`src-tauri/src/ssh/client.rs`**（SSH 协议集成）
   - 在 `connect_and_auth` 建立连接前由调用方传入 `session_id` 与 `Arc<X11ForwardRegistry>`，挂载至 `ClientHandler`。
   - 实现 `russh::client::Handler::server_channel_open_x11`：
     - 从 `X11ForwardRegistry` 查找当前 `session_id` 的路由许可（需存在有效 route 且当前全局 X11 允许接入）；
     - 若不允许：调用 `reply.reject(russh::ChannelOpenFailure::AdministrativelyProhibited, ...).await`，返回 `Ok(())`；
     - 若允许：调用 `reply.accept().await`，随后 `tokio::spawn` 转发协程对 `channel.into_stream()` 执行首包 Cookie 验证替换 + 本地 `X11Target` 连接 + `tokio::io::copy_bidirectional`。
   - 注：`server_channel_open_x11` 必须立即返回而不能阻塞在 I/O 上，否则会卡住整个 `russh` 会话读循环（包括 SFTP 和 PTY）。

5. **`src-tauri/src/app_services/ssh_sessions.rs` & `src-tauri/src/app_services/terminal.rs`**
   - `commands/ssh.rs` 建立 SSH 会话时预先生成 `session_id` 并将其传入 `connect_and_auth`，连上后与 `X11Manager` 关联；会话断开时从 `X11ForwardRegistry` 注销该 `session_id`。
   - `terminal.rs::open_pty`：
     - 签名新增 `x11: Arc<X11Manager>`（或从 `AppState` 传入）。
     - 在 `request_pty(...)` 之后、`request_shell(true)` 之前，若 `x11.is_enabled()`：
       - 先 `prepare_for_session(session_id)`，再调用 `channel.request_x11(true, false, "MIT-MAGIC-COOKIE-1", &spoofed_hex, 0)`；
       - 失败时（无论本地 X Server 不可用还是远端 sshd 拒绝 `x11-req`）不终止 PTY 建立，记录 `log::warn!` 并发送非阻塞事件 `{ type: "x11Warning", message }` 给前端提示，保证命令行终端永远可用。
   - `terminal.rs::run_exec`：
     - 在 `channel.exec(true, ...)` 之前执行同样的 X11 申请（`want_reply = true`）；同样采用失败降级放行策略，确保构建命令不会因无 GUI 环境而失败。

6. **`src-tauri/src/commands/x11.rs` & `src-tauri/src/lib.rs`**
   - `AppState` 新增 `pub x11: Arc<app_services::x11::X11Manager>`，在 `setup` 钩子传入 `app.path().resource_dir().ok()` 与临时数据目录。
   - 新增两个 Thin Tauri Command：
     - `x11_set_config(enabled: bool, display_address: String)`
     - `x11_get_status() -> X11StatusDto`
   - 在 `shutdown_runtime_sessions_async` 与 `shutdown_runtime_sessions` 中调用 `state.x11.shutdown()`，确保最后一个窗口关闭或应用自动更新重启前彻底释放 VcXsrv 与临时认证文件。

#### 前端
1. **`src/services/x11.ts`**
   - 封装 `X11StatusDto` 类型与 `x11Api.setConfig(enabled, displayAddress)`、`x11Api.getStatus()`，使用 `wrapCmdError` 统一错误包裹。
2. **`src/services/terminal.ts`**
   - `TerminalEvent` 联合类型增加 `| { type: "x11Warning"; message: string }`，在 `TerminalPanel.tsx`（打开 SSH 终端与执行任务时）收到该告警后通过 `showToast(..., "warning")` 做单次轻量提示。
3. **`src/stores/settings.ts`**
   - `AppSettings` 新增：
     - `x11ForwardingEnabled: boolean`（`DEFAULT_SETTINGS` 为 `true`）
     - `x11DisplayAddress: string`（`DEFAULT_SETTINGS` 为 `""`）
   - 在 `hydrate()` 完成读取后及每次 `update()` 修改 `x11ForwardingEnabled` 或 `x11DisplayAddress` 时，异步同步调用 `x11Api.setConfig(...)`（在单元测试/非 Tauri 浏览器环境下静默捕获异常）。
4. **`src/components/editor/SettingsTabView.tsx`（「SSH 与终端」分区）**
   - 严格遵循 [开发规范.md](../../开发规范.md) §6.6 简洁自解释文案规范（不堆砌冗余介绍段落）：
     - 开关项：**X11 图形转发**（`ToggleSwitch`，默认开启）
     - 地址输入框：**本地 X Server 地址**（单行输入框，placeholder `自动（留空由内置或本机自动探测）`，失焦或按回车提交保存）
     - 状态行：**X11 服务状态**（显示状态标识与解析地址，右侧提供「检测」C 类次级按钮调用 `x11Api.getStatus()` 刷新）

---

## 三、打包与 CI 集成方案

### 3.1 开发期与 CI 拉取脚本 `scripts/prepare-vcxsrv.ps1`
- 目标目录：`src-tauri/resources/vcxsrv/`（已在 `.gitignore` 忽略二进制内容，仅保留 `.gitkeep` 占位）。
- 固定下载官方 `marchaesen/vcxsrv` 64 位已验证版本安装包（例如 `vcxsrv-64.<pinned_version>.installer.exe`），并在脚本内硬编码对应的 **SHA256 校验值**，下载后先校验哈希再解包。
- 使用 `7z x` 解压运行所需文件（`vcxsrv.exe`、`*.dll`、`xkbdata/`、`fonts/` 等，排除卸载器与文档，压缩体积），并写入 `vcxsrv-version.txt` 记录版本号；再次运行脚本时若版本与核心文件已存在且校验完好则直接跳过，实现幂等。
- 若本机开发环境中未安装 `7z`（GitHub Actions `windows-latest` 已内置 7-Zip），脚本直接输出明确的安装指引并退出非零状态，日常本地 `npm run tauri dev` 仍可回退本机已装 VcXsrv 或已有监听端口正常运行。

### 3.2 Windows 专用打包配置 `src-tauri/tauri.windows.conf.json`
- 新增 [src-tauri/tauri.windows.conf.json](../../../src-tauri/tauri.windows.conf.json)：
  ```json
  {
    "bundle": {
      "resources": ["resources/vcxsrv/**"]
    }
  }
  ```
- 说明：不直接把 `"resources/vcxsrv/**"` 放进主 `tauri.conf.json`，这样 macOS CI 打包与普通前端/Rust 本地测试完全不需要拉取 Windows 的 VcXsrv 文件。

### 3.3 Release Workflow 调整（`.github/workflows/release.yml`）
- 在 `build-windows` job 中：
  1. 在 `npm run build` 之前（或之间）执行 `pwsh -File scripts/prepare-vcxsrv.ps1`；
  2. 将打包命令改为 `npm run tauri build -- --config src-tauri/tauri.windows.conf.json`；
  3. 其余资产收集（`*-setup.exe` 与 `*.msi`）保持不变，NSIS 与 MSI 安装包将自动携带精简版 `vcxsrv/` 到安装目录。

---

## 四、错误处理与降级策略

| 异常场景 | 处理方式 | 用户可见表现 |
|---|---|---|
| 远端 `sshd` 禁用 X11（`X11Forwarding no` 或缺少 `xauth`） | `channel.request_x11` 返回错误时不中断 PTY/exec，仅记录日志并推送 `x11Warning` | 终端/任务正常运行，顶部轻量提示「远端未开启 X11 转发，命令将继续运行」 |
| Windows 未找到内置及系统 VcXsrv 且 `127.0.0.1:6000` 未监听 | 准备阶段返回描述性错误并降级放行终端 | 终端正常打开，轻量提示「未找到可用的本地 X Server，可在设置中检查 X11 状态」 |
| 托管 VcXsrv 进程启动超时（>5s）或立即崩溃退出 | 强制清理子进程与临时 `.Xauthority` 后降级放行 | 终端正常打开，设置状态页与提示给出具体启动失败原因 |
| macOS 未安装或未启动 XQuartz | 自动探测无可用 socket/端口后降级放行 | 终端正常打开，状态栏/提示说明「未检测到运行中的 XQuartz」 |
| 未知来源/伪造 X11 Cookie 试图连接 | 握手解析层比对 `spoofed_cookie` 失败或未启用路由，立刻关闭隧道 | 非法连接被静默拒绝，不接触本地 X Server |
| 用户关闭 X11 开关或退出/崩溃 | `set_config(false)` / `shutdown()` 终止托管 VcXsrv + Win32 Job Object 内核强杀兜底 | 无 `vcxsrv.exe` 孤儿进程，临时 `.Xauthority` 已删除 |

---

## 五、安全设计

1. **双 Cookie 隔离**：远端 `sshd` 只拿到每次 SSH 会话临时生成的随机 `spoofed_cookie`，永远无法得知用户本机（macOS `~/.Xauthority` 或 Windows 临时 Xauth）的真实 Cookie。
2. **禁止无鉴权暴露**：内置托管 VcXsrv 始终携带 `-auth <temp_xauth>` 参数启动，禁止使用开放访问的 `-ac` 参数，且仅监听本机回环高端口（`6010–6099`）。
3. **非活跃会话零暴露**：全局关闭 X11 开关或未申请 X11 的 SSH 会话，在 `server_channel_open_x11` 阶段直接拒绝来自远端的全部 X11 建连请求。
4. **首包大小边界**：X11 Connection Setup 解析对认证串总长度设置 4096 字节上限并校验溢出，防止畸形报文造成过度内存分配。

---

## 六、测试与验收计划

### 6.1 自动化单元测试（`cargo test --lib`）
- `x11::protocol`：
  - 小端 `'l'` 与大端 `'B'` 握手包解析、4 字节对齐与 Cookie 精确替换（含等长及非等长重写测试）；
  - 当本地服务器无 Cookie 时降级重写为空认证段；
  - 伪造 Cookie 不匹配、非法字节序、截断/超长报文拒绝测试；
  - `.Xauthority` 二进制读写回环测试（校验 `FamilyInternet` / `FamilyWild` / `FamilyLocal` 匹配）。
- `x11::server`：
  - 自定义地址解析测试（`127.0.0.1:6000`、`localhost:0`、`127.0.0.1:10.0`、`:2`、Unix Socket 路径、非法格式拒绝对照）；
  - 空闲显示端口探测（模拟占用端口后自动跳至下一可用端口）。
- `x11::mod`：
  - `spoofed_cookie` 格式合法性（32 字符小写 hex）及会话注销清理测试。

### 6.2 前端与基线编译验证
- `npm run typecheck`
- `npm run build`
- `cargo test --lib`（在 `src-tauri/` 下确保全部既有测试及新增 X11 单测 100% 通过）

### 6.3 真机端到端验收清单
1. **Windows 托管模式**：保持内置或脚本拉取 VcXsrv、全局 X11 默认开启、地址留空 → 连接开启了 `X11Forwarding yes` 的远程 Linux 设备 → 在 SSH 终端运行 `xeyes` / `rviz2`，桌面正常弹出远端 GUI 窗口并支持鼠标/剪贴板交互。
2. **远程任务执行**：在底部「任务」面板运行图形输出命令（如 `xclock`），窗口正常弹出且命令行标准输出不乱码。
3. **非阻塞降级**：连接 `X11Forwarding no` 的测试主机或临时填错自定义地址 → SSH 终端与任务仍正常可用，给出非阻塞警告提示。
4. **生命周期回收**：关闭设置中「X11 图形转发」开关或退出 Glance IDE 后，检查任务管理器确认无 `vcxsrv.exe` 进程残留，临时目录无残留 `.Xauthority` 文件。
5. **macOS 对接 XQuartz**：本机安装并运行 XQuartz 后连接同一远程 Linux 主机执行 `xeyes`，确认通过 XQuartz 正常渲染弹出。
