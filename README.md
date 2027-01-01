# Mi Band Emulator · 小米手环模拟器

用 Rust 实现的 Thumb / Thumb-2 解释器直接运行小米手环固件：把有权使用的固件交给模拟器，就能在电脑或手机上操作一台“虚拟手环”，无需真机即可测试快应用与表盘。

**核心特性**

- **直接运行固件**：CPU 解释器加设备回调模拟，指令和外设支持以适配的固件为准
- **Windows 桌面端**：多标签同时运行多台手环，每台独立存档
- **Android 端**：通过 JNI 复用同一套仿真核心
- **模拟交互**：点击拖动画面模拟触摸，支持模拟连接、模拟配对、运动数据和时间设置
- **应用与表盘安装**：预览并安装 `.rpk`、`.face` 或表盘 `.bin`
- **文件管理器**：浏览手环文件系统，支持导入、导出、文本预览、重命名和删除

> 这是一个非官方项目。固件和厂商资源由权利人保留权利，请自行准备有权使用的固件。

## 快速开始

### 1. 下载模拟器

登录 GitHub，打开[最近一次成功的 `main` 构建](https://github.com/dtyg123/Mi-Band-Emulator/actions/workflows/release.yml)，在运行摘要或 Artifacts 中选择对应平台的文件。每个平台只需下载一个文件，无需解压。文件有保留期限。

| 平台 | 下载文件 | 启动方式 |
| --- | --- | --- |
| Windows x64 | `mi-band-emulator-windows-x64.exe` | 双击运行 |
| Linux x64 | `mi-band-emulator-linux-x64` | `chmod +x mi-band-emulator-linux-x64 && ./mi-band-emulator-linux-x64` |
| macOS ARM64 | `mi-band-emulator-macos-arm64` | `chmod +x mi-band-emulator-macos-arm64 && ./mi-band-emulator-macos-arm64` |
| Android ARM64 | `mi-band-emulator-android-arm64.apk` | 安装 APK 后打开应用 |

桌面端请先把程序放入独立的可写目录。Linux 和 macOS 的启动命令在该目录中执行。

### 2. 准备固件

首次运行请自行准备有权使用的 **N67CN 3.1.175 完整系统 `.bin`**。程序包含 CPU 解释器，构建和常规测试无需固件。

### 3. 首次启动

1. 下载的桌面程序按上表启动。自行从源码构建时，运行 `n67sim`（Windows 为 `n67sim.exe`）。
2. 首次运行若没有基础资源，在弹出的文件选择器中打开 **N67CN 3.1.175 完整系统 .bin**，文件名不限。启动器校验并解包到程序旁的 `guest\`，以后可以直接启动。也可预先放好 `guest\`、`firmware.bin` 或 `系统.bin`。
3. 选择临时运行或存档，点击“开机”。首次使用时在手环上选择语言，进入“连接设备”，按 **F6** 点击“发起模拟配对”，再在手环上点击“立即体验”。

## 功能支持

| 平台 | 固件 | 功能范围 |
| --- | --- | --- |
| Windows x64 | N67CN 3.1.175 | 触摸、多标签、存档、模拟连接、运动数据、时间、电源、应用与表盘安装、文件管理 |
| Windows x64 | P67CN 3.101.042 | 启动、画面、触摸与电源控制。仍需 N67CN 基础资源。 |
| Linux x64 | N67CN 3.1.175 | 共用桌面核心。文件选择器需要 XDG Desktop Portal |
| macOS ARM64 | N67CN 3.1.175 | 共用桌面核心，使用原生文件选择器 |
| Android ARM64 | N67CN 3.1.175 | 触摸、模拟配对、步数与目标同步、查找手环、重启和关机。尚未完成真机验证。 |

## 使用说明

### Windows 操作

| 操作 | 用途 |
| --- | --- |
| 鼠标左键点击或拖动 | 触摸和滑动手环画面 |
| `Ctrl+T` | 新建同固件的手环标签 |
| `F6` / `F7` | 模拟连接 / 电源 |
| `F8` / `F9` | 运动数据 / 时间设置 |
| `F10` | 预览并安装 `.rpk`、`.face` 或表盘 `.bin` |
| `F11` | 查看当前标签的模拟器和固件日志 |
| `F12` | 打开或收起文件管理器 |

### 文件管理（N67CN）

从 `/` 开始浏览，左键进入目录或查看文件，右键点击整行进入管理页。支持搜索、导入、导出、文本预览、重命名和删除。写入权限、可用空间由手环文件系统决定。`/data` 可持久保存，`/system` 只读，`/tmp` 重启后清空。覆盖重要文件前建议先导出备份。

### 存档

按上述目录构建时，存档默认位于仓库根目录的 `saves\`，按机型和固件分开。若将 EXE 和 `guest\` 一起放到独立目录，存档默认位于该目录的 `saves\`。临时运行的修改在退出后丢弃。也可在首次启动前指定独立位置：

```powershell
$env:N67_SAVE_DIR = Join-Path $HOME 'MiBandSaves'
.\rust\target\release\n67sim.exe
```

已配对的 N67CN 默认跳过开机动画。设置 `$env:N67_SKIP_BOOT = '0'` 后重新启动，可查看原始开机过程。

### 切换系统

在开机前点击“导入系统 .bin”，或把一个 `.bin` 拖入启动器。校验通过后会显示文件名，再选择临时模式或对应存档，点击“开机”。仅当前标签切换系统，其他运行中的手环不受影响。“恢复默认”可切回基础系统。切换不会覆盖 `guest\` 或删除存档，重新打开程序后需再次选择外部镜像。

已有基础系统时可导入与 N67CN 3.1.175 布局兼容的完整系统包或 AP 裸镜像。单独的 `vela_ap.bin` 无法替代首次启动所需的系统资源。P67CN 还需下述配套资源。开机后的文件拖放仍由安装器或文件管理器处理。

```text
Mi-Band-Emulator/
├── firmware.bin                     # 首次解包使用
├── guest/                           # 解包后生成，保留完整目录
│   ├── data/ota/app/vela_ap.bin
│   └── system/font/MiSans-Medium.ttf
└── rust/target/<平台>/release/
    └── n67sim                       # Windows 为 n67sim.exe
```

#### 载入 P67CN

先完成 N67CN 基础资源准备，再传入 P67CN 3.101.042 的原始升级 ZIP，或直接传入与 `vela_resource.bin` 同目录的 `vela_ap.bin`。以下文件名为示例：

```powershell
.\rust\target\release\n67sim.exe .\p67\update.zip
.\rust\target\release\n67sim.exe .\p67\vela_ap.bin
```

固件回调依赖特定版本的内存布局。遇到版本不匹配提示时，请检查机型、版本和资源是否配套。

## 从源码构建

### 在 Windows 上构建

安装 Rust stable（`x86_64-pc-windows-msvc`）、Visual Studio C++ 生成工具和 Windows SDK。以下命令在仓库根目录的 **Developer PowerShell for VS** 中运行。开发环境使用 Rust 1.98 和 PowerShell 7。

```powershell
git clone https://github.com/dtyg123/Mi-Band-Emulator.git
cd Mi-Band-Emulator
cargo build --locked --release --manifest-path .\rust\Cargo.toml
cargo test --locked --release --manifest-path .\rust\Cargo.toml
```

可执行文件位于 `rust\target\release\n67sim.exe`。也可用 `pwsh -File .\rust\build-local.ps1` 构建，添加 `-Test` 运行测试。

### 在 Linux 和 macOS 上构建

Linux 需要 Rust stable、`pkg-config`、`libdbus-1-dev` 和可用的 XDG Desktop Portal。macOS 需要 Rust stable 和 Xcode Command Line Tools。

```bash
git clone https://github.com/dtyg123/Mi-Band-Emulator.git
cd Mi-Band-Emulator
bash ./rust/build-desktop.sh
bash ./rust/build-desktop.sh --test
```

输出位于 `rust/target/<平台目标>/release/`。Linux 和 macOS 使用原生文件对话框选择安装包、导入文件和导出文件，也可将安装包拖入窗口。

### 构建 Android 版

首次打开 APK 时，从系统文件选择器导入 N67CN 3.1.175 完整系统包。以后可以通过“系统 .bin”切换到布局兼容的完整系统包或恢复基础系统。切换会重新启动手环，清空临时运行数据。文件仅在应用私有目录解包，取消或校验失败会保留当前系统。

准备 JDK 17、Gradle 9.5.1（在 `PATH` 中）、Android SDK 37（`platforms;android-37.0`）、Build Tools 36.0.0 和 NDK 28.2.13676358。设置 `JAVA_HOME`、`ANDROID_HOME` 和 `ANDROID_NDK_HOME`。APK 面向 ARM64，最低 Android API 24。

默认 APK 只包含应用及其 ARM64 JNI 库。构建命令：

```powershell
rustup target add aarch64-linux-android
pwsh -File .\rust\build-android.ps1 -Check
pwsh -File .\rust\build-apk.ps1
```

Linux 和 macOS 可使用等价脚本：

```bash
rustup target add aarch64-linux-android
bash ./rust/build-android.sh
bash ./rust/build-apk.sh
```

`-Check` 只检查 Rust JNI 工程。打包脚本会编译原生库并调用 Gradle。调试包输出到 `rust\android\app\build\outputs\apk\debug\app-debug.apk`。`-Release` 生成未签名的发布包，签名材料由使用者自行管理。

如需在本地测试内置系统，可显式传入 PowerShell 的 `-IncludeGuest` 或 Bash 的 `--include-guest`。这会把本地 `guest/` 的系统资源加入 APK，请将该包留在本地。

### 测试与源码

常规测试自动跳过两项需要真实开机图片和内置表盘的测试。准备好 `guest\` 后可运行完整测试。P67 回归脚本在独立工作目录分别检查 BIN 和 ZIP 的首帧、看门狗、执行进度和退出状态，需要图形桌面及 PowerShell 7.2 或更新版本。

```powershell
cargo test --locked --release --manifest-path .\rust\Cargo.toml -- --include-ignored
pwsh -File .\rust\p67-smoke.ps1 -Bin .\p67\vela_ap.bin -Zip .\p67\update.zip
```

| 目录 | 内容 |
| --- | --- |
| [`rust/core`](rust/core) | CPU 接口、固件加载、设备回调、NAND、显示与输入 |
| [`rust/desktop`](rust/desktop) | Windows 窗口、标签、存档、安装和文件管理 |
| [`rust/android`](rust/android) | JNI 桥接层和 Kotlin 应用 |

### GitHub Actions 发行版

Pull Request 和推送到 `main` 时，[仅修改文档](CONTRIBUTING.md#6-pull-request-要求)会跳过整轮 CI。文档与代码一起改动时照常检查和构建。手动运行和推送 `v*` 标签始终可以触发工作流。

`.github/workflows/release.yml` 为 Windows、Linux、macOS 和 Android 共用一份平台矩阵，按以下顺序执行：

1. **检查**：四个平台并行运行 `cargo check --locked`。桌面端还会执行 Release 模式测试，Linux 检查构建脚本语法。任一平台检查失败，整轮发行构建都会跳过。
2. **构建**：全部检查通过后，四个平台并行构建，直接上传各自的桌面可执行文件或 APK。普通构建只提供 Actions Artifacts，不发布预览版。
3. **发布**：仅对 `v*` 标签，在全部构建成功后发布 GitHub Release。示例：

```bash
git tag v0.1.0
git push origin v0.1.0
```

普通 CI 的 APK 使用每次构建独立生成的临时签名。不同签名的版本无法覆盖安装。卸载会删除应用数据，请提前备份。正式标签产物中的 `-unsigned.apk` 需要维护者签名后才能安装。

## 参与贡献

欢迎报告 Issue 或提交 Pull Request，规范见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 贡献者

[![贡献者](assets/contributors.svg)](https://github.com/dtyg123/Mi-Band-Emulator/graphs/contributors)

本图由 [`.github/workflows/readme-stats.yml`](.github/workflows/readme-stats.yml) 每小时自动重新生成，有变化时自动提交，数据取自 GitHub API。也可以手动运行该工作流立即刷新。贡献者按 GitHub 默认顺序（提交次数从多到少）排列，最多展示前 98 位（7 列排满 14 行），图底部标注贡献者总数。

## Star 星图

[![Star 星图](assets/star-history.svg)](https://github.com/dtyg123/Mi-Band-Emulator/stargazers)

自建仓日起的累计 Star 走势，每小时随贡献者图一起刷新。

## 许可

桌面可执行文件内含许可证和第三方说明，无需导入系统即可查看。Linux 和 macOS 在启动命令后加 `--license`，Windows 在 PowerShell 中运行 `.\mi-band-emulator-windows-x64.exe --license | Out-Host`。

本项目自有代码采用 [MIT](LICENSE)。各依赖适用各自的许可证。固件和厂商资源由权利人保留权利。分享任何包含额外资源的构建产物前，请先阅读[第三方组件与资源说明](THIRD_PARTY.md)。
