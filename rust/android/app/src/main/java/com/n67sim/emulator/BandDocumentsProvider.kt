package com.n67sim.emulator

import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.os.CancellationSignal
import android.os.Handler
import android.os.HandlerThread
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.webkit.MimeTypeMap
import kotlinx.coroutines.flow.MutableStateFlow
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.util.concurrent.atomic.AtomicInteger

/**
 * Exposes the running guest filesystem to Android's built-in Files app
 * through the platform Storage Access Framework (zero external dependencies).
 */
class BandDocumentsProvider : DocumentsProvider() {
    companion object {
        const val AUTHORITY = "com.n67sim.emulator.documents"
        const val ROOT_ID = "band_root"
        private const val ROOT_DOC_ID = "/"

        private val DEFAULT_ROOT_PROJECTION = arrayOf(
            Root.COLUMN_ROOT_ID,
            Root.COLUMN_FLAGS,
            Root.COLUMN_ICON,
            Root.COLUMN_TITLE,
            Root.COLUMN_SUMMARY,
            Root.COLUMN_DOCUMENT_ID,
        )

        private val DEFAULT_DOCUMENT_PROJECTION = arrayOf(
            Document.COLUMN_DOCUMENT_ID,
            Document.COLUMN_MIME_TYPE,
            Document.COLUMN_DISPLAY_NAME,
            Document.COLUMN_LAST_MODIFIED,
            Document.COLUMN_FLAGS,
            Document.COLUMN_SIZE,
        )

        private val activeCounter = AtomicInteger(0)
        val activeRequests = MutableStateFlow(0)

        fun notifyRootsChanged(context: Context) {
            context.contentResolver.notifyChange(
                DocumentsContract.buildRootsUri(AUTHORITY),
                null,
            )
        }
    }

    private val ioThread by lazy {
        HandlerThread("band-doc-io").apply { start() }
    }
    private val ioHandler by lazy { Handler(ioThread.looper) }

    override fun onCreate(): Boolean = true

