# 贡献指南

欢迎参与小米手环模拟器的开发。你可以从修复一个 Bug、增加一项功能或翻译几条界面提示开始。**本项目允许使用 AI 辅助贡献。**

## 1. 参与方式

- **修复 Bug**：请写明复现步骤、预期结果和实际表现。修复后按相同步骤复测，条件允许时补充回归测试。
- **增加新功能**：说明使用场景、操作方式和适用平台。较大的功能、跨平台改动或构建系统改动，建议先开 Issue 讨论方案。
- **增加更多语言翻译**：欢迎为模拟器界面、错误提示和使用文档新增语言版本，也可以补全或校对已有译文。请注明目标语言和翻译范围，保留原文中的占位符、命令和快捷键。翻译界面时请检查文字是否被截断或遮挡。

也欢迎通过 Issue 报告问题，或提交 Pull Request 改进文档和测试。

### 使用 AI

可以使用 AI 分析问题、生成或修改代码、编写测试、起草文档和翻译（建议只翻译你熟悉的语言）。提交前请亲自审阅改动，验证代码行为，结合上下文校对译文。你需要对提交内容的准确性和授权情况负责。

使用 AI 服务时，请勿上传受限固件、用户存档、密钥或含个人信息的日志。

## 2. 分支和提交

- 从最新的默认分支创建个人工作分支。
- 一个 Pull Request 聚焦一个主题，避免把无关格式化、重命名或生成文件混入其中。
- 提交信息应简短、明确，例如 `fix: 修复系统导入失败后无法重试的问题`、`feat: 支持拖放导入系统`、`i18n: 新增日语界面翻译`。
- 不要提交构建目录、APK/EXE、动态库、固件、解包后的 `guest/`、存档、日志、密钥或本机路径配置。
- 提交前检查 `git status`，确认没有把本地测试数据或敏感文件加入暂存区。

## 3. 本地开发环境

### Rust 桌面端

Rust workspace 位于 `rust/`，桌面二进制名称为 `n67sim`。

Windows 本地构建和测试：

```powershell
cargo build --locked --release --manifest-path .\rust\Cargo.toml
cargo test --locked --release --manifest-path .\rust\Cargo.toml
```

Linux 和 macOS 可以使用 Cargo 直接构建桌面包：

```bash
cargo build --locked --release --manifest-path rust/Cargo.toml --package n67sim
```

Linux 需要安装窗口和 OpenGL 相关开发包。具体依赖以 `.github/workflows/release.yml` 为准。

### Android

Android 模块位于 `rust/android/`，当前发行目标为 `arm64-v8a`。本地 Android 构建需要 Java 17、Android SDK、NDK `28.2.13676358` 和 Gradle。

Android 原生库和 APK 的完整说明见 README 的“构建 Android 版”一节。Windows 上先编译原生库，再调用 Gradle 打包：

```powershell
cargo build --locked --manifest-path .\rust\Cargo.toml -p n67-android --release --target aarch64-linux-android --config "target.aarch64-linux-android.linker=`"$env:ANDROID_NDK_HOME\toolchains\llvm\prebuilt\windows-x86_64\bin\aarch64-linux-android24-clang.cmd`""
gradle -p .\rust\android assembleRelease --no-daemon --console=plain
```

Linux 和 macOS 可以使用 `rust/build-android.sh` 和 `rust/build-apk.sh`。Release 构建在未配置签名时生成 `rust/android/app/build/outputs/apk/release/app-release-unsigned.apk`。

### 云端构建

`.github/workflows/release.yml` 使用同一份矩阵检查和构建 Windows x64、Linux x64、macOS ARM64 和 Android ARM64。四个平台均执行 `cargo check --locked`，桌面端额外运行 Release 模式测试，Linux 还会检查构建脚本语法。任一检查失败，所有平台都跳过发行构建和发布。Pull Request 只运行这组检查，不构建安装包。

推送 `main`、推送 `v*` 标签或手动运行工作流时，检查通过后才构建并上传安装包。如果一次推送只改了 `.github/workflows/` 下的工作流文件，只运行检查，不构建安装包。每个平台只上传一个原始文件：Windows 的 `.exe`、Linux 和 macOS 的无扩展名可执行文件、Android 的 `.apk`。修改工作流时，请确认从 Actions 下载后无需解压。Linux 和 macOS 下载后可能需要先用 `chmod +x` 赋予执行权限。

普通构建使用临时密钥签署 APK，首次启动由使用者导入自己的系统包。CI 不需要私有运行资源或下载地址。仅推送 `v*` 标签时发布正式 Release，其中 APK 仍需维护者签名。

## 4. 代码和资源要求

- Rust 代码遵循仓库现有模块边界，优先复用共享核心，避免为单个平台复制业务逻辑。
- CPU 指令解释、访存和回调共用 `rust/core/src/cpu.rs` 和 `cpu/` 下的 Rust 实现。修改指令行为时请补充相应的边界测试，避免引入外部 CPU 引擎或本机绝对路径。
- 固件、`guest/`、桌面运行库、Android 运行库和存档属于本地或受限资源，除非维护者明确授权，不得加入提交或公开发布包。
- 新增第三方依赖时说明用途、版本和许可证，并更新 `THIRD_PARTY.md`（如适用）。

## 5. 测试和验证

如果只修改文档或译文，请说明改动范围和校对方式。涉及界面翻译时，请注明实际查看过的平台和页面。

代码或构建相关的 Pull Request 请说明：

1. 修改了哪些平台或模块；
2. 执行了哪些构建或测试命令；
3. Windows、Linux、macOS、Android 哪些平台已经验证，哪些平台仍未验证；
4. 是否需要特定固件、设备、存档或环境变量；
5. 是否存在已知限制。

功能改动至少运行受影响模块的测试。构建系统改动应确认对应平台的发行 job 能够完成。涉及 Android 的改动应检查 Rust 动态库、APK 输出和 ABI。涉及桌面的改动应检查目标平台的可执行文件。

## 6. Pull Request 要求

Pull Request 标题应准确概括变更。正文建议包含：

- 变更背景；
- 实现内容；
- 验证命令和结果；
- 资源、权限或兼容性影响；
- 已知问题和后续工作。

Pull Request 和推送到 `main` 时，如果所有改动都在 `docs/` 下、属于 `.md`、`.mdx`、`.rst`、`.adoc` 文件、属于 Issue 模板或只更新 `assets/` 下的统计图，改动范围判定会得出无需检查，平台检查与构建都不运行。规则统一写在工作流的范围判定步骤里。只要还改动了其他文件，就必须通过 CI 才能合并。手动运行和推送 `v*` 标签不受这条规则影响。

桌面程序会在编译时嵌入 `THIRD_PARTY.md`。单独修改该文件后，新文本会随下一次构建生效。如需立即更新下载文件，可手动运行工作流。

检查全部通过后，四个平台并行构建。只有推送 `v*` 标签且构建全部成功后才会创建 GitHub Release。

## 7. Issue 和安全问题

普通 Bug 请提供复现步骤、系统版本、应用版本、日志摘要和预期结果。不要在公开 Issue 中上传固件、存档、密钥、设备标识或包含个人数据的日志。

疑似安全问题请通过维护者指定的私下渠道报告，避免在公开 Issue 或 Pull Request 中披露可被利用的细节。

## 8. 行为准则

参与者应保持尊重、具体和可复现的技术讨论。批评应针对代码、文档或方案，避免针对个人。维护者可以关闭重复、缺少必要信息或偏离项目范围的讨论，并在条件允许时说明原因。
