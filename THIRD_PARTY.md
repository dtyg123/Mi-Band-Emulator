# 第三方组件与资源

本仓库的 [MIT 许可证](LICENSE) 适用于 dtyg123 发布的模拟器源码和文档。下列组件和资源各自保留原有许可与权利。

| 组件 | 用途 | 许可与来源 |
| --- | --- | --- |
| Unicorn Engine | Windows 和 Android 运行时动态加载的 CPU 仿真引擎 | [上游 GPLv2 许可](https://github.com/unicorn-engine/unicorn/blob/master/COPYING) · [上游源码](https://github.com/unicorn-engine/unicorn) |
| Rust 依赖 | 窗口、字体渲染、镜像读取、压缩、JNI 等 | 确切版本及校验值见 [Cargo.lock](rust/Cargo.lock)。各 crate 的许可证见其清单和所附许可文件。 |
| rfd | Linux 和 macOS 的原生文件选择器 | MIT · 依赖许可证见 [Cargo.lock](rust/Cargo.lock) |
| Android 构建依赖 | Android Gradle 插件、Kotlin 和协程 | 见 [工程配置](rust/android/build.gradle.kts) 和 [应用配置](rust/android/app/build.gradle.kts)，包括 [kotlinx.coroutines](https://github.com/Kotlin/kotlinx.coroutines)（Apache-2.0）。 |

在 `rust` 目录运行 `cargo metadata --locked --format-version 1` 可查看依赖的 `license`、`license_file` 和来源。打包前还应检查实际目标平台和启用的功能，例如桌面测试使用的 egui 内置字体。

仓库不分发 Unicorn 库、手环固件、系统资源、字体、表盘或配对二维码。请自行取得有权使用的文件。Android 构建会把本地 `guest/` 和 `libunicorn.so` 打入 APK，供本地测试。公开或转交包含这些文件的包之前，须确认相应的再分发权，并遵守适用的第三方许可，包括 GPLv2 对组合分发、许可声明及相应源码的要求。动态加载本身不免除这些义务。

小米、Mi Band 等名称和商标归各自权利人所有，仅用于标明兼容设备。
