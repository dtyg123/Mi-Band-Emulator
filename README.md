# Mi Band Emulator · 小米手环模拟器

用 Rust 和 Unicorn 在电脑上运行手环固件，查看手环界面、模拟触摸和配对，测试快应用与表盘。Windows 版支持多标签和独立存档，Android 版通过 JNI 使用同一套仿真核心。

这是一个非官方项目。**仓库只提供源码。** 构建 Windows 程序和运行常规测试无需固件。启动模拟器需要自行准备有权使用的固件、系统资源和 Unicorn 动态库。

| 平台 | 固件 | 功能范围 |
| --- | --- | --- |
| Windows x64 | N67CN 3.1.175 | 触摸、多标签、存档、模拟连接、运动数据、时间、电源、应用与表盘安装、文件管理 |
| Windows x64 | P67CN 3.101.042 | 启动、画面、触摸与电源控制。仍需 N67CN 基础资源。 |
| Linux x64 | N67CN 3.1.175 | 与桌面 Rust 核心相同；需要 XDG 文件对话框环境和 Linux Unicorn 运行库 |
| macOS ARM64 | N67CN 3.1.175 | 与桌面 Rust 核心相同；需要 macOS Unicorn 运行库 |
| Android ARM64 | N67CN 3.1.175 | 触摸、模拟配对、步数与目标同步、查找手环、重启和关机。尚未完成真机验证。 |

## 在 Windows 上构建

安装 Rust stable（`x86_64-pc-windows-msvc`）、Visual Studio C++ 生成工具和 Windows SDK。以下命令在仓库根目录的 **Developer PowerShell for VS** 中运行。开发环境使用 Rust 1.98 和 PowerShell 7。

```powershell
git clone https://github.com/dtyg123/Mi-Band-Emulator.git
cd Mi-Band-Emulator
cargo build --locked --release --manifest-path .\rust\Cargo.toml
cargo test --locked --release --manifest-path .\rust\Cargo.toml
```

可执行文件位于 `rust\target\release\n67sim.exe`。也可用 `pwsh -File .\rust\build-local.ps1` 构建，添加 `-Test` 运行测试。

## 在 Linux 和 macOS 上构建

Linux 需要 Rust stable、`pkg-config`、`libdbus-1-dev` 和可用的 XDG Desktop Portal；macOS 需要 Rust stable 和 Xcode Command Line Tools。两个平台都需要能被当前用户取得的 Unicorn 运行库：Linux 使用 `libunicorn.so`，macOS 优先使用 `libunicorn.dylib`，也接受 `libunicorn.so`。

```bash
git clone https://github.com/dtyg123/Mi-Band-Emulator.git
cd Mi-Band-Emulator
bash ./rust/build-desktop.sh
bash ./rust/build-desktop.sh --test
```

输出位于 `rust/target/<平台目标>/release/`。程序会依次查找程序旁、`rust/runtime/` 和仓库根目录中的平台动态库，也可以显式指定：

```bash
export N67_UNICORN="$HOME/lib/libunicorn.so"       # Linux
export N67_UNICORN="$HOME/lib/libunicorn.dylib"    # macOS
```

Linux 和 macOS 使用原生文件对话框选择安装包、导入文件和导出文件；窗口环境需要提供 XDG Desktop Portal。拖入安装包仍然可以作为备用方式。

## 首次启动

