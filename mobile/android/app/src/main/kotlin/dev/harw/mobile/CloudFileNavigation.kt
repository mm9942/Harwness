package dev.harw.mobile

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
