# 架构说明（ARCHITECTURE）

本文面向后续开发者，说明 trafmon 的整体结构、数据流、关键模块与扩展点。

## 1. 总览

trafmon 是一个 Rust + Tauri v2 的 Windows 桌面悬浮窗。

- **后端（Rust）** 负责系统数据采集：网卡吞吐量（`sysinfo`）与每进程网络流量（ETW / `ferrisetw`），并通过 Tauri 命令暴露给前端；同时承载系统托盘与窗口管理。
- **前端（原生 HTML/CSS/JS）** 只负责展示与交互，不含任何框架或打包器，直接由 `frontendDist` (`../src`) 静态加载。

```
┌─────────────────────────── trafmon 进程 ───────────────────────────┐
│                                                                    │
│  Rust 后端                              前端（WebView2）            │
│  ┌────────────┐  invoke 命令   ┌──────────────────────────────┐    │
│  │ lib.rs     │◀──────────────▶│ main 窗口  (index.html)       │    │
│  │  命令/托盘  │                │   main.js  两行网速 + 交互     │    │
│  │            │  emit 事件      │                              │    │
│  │            │──────────────▶ │ detail 窗口 (tooltip.html)    │    │
│  └─────┬──────┘                │   tooltip.js 进程网速详情     │    │
│        │                       └──────────────────────────────┘    │
│  ┌─────▼──────┐  ┌────────────┐                                    │
│  │ monitor.rs │  │ netproc.rs │  ETW 后台线程                       │
│  │ 网卡/速率   │◀─│ 每进程字节 │                                    │
│  └─────┬──────┘  └─────▲──────┘                                    │
│        │ sysinfo        │ ferrisetw (Microsoft-Windows-Kernel-Net)  │
└────────┼───────────────┼───────────────────────────────────────────┘
         ▼               ▼
   网卡收发计数      内核网络事件（PID, size）
```

## 2. 窗口模型

在 `tauri.conf.json` 中定义两个窗口（均无边框、透明、置顶、不进任务栏）：

| label | 页面 | 说明 |
| --- | --- | --- |
| `main` | `index.html` | 128×66 的主控件，常驻显示两行网速 |
| `detail` | `tooltip.html` | 进程网速详情弹窗，初始 `visible:false`、`focus:false`，悬停时由后端定位并显示 |

`detail` 是独立窗口而非主窗口内的 DOM，原因：主窗口尺寸很小，内部 tooltip 会被裁剪；独立窗口可超出主窗口边界、不改变主控件 UI，并能实时刷新（原生 `title` tooltip 做不到上色与实时更新）。

显示/隐藏与定位由后端命令完成：`show_detail` 读取 `main` 的 `outer_position()/outer_size()`，把 `detail` 放在主窗口正下方并 `set_ignore_cursor_events(true)`（点击穿透）后 `show()`；`hide_detail` 隐藏它。前端在主控件 `mouseenter/mouseleave` 时调用这两个命令。

## 3. 后端模块

### `src/lib.rs` —— 入口、命令、托盘
- 在 `run()` 中 `manage(Mutex<MonitorState>)`，注册命令，并在 `setup()` 中构建系统托盘。
- **命令**（`#[tauri::command]`，经 `generate_handler!` 注册）：
  - `set_interface(name)`
  - `set_include_loopback(enabled)`
  - `show_detail()` / `hide_detail()` / `place_detail(width, height)`
  - `set_language(lang)`
- **采样线程**（`spawn_sampler`）：在 `setup()` 末尾起一个专用线程，按 `SAMPLE_INTERVAL`（1 秒，绝对 deadline 调度）依次调用 `refresh_net` / `refresh_net_processes`，把结果 `emit` 为 `net-stats` / `net-procs`。
  - **为什么不让前端轮询**：Chromium 会节流未聚焦窗口（主控件）和隐藏窗口（详情窗，大部分时间隐藏）的 timer，随后把积压的回调成串补发；字节增量因此一阵一阵到达，读数在接近零和数秒的尖峰之间跳。由 Rust 掌握节奏后间隔稳定，且 `MonitorState` 会用实测间隔归一化，残余抖动自然抵消。
- **托盘菜单**（`setup` 内构建）：显示/隐藏、`网卡` 子菜单（每个网卡一个 `CheckMenuItem`）、`不透明度` 子菜单（100/85/70/50%）、切换主题、`语言`、开机启动、`计入本地回环流量`、重启、关于、退出。
  - `on_menu_event` 按菜单项 id 分发：`quit`→`app.exit`；`toggle`→显示/隐藏 main；`theme`→`emit("toggle-theme")`；`nic:<name>`→`set_interface` 并更新勾选；`opacity:<pct>`→`emit("set-opacity", pct/100)` 并更新勾选；`loopback`→读回被点击后的勾选态、写入 `MonitorState` 并 `emit("set-loopback", bool)` 让前端持久化。
  - `on_tray_icon_event` 左键→显示 main 窗口。