1. 准备 [Unicorn Engine](https://github.com/unicorn-engine/unicorn) 的对应平台运行库，已验证版本为 2.1.4。Windows 将 `unicorn.dll`、Linux 将 `libunicorn.so`、macOS 将 `libunicorn.dylib` 放在 `n67sim` 旁。也可放在仓库根目录的 `rust/runtime/` 中。
2. 把 **N67CN 3.1.175 完整系统镜像**放在仓库根目录并命名为 `firmware.bin`。启动器会检查版本并解包到 `guest\`。如已有对应版本的完整 `guest\`，可直接使用该目录，跳过解包。
3. 从仓库根目录运行 `rust/target/release/n67sim`（Windows 为 `rust\target\release\n67sim.exe`），选择临时运行或存档，点击“开机”。首次使用时在手环上选择语言，进入“连接设备”，按 **F6** 点击“发起模拟配对”，再在手环上点击“立即体验”。

`firmware.bin` 是基础系统包。单独的 `vela_ap.bin` 只包含应用处理器镜像，无法替代系统资源。启动器从工作目录和程序所在目录向上查找 `guest\` 或 `firmware.bin`。如有多个版本，请从对应的资源目录启动。

```text
Mi-Band-Emulator/
├── firmware.bin                     # 首次解包使用
├── guest/                           # 解包后生成，保留完整目录
│   ├── data/ota/app/vela_ap.bin
│   └── system/font/MiSans-Medium.ttf
└── rust/target/<平台>/release/
    ├── n67sim                       # Windows 为 n67sim.exe
    └── Unicorn 动态库               # Windows: unicorn.dll；Linux: libunicorn.so；macOS: libunicorn.dylib
```

### 载入 P67CN

先完成 N67CN 基础资源准备，再传入 P67CN 3.101.042 的原始升级 ZIP，或直接传入与 `vela_resource.bin` 同目录的 `vela_ap.bin`。以下文件名为示例：

```powershell
.\rust\target\release\n67sim.exe .\p67\update.zip
.\rust\target\release\n67sim.exe .\p67\vela_ap.bin
```

固件回调依赖特定版本的内存布局。遇到版本不匹配提示时，请检查机型、版本和资源是否配套。

## Windows 操作

| 操作 | 用途 |
| --- | --- |
| 鼠标左键点击或拖动 | 触摸和滑动手环画面 |
| `Ctrl+T` | 新建同固件的手环标签 |
| `F6` / `F7` | 模拟连接 / 电源 |
| `F8` / `F9` | 运动数据 / 时间设置 |
| `F10` | 预览并安装 `.rpk`、`.face` 或表盘 `.bin` |
| `F11` | 查看当前标签的模拟器和固件日志 |
| `F12` | 打开或收起文件管理器 |

**文件管理（N67CN）**：从 `/` 开始浏览，左键进入目录或查看文件，右键点击整行进入管理页。支持搜索、导入、导出、文本预览、重命名和删除。写入权限、可用空间由手环文件系统决定。`/data` 可持久保存，`/system` 只读，`/tmp` 重启后清空。覆盖重要文件前建议先导出备份。

**存档**：按上述目录构建时，存档默认位于仓库根目录的 `saves\`，按机型和固件分开。若将 EXE 和 `guest\` 一起放到独立目录，存档默认位于该目录的 `saves\`。临时运行的修改在退出后丢弃。也可在首次启动前指定独立位置：

```powershell
$env:N67_SAVE_DIR = Join-Path $HOME 'MiBandSaves'
.\rust\target\release\n67sim.exe
```

已配对的 N67CN 默认跳过开机动画。设置 `$env:N67_SKIP_BOOT = '0'` 后重新启动，可查看原始开机过程。

## 构建 Android 版

准备 JDK 17、Gradle 9.5.1（在 `PATH` 中）、Android SDK 37（`platforms;android-37.0`）、Build Tools 36.0.0 和 NDK 28.2.13676358。设置 `JAVA_HOME`、`ANDROID_HOME` 和 `ANDROID_NDK_HOME`。APK 面向 ARM64，最低 Android API 24。

1. 先按上文解包 `guest\`。请使用干净的资源目录，打包时会包含此目录的全部内容。
2. 自行准备 Android ARM64 的 `libunicorn.so`，放在 `rust\vendor\arm64-v8a\`。
3. 执行：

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

`-Check` 只检查 Rust JNI 工程，无需固件和 Unicorn 库。打包脚本会编译原生库并调用 Gradle。调试包输出到 `rust\android\app\build\outputs\apk\debug\app-debug.apk`。`-Release` 生成未签名的发布包，签名材料由使用者自行管理。

## 测试与源码

常规测试自动跳过两项需要真实开机图片和内置表盘的测试。准备好 `guest\` 后可运行完整测试。P67 回归脚本分别检查 BIN 和 ZIP 的首帧、看门狗、执行进度和退出状态，需要图形桌面及 PowerShell 7.2 或更新版本。脚本使用独立工作目录，请将对应平台的 Unicorn 动态库放在可执行文件旁。

```powershell
cargo test --locked --release --manifest-path .\rust\Cargo.toml -- --include-ignored
pwsh -File .\rust\p67-smoke.ps1 -Bin .\p67\vela_ap.bin -Zip .\p67\update.zip
```

| 目录 | 内容 |
| --- | --- |
| [`rust/core`](rust/core) | CPU 接口、固件加载、设备回调、NAND、显示与输入 |
| [`rust/desktop`](rust/desktop) | Windows 窗口、标签、存档、安装和文件管理 |
| [`rust/android`](rust/android) | JNI 桥接层和 Kotlin 应用 |

## GitHub Actions 发行版

`.github/workflows/release.yml` 在 Pull Request、推送到 `main`、推送 `v*` 标签或手动运行时触发。Windows、Linux、macOS 和 Android 共用一份平台矩阵，按以下顺序执行：

1. **检查**：四个平台并行运行 `cargo check --locked`。桌面端还会执行 Release 模式测试，Linux 检查构建脚本语法。任一平台检查失败，整轮发行构建都会跳过。
2. **构建**：全部检查通过后，四个平台并行构建并上传归档：Windows x64 的 ZIP、Linux x64 和 macOS ARM64 的 tar.gz，以及包含 Android ARM64 JNI 动态库的 tar.gz。
3. **发布**：仅对 `v*` 标签，在全部构建成功后发布 GitHub Release。示例：

```bash
git tag v0.1.0
git push origin v0.1.0
```

Android 默认只打包 JNI 动态库。Pull Request 不读取私有资源。其他构建可通过两个 Actions Secrets 启用未签名 APK 构建：`N67_ANDROID_GUEST_URL` 指向包含顶层 `guest/` 目录的 `.tar.gz`，`N67_ANDROID_UNICORN_URL` 直接返回 ARM64 `libunicorn.so`。

APK 内含上述运行资源。仅在确认拥有[再分发权](THIRD_PARTY.md)后，才可将 Actions 仓库变量 `N67_PUBLISH_APK` 设为 `true`，将 APK 加入可下载的 Android 归档。签名材料由发布者自行管理。

## 许可

本项目自有代码采用 [MIT](LICENSE)。Unicorn 及其他依赖各自适用其许可证。固件和厂商资源由权利人保留权利。分享任何包含运行库或固件的构建产物前，请先阅读[第三方组件与资源说明](THIRD_PARTY.md)。
