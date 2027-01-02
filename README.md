# Mi Band Emulator · 小米手环模拟器

用 Rust 实现的 Thumb / Thumb-2 解释器直接运行小米手环固件：把有权使用的固件交给模拟器，就能在电脑或手机上操作一台“虚拟手环”，无需真机即可测试快应用与表盘。

目前完整支持的机型包括 **小米手环 9 Pro（N67CN，3.1.175 原版固件）** 和 **小米手环 10 Pro（P67CN，3.101.042）**。导入时自动识别型号，无需手动选择设备。

**核心特性**

- **直接运行固件**：CPU 解释器加设备回调模拟，指令和外设支持以适配的固件为准
- **Windows 桌面端**：多标签同时运行多台手环，每台独立存档
- **Android 端**：通过 JNI 复用同一套仿真核心
- **模拟交互**：点击拖动画面模拟触摸，支持模拟连接、模拟配对、运动数据和时间设置
- **应用与表盘安装**：预览并安装 `.rpk`、`.face` 或表盘 `.bin`
- **文件管理**：按 F12 在系统文件管理器中直接访问当前手环的文件

> 这是一个非官方项目。固件和厂商资源由权利人保留权利，请自行准备有权使用的固件。

## 快速开始

### 1. 下载模拟器

提供两种下载方式，下载到的文件都按下表选择对应平台：

**方式一：GitHub Release（推荐）**