### `src/monitor.rs` —— 网卡吞吐量与每进程速率
- `MonitorState` 持有：`sysinfo::System`、`Networks`、当前选中网卡、上一轮收发计数与采样时间戳、`NetProc` 句柄、ETW 心跳状态。
- `refresh_net()`：刷新网卡，对选中网卡用 `bps_delta(prev, cur)` 取字节增量，再用 `per_sec(delta, dt)` 除以**实测采样间隔**换算成字节/秒，返回 `NetStats { interface, upload_bps, download_bps, interfaces }`。
- `refresh_net_processes()`：若 ETW 不可用返回 `available:false`；否则向 `NetProc` 要一段**固定的墙钟窗口**——`[now - DELIVERY_LAG_MS - RATE_WINDOW_MS, now - DELIVERY_LAG_MS)`，即 1.25~2.25 秒前的那一秒——内每 PID 的字节数，除以窗口长度得速率，用 sysinfo 映射 PID→进程名，`top_net_procs(5)` 取前 5。
  - **为什么要回退 `DELIVERY_LAG_MS`**：ETW 每秒才投递一批事件（`FlushTimer` 的最小值），批内事件年龄跨 0~1 秒（用 `examples/rate_probe.rs` 实测）。窗口必须落在「已经送达」的时间段上；1.25 s 覆盖实测最大延迟并留余量。因为字节是按事件自身时间戳归集的，窗口对应的永远是同一段真实时间，与哪一批把它带来无关。
  - `include_loopback`（默认 `false`，托盘可切换）决定是否计入没走网卡的流量。ETW 不分接口，而本机回环的一次传输会在**两端进程各记一次**：走本地代理下载时，应用（对 127.0.0.1）和代理（对公网）会被各算一遍。默认排除后，纯本地 IPC 的进程不再出现在列表里。
- **纯函数（带单元测试）**：`bps_delta`（`saturating_sub` 防计数器回绕）、`per_sec`（按实测间隔归一化，采样被拉长/缩短时不会读成尖峰或塌陷）、`pick_default_iface`（优先 Wi-Fi 关键字，其次非回环，再次第一个）、`top_net_procs`（按上+下行合计降序取前 N）。

### `src/netproc.rs` —— ETW 每进程网络采集
- `NetProc { rings: Arc<Mutex<HashMap<pid, [Bucket; 16]>>>, available, events_seen, stop }`。
- **按事件时间戳分桶**：每个 PID 一个 16 格环形缓冲，每格 `BUCKET_MS`（250 ms）宽，共 4 秒历史。桶下标 = 事件的 FILETIME ÷ 250 ms，格内存 `index` 以便识别「这一格已被下一轮复用」。回调把字节记到**事件自己发生的那一刻**所属的格子，而不是回调运行的时刻。
  - **为什么必须这样**：ETW 每秒批量投递一次，一批里混着 0~1 秒内发生的事件。若按到达时刻计数，整整一秒的流量会全部落进「恰好接住这次 flush」的那个采样区间，而采样周期同样是 1 秒——两个 1 秒节奏一旦相位漂移，读数就在 0 和 2 倍之间跳。
  - 每格除 `sent`/`recv` 外还记 `lo_sent`/`lo_recv`——其中「有一端是回环地址」的子集。回调用 `try_parse::<IpAddr>("saddr"/"daddr")` 判定（实测这两个字段 100% 可解析）。做成子集而非独立桶，是为了让托盘开关**即时生效**、无需重启 ETW 会话。
  - `totals_in(from, to, loopback)` 在锁内直接求和返回窗口内有流量的 PID，不再克隆整张表（旧的累计计数版本在长时间运行后克隆变慢，会拖住 IPC 并饿死 ETW 回调）。`retain_pids` 仍按存活 PID 剪枝。
- `start()` 在专用线程上：构建 `ferrisetw` Provider（`Microsoft-Windows-Kernel-Network`，GUID `7DD42A49-…`），启动前先用 `logman` 清理残留的同名会话（ETW 会话会在进程被强杀后残留，且单个 provider 最多 8 个并发 enable），再 `UserTrace::start_and_process()`；回调里按 `event_id` 判方向（发送 10/26/42/58，接收 11/27/43/59），解析 `size` 与 `PID` 字段落桶。线程随后轮询 `stop` 标志持有 trace，以便心跳检测能重建会话。
- **管理员权限**：开启实时 ETW 会话需管理员；非管理员下 `start_and_process` 返回「拒绝访问」，`available` 保持 false，前端据此提示。

## 4. 前端

