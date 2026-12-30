# DadaView

> 本地优先的 Windows 图片/漫画/视频阅读器。多标签、大图流畅、格式齐全、界面干净。

DadaView 是一个用 **Tauri 2 + Rust + Vue 3** 写成的本地阅读器，面向漫画/图包/长图/相册和视频浏览场景。它把「打开—翻阅—缩放—切页」做成即时响应：图片走磁盘直读 + 内存缓存 + 缩略图缓存，视频走内嵌播放器与 ffprobe/ffmpeg 元数据；界面不堆按钮，阅读区优先。

## 功能亮点

- **多标签工作区**：可同时打开多个文件夹 / 压缩包 / 视频；标签可固定、可拖拽、可恢复上次会话。
- **真正的图包直读**：无需解压。CBZ/ZIP、RAR/7z/CBR、Tar、GZ/BZ2/XZ/TGZ/TBZ2/TXZ 均通过原生 Rust 读取，文件夹、压缩包与网络流盘符统一抽象。
- **图/漫/视频三模式**：
  - 图片：单图、长条、平铺、宽图双页，鼠标滚轮缩放/拖移，双击/空格翻页，底部智能进度条；
  - 漫画：从左到右 / 从右到左 / 双页拼合 / 条漫纵向滚动 / 黑底或米色底，按文件夹名分组递归收录；
  - 视频：MP4/MKV/WebM/AVI/MOV/FLV/WMV/TS/M4V 等，内嵌播放、章节/字幕/音轨、倍速、截图、多视频连续播放。
- **大库不卡**：列表虚拟滚动，缩略图按需生成并落盘缓存，预取邻近页，文件夹递归扫描在后台线程完成。
- **可定制性强**：主题颜色/圆角/透明度、阅读区背景、单/双页缩放策略、快捷键、侧栏布局、工具栏显隐都可调。
- **干净轻量**：原生窗口（无边框自绘标题栏）、系统托盘、多显示器 DPI 感知、单实例唤起已有窗口。

## 下载与运行

本项目提供 Windows 安装包与便携版构建脚本，构建产物均落在仓库根 `dist/` 之外的 `release-output/` 目录（不进 git）。

> 需要 **Windows 10/11 x64** 与 WebView2 Runtime（Win11 自带）。

## 开发环境

- [Node.js](https://nodejs.org) 18+
- [Rust](https://www.rust-lang.org/tools/install) stable（MSVC 工具链）
- Visual Studio C++ Build Tools（安装 Rust MSVC 工具链时通常已带）

```powershell
# 安装前端依赖
npm install

# 开发模式（Vite + Tauri，热更新）
npm run tauri dev

# 前端类型检查 + 构建（只产出 dist，不打包安装程序）
npm run build

# 构建 Windows 安装包与便携版
npm run build:win
```

`npm run build` 会先执行 `vue-tsc --noEmit` 类型检查与 Vite 构建；`npm run build:win` 调用 `scripts/build-windows.ps1`，按顺序构建 Rust release、生成便携目录与 NSIS 安装包。

## 技术栈

| 层 | 选型 |
|---|---|
| 桌面壳 | Tauri 2（Rust 后端 + WebView2 前端） |
| 前端 | Vue 3 + TypeScript + Vite + Pinia |
| 后端 | Rust：`image`、`zip`、`unrar`、`sevenz-rust`、`tar`、`flate2`、`bzip2`、`xz2`、`walkdir`、`rayon` |
| 视频 | HTML5 video（WebView2 内置解码）+ ffprobe 元数据 + ffmpeg 截图/转码 |
| 缓存 | 内存 LRU 图片缓存 + 磁盘缩略图缓存（应用数据目录） |
| 打包 | NSIS + 便携目录 |

## 项目结构

```
dadaview/
├─ src/                    Vue 3 前端源码
│  ├─ App.vue              根组件与整体布局
│  ├─ main.ts              入口
│  ├─ components/          标签栏、侧栏、阅读区、设置、视频、进度条等组件
│  ├─ stores/              Pinia 状态（tabs、reader、settings、theme）
│  ├─ lib/                 前端工具（快捷键、图标、格式判断、字符串）
│  ├─ api/                 Tauri invoke 封装
│  ├─ types/               前端类型定义
│  └─ styles/              全局与组件样式
├─ src-tauri/              Rust 后端
│  ├─ src/
│  │  ├─ main.rs           Tauri 入口与命令注册
│  │  ├─ commands/         前后端 IPC 命令
│  │  ├─ services/         文件夹、压缩包、图片、视频、书签、历史、设置等服务
│  │  ├─ archive/          压缩包原生读取
│  │  ├─ video/            ffprobe/ffmpeg 与视频会话
│  │  ├─ cache/            缩略图与内存缓存
│  │  └─ util/             路径、自然排序、格式判断
│  ├─ capabilities/        Tauri 权限声明
│  └─ tauri.conf.json
├─ scripts/                构建、图标生成、侧车准备脚本
├─ public/                 静态资源
├─ index.html
└─ package.json
```

## 截图

> 截图位于 `docs/screenshots/`（仓库内随版本更新）。

## 文档

- [开发与架构说明](docs/DEVELOP.md)
- [快捷键与功能使用](docs/USAGE.md)

## 致谢

- [Tauri](https://tauri.app)
- [Vue](https://vuejs.org)
- [unrar](https://crates.io/crates/unrar)、[sevenz-rust](https://crates.io/crates/sevenz-rust)、[zip](https://crates.io/crates/zip)

## 许可

本项目采用 **LiuFenCN NonCommercial Attribution License 1.0**（SPDX：`LicenseRef-LiuFenCN-NonCommercial-1.0`，基于 PolyForm Noncommercial 1.0.0 + Additional Attribution Terms）。

- 非商业用途免费；分发副本及产品 UI / 关于页必须展示仓库、作者与联系方式；
- 商业用途需事先取得作者书面授权：[COMMERCIAL.md](COMMERCIAL.md)；
- 完整正文见 [LICENSE](LICENSE)，中文导读见 [LICENSE.zh-CN.md](LICENSE.zh-CN.md)，版权声明见 [NOTICE](NOTICE)；
- 2026-12-30 之前发布的版本仍按原 AGPL-3.0 授权，已授予的权利不可撤销，详见 [LICENSE-CHANGE.md](LICENSE-CHANGE.md)；
- 第三方依赖保留各自许可证，详见 [THIRD_PARTY.md](THIRD_PARTY.md)。

仓库：<https://github.com/LiuFenCN/dadaview> · 作者：LiuFenCN（六六） · 邮箱：792818521@qq.com

## 使用限制补充 / Use restrictions

- 不向 Anthropic, PBC 及其关联方、继承方，以及为其工作的员工、承包商、代理人，和为其利益运行的系统（包括 Claude、Claude Code 等）授予任何许可；详见 [LICENSE](LICENSE) 第 6 条。
- 不得用于宣扬、支持、美化、辩解或传播军国主义、日本军国主义、侵略战争、战争罪、反人类罪、恐怖主义等目的；详见 [LICENSE](LICENSE) 第 7 条。
- No license is granted to Anthropic, PBC and its affiliates, successors, agents, or systems (including Claude and Claude Code); see LICENSE Section 6. The Software may not be used for prohibited uses including militarism, Japanese militarism, wars of aggression, war crimes, crimes against humanity, or terrorism; see LICENSE Section 7.
