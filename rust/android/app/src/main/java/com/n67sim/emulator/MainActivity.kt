package com.n67sim.emulator

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.net.Uri
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.graphics.RectF
import android.os.Process
import android.os.SystemClock
import android.provider.DocumentsContract
import android.util.Log
import android.view.MotionEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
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
        private val importLock = Mutex()
        private const val PICK_SYSTEM = 67
        private const val IMPORT_PREFIX = "n67-import-"
        private const val IMPORT_MARKER = ".n67-generated-v1"
        private val nandCache = Regex("""\.n67sim-nand-\d+-\d+\.bin""")
    }

    private lateinit var screenView: ScreenView
    private lateinit var statusText: TextView
    private lateinit var filesButton: Button
    private lateinit var systemButton: Button
    private val systemPrefs by lazy { getSharedPreferences("firmware", MODE_PRIVATE) }
    private val systems get() = File(noBackupFilesDir, "systems")
    private enum class SwitchMode { INSTALL_BASE, USE_ALTERNATE, RESTORE }
    private data class SystemSwitch(val root: File, val mode: SwitchMode)
    private var requestedSystem: SystemSwitch? = null
    private var firmwareLabel: String? = null
    private var importing = false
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
        val controls = LinearLayout(this).apply { gravity = android.view.Gravity.CENTER_VERTICAL }
        controls.addView(statusText, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        filesButton = Button(this).apply {
            text = "文件管理"
            isAllCaps = false
            setOnClickListener { openBandFiles() }
        }
        controls.addView(filesButton)
        systemButton = Button(this).apply {
            text = "系统"
            isAllCaps = false
            isEnabled = false
            setOnClickListener {
                if (requestedSystem == null) showSystems() else {
                    requestedSystem = null
                    engineScope.cancel()
                    recreate()
                }
            }
        }
        controls.addView(systemButton)
        column.addView(controls)

        setContentView(root)

        val request = lastNonConfigurationInstance as? SystemSwitch
        requestedSystem = request
        engineScope.launch {
            var switching = request != null
            try {
                sessionLock.withLock {
                    postUi { statusText.text = "正在检查系统…" }
                    val handle = importLock.withLock {
                        ensureActive()
                        cleanUnusedSystems(requestedSystem?.root)
                        val rootDir = request?.root ?: activeSystem()
                        if (rootDir == null) {
                            postUi {
                                if (importing || requestedSystem != null) return@postUi
                                statusText.text = "请导入小米手环 9 Pro 完整系统 .bin 或 10 Pro 升级 .zip"
                                systemButton.isEnabled = true
                                if (savedInstanceState == null && !isFinishing) showSystems()
                            }
                            return@launch
                        }
                        check(hasSystem(rootDir)) { "系统资源不完整，请重新导入或恢复默认系统" }
                        postUi {
                            statusText.text = "正在启动仿真…"
                            if (request != null) {
                                systemButton.text = "取消切换"
                                systemButton.isEnabled = true
                            }
                        }
                        ensureActive()
                        NativeBridge.nativeStart(rootDir.absolutePath).also {
                            check(it != 0L) { "引擎初始化失败" }
                        }
                    }
                    try {
                        val label = NativeBridge.nativeFirmwareLabel(handle)
                        postUi {
                            firmwareLabel = label
                            statusText.text = "正在启动：$label"
                            if (request == null && !importing && requestedSystem == null) systemButton.isEnabled = true
                        }
                        // nativeStart only runs the first CPU slice. A later step can
                        // still fail before the guest has produced a usable frame.
                        engineLoop(this, handle) {
                            if (request != null) {
                                postUi { systemButton.isEnabled = false }
                                importLock.withLock {
                                    ensureActive()
                                    saveSystem(request)
                                    switching = false
                                    cleanUnusedSystems(request.root)
                                }
                                postUi {
                                    requestedSystem = null
                                    Toast.makeText(this@MainActivity, label, Toast.LENGTH_LONG).show()
                                    systemButton.text = "系统"
                                    systemButton.isEnabled = true
                                }
                            }
                        }
                    } finally {
                        NativeBridge.nativeClose(handle)
                        BandDocumentsProvider.notifyRootsChanged(this@MainActivity)
                    }
                }
            } catch (e: kotlinx.coroutines.CancellationException) {
                // Normal shutdown on destroy.
            } catch (e: Throwable) {
                if (switching) {
                    postUi {
                        requestedSystem = null
                        Toast.makeText(this@MainActivity, "切换失败：${e.message}", Toast.LENGTH_LONG).show()
                        recreate()
                    }
                    return@launch
                }
                postUi {
                    statusText.text = (if (ready) "引擎错误：" else "启动失败：") + e.message
                    if (!importing && requestedSystem == null) systemButton.isEnabled = true
                    ready = false
                    companionDialog?.dismiss()
                }
            }
        }
    }

    // Carry the request across further configuration changes until the first
    // frame. Process death before confirmation falls back to the saved choice.
    override fun onRetainNonConfigurationInstance(): Any? = requestedSystem

    private fun switchSystem(request: SystemSwitch) {
        requestedSystem = request
        systemButton.isEnabled = false
        recreate()
    }

    private fun saveSystem(request: SystemSwitch) {
        val oldBase = systemPrefs.getString("base", null)
        val oldSelected = systemPrefs.getString("selected", null)
        val edit = systemPrefs.edit()
        when (request.mode) {
            SwitchMode.INSTALL_BASE -> edit.putString("base", request.root.name).remove("selected")
            SwitchMode.USE_ALTERNATE -> edit.putString("selected", request.root.name)
            SwitchMode.RESTORE -> edit.remove("selected")
        }
        // Never retire the old directory before the replacement is durable.
        if (!edit.commit()) {
            // SharedPreferences can update its in-memory map even on a failed write.
            systemPrefs.edit().putString("base", oldBase).putString("selected", oldSelected).commit()
            error("无法保存系统选择，请检查可用空间")
        }
    }

    private fun showSystems() {
        val base = defaultSystem()
        val imported = systemPrefs.contains("selected")
        val dialog = AlertDialog.Builder(this)
            .setTitle(when {
                base == null -> "导入基础系统"
                imported -> "当前系统：备用"
                else -> "当前系统：默认"
            })
            .setMessage(if (base == null) {
                "请选择你有权使用的 9 Pro（N67CN 3.1.175）完整系统 .bin 或 10 Pro（P67CN 3.101.042）原始升级 .zip。首次导入后将用作默认系统。"
            } else {
                firmwareLabel?.let { "$it\n\n" }.orEmpty() +
                    "请选择 9 Pro 完整系统 .bin 或 10 Pro 原始升级 .zip。切换成功后会重启手环，当前临时数据将清空。"
            })
            .setPositiveButton("导入系统") { _, _ ->
                val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "*/*"
                }
                try {
                    startActivityForResult(intent, PICK_SYSTEM)
                } catch (_: android.content.ActivityNotFoundException) {
                    Toast.makeText(this, "未找到系统文件选择器", Toast.LENGTH_LONG).show()
                }
            }
            .setNegativeButton("取消", null)
        if (imported && base != null) dialog.setNeutralButton("恢复默认") { _, _ ->
            switchSystem(SystemSwitch(base, SwitchMode.RESTORE))
        }
        dialog.show()
    }

    @Deprecated("Framework Activity uses onActivityResult for the document picker")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != PICK_SYSTEM || resultCode != RESULT_OK) return
        val uri = data?.data ?: return
        if (importing || requestedSystem != null) return
        importing = true
        systemButton.isEnabled = false
        systemButton.text = "校验中…"
        engineScope.launch(Dispatchers.IO) {
            try {
                importLock.withLock {
                    val request = importSystem(uri)
                    postUi { switchSystem(request) }
                }
            } catch (e: kotlinx.coroutines.CancellationException) {
                throw e
            } catch (e: Exception) {
                postUi {
                    importing = false
                    systemButton.isEnabled = true
                    systemButton.text = "系统"
                    Toast.makeText(this@MainActivity, "导入失败：${e.message}", Toast.LENGTH_LONG).show()
                }
            }
        }
    }

    private suspend fun importSystem(uri: Uri): SystemSwitch {
        val base = defaultSystem()
        val file = File.createTempFile("system-", ".bin", cacheDir)
        try {
            checkNotNull(contentResolver.openInputStream(uri)) { "无法读取文件" }.use { input ->
                file.outputStream().use { output ->
                    val buffer = ByteArray(64 * 1024)
                    var total = 0L
                    while (true) {
                        kotlinx.coroutines.currentCoroutineContext().ensureActive()
                        val count = input.read(buffer)
                        if (count < 0) break
                        total += count
                        check(total <= 256L * 1024 * 1024) { "系统文件过大" }
                        output.write(buffer, 0, count)
                    }
                }
            }
            val dest = prepareSystem { guest ->
                NativeBridge.nativeImportSystem(
                    file.absolutePath, guest.absolutePath, base?.resolve("guest")?.absolutePath.orEmpty()
                )
            }
            return SystemSwitch(dest, if (base == null) SwitchMode.INSTALL_BASE else SwitchMode.USE_ALTERNATE)
        } finally {
            file.delete()
        }
    }

    private fun hasSystem(root: File) =
        root.resolve("guest/data/ota/app/vela_ap.bin").isFile &&
            root.resolve("guest/system/font/MiSans-Medium.ttf").isFile

    private fun defaultSystem(): File? {
        systemPrefs.getString("base", null)?.let { id ->
            File(systems, id).takeIf(::hasSystem)?.let { return it }
        }
        // Preserve a completed extraction from older APKs across upgrades.
        return File(noBackupFilesDir, "runtime").takeIf { it.resolve(".complete").isFile && hasSystem(it) }
    }

    private fun activeSystem(): File? {
        systemPrefs.getString("selected", null)?.let { return File(systems, it) }
        defaultSystem()?.let { return it }
        if (assets.list("")?.contains("guest") != true) return null
        val root = prepareSystem { copyAssetDir("guest", it) }
        saveSystem(SystemSwitch(root, SwitchMode.INSTALL_BASE))
        return root
    }

    private fun prepareSystem(populate: (File) -> Unit): File {
        val root = File(systems.canonicalFile, IMPORT_PREFIX + java.util.UUID.randomUUID())
        check(root.mkdirs()) { "无法创建系统目录" }
        try {
            val marker = root.resolve(IMPORT_MARKER)
            marker.writeText("staging")
            populate(root.resolve("guest"))
            check(hasSystem(root)) { "系统包缺少 AP 或字体资源" }
            marker.writeText(systemInventory(root))
            return root
        } catch (e: Throwable) {
            root.deleteRecursively()
            throw e
        }
    }

    // Only the original extraction is disposable. Additional files (including
    // saves), changed files, unreadable subtrees and directory links veto removal.
    private fun systemInventory(root: File): String = root.walkTopDown()
        .onEnter { check(it.canonicalFile == it) { "系统目录包含链接" }; true }
        .onFail { _, error -> throw error }
        .filterNot { it == root || (it.parentFile == root && it.isFile &&
            (it.name == IMPORT_MARKER || nandCache.matches(it.name))) }
        .map {
            val attributes = if (it.isDirectory) "dir" else "${it.length()}:${it.lastModified()}"
            "$attributes:${it.relativeTo(root).path}"
        }
        .sorted().joinToString("\n")

    // Called under both locks. No older native handle can still own a NAND
    // cache here. Never sweep legacy UUID folders or the extracted runtime.
    private fun cleanUnusedSystems(inFlight: File?) {
        val keep = setOf(systemPrefs.getString("base", null), systemPrefs.getString("selected", null), inFlight?.name)
        for (dir in systems.listFiles().orEmpty()) {
            if (!dir.name.startsWith(IMPORT_PREFIX) || dir.name in keep) continue
            try {
                val root = File(systems.canonicalFile, dir.name)
                val marker = root.resolve(IMPORT_MARKER)
                if (root.canonicalFile != root || !marker.isFile || marker.canonicalFile != marker) continue
                val original = marker.readText()
                val inventory = systemInventory(root)
                if (original == "staging") {
                    // Interrupted extraction, never opened by the engine.
                    val entries = root.listFiles() ?: continue
                    if (entries.any { it != marker && it.name != "guest" && !it.name.startsWith(".guest-import-") }) continue
                } else if (original.isEmpty() || inventory != original) continue
                root.deleteRecursively()
            } catch (e: Exception) {
                Log.w("N67System", "保留无法确认内容的系统目录：${dir.name}", e)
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

    private fun openBandFiles() {
        if (!ready || !NativeBridge.nativeFilesReady()) {
            Toast.makeText(this, "请等待手环启动完成后再打开文件管理。", Toast.LENGTH_SHORT).show()
            return
        }
        BandDocumentsProvider.notifyRootsChanged(this)
        val rootUri = DocumentsContract.buildRootUri(
            BandDocumentsProvider.AUTHORITY,
            BandDocumentsProvider.ROOT_ID,
        )
        val docUri = DocumentsContract.buildDocumentUri(BandDocumentsProvider.AUTHORITY, "/")
        val intents = buildList {
            add(Intent(Intent.ACTION_VIEW).setDataAndType(rootUri, DocumentsContract.Root.MIME_TYPE_ITEM))
            add(Intent(Intent.ACTION_VIEW).setData(rootUri))
            add(Intent(Intent.ACTION_VIEW).setData(docUri))
            add(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    putExtra(DocumentsContract.EXTRA_INITIAL_URI, rootUri)
                }
            })
        }
        for (intent in intents) {
            try {
                startActivity(intent)
                return
            } catch (_: android.content.ActivityNotFoundException) {
                // Try the next standard system Files entry point.
            }
        }
        Toast.makeText(
            this,
            "未找到系统文件管理器，可在系统「文件」应用侧边栏中打开「小米手环文件」。",
            Toast.LENGTH_LONG,
        ).show()
    }

    private suspend fun postUi(action: () -> Unit) {
        withContext(Dispatchers.Main.immediate) { action() }
    }

    private suspend fun engineLoop(scope: CoroutineScope, handle: Long, onFirstFrame: suspend () -> Unit) {
        var waitingForFrame = true
        var nextFrame = 0L
        var dragging = false
        var fastUntil = 0L
        var checkingFind = false
        var awaitingReply = false
        var power = NativeBridge.RUNNING
        while (scope.isActive) {
            if (!visible.value && BandDocumentsProvider.activeRequests.value <= 0) {
                combine(visible, BandDocumentsProvider.activeRequests) { vis, req -> vis || req > 0 }
                    .first { it }
            }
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
                    BandDocumentsProvider.notifyRootsChanged(this@MainActivity)
                    statusText.text = when (state) {
                        NativeBridge.OFF -> "手环已关机 · 点击开机"
                        NativeBridge.SHUTTING_DOWN -> "正在关闭手环系统…"
                        else -> "正在开机…"
                    }
                }
            }
            if (state == NativeBridge.OFF || state == NativeBridge.RESTARTING) continue
            if (!visible.value) continue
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
                    if (waitingForFrame && state == NativeBridge.RUNNING) {
                        onFirstFrame()
                        waitingForFrame = false
                    }
                    postUi {
                        if (!ready && state == NativeBridge.RUNNING) {
                            updateCompanionStatus()
                            ready = true
                            BandDocumentsProvider.notifyRootsChanged(this@MainActivity)
                        }
                        screenView.updateFrame(pixels)
                    }
                }
            }
        }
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
        engineScope.cancel()
        if (::screenView.isInitialized) screenView.clearFrame()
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
            bitmap?.recycle()
            bitmap = null
            invalidate()
        }

        fun updateFrame(colors: IntArray) {
            var bmp = bitmap
            if (bmp == null || bmp.isRecycled || bmp.width != SCREEN_W || bmp.height != SCREEN_H) {
                bmp?.recycle()
                bmp = Bitmap.createBitmap(SCREEN_W, SCREEN_H, Bitmap.Config.ARGB_8888)
                bitmap = bmp
            }
            bmp.setPixels(colors, 0, SCREEN_W, 0, 0, SCREEN_W, SCREEN_H)
            if (measureRun != null) nonSolid = colors.any { it != colors[0] }
            invalidate()
        }

        fun toArgb(bgr: ByteArray): IntArray {
            var i = 0
            var src = 0
            val count = pixels.size
            while (i < count) {
                val b = bgr[src].toInt() and 0xFF
                val g = bgr[src + 1].toInt() and 0xFF
                val r = bgr[src + 2].toInt() and 0xFF
                pixels[i] = (0xFF shl 24) or (r shl 16) or (g shl 8) or b
                i++
                src += 3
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