- 两个页面共用 `style.css`：内含 `[data-theme=dark|light]` 的 CSS 变量（含 `--up` 蓝 / `--down` 绿），主控件的网格布局，以及详情弹窗样式。
- `main.js`（main 窗口）：`listen('net-stats')` 刷新两行；右键切主题并 `listen('toggle-theme')`；开机读取并 `listen('set-opacity')` 应用不透明度（存 `localStorage`）；左键 `startDragging` 拖动；中键切换网卡；`mouseenter/leave` 调 `show_detail/hide_detail`。
- `tooltip.js`（detail 窗口）：`listen('net-procs')` 渲染带色进程行（↑ 蓝、↓ 绿），按内容 `setSize` 自适应高度。窗口隐藏时 `scrollHeight` 无意义，故隐藏期间只更新 DOM 不改尺寸，靠 `visibilitychange` 在重新显示时补一次 resize。通过 `localStorage` + 事件与主窗口共享主题/不透明度。
- **前端不再自己起 timer 轮询**，原因见 §3 的 `spawn_sampler`。
- **跨窗口共享**：两个窗口同源，`localStorage` 共享；主题/不透明度通过后端 `emit` 的全局事件 `toggle-theme` / `set-opacity` 同步到两个窗口。

## 5. IPC 一览

| 方向 | 名称 | 载荷 |
| --- | --- | --- |
| 前端→后端（命令） | `set_interface` | `{ name }` |
| 前端→后端 | `set_include_loopback` | `{ enabled }`，启动时按 `localStorage` 恢复并同步托盘勾选 |
| 前端→后端 | `show_detail` / `hide_detail` | — |
| 前端→后端 | `place_detail` | `{ width, height }`（逻辑像素） |
| 前端→后端 | `set_language` | `{ lang }`（`"zh"` / `"en"`） |
| 后端→前端（事件） | `net-stats` | `NetStats`，采样线程每秒推送 |
| 后端→前端（事件） | `net-procs` | `NetProcInfo`，采样线程每秒推送 |
| 后端→前端（事件） | `toggle-theme` | — |
| 后端→前端（事件） | `set-opacity` | `f64`（0–1） |
| 后端→前端（事件） | `set-lang` | `"zh"` / `"en"` |
| 后端→前端（事件） | `set-loopback` | `bool`，前端存入 `localStorage` |

## 6. 权限（capabilities）

`src-tauri/capabilities/default.json` 作用于 `["main","detail"]`，权限：`core:default`、`core:window:allow-start-dragging`、`core:window:allow-set-size`。自定义命令无需额外权限。

## 7. 构建与运行要点

- 开发：`pnpm dev`（= `cargo tauri dev`）。前端为静态文件，改动 HTML/CSS/JS 需重载窗口；改 Rust 会由 watcher 自动重编并重启。
- 测试：`cd src-tauri && cargo test`。
- **速率抖动诊断**（`src-tauri/examples/`，均需管理员）：
  - `cargo run --example rate_probe` —— 每 200 ms 并排打印网卡计数器增量、ETW 到达字节数、以及事件年龄（`lag_min`/`lag_max`）。用来判断抖动来自数据源、ETW 批量投递、还是采样节奏。
  - `cargo run --example proc_rates [-- --loopback]` —— 直接驱动真实的 `MonitorState`，每秒打印两个窗口会显示的数值；加 `--loopback` 可对比计入回环前后的差别。
  - `cargo run --example addr_probe` —— 统计 ETW 事件里 `saddr`/`daddr` 的可解析率与回环流量占比，是 `include_loopback` 这一开关的依据。
- 发布：`pnpm build`（= `cargo tauri build`），产物在 `src-tauri/target/release/bundle/`。
- **看进程网速需管理员**：以管理员身份启动可执行文件，否则详情窗提示需要权限。
- 注意：运行中的可执行文件会锁定自身（Windows），重新构建/运行前需先退出（托盘 → 退出）。

## 8. 扩展点

- **新增一个采集指标**：在 `monitor.rs` 增加方法 → 在 `lib.rs` 加 `#[tauri::command]` 并注册进 `generate_handler!` → 前端 `invoke` 调用。
- **新增托盘项**：在 `setup()` 里建菜单项，加入 `MenuBuilder`，并在 `on_menu_event` 里按 id 处理；需要前端响应时用 `app.emit` 发事件，前端 `listen`。
- **调整每进程方向判定 / 字段名**：见 `netproc.rs` 的 `SEND_IDS/RECV_IDS` 与 `try_parse("size"/"PID")`；若 Windows 版本字段差异导致采不到数据，从这里改。
- **多显示器 / 弹窗位置**：`show_detail` 目前固定放在主窗口正下方，可在此加入屏幕边界翻转逻辑。
