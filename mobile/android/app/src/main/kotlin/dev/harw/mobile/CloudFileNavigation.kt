package dev.harw.mobile

import kotlinx.coroutines.CancellationException
import uniffi.harw_mobile_ffi.MobileTerminalException

internal data class CloudCatalogRow(
    val source: CloudFileSource, val exports: List<CloudFileExport>, val issue: CloudFileIssue? = null,
)
/** Keep only a previously authorized source label across temporary outages in the same visit. */
internal fun visibleCloudSources(rows: List<CloudCatalogRow>, previous: Set<String>): List<CloudCatalogRow> =
    rows.filter { it.exports.isNotEmpty() || (it.source.id in previous && it.issue == CloudFileIssue.Offline) }

internal data class CloudCrumb(val id: String?, val label: String, val name: String = label)
internal data class CloudFolder(
    val source: CloudFileSource, val export: CloudFileExport,
    val crumbs: List<CloudCrumb> = listOf(CloudCrumb(null, export.absolutePath ?: if (export.label == "Home") "~" else ".")),
) {
    val displayPath: String
        get() = joinPath(crumbs.drop(1).map { it.label })

    fun copyPath(entry: CloudFileEntry): String = joinPath(crumbs.drop(1).map { it.name } + entry.label)

    private fun joinPath(parts: List<String>): String =
        if (parts.isEmpty()) crumbs.first().label else (listOf(crumbs.first().label.trimEnd('/')) + parts).joinToString("/")

    fun child(entry: CloudFileEntry): CloudFolder? {
        if (!entry.isDirectory) return null
        return copy(crumbs = crumbs + CloudCrumb(entry.reference, cloudDisplayName(entry.label), entry.label))
    }

    fun ancestor(index: Int): CloudFolder? =
        if (index in crumbs.indices) copy(crumbs = crumbs.take(index + 1)) else null

    fun parent(exports: List<CloudFileExport>): CloudFolder? {
        ancestor(crumbs.lastIndex - 1)?.let { return it }
        val path = export.absolutePath?.trimEnd('/')?.takeIf { it.isNotEmpty() } ?: return null
        val parent = path.substringBeforeLast('/', "").ifEmpty { "/" }
        return exports.firstOrNull { it.absolutePath == parent }?.let { CloudFolder(source, it) }
    }
}
internal enum class CloudFilesTab { Devices, Folders, Profiles }

/** The registry key belongs to the in-memory visit. The destination is accepted only for the
 * selected row in the same logical folder while its owner is still current. */
internal data class CloudFileSave<T>(val folder: CloudFolder, val entry: CloudFileEntry, val destination: T? = null) {
    fun valid(current: Boolean, selected: CloudFolder?, page: CloudFilePage?): Boolean =
        current && folder == selected && page?.entries?.contains(entry) == true

    fun receive(uri: T?, current: Boolean, selected: CloudFolder?, page: CloudFilePage?): CloudFileSave<T>? =
        if (destination == null && uri != null && valid(current, selected, page)) copy(destination = uri) else null
}

// ---- from a folder to the terminal and back ----

/** The transfer notification opens the list of transfers with this action. It carries nothing else. */
internal const val OpenCloudTransfersAction = "dev.harw.mobile.OPEN_CLOUD_TRANSFERS"

private const val MaxTerminalFolderBytes = 4096

/** The full path of [folder] on its host, or null if the host did not give a usable one. */
internal fun cloudTerminalFolder(folder: CloudFolder): String? {
    val base = folder.export.absolutePath?.takeIf { it.startsWith("/") } ?: return null
    val names = folder.crumbs.drop(1).map { cloudRemoteName(it.name) ?: return null }
    val root = base.trimEnd('/')
    val path = if (names.isEmpty()) root.ifEmpty { "/" } else root + "/" + names.joinToString("/")
    return path.takeIf { it.encodeToByteArray().size <= MaxTerminalFolderBytes }
}

private fun pathParts(path: String): List<String> = path.split('/').filter { it.isNotEmpty() }

/** The longest export that holds [directory], by whole path parts, and the parts below it. */
internal fun cloudCoveringExport(
    exports: List<CloudFileExport>, directory: String,
): Pair<CloudFileExport, List<String>>? {
    if (!directory.startsWith("/")) return null
    val wanted = pathParts(directory)
    if (wanted.any { it == "." || it == ".." }) return null
    val (export, depth) = exports.mapNotNull { export ->
        val root = pathParts(export.absolutePath?.takeIf { it.startsWith("/") } ?: return@mapNotNull null)
        if (root.size <= wanted.size && wanted.subList(0, root.size) == root) export to root.size else null
    }.maxByOrNull { it.second } ?: return null
    return export to wanted.drop(depth)
}

/** Which of Files and the terminal lies on top, and where Back leads from the terminal. */
internal data class CloudTerminalStack(val filesAbove: Boolean = false, val backToFiles: Boolean = false) {
    fun openFiles() = CloudTerminalStack(filesAbove = true)
    fun openTerminal() = CloudTerminalStack(backToFiles = filesAbove)
    /** Null: the terminal is left as usual. */
    fun terminalBack(): CloudTerminalStack? = if (backToFiles) CloudTerminalStack(filesAbove = true) else null
}

/** Why no terminal can be opened in a folder. */
internal enum class CloudTerminalBlock(val message: Int) {
    Checking(R.string.cloud_terminal_checking),
    NoPath(R.string.cloud_terminal_no_path),
    NoRight(R.string.cloud_terminal_no_right),
    OldHost(R.string.cloud_terminal_old_host),
    Unavailable(R.string.cloud_terminal_unavailable),
}

/** The terminal as Files sees it. */
internal class CloudFolderTerminal(
    val probe: suspend (sourceId: String) -> CloudTerminalBlock?,
    val open: (sourceId: String, directory: String) -> Unit,
)

/** Null: a folder of this host can be opened. It only lists; no session is opened or closed. */
internal suspend fun cloudTerminalBlock(access: PinnedOnionAccess?, sourceId: String): CloudTerminalBlock? {
    if (access == null) return CloudTerminalBlock.Unavailable
    return try {
        val pin = access.sources().singleOrNull { it.serverNodeId == sourceId } ?: return CloudTerminalBlock.Unavailable
        val native = access.openTerminal(pin) ?: return CloudTerminalBlock.Unavailable
        var lease: AutoCloseable? = null
        try {
            lease = access.lease(pin, native::retire) ?: return CloudTerminalBlock.Unavailable
            val directory = native.directory()
            try {
                if (directory.supportsDirectory()) {
                    directory.choices().forEach { it.close() }
                    null
                } else CloudTerminalBlock.OldHost
            } finally {
                directory.close()
            }
        } finally {
            native.retire()
            lease?.close()
            native.close()
        }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: MobileTerminalException.GrantRequired) {
        CloudTerminalBlock.NoRight
    } catch (_: MobileTerminalException.UpdateRequired) {
        CloudTerminalBlock.OldHost
    } catch (_: Exception) {
        CloudTerminalBlock.Unavailable
    }
}
