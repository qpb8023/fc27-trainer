# EA SPORTS FC 27 独立单机修改器 (Rust + GPUI)

<p align="center">
  <strong>简体中文</strong> | <a href="README.en.md">English</a>
</p>

> 🤖 **本项目使用 [Google Antigravity (AGY)](https://antigravity.google/) 辅助逆向与开发**。
>
> ⚠️ **仅限离线单机模式使用**（开球 / 经理生涯 / 球员生涯）。严禁在 Ultimate Team 等任何联网模式中使用。

基于 **`FC27.exe` v27.0.9383086** 全量静态逆向 + 实机验证打造，**完全独立运行，零外部依赖**——无需 Live Editor、无需 Cheat Engine、无需执行任何外部脚本，全部功能通过 **Rust 纯内存读写 + 内置 EA TDB 数据库引擎（含 Huffman 姓名解码）** 毫秒级直改生效。

## 功能总览 (6 大标签页)

### 1. `⚽ 比赛控制`（全部局内实时内存直改）
- **比赛时间**：冻结 / 解冻时间 `[F1]`（`MatchClock::Update` 单字节补丁）、时间流速倍率（`0.25x ~ 4.0x`）、跳转任意分钟、一键结束当前半场 `[F4]`。
- **体力与疲劳**：我方无限体力 `[F2]`（自动识别人类队）、对手全员零体力 `[F3]`、全局疲劳消耗倍率（`0x ~ 3.0x`）。
- **比分 / 规则 / 局内强化**：实时比分 ±1、无犯规 / 无越位 / 无红黄牌 / 无伤病 `[F6]`（关闭还原）、我方全员 99 全属性 `[F5]`（关闭还原）、我方全员 5★ 花式、局内实时注入 PlayStyles+、全员局内属性增量。
- **进阶玩法 & 娱乐恶搞**：
  - 百发百中（关闭射门/传球误差 `DebugFlags+0x18`）
  - 强制射门锁死角（左角 / 右角 `DebugFlags+0xC40`）
  - 禁止 CPU 门将出击（`DebugFlags+0x563`）
  - 点球常驻瞄准辅助线（`DebugFlags+0x566`）
  - 封死球门 / 禁止进球（主客队独立 `MatchRules+0x17E0/+0x17E8`）
  - 下一球金球制胜（主客队独立 `MatchRules+0x16C8/+0x16C9`）
  - 进球倍数 / 一球顶 N 球（主客队独立 `1x ~ 10x`）
  - 局内实时切换 CPU 难度（初学者 ~ 传奇 `MatchData+0xFF2C`）

### 2. `🎥 镜头与球场`（纯内存实时读写）
- 实时读取当前镜头名（`CameraSystem+0xB0`）、过渡平滑时长（`+0x68`）、球场 ID（`MatchData+0xFF04`）、半场分钟（`+0xFF24`）。
- 调节镜头切换过渡平滑时长（`0.0s` 瞬切 ~ `5.0s` 慢镜）。
- 导演自由注视点覆盖（`CameraSystem+0x90/+0xA0`）：中圈全景 / 两侧禁区 / 场边低机位预设、`X / 高度 / Z` 坐标实时微调与一键恢复跟球。

### 3. `🔍 内存球员库`（内置全内存 TDB 引擎）
- 通过 EA `ServiceLocator` 哈希表直查 `FifaDatabase`，配合字节级 **Huffman 字符串解码器**，约 **275 ms** 加载内存中全部 **22,000+ 名球员**（含中文队名与传奇自定义名）。
- 支持按 **姓名 / 球队 / Player ID** 多词模糊检索，并支持一键筛选「只看我方当前生涯球队」。
- 一键 **「⚡一键99+双5★」** 直接改写内存，或点 **「编辑」** 将该球员当前所有位置与 PlayStyles/PlayStyle+ 自动载入到编辑器。

### 4. `👤 球员编辑`（纯内存 TDB 直改 + 局内注入）
- 41 项 FC 27 真实 PlayStyles & PlayStyle+（精准位域拆分 `trait1/trait2` & `icontrait1/icontrait2`，支持追加保留或完全覆盖）。
- 可用位置 `preferredposition1~7`（支持追加空槽或覆盖）。
- **状态 Form (`0..5`)** 与 **一键治愈伤病 / 清除红黄牌**（直改 `teamplayerlinks` 内存表）。
- 永久 **5★ 花式 + 5★ 逆足**、潜力 99、总评 99、**全部 34 项能力值拉满 99**、返老还童（`-5` 岁）。
- 一键直接写入游戏内存立即生效，同时支持局内一键注入我方场上全员。

### 5. `🏆 生涯模式`（全队 / 青训 / 俱乐部内存直改）
- 自动从内存 `cm_teamsheets` 识别你当前存档的我方球队，以及 `career_youthplayers` 青训学院名单。
- 一键全队状态拉满 (`Form=5`) + 治愈伤病 + 清红黄牌。
- 一键全队老将防衰退 / 全队双 5★ / 全队潜力 99 / 全队 34 项能力 99 / 全队批量加 PlayStyles+。
- 一键青训学院全员潜力 99（同步清零潜力波动）与俱乐部估值 / 盈利 / 青训评级拉满。

### 6. `⌨ 热键与日志`
- 游戏内全局快捷键 `F1`~`F6` 开关（带高低音提示音，无需切出游戏）与实时操作日志。

## 下载与运行

### 方式一：直接下载预编译版本（推荐）
前往 [GitHub Releases](https://github.com/qpb8023/fc27-trainer/releases) 下载最新的 `fc27_trainer-v*-windows-x64.zip`（内含 `fc27_trainer.exe` 与 `trainer.toml`），解压后直接双击运行 `fc27_trainer.exe` 即可。

### 方式二：从源码编译

```powershell
# 编译 Release 版本
cargo build --release
Copy-Item -Force trainer.toml target\release\trainer.toml

# 启动修改器 GUI
cd target\release
.\fc27_trainer.exe

# 命令行诊断 (验证冻结时间 AOB / g_Gameplay / 内存 TDB 球员库)
.\fc27_trainer.exe --diag
```

### 发布新版本（自动打包 Release）

推送符合语义化版本号的 tag（如 `v0.3.1`）即可自动触发 GitHub Actions 编译打包并发布到 Releases：

```powershell
git tag v0.3.1
git push origin v0.3.1
```

## 技术致谢

- 开发工具：**Google Antigravity (AGY)**
- 技术栈：Rust + [GPUI](https://www.gpui.rs/) + Win32 Memory API + 静态逆向（`FC27.exe`）
