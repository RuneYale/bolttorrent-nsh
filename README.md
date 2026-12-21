# BoltTorrent (NSH Edition)

使用纯 Rust + **[Native Shell (NSH)](https://github.com/longbridge/nsh)** 重写的 **[BoltTorrent](https://github.com/Piwqust/BoltTorrent)** 桌面客户端界面，完整保留原版 **Tablo（看板）** 与 **Classic（经典）** 双界面视觉设计，原生嵌入 `bolttorrent-core` / `bolttorrent-services` 引擎，并新增**完整简体中文（zh-CN）**本地化支持。

BoltTorrent desktop UI rewritten in pure Rust using **[Native Shell (NSH)](https://github.com/longbridge/nsh)** (Win32 + Direct2D + DirectWrite, zero QuickJS overhead), preserving both **Tablo** and **Classic** looks, embedding `bolttorrent-core` and `bolttorrent-services` directly in-process, and adding first-class **Simplified Chinese (`zh-CN`)** support alongside English and Russian.

---

## ✨ 特性 / Features

- **双视觉风格 / Dual Visual Looks**
  - **看板视图 (Tablo)**：自定义无边框标题栏、大号等宽速度指标与实时矢量曲线图（`canvas`）、行/表格双模式列表、右侧详情抽屉、14 套深浅色预设主题与 10 种强调色。
  - **经典视图 (Classic)**：qBittorrent 风格菜单栏、工具栏、6 组左侧筛选栏（状态/网络/分类/标签/Tracker）、11 列可排序高密度表格与底部详情面板，内置视图对比选择器。
- **三语实时切换 / Live i18n (`zh-CN` / `en` / `ru`)**
  - 100% 简体中文覆盖（440+ 词条），支持界面与引擎消息即时切换、中文化体积/速度/时间格式与 Windows DirectWrite CJK 字体清晰渲染。
- **完整功能模块 / Full Feature Coverage**
  - 详情面板 8 个标签页（概览、文件、节点、Tracker、来源、区块热力图、选项、日志）
  - 11 个模态对话框（添加种子、批量链接、制作种子、删除确认、限速、网络健康、移动/重定位、重命名、qBittorrent 导入、视图选择、关于）
  - 命令面板（`Ctrl+P`）、14 个设置分区、传输统计（30 天矢量柱状图）、RSS 订阅、插件搜索、成就里程碑
- **实机引擎 + 演示模式 / Live Engine & Demo Mode**
  - 默认直连 `bolttorrent-core` + `bolttorrent-services`；支持 `--demo` 离线演示模式（12 种场景）。

---

## 🛠️ 构建与运行 / Build & Run (Windows)

### 环境要求 / Prerequisites
- Windows 10 1809+ / Windows 11
- Rust toolchain (Edition 2024, MSVC) + Windows SDK

### 编译 / Build
```powershell
$env:RUST_MIN_STACK = "268435456"
cargo build --release
```

### 运行 / Run
```powershell
# 启动真实引擎（默认简体中文 / 看板视图）
cargo run --release

# 演示模式 - 简体中文 - 看板深色
.\target\release\bolttorrent-nsh.exe --demo --lang zh-CN --look tablo --theme dark

# 演示模式 - 简体中文 - 看板浅色
.\target\release\bolttorrent-nsh.exe --demo --lang zh-CN --look tablo --theme light

# 演示模式 - 简体中文 - 经典深色
.\target\release\bolttorrent-nsh.exe --demo --lang zh-CN --look classic --theme dark
```

### 命令行参数 / CLI Flags
- `--demo`：启用内置离线演示后端
- `--scenario <name>`：演示场景（`normal` / `lost` / `empty` / `unwell` / `troubles` 等）
- `--lang <en|ru|zh-CN>`：指定界面语言
- `--look <tablo|classic>`：指定界面风格
- `--theme <dark|light|system>`：指定深浅色主题
- `--preset <key>`：指定预设配色（如 `night` / `paper` / `graphite` / `fjord` / `oled` 等）

---

## 🙏 致谢与协议 / Attribution & License

- 核心 BitTorrent 引擎与设计语言源自 [Piwqust/BoltTorrent](https://github.com/Piwqust/BoltTorrent)（Apache-2.0）。
- 跨平台原生渲染框架源自 [longbridge/nsh](https://github.com/longbridge/nsh)（Apache-2.0）。
- 本项目遵循 **Apache License 2.0** 协议，详见 [LICENSE](LICENSE)。