    override fun queryRoots(projection: Array<out String>?): Cursor {
        val result = MatrixCursor(projection ?: DEFAULT_ROOT_PROJECTION)
        if (!NativeBridge.nativeFilesReady()) return result
        val ctx = context ?: return result
        val icon = ctx.applicationInfo.icon.takeIf { it != 0 } ?: android.R.drawable.sym_def_app_icon
        result.newRow().apply {
            add(Root.COLUMN_ROOT_ID, ROOT_ID)
            add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_CREATE or Root.FLAG_LOCAL_ONLY)
            add(Root.COLUMN_ICON, icon)
            add(Root.COLUMN_TITLE, "小米手环文件")
            add(Root.COLUMN_SUMMARY, "运行中的手环文件系统")
            add(Root.COLUMN_DOCUMENT_ID, ROOT_DOC_ID)
        }
        return result
    }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor {
        val path = normalizePath(documentId)
        val meta = withActiveRequest { NativeBridge.nativeFilesStat(path) }
            ?: throw FileNotFoundException("手环路径不存在：$path")
        val result = MatrixCursor(projection ?: DEFAULT_DOCUMENT_PROJECTION)
        appendRow(result, path, meta[0] != 0L, meta[1], meta[2])
        return result
    }

    override fun queryChildDocuments(
        parentDocumentId: String,
        projection: Array<out String>?,
        sortOrder: String?,
    ): Cursor {
        val parent = normalizePath(parentDocumentId)
        val entries = withActiveRequest { NativeBridge.nativeFilesList(parent) }
        val result = MatrixCursor(projection ?: DEFAULT_DOCUMENT_PROJECTION)
        for (raw in entries) {
            val parts = raw.split('\t', limit = 4)
            if (parts.size != 4) continue
            val isDir = parts[0] == "D"
            val size = parts[1].toLongOrNull() ?: 0L
            val modified = parts[2].toLongOrNull() ?: 0L
            val name = parts[3]
            appendRow(result, childPath(parent, name), isDir, size, modified)
        }
        return result
    }

    override fun openDocument(
        documentId: String,
        mode: String,
        signal: CancellationSignal?,
    ): ParcelFileDescriptor {
        val path = normalizePath(documentId)
        if (path == ROOT_DOC_ID) throw FileNotFoundException("不能直接打开根目录")
        val ctx = context ?: throw FileNotFoundException("Provider context unavailable")
        val accessMode = ParcelFileDescriptor.parseMode(mode)
        val isWrite = mode.contains('w')
        val truncate = mode.contains('t')
        val cache = File.createTempFile("band-doc-", ".tmp", ctx.cacheDir)
        try {
            if (!isWrite || !truncate) {
                val stat = withActiveRequest { NativeBridge.nativeFilesStat(path) }
                if (stat == null) {
                    if (!isWrite) throw FileNotFoundException("手环文件不存在：$path")
                } else {
                    if (stat[0] != 0L) throw FileNotFoundException("目标是目录：$path")
                    val bytes = withActiveRequest { NativeBridge.nativeFilesRead(path) }
                    cache.writeBytes(bytes)
                }
            }
            return ParcelFileDescriptor.open(cache, accessMode, ioHandler) { error ->
                try {
                    if (isWrite && error == null) {
                        val bytes = cache.readBytes()
                        withActiveRequest { NativeBridge.nativeFilesWrite(path, bytes) }
                    }
                } catch (_: Throwable) {
                    // Errors during close cannot be rethrown across Binder onClose.
                } finally {
                    cache.delete()
                }
            }
        } catch (e: FileNotFoundException) {
            cache.delete()
            throw e
        } catch (e: Throwable) {
            cache.delete()
            throw FileNotFoundException(e.message ?: "无法打开手环文件").apply { initCause(e) }
        }
    }

    override fun createDocument(
        parentDocumentId: String,
        mimeType: String,
        displayName: String,
    ): String {
        val path = childPath(normalizePath(parentDocumentId), displayName)
        withActiveRequest {
            if (mimeType == Document.MIME_TYPE_DIR) {
                NativeBridge.nativeFilesMkdir(path)
            } else {
                NativeBridge.nativeFilesWrite(path, ByteArray(0))
            }
        }
        return path
    }

    override fun renameDocument(documentId: String, displayName: String): String {
        val path = normalizePath(documentId)
        if (path == ROOT_DOC_ID) throw UnsupportedOperationException("不能重命名根目录")
        val cleanName = validateSegment(displayName)
        withActiveRequest { NativeBridge.nativeFilesRename(path, cleanName) }
        val parent = path.substringBeforeLast('/', "").ifEmpty { ROOT_DOC_ID }
        return childPath(parent, cleanName)
    }

    override fun deleteDocument(documentId: String) {
        val path = normalizePath(documentId)
        if (path == ROOT_DOC_ID) throw UnsupportedOperationException("不能删除根目录")
        withActiveRequest { NativeBridge.nativeFilesDelete(path) }
    }

    private fun <T> withActiveRequest(block: () -> T): T {
        activeRequests.value = activeCounter.incrementAndGet()
        return try {
            block()
        } catch (e: IllegalStateException) {
            throw FileNotFoundException(e.message ?: "手环文件系统不可用").apply { initCause(e) }
        } catch (e: IOException) {
            throw FileNotFoundException(e.message ?: "手环文件读写失败").apply { initCause(e) }
        } finally {
            activeRequests.value = activeCounter.decrementAndGet().coerceAtLeast(0)
        }
    }

    private fun appendRow(
        cursor: MatrixCursor,
        path: String,
        isDir: Boolean,
        size: Long,
        modifiedSec: Long,
    ) {
        val name = if (path == ROOT_DOC_ID) "小米手环" else path.substringAfterLast('/')
        val mime = if (isDir) Document.MIME_TYPE_DIR else guessMimeType(name)
        val flags = if (isDir) {
            if (path == ROOT_DOC_ID) {
                Document.FLAG_DIR_SUPPORTS_CREATE
            } else {
                Document.FLAG_DIR_SUPPORTS_CREATE or
                    Document.FLAG_SUPPORTS_DELETE or
                    Document.FLAG_SUPPORTS_RENAME
            }
        } else {
            Document.FLAG_SUPPORTS_WRITE or
                Document.FLAG_SUPPORTS_DELETE or
                Document.FLAG_SUPPORTS_RENAME
        }
        cursor.newRow().apply {
            add(Document.COLUMN_DOCUMENT_ID, path)
            add(Document.COLUMN_DISPLAY_NAME, name)
            add(Document.COLUMN_MIME_TYPE, mime)
            add(Document.COLUMN_SIZE, if (isDir) 0L else size)
            add(Document.COLUMN_LAST_MODIFIED, if (modifiedSec > 0L) modifiedSec * 1000L else null)
            add(Document.COLUMN_FLAGS, flags)
        }
    }

    private fun guessMimeType(name: String): String {
        val ext = name.substringAfterLast('.', "").lowercase()
        if (ext.isEmpty()) return "application/octet-stream"
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "application/octet-stream"
    }

    private fun normalizePath(raw: String): String {
        if (raw.isEmpty() || raw == ROOT_DOC_ID) return ROOT_DOC_ID
        val parts = raw.split('/').filter { it.isNotEmpty() }
        val stack = ArrayList<String>(parts.size)
        for (part in parts) {
            when (part) {
                "." -> {}
                ".." -> if (stack.isNotEmpty()) stack.removeAt(stack.lastIndex)
                else -> stack.add(validateSegment(part))
            }
        }
        return if (stack.isEmpty()) ROOT_DOC_ID else "/" + stack.joinToString("/")
    }

    private fun childPath(parent: String, name: String): String {
        val clean = validateSegment(name)
        return if (parent == ROOT_DOC_ID) "/$clean" else "$parent/$clean"
    }

    private fun validateSegment(name: String): String {
        if (name.isEmpty() || name == "." || name == ".." || '/' in name || '\u0000' in name) {
            throw IllegalArgumentException("无效的文件名：$name")
        }
        return name
    }
}
