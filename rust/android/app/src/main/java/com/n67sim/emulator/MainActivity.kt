package com.n67sim.emulator

import android.app.Activity
import android.app.AlertDialog
import android.content.pm.ApplicationInfo
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.os.Bundle
import android.graphics.RectF
import android.os.Process
import android.os.SystemClock
import android.util.Log
import android.view.MotionEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.ConcurrentLinkedQueue

class MainActivity : Activity() {
    companion object {
        const val SCREEN_W = 336
        const val SCREEN_H = 480
        const val FRAME_BYTES = SCREEN_W * SCREEN_H * 3
        private val sessionLock = Mutex()
    }

    private lateinit var screenView: ScreenView
    private lateinit var statusText: TextView
    private data class Touch(val x: Int, val y: Int, val code: Int)
    private val touches = ConcurrentLinkedQueue<Touch>()
    private data class CompanionChange(
        val link: Int = -1, val steps: Int = -1, val goal: Int = -1, val find: Int = -1
    )
    private val changes = ConcurrentLinkedQueue<CompanionChange>()
    private var link = 0
    private var steps = 0
    private var syncedSteps = 0
    private var goal = 8000
    private var syncedGoal = 8000
    private var finding = false
    private var pending = false
    private var companionDialog: AlertDialog? = null
    private var bandStatus: TextView? = null
    private var findButton: Button? = null
    private var ready = false
    private var poweredOff = false
    private val powerRequests = Channel<Int>(Channel.CONFLATED)
    private val visible = MutableStateFlow(false)
    private var engineJob: Job? = null
    private val engineScope = CoroutineScope(Dispatchers.Default)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val root = FrameLayout(this)
        root.setBackgroundColor(Color.BLACK)

