package com.n67sim.emulator

/**
 * JNI bridge to the Rust emulator core (libn67_android.so).
 *
 * 命名约定与参考工程 MiCore 一致：Kotlin `object` 的 `external fun`
 * 对应 Rust 侧 `Java_com_n67sim_emulator_NativeBridge_*` 静态导出。
 */
object NativeBridge {
    init {
        System.loadLibrary("n67_android")
    }

    /** 启动引擎。返回句柄（0 = 失败，已抛异常）。 */
    external fun nativeStart(root: String): Long
    external fun nativeFirmwareLabel(handle: Long): String

    external fun nativeImportSystem(source: String, guest: String, reference: String)

    // 与 Rust PowerState 对应；前三个值也可作为电源操作传给 nativePower。
    const val RUNNING = 0
    const val OFF = 1
    const val RESTARTING = 2
    const val SHUTTING_DOWN = 3
    external fun nativePower(handle: Long, command: Int)

    /** 推进一个有界仿真步，返回电源状态。失败时抛出异常。 */
    external fun nativeStep(handle: Long): Int

    /** 取最新发布的 BGR 帧；无新帧时返回 null。 */
    external fun nativeTakeFrame(handle: Long): ByteArray?

    /** 触摸事件：2 按下 / 4 移动 / 8 抬起，坐标为 336x480 设备像素。 */
    external fun nativeTouch(handle: Long, x: Int, y: Int, event: Int)

    /** 自定义时钟（Unix 秒）；-1 表示跟随宿主时间。 */
    external fun nativeSetTime(handle: Long, customEpochSeconds: Long)

    /** 自定义电量百分比 0-100；-1 表示跟随宿主。 */
    external fun nativeSetBattery(handle: Long, customPercent: Int)

    /** 模拟蓝牙配对（true = 已配对）。 */
    external fun nativeSimulatePairing(handle: Long, paired: Boolean)

    /** 本地模拟：link 0 解除配对、1 在线、2 离线。任一参数 -1 表示保留原值。 */
    external fun nativeCompanion(handle: Long, link: Int, steps: Int, goal: Int, find: Int)
    external fun nativeCompanionApplied(handle: Long): Boolean
    external fun nativeFindingBand(handle: Long): Boolean

    /** 引擎统计信息。 */
    external fun nativeStats(handle: Long): String

    /** 关闭引擎。 */
    external fun nativeClose(handle: Long)

    // 共享 VFS 桥接接口（供系统 DocumentsProvider 安全访问运行中手环文件系统）。
    external fun nativeFilesReady(): Boolean
    /** 返回 [isDir(0/1), size, modifiedSec]，路径不存在时返回 null。 */
    external fun nativeFilesStat(path: String): LongArray?
    /** 返回 "{D|F}\t{size}\t{modifiedSec}\t{name}" 格式数组。 */
    external fun nativeFilesList(path: String): Array<String>
    external fun nativeFilesRead(path: String): ByteArray
    external fun nativeFilesWrite(path: String, data: ByteArray)
    external fun nativeFilesMkdir(path: String)
    external fun nativeFilesRename(path: String, newName: String)
    external fun nativeFilesDelete(path: String)
}
