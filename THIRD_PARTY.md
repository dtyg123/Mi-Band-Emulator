# 第三方组件与资源

本仓库的 [MIT 许可证](LICENSE) 适用于 dtyg123 发布的模拟器源码和文档。下列组件和资源各自保留原有许可与权利。

| 组件 | 用途 | 许可与来源 |
| --- | --- | --- |
| Rust 依赖 | 窗口、字体渲染、镜像读取、压缩、JNI 等 | 确切版本及校验值见 [Cargo.lock](rust/Cargo.lock)。各 crate 的许可证见其清单和所附许可文件。 |
| rfd | Linux 和 macOS 的原生文件选择器 | MIT · 依赖许可证见 [Cargo.lock](rust/Cargo.lock) |
| [dav-server](https://github.com/messense/dav-server-rs) | F12 本机 WebDAV 服务 | [Apache-2.0](LICENSE-APACHE-2.0) |
| bytes、hyper、hyper-util、tokio | HTTP 连接与异步读写 | MIT |
| futures-util、getrandom、tempfile | 请求处理、随机共享名、上传暂存 | MIT 或 Apache-2.0 |
| Android 构建依赖 | Android Gradle 插件、Kotlin 和协程 | 见 [工程配置](rust/android/build.gradle.kts) 和 [应用配置](rust/android/app/build.gradle.kts)，包括 [kotlinx.coroutines](https://github.com/Kotlin/kotlinx.coroutines)（Apache-2.0）。 |

F12 所用 MIT 组件的版权声明（许可正文见 [LICENSE](LICENSE)）：

- bytes: Copyright (c) 2018 Carl Lerche
- hyper: Copyright (c) 2014-2026 Sean McArthur
- hyper-util: Copyright (c) 2023-2025 Sean McArthur
- tokio: Copyright (c) Tokio Contributors
- futures-util: Copyright (c) 2016 Alex Crichton; Copyright (c) 2017 The Tokio Authors
- getrandom: Copyright (c) 2018-2026 The rust-random Project Developers; Copyright (c) 2014 The Rust Project Developers
- tempfile: Copyright (c) 2015 Steven Allen

在 `rust` 目录运行 `cargo metadata --locked --format-version 1` 可查看依赖的 `license`、`license_file` 和来源。打包前还应检查实际目标平台和启用的功能，例如桌面测试使用的 egui 内置字体。

CPU 解释器由本项目用 Rust 实现。仓库和 CI 产物不分发手环固件、系统资源、厂商字体、表盘或配对二维码。请自行取得有权使用的系统包，在首次运行时导入。转交包含自备资源的本地构建前，须确认相应的再分发权并遵守适用许可。

小米、Mi Band 等名称和商标归各自权利人所有，仅用于标明兼容设备。