        screenView = ScreenView()
        val column = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(column)
        column.addView(
            screenView,
            LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f)
        )

        statusText = TextView(this)
        statusText.setTextColor(Color.WHITE)
        statusText.textSize = 13f
        statusText.gravity = android.view.Gravity.CENTER
        statusText.minHeight = (48 * resources.displayMetrics.density).toInt()
        statusText.setOnClickListener {
            if (poweredOff) {
                poweredOff = false
                statusText.text = "正在开机…"
                powerRequests.trySend(NativeBridge.RUNNING)
            } else if (ready) showCompanion()
        }
        column.addView(statusText)

        setContentView(root)

        engineJob = engineScope.launch {
            try {
                sessionLock.withLock {
                    postUi { statusText.text = "正在解压固件资源…" }
                    val rootDir = extractAssets()
                    postUi { statusText.text = "正在启动仿真…" }
                    ensureActive()
                    val handle = NativeBridge.nativeStart(rootDir.absolutePath)
                    check(handle != 0L) { "引擎初始化失败" }
                    try {
                        engineLoop(this, handle)
                    } finally {
                        NativeBridge.nativeClose(handle)
                    }
                }
            } catch (e: kotlinx.coroutines.CancellationException) {
                // Normal shutdown on destroy.
            } catch (e: Throwable) {
                postUi {
                    statusText.text = (if (ready) "引擎错误：" else "启动失败：") + e.message
                    ready = false
                    companionDialog?.dismiss()
                }
            }
        }
    }

    private fun sendCompanion(change: CompanionChange) {
        pending = true
        changes.add(change)
    }

    private fun updateCompanionStatus() {
        val status = when {
            pending -> "等待手环响应…"
            finding -> "正在查找"
            link == 1 -> "已连接 · $steps 步"
            link == 2 -> "已断开 · $steps 步"
            else -> "模拟配对"
        }
        statusText.text = "小米运动健康 · $status  ›"
        bandStatus?.text = if (pending) "等待手环响应…" else
            "手环 $steps 步 · 目标 $syncedGoal 步\n手机已同步 $syncedSteps 步"
        findButton?.text = if (finding) "停止查找" else "查找手环"
    }

    private fun showCompanion() {
        val panel = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val dialog = AlertDialog.Builder(this)
            .setTitle("小米运动健康 · 本地模拟")
            .setView(ScrollView(this).apply { addView(panel) })
            .setNeutralButton("手环电源") { _, _ ->
                AlertDialog.Builder(this)
                    .setTitle("手环电源")
                    .setItems(arrayOf("重启手环", "关闭手环")) { _, choice ->
                        if (ready) powerRequests.trySend(if (choice == 0) NativeBridge.RESTARTING else NativeBridge.OFF)
                    }
                    .setNegativeButton("取消", null).show()
            }
            .setPositiveButton("完成", null).create()
        fun action(label: String, run: () -> Unit): Button = Button(this).apply {
            text = label
            setOnClickListener { if (ready) run() }
            panel.addView(this)
        }
        fun rebuild() {
            findButton = null
            bandStatus = null
            panel.removeAllViews()
            updateCompanionStatus()
            if (link != 1) {
                action(if (link == 0) "发起模拟配对" else "重新连接并同步") {
                    if (link == 0) steps = 3280
                    link = 1
                    syncedSteps = steps
                    syncedGoal = goal
                    sendCompanion(CompanionChange(link, steps, goal))
                    rebuild()
                }
            }
            if (link == 0) return
            bandStatus = TextView(this).apply {
                gravity = android.view.Gravity.CENTER
                panel.addView(this)
            }
            updateCompanionStatus()
            action("模拟行走 100 步") {
                steps = steps.coerceAtMost(Int.MAX_VALUE - 100) + 100
                sendCompanion(CompanionChange(steps = steps))
                rebuild()
            }
            val label = TextView(this).apply { text = "目标步数：$goal" }
            panel.addView(label)
            panel.addView(SeekBar(this).apply {
                max = 38
                progress = (goal - 1000) / 500
                setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                    override fun onProgressChanged(bar: SeekBar, value: Int, user: Boolean) {
                        goal = 1000 + value * 500
                        label.text = "目标步数：$goal"
                    }
                    override fun onStartTrackingTouch(bar: SeekBar) {}
                    override fun onStopTrackingTouch(bar: SeekBar) {}
                })
            })
            if (link == 1) {
                action("同步步数和目标") {
                    syncedSteps = steps
                    syncedGoal = goal
                    sendCompanion(CompanionChange(steps = steps, goal = goal))
                    rebuild()
                }
                findButton = action(if (finding) "停止查找" else "查找手环") {
                    finding = !finding
                    sendCompanion(CompanionChange(find = if (finding) 1 else 0))
                    updateCompanionStatus()
                    if (finding) dialog.dismiss()
                }
                action("断开连接") {
                    link = 2
                    finding = false
                    sendCompanion(CompanionChange(link))
                    rebuild()
                }
            } else {
                action("解除配对并清除示例数据") {
                    link = 0
                    steps = 0
                    syncedSteps = 0
                    goal = 8000
                    syncedGoal = goal
                    sendCompanion(CompanionChange(link))
                    rebuild()
                }
            }
        }
        companionDialog = dialog
        dialog.setOnDismissListener {
            companionDialog = null
            bandStatus = null
            findButton = null
        }
        rebuild()
        dialog.show()
    }

    private suspend fun postUi(action: () -> Unit) {
        withContext(Dispatchers.Main.immediate) { action() }
    }

    private suspend fun engineLoop(scope: CoroutineScope, handle: Long) {
        var nextFrame = 0L
        var dragging = false
        var fastUntil = 0L
        var checkingFind = false
        var awaitingReply = false
        var power = NativeBridge.RUNNING
        while (scope.isActive) {
            if (!visible.value) visible.first { it }
            val command = if (power == NativeBridge.OFF) powerRequests.receive() else powerRequests.tryReceive().getOrNull()
            if (command != null) NativeBridge.nativePower(handle, command)
            while (true) {
                val change = changes.poll() ?: break
                NativeBridge.nativeCompanion(handle, change.link, change.steps, change.goal, change.find)
                awaitingReply = true
            }
            while (true) {
                val touch = touches.poll() ?: break
                if (touch.code == 2) nextFrame = 0L
                dragging = touch.code != 8
                if (!dragging) fastUntil = SystemClock.uptimeMillis() + 250L
                NativeBridge.nativeTouch(handle, touch.x, touch.y, touch.code)
            }
            val state = NativeBridge.nativeStep(handle)
            check(state >= 0) { "仿真步进失败" }
            if (state != power) {
                power = state
                awaitingReply = false
                checkingFind = false
                dragging = false
                fastUntil = 0L
                nextFrame = 0L
                postUi {
                    ready = false
                    pending = false
                    finding = false
                    poweredOff = state == NativeBridge.OFF
                    companionDialog?.dismiss()
                    touches.clear()
                    changes.clear()
                    powerRequests.tryReceive()
                    if (state != NativeBridge.SHUTTING_DOWN) screenView.clearFrame()
                    statusText.text = when (state) {
                        NativeBridge.OFF -> "手环已关机 · 点击开机"
                        NativeBridge.SHUTTING_DOWN -> "正在关闭手环系统…"
                        else -> "正在开机…"
                    }
                }
            }
            if (state == NativeBridge.OFF || state == NativeBridge.RESTARTING) continue
            val now = SystemClock.uptimeMillis()
            if (now >= nextFrame) {
                val applied = awaitingReply && NativeBridge.nativeCompanionApplied(handle)
                val ended = !awaitingReply && checkingFind && !NativeBridge.nativeFindingBand(handle)
                if (applied || ended) {
                    val active = applied && NativeBridge.nativeFindingBand(handle)
                    awaitingReply = false
                    checkingFind = active
                    postUi {
                        // The engine loop waits for this UI callback. A queued
                        // change therefore belongs to a newer request.
                        if (changes.isEmpty()) {
                            pending = false
                            finding = active
                            updateCompanionStatus()
                        }
                    }
                }
                nextFrame = now + if (dragging || now < fastUntil) 16L else 33L
                val frame = NativeBridge.nativeTakeFrame(handle)
                if (frame != null && frame.size == FRAME_BYTES) {
                    // postUi waits for setPixels before the next buffer reuse.
                    val pixels = screenView.toArgb(frame)
                    postUi {
                        if (!ready && state == NativeBridge.RUNNING) {
                            updateCompanionStatus()
                            ready = true
                        }
                        screenView.updateFrame(pixels)
                    }
                }
            }
        }
    }

    /**
     * Extracts the bundled guest assets and the prebuilt Unicorn engine into
     * the app's private storage. Returns the directory that contains `guest/`
     * (the root that nativeStart expects).
     */
    private fun extractAssets(): File {
        val rootDir = File(noBackupFilesDir, "runtime")
        val marker = File(rootDir, ".complete")
        val version = File(applicationInfo.sourceDir).lastModified().toString()
        val unicorn = File(rootDir, "libunicorn.so")
        if (marker.isFile && marker.readText() == version && unicorn.isFile &&
            File(rootDir, "guest/data/ota/app/vela_ap.bin").isFile &&
            File(rootDir, "guest/system/font/MiSans-Medium.ttf").isFile) return rootDir

        check(rootDir.deleteRecursively()) { "无法清理旧资源" }
        copyAssetDir("guest", File(rootDir, "guest"))
        assets.open("libunicorn.so").use { input ->
            FileOutputStream(unicorn).use { output -> input.copyTo(output) }
        }
        marker.writeText(version)
        return rootDir
    }

    private fun copyAssetDir(assetPath: String, target: File) {
        val children = checkNotNull(assets.list(assetPath)) { "无法读取 $assetPath" }
        target.mkdirs()
        for (child in children) {
            val childPath = "$assetPath/$child"
            val childFile = File(target, child)
            val items = assets.list(childPath)
            if (items.isNullOrEmpty()) {
                assets.open(childPath).use { input ->
                    FileOutputStream(childFile).use { output -> input.copyTo(output) }
                }
            } else {
                copyAssetDir(childPath, childFile)
            }
        }
    }

    private fun handleTouch(event: MotionEvent, bounds: RectF): Boolean {
        if (!ready || bounds.isEmpty) return false
        if (event.actionMasked == MotionEvent.ACTION_DOWN && !bounds.contains(event.x, event.y)) return false
        val x = ((event.x - bounds.left) * SCREEN_W / bounds.width()).toInt().coerceIn(0, SCREEN_W - 1)
        val y = ((event.y - bounds.top) * SCREEN_H / bounds.height()).toInt().coerceIn(0, SCREEN_H - 1)
        val code = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> 2
            MotionEvent.ACTION_MOVE -> 4
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> 8
            else -> return true
        }
        touches.add(Touch(x, y, code))
        return true
    }

    override fun onStart() {
        super.onStart()
        visible.value = true
    }

    override fun onStop() {
        visible.value = false
        super.onStop()
    }

    override fun onDestroy() {
        super.onDestroy()
        engineJob?.cancel()
    }

    /** Renders the tightly packed BGR framebuffer as an ARGB bitmap. */
    private inner class ScreenView : View(this@MainActivity) {
        private var bitmap: Bitmap? = null
        // Only the debug measurement launcher requests a single guest draw report.
        private var measureRun = if (applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0) {
            intent.getStringExtra("n67_measure")?.takeIf { it.matches(Regex("[0-9a-f]{32}")) }
        } else null
        private var nonSolid = false

        private val bounds = RectF()
        private val pixels = IntArray(SCREEN_W * SCREEN_H)

        override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
            val scale = minOf(w.toFloat() / SCREEN_W, h.toFloat() / SCREEN_H)
            val left = (w - SCREEN_W * scale) / 2f
            val top = (h - SCREEN_H * scale) / 2f
            bounds.set(left, top, w - left, h - top)
        }

        override fun onTouchEvent(event: MotionEvent) = handleTouch(event, bounds)

        fun clearFrame() {
            bitmap = null
            invalidate()
        }

        fun updateFrame(colors: IntArray) {
            var bmp = bitmap
            if (bmp == null || bmp.width != SCREEN_W || bmp.height != SCREEN_H) {
                bmp = Bitmap.createBitmap(SCREEN_W, SCREEN_H, Bitmap.Config.ARGB_8888)
                bitmap = bmp
            }
            bmp.setPixels(colors, 0, SCREEN_W, 0, 0, SCREEN_W, SCREEN_H)
            if (measureRun != null) nonSolid = colors.any { it != colors[0] }
            invalidate()
        }

        fun toArgb(bgr: ByteArray): IntArray {
            var i = 0
            while (i < pixels.size) {
                val b = bgr[i * 3].toInt() and 0xFF
                val g = bgr[i * 3 + 1].toInt() and 0xFF
                val r = bgr[i * 3 + 2].toInt() and 0xFF
                pixels[i] = Color.argb(255, r, g, b)
                i++
            }
            return pixels
        }

        override fun onDraw(canvas: Canvas) {
            canvas.drawBitmap(bitmap ?: return, null, bounds, null)
            val run = measureRun ?: return
            if (!nonSolid || bounds.isEmpty) return
            measureRun = null
            val ms = SystemClock.uptimeMillis() - Process.getStartUptimeMillis()
            val origin = IntArray(2)
            getLocationOnScreen(origin)
            val rect = android.graphics.Rect()
            bounds.round(rect)
            rect.offset(origin[0], origin[1])
            Log.i("N67Measure", "run=$run pid=${Process.myPid()} drawMs=$ms " +
                "frame=${SCREEN_W}x$SCREEN_H rect=${rect.flattenToString()}")
        }
    }
}