前往 [Releases 发行版页面](https://github.com/dtyg123/Mi-Band-Emulator/releases)下载对应平台的附件。发行版由 `v*` 标签触发构建并经过完整 CI 检查后发布，适合长期留存。目前正式发行版尚未发布，发布后会自动出现在该页面。

**方式二：Actions 构建产物**

登录 GitHub，打开[最近一次成功的 `main` 构建](https://github.com/dtyg123/Mi-Band-Emulator/actions/workflows/release.yml)，在页面底部的 Artifacts 中下载对应平台的文件。每个平台只需下载一个文件，无需解压。文件有保留期限。

| 平台 | 下载文件 | 启动方式 |
| --- | --- | --- |
| Windows x64 | `mi-band-emulator-windows-x64.exe` | 双击运行 |
| Linux x64 | `mi-band-emulator-linux-x64` | `chmod +x mi-band-emulator-linux-x64 && ./mi-band-emulator-linux-x64` |
| macOS ARM64 | `mi-band-emulator-macos-arm64` | `chmod +x mi-band-emulator-macos-arm64 && ./mi-band-emulator-macos-arm64` |
| Android ARM64 | `mi-band-emulator-android-arm64.apk` | 安装 APK 后打开应用 |

桌面端请先把程序放入独立的可写目录。Linux 和 macOS 的启动命令在该目录中执行。

### 2. 准备固件

首次运行请自行准备有权使用的 **小米手环 9 Pro（N67CN 3.1.175）完整系统 `.bin`** 或 **小米手环 10 Pro（P67CN 3.101.042）原始升级 ZIP**。P67 ZIP 需要在根目录同时包含 `vela_ap.bin` 和 `vela_resource.bin`，其中已经包含 P67 自己的运行资源，可以独立首次启动。构建和常规测试无需固件。

### 3. 首次启动

1. 下载的桌面程序按上表启动。自行从源码构建时，运行 `n67sim`（Windows 为 `n67sim.exe`）。
2. 首次运行若没有基础资源，在“新建设备”页点击选择或拖入 **N67CN 3.1.175 完整系统 .bin** 或 **P67CN 3.101.042 原始升级 ZIP**。核对识别结果，填写名称或保留默认名称，点击“创建设备”。创建完成后回到启动器。也可预先放好 `guest\`、`firmware.bin` 或 `系统.bin`。
3. 选择临时运行或存档，点击“开机”。首次使用时在手环上选择语言，进入“连接设备”，按 **F6** 点击“发起模拟配对”，再在手环上点击“立即体验”。

## 功能支持

启动器中的支持程度描述固件适配情况。各平台提供的操作如下：

| 平台 | 机型及固件 | 功能范围 |
| --- | --- | --- |
| Windows x64 | **小米手环 9 Pro** · N67CN 3.1.175 | **完整支持**：触摸、多标签、存档、模拟连接、运动数据、时间、电源、模拟充电、应用与表盘安装、文件管理 |
| Windows x64 | **小米手环 10 Pro** · P67CN 3.101.042 | **完整支持**：启动、触摸、模拟连接、运动数据、查找手环、时间、电量、电源、存档、应用与表盘安装、文件管理 |
| Linux x64 | 小米手环 9 Pro · N67CN 3.1.175 | 共用桌面核心。文件选择器需要 XDG Desktop Portal |
| macOS ARM64 | 小米手环 9 Pro · N67CN 3.1.175 | 共用桌面核心，使用原生文件选择器 |
| Android ARM64 | 小米手环 9 Pro · N67CN 3.1.175 | 触摸、模拟配对、步数与目标同步、查找手环、重启、关机与系统文件管理（DocumentsProvider）。尚未完成真机验证。 |

## 使用说明

### Windows 操作

| 操作 | 用途 |
| --- | --- |
| 鼠标左键点击或拖动 | 触摸和滑动手环画面 |
| `Ctrl+O` | 选择 `.bin` 或 `.zip`，确认后在新标签中打开 |
| `Enter` / `Esc` | 新建设备页：确认创建 / 取消返回 |
| `Ctrl+T` | 新建同固件的手环标签 |
| `F6` / `F7` | 模拟连接 / 电源 |
| `F8` / `F9` | 运动数据 / 时间设置 |
| `F10` | 预览并安装 `.rpk`、`.face` 或表盘 `.bin` |
| `F11` | 查看当前标签的模拟器和固件日志 |
| `F12` | 用系统文件管理器打开当前手环的根目录 |

### 文件管理

切换到要管理的手环，等开机完成后按 **F12** 或点击 **文件管理**。系统文件管理器会打开手环根目录。直接在这里浏览、预览、复制、移动、重命名或删除文件。将电脑文件拖入手环目录即可写入，复制回电脑即可导出。

每个标签通过独立的本机 WebDAV 连接（`127.0.0.1`）访问运行中固件的文件系统。Windows 使用文件资源管理器，需安装并允许启动 **WebClient** 服务，无需手动映射盘符。等传输结束后再关机、重启或关闭标签。原连接随之失效，再次开机后请重新按 F12。

删除和覆盖会直接更改手环数据，操作前建议备份。使用存档时可保留 `/data` 的更改，临时模式退出后丢弃更改。`/tmp` 重启后清空，9 Pro 的 `/system` 只读。权限由固件决定；模拟器不另设文件大小和目录条目数上限，实际受系统 WebDAV 客户端、文件系统和剩余空间限制。

### 存档

按上述目录构建时，存档默认位于仓库根目录的 `saves\`，按机型和固件分开。若将 EXE 和 `guest\` 一起放到独立目录，存档默认位于该目录的 `saves\`。临时运行的修改在退出后丢弃。也可在首次启动前指定独立位置：

```powershell
$env:N67_SAVE_DIR = Join-Path $HOME 'MiBandSaves'
.\rust\target\release\n67sim.exe
```

N67CN 每次开机和重启都会按固件原始流程显示完整启动动画。

### 新建设备与切换固件

**添加其他机型或版本**：开机前点击 **新建设备** 或 **导入固件**，也可直接把单个 `.bin` / `.zip` 拖入启动器。页面显示文件名、大小、机型、版本和支持程度。校验失败时按页面提示重新选择。名称可留空，手动填写时最多 40 个字符，不能重名。确认创建前可按 `Esc` 取消；首次启动还没有设备时，取消会退出启动器。

**切换设备**：开机前从首页的 **设备** 下拉框选择。启动器把导入的固件复制到可执行文件旁的 `firmwares/`，原文件保持不变；下次打开会恢复上次选择。移动启动器时请一并带上 `firmwares/`、`guest/` 和 `saves/`。如果库里的固件副本丢失或损坏，重新选择相同固件即可按提示修复。

**同一固件下使用不同环境**：选择 **使用存档 → 新建存档**。重复导入同一版本时可点 **切换到该设备并新建存档**，启动器会打开存档表单，开机时才创建存档。一次性体验可选 **临时模式**，退出或返回启动器后会清空本次数据。

**同时运行多台手环**：点击右上角 **打开固件**（`Ctrl+O`），确认后在新标签中打开，已有手环继续运行。点击 **＋**（`Ctrl+T`）可沿用当前固件新开标签。命令行第一个参数或 `N67_AP` 仍可指定外部镜像。

- **小米手环 9 Pro**：可导入完整系统 `.bin`、AP 裸镜像，或根目录包含 `vela_ap.bin` 的升级 ZIP。AP 和升级 ZIP 复用基础系统资源。与原版关键函数布局一致的其他镜像以“兼容模式”运行，隐藏依赖原版固件的应用安装和文件管理入口。
- **小米手环 10 Pro**：请使用下文介绍的配套 AP 和资源镜像。单独的 AP 无法启动。
- **识别失败或版本不兼容**：检查文件是否完整、机型和资源是否匹配。启动器保留当前系统，已识别但不兼容的版本不会加载到其他机型上。固件指纹和布局检查仅用于判断兼容性，请自行确认文件来源。

切换只影响当前标签。原 `guest\` 和已有存档会保留，存档目录仍使用机型代号、AP 长度与 CRC32。开机后将安装包拖入模拟器窗口可预览安装；传输普通文件请拖入 F12 打开的系统文件管理器。

```text
Mi-Band-Emulator/
├── firmware.bin                     # 首次解包使用
├── guest/                           # 解包后生成，保留完整目录
│   ├── data/ota/app/vela_ap.bin
│   └── system/font/MiSans-Medium.ttf
└── rust/target/<平台>/release/
    ├── n67sim                       # Windows 为 n67sim.exe
    └── firmwares/                   # 确认创建后保存固件及 devices.json
```

#### 载入小米手环 10 Pro（P67CN）

可以直接传入 P67CN 3.101.042 的原始升级 ZIP（根目录包含 `vela_ap.bin` 和 `vela_resource.bin`），也可以直接传入与 `vela_resource.bin` 同目录的 `vela_ap.bin`。P67 固件自带运行所需的 ROMFS 和字体资源，不依赖 N67 基础系统。以下文件名为示例：

```powershell
.\rust\target\release\n67sim.exe .\p67\update.zip
.\rust\target\release\n67sim.exe .\p67\vela_ap.bin
```

固件回调依赖特定版本的内存布局。遇到版本不匹配提示时，请检查机型、版本和资源是否配套。

### 脚本与自动化

桌面端（Windows、Linux、macOS）支持在启动前用环境变量编排一次运行，适合用 PowerShell、Python 或 CI 自动完成开机、点击、模拟配对、截图和退出。模拟器没有可供外部实时下发命令的端口，动作都在启动时写入环境变量，由进程按“已发布帧数”到点触发。自动化运行仍会打开窗口，需要图形桌面，Android 端不支持这些变量。

最小示例（PowerShell，在放有 `n67sim.exe` 和 `guest\` 的目录中运行）：

```powershell
$env:N67_TEMPORARY = '1'          # 跳过启动器，直接以临时会话开机
$env:N67_AUTOCLOSE_MS = '12000'   # 12 秒后自动关闭
$env:N67_DUMP_FRAME = Join-Path $PWD 'shot.png'
$env:N67_DUMP_FRAME_AFTER = '30'  # 第 30 帧时保存一张截图
$env:N67_TEST_SEQ = '168,400,2,40;168,400,8,46'  # 第 40 帧按下，第 46 帧抬起
.\n67sim.exe
```

Python 里用 `subprocess.run(..., env={**os.environ, ...})` 可以达到同样效果：

```python
import os, subprocess

env = os.environ | {
    "N67_TEMPORARY": "1",
    "N67_AUTOCLOSE_MS": "12000",
    "N67_DUMP_FRAME": os.path.abspath("shot.png"),
    "N67_DUMP_FRAME_AFTER": "30",
}
subprocess.run(["n67sim.exe"], env=env)
```

#### 启动与退出

| 变量 | 说明 |
| --- | --- |
| 第一个命令行参数 / `N67_AP` | 指定系统文件（完整 `.bin`、升级 ZIP）或 AP 裸镜像，等价于启动器中选择系统。`--license` 仍用于打印许可信息。 |
| `N67_TEMPORARY=1` | 跳过存档选择器，第一台手环以临时会话直接开机，退出后丢弃修改。 |
| `N67_AUTOCLOSE_MS=<毫秒>` | 到达时间后走正常关闭流程并退出。有存档时先保存，临时会话直接丢弃。计时按实际时间，与帧无关。 |
| `N67_SAVE_DIR=<目录>` | 指定存档根目录。 |
| `N67_BATCH=1` | 不弹错误对话框。缺少基础系统时直接报错退出，不会打开文件选择器。 |

#### 画面、日志与蓝牙输出

| 变量 | 说明 |
| --- | --- |
| `N67_DUMP_FRAME=<png>` | 在指定帧保存一张 PNG 截图，尺寸 336×480。 |
| `N67_DUMP_FRAME_AFTER=<帧>` | 与上一项配合使用，默认值为 1，到达该帧时保存一次。 |
| `N67_DUMP_DIR=<目录>` | 每发布一帧保存一张，文件名从 `frame-00001.png` 开始。 |
| `N67_BT_ADDR=<地址>` | 启动 TCP 桥接并监听，例如 `127.0.0.1:4567`，只写端口时等价于本机回环。只接受回环地址。新客户端会先收到最近 256 批记录，之后实时广播。 |
| `N67_HCI_LOG=<文件>` | 把相同的 HCI 记录追加写入文件。 |

每条 HCI 记录是一行 JSON 数组，元素字段为 `sequence`、`address`、`timestamp_ms`、`length` 和 `bytes_hex`。桥接只单向广播抓到的 TX 数据，不接收命令，也不模拟射频、BLE 链路层或 GATT。

#### 操作调度

`N67_TEST_SEQ="x,y,code,frame;..."` 按帧触发动作。每项在已发布帧数达到 `frame` 时执行一次，`frame` 为 0 表示开机流程刚开始，数值按十进制解析，`y` 仅触摸类动作使用。

| `code` | 动作 | 参数 |
| --- | --- | --- |
| `2` / `4` / `8` | 触摸按下 / 移动 / 抬起 | `x,y` 为屏幕坐标，范围 0–335 与 0–479 |
| `64` | 模拟配对或解除配对 | `x=1` 配对，`x=0` 解除 |
| `65` | 电量 | `x=0..100`，`x=-1` 恢复跟随本机 |
| `66` | 时间 | `x` 为 Unix 秒，`x=-1` 恢复跟随本机 |
| `67` | 步数 | `x` 为目标步数 |
| `68` | 步数目标 | `x` 范围 1000–20000，超出按边界截断 |
| `69` | 查找手环 | `x=1` 开始，`x=0` 停止 |
| `70` | 模拟连接 | `x=1` 在线，`x=0` 离线 |
| `71` | 电源 | `x=1` 重启，`x=0` 关机 |
| `72` | 安装应用或表盘 | 读取 `N67_TEST_INSTALL` 指定的包文件 |

另外两个辅助变量：

- `N67_TEST_TOUCH="x,y,start_frame,gap_frames"`：在 `start_frame` 按下一次。只有同时设置 `N67_TEST_TOUCH_UP` 才会在 `gap_frames` 帧后抬起，否则保持按住状态。
- `N67_TEST_INSTALL=<文件>`：供 `code=72` 使用的安装包，支持 `.rpk`、`.face` 和表盘 `.bin`。

#### 注意事项

- 调度与抓帧都以已发布帧数为准。画面完全静止、固件不再刷新时帧数不会增长，后续动作和截图也不会触发，需要先有一次触摸或其他引起刷新的操作。
- 上述调度与抓帧变量只对第一个标签页生效，之后新建的手环标签不受影响。
- Windows 下程序不会弹出控制台窗口，重定向标准输出和标准错误即可收集日志。启动失败时退出码为 1 或 2。运行中引擎错误会写入输出：临时会话自动关闭窗口，存档模式会停留在错误提示页，脚本应结合日志判断结果。
- 环境变量会被子进程继承，多次运行时注意清理或在子进程中单独设置。
- 其它 `N67_TRACE_*`、`N67_TEST_UI`、`N67_HOOK_MASK` 等属于内部调试开关，行为可能随版本变化，不建议脚本依赖。

## 从源码构建

### 在 Windows 上构建

安装 Rust stable（`x86_64-pc-windows-msvc`）、Visual Studio C++ 生成工具和 Windows SDK。以下命令在仓库根目录的 **Developer PowerShell for VS** 中运行。开发环境使用 Rust 1.98 和 PowerShell 7。

```powershell
git clone https://github.com/dtyg123/Mi-Band-Emulator.git
cd Mi-Band-Emulator
cargo build --locked --release --manifest-path .\rust\Cargo.toml
cargo test --locked --release --manifest-path .\rust\Cargo.toml
```

可执行文件位于 `rust\target\release\n67sim.exe`。

### 在 Linux 和 macOS 上构建

Linux 需要 Rust stable、`pkg-config`、`libdbus-1-dev` 和可用的 XDG Desktop Portal。macOS 需要 Rust stable 和 Xcode Command Line Tools。

```bash
git clone https://github.com/dtyg123/Mi-Band-Emulator.git
cd Mi-Band-Emulator
bash ./rust/build-desktop.sh
bash ./rust/build-desktop.sh --test
```

输出位于 `rust/target/<平台目标>/release/`。Linux 和 macOS 使用原生文件对话框选择安装包，也可将安装包拖入窗口。F12 在 macOS 上调用 Finder 挂载 WebDAV，在 Linux 上优先通过 `gio open`（回退 `xdg-open`）打开 `dav://` 地址，需桌面文件管理器支持该协议；Android 通过内置 `DocumentsProvider` 接入系统“文件”应用。

### 构建 Android 版

首次打开 APK 时，从系统文件选择器导入小米手环 9 Pro（N67CN 3.1.175）完整系统包。启动时会显示识别出的机型和版本，之后可点“系统 .bin”查看当前固件、切换到布局兼容的完整系统包或恢复基础系统。Android 目前仅支持完整系统 `.bin`，升级 ZIP 和裸 AP 请使用桌面端。切换会重新启动手环，清空临时运行数据。文件仅在应用私有目录解包，取消或校验失败会保留当前系统。

准备 JDK 17、Gradle 9.5.1（在 `PATH` 中）、Android SDK 37（`platforms;android-37.0`）、Build Tools 36.0.0 和 NDK 28.2.13676358。设置 `JAVA_HOME`、`ANDROID_HOME` 和 `ANDROID_NDK_HOME`。APK 面向 ARM64，最低 Android API 24。

默认 APK 只包含应用及其 ARM64 JNI 库。构建命令：

```powershell
rustup target add aarch64-linux-android
cargo check --locked --manifest-path .\rust\Cargo.toml -p n67-android --target aarch64-linux-android

# 编译原生库，链接器使用 NDK 自带的 clang
cargo build --locked --manifest-path .\rust\Cargo.toml -p n67-android --release --target aarch64-linux-android `
  --config "target.aarch64-linux-android.linker=`"$env:ANDROID_NDK_HOME\toolchains\llvm\prebuilt\windows-x86_64\bin\aarch64-linux-android24-clang.cmd`""

# 打包 APK
cd .\rust\android
gradle assembleDebug --no-daemon --console=plain
```

Linux 和 macOS 可使用等价脚本：

```bash
rustup target add aarch64-linux-android
bash ./rust/build-android.sh
bash ./rust/build-apk.sh
```

上面的 `cargo check` 只检查 Rust JNI 工程，编译原生库和打包需要继续执行后面的 `cargo build` 与 `gradle`。调试包输出到 `rust\android\app\build\outputs\apk\debug\app-debug.apk`。把 Gradle 任务换成 `assembleRelease` 生成未签名的发布包，签名材料由使用者自行管理。

如需在本地测试内置系统，可在 Gradle 任务后追加 `-PincludeGuest=true`。这会把本地 `guest/` 的系统资源加入 APK，请将该包留在本地。

### 测试与源码

常规测试自动跳过两项需要真实开机图片和内置表盘的测试。准备好 `guest\` 后可运行完整测试。P67 回归检查依赖受限固件与图形桌面，只在维护者本地运行，不随仓库分发。

```powershell
cargo test --locked --release --manifest-path .\rust\Cargo.toml -- --include-ignored
```

| 目录 | 内容 |
| --- | --- |
| [`rust/core`](rust/core) | CPU 接口、固件加载、设备回调、NAND、显示与输入 |
| [`rust/desktop`](rust/desktop) | Windows 窗口、标签、存档、安装和文件管理 |
| [`rust/android`](rust/android) | JNI 桥接层和 Kotlin 应用 |

### 扩展机型适配

1. 在 [`firmware.rs`](rust/core/src/firmware.rs) 注册设备配置，填写机型代号、显示名、已验证的 AP 指纹、入口基址、计时参数、NAND 范围及独立存档标识。已有机型的代号和存档标识需保持稳定。
2. 在 [`import.rs`](rust/core/src/import.rs) 校验该版本依赖的固件布局和资源。已知机型的其他版本应先校验再启用对应功能。
3. 在 [`engine.rs`](rust/core/src/engine.rs) 和 [`engine/`](rust/core/src/engine) 实现设备专用的启动、外设、显示与电源回调。补齐导入、存档隔离及真实固件启动测试后，再更新支持范围。只登记型号无法运行新设备的固件。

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

## Star 星图

[![Star 星图](assets/star-history.svg)](https://github.com/dtyg123/Mi-Band-Emulator/stargazers)

## 许可

桌面可执行文件内含许可证和第三方说明，无需导入系统即可查看。Linux 和 macOS 在启动命令后加 `--license`，Windows 在 PowerShell 中运行 `.\mi-band-emulator-windows-x64.exe --license | Out-Host`。

本项目自有代码采用 [MIT](LICENSE)。各依赖适用各自的许可证。固件和厂商资源由权利人保留权利。分享任何包含额外资源的构建产物前，请先阅读[第三方组件与资源说明](THIRD_PARTY.md)。
