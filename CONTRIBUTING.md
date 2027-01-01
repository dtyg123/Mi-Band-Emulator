# 贡献规范（草案）

> 这是一份初稿，后续会根据维护者的补充意见继续调整。项目涉及 Windows、Linux、macOS 和 Android 四个平台，提交前请先确认改动对应的构建与测试范围。

## 1. 参与方式

欢迎提交问题报告、文档修正、测试改进和代码修改。较大的功能、跨平台改动或构建系统改动，建议先创建 Issue 说明目标和方案，再提交 Pull Request。

提交内容应当与项目目标相关，描述清楚改动原因、影响范围和验证结果。对固件、设备数据和第三方组件的使用必须遵守相应授权条件。

## 2. 分支和提交

- 从最新的默认分支创建个人工作分支。
- 一个 Pull Request 聚焦一个主题，避免把无关格式化、重命名或生成文件混入其中。
- 提交信息使用简短、明确的动词开头，例如 `fix: 修复 Android 资源复制`、`build: 增加 macOS 构建`。
- 不要提交构建目录、APK/EXE、动态库、固件、解包后的 `guest/`、存档、日志、密钥或本机路径配置。
- 提交前检查 `git status`，确认没有把本地测试数据或敏感文件加入暂存区。

## 3. 本地开发环境

### Rust 桌面端

Rust workspace 位于 `rust/`，桌面二进制名称为 `n67sim`。

Windows 本地构建和测试：

```powershell
pwsh -NoProfile -File .\rust\build-local.ps1
pwsh -NoProfile -File .\rust\build-local.ps1 -Test
```

Linux 和 macOS 可以使用 Cargo 直接构建桌面包：

```bash
cargo build --manifest-path rust/Cargo.toml --package n67sim --release
```

Linux 需要安装窗口和 OpenGL 相关开发包。具体依赖以 `.github/workflows/release.yml` 为准。

### Android

Android 模块位于 `rust/android/`，当前发行目标为 `arm64-v8a`。本地 Android 构建需要 Java 17、Android SDK、NDK `28.2.13676358` 和 Gradle。

```powershell
pwsh -NoProfile -File .\rust\build-android.ps1
pwsh -NoProfile -File .\rust\build-apk.ps1 -Release
```

Android 构建结束后应以脚本输出的实际 APK 路径为准。Release 构建在未配置签名时可能生成 `app-release-unsigned.apk`。

### 云端构建

`.github/workflows/release.yml` 使用同一份矩阵检查和构建 Windows x64、Linux x64、macOS ARM64 和 Android ARM64。四个平台均执行 `cargo check --locked`，桌面端额外运行 Release 模式测试，Linux 还会检查构建脚本语法。任一检查失败，所有平台都跳过发行构建和发布。

Android 原生库的检查无需私有资源。构建 APK 需要维护者在仓库 Secrets 中配置有权使用的资源地址：

- `N67_ANDROID_GUEST_URL`：受限 `guest` 资源压缩包地址；
- `N67_ANDROID_UNICORN_URL`：Android ARM64 `libunicorn.so` 地址。

Pull Request 或缺少任一 Secret 时，云端只构建 Android Rust 原生库，跳过 APK。不得把资源地址、访问令牌或资源文件写入仓库。APK 会包含固件和 Unicorn；默认只验证打包，只有维护者确认再分发许可并设置仓库变量 `N67_PUBLISH_APK=true` 后才上传 APK。

## 4. 代码和资源要求

- Rust 代码遵循仓库现有模块边界，优先复用共享核心，避免为单个平台复制业务逻辑。
- 涉及动态库加载时，必须同时考虑 Windows、Linux 和 macOS 的库文件命名与查找路径。
- Unicorn 保持独立动态加载，不把它改为静态链接，也不把本机绝对路径写进源码或构建脚本。
- 固件、`guest/`、桌面运行库、Android 运行库和存档属于本地或受限资源，除非维护者明确授权，不得加入提交或公开发布包。
- 新增第三方依赖时说明用途、版本和许可证，并更新 `THIRD_PARTY.md`（如适用）。

## 5. 测试和验证

Pull Request 描述中至少说明：

1. 修改了哪些平台或模块；
2. 执行了哪些构建或测试命令；
3. Windows、Linux、macOS、Android 哪些平台已经验证，哪些平台仍未验证；
4. 是否需要特定固件、设备、存档或环境变量；
5. 是否存在已知限制。

功能改动至少运行受影响模块的测试。构建系统改动应确认对应平台的发行 job 能够完成。涉及 Android 的改动应检查 Rust 动态库、APK 输出和 ABI；涉及桌面的改动应检查目标平台的可执行文件。

## 6. Pull Request 要求

Pull Request 标题应准确概括变更。正文建议包含：

- 变更背景；
- 实现内容；
- 验证命令和结果；
- 资源、权限或兼容性影响；
- 已知问题和后续工作。

CI 必须通过后才能合并。Pull Request、推送到 `main`、推送 `v*` 标签和手动运行都会触发检查。检查全部通过后，四个平台并行构建。只有 `v*` 标签在构建全部成功后才会创建 GitHub Release。

## 7. Issue 和安全问题

普通 Bug 请提供复现步骤、系统版本、应用版本、日志摘要和预期结果。不要在公开 Issue 中上传固件、存档、密钥、设备标识或包含个人数据的日志。

疑似安全问题请通过维护者指定的私下渠道报告，避免在公开 Issue 或 Pull Request 中披露可被利用的细节。

## 8. 行为准则

参与者应保持尊重、具体和可复现的技术讨论。批评应针对代码、文档或方案，避免针对个人。维护者可以关闭重复、缺少必要信息或偏离项目范围的讨论，并在条件允许时说明原因。

## 9. 待维护者补充

- 默认分支和发布分支的正式名称；
- 提交信息是否采用固定格式或 Conventional Commits；
- Issue / Pull Request 模板；
- 代码审查人和合并权限；
- Release APK 的签名、密钥托管和发布审批流程；
- 贡献者许可协议或其他法律条款。
